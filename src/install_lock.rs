//! Admit a command under the account's install lock. Once every later
//! invocation can use a leased executable, the installer is free to publish.
use anyhow::{Context, Result};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// POSIX locks belong to the process. Opening and closing a second descriptor
// for the same file would release the first lock. Keep one until exit.
#[derive(Debug)]
struct Guard {
    file: File,
    image: Option<PathBuf>,
}

static GUARD: OnceLock<Guard> = OnceLock::new();

pub fn executable() -> io::Result<PathBuf> {
    match image() {
        Some(path) => Ok(path.to_owned()),
        None => std::env::current_exe(),
    }
}

pub fn image() -> Option<&'static Path> {
    GUARD.get()?.image.as_deref()
}

fn open(path: &Path) -> io::Result<Option<File>> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    match opts.open(path) {
        Ok(file) => return Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    // A new lock-aware binary may have been installed directly from an
    // archive. Register its first build before a managed installer arrives.
    let created = DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path.parent().unwrap())
        .and_then(|()| {
            opts.write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
        });
    match created {
        Ok(file) => Ok(Some(file)),
        // A read-only home can use an existing guard; if none can be created
        // here, builds using a separate writable cache still work.
        Err(e)
            if matches!(e.raw_os_error(), Some(libc::EROFS | libc::EACCES))
                && !path.try_exists()? =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn shared(file: &File, path: &Path) -> Result<()> {
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "expected a regular file at {}",
        path.display()
    );
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_RDLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    loop {
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLKW, &lock) } != -1 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err).with_context(|| format!("locking {}", path.display()));
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) use linux::{
    compiler_images, hold_previous, previous_for_script, previous_images, script_image,
};

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::{self, Metadata, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::os::unix::process::CommandExt;
    use std::time::SystemTime;

    fn id(meta: &Metadata) -> (u64, u64) {
        (meta.dev(), meta.ino())
    }

    fn reexec(path: &Path) -> io::Error {
        let mut args = std::env::args_os();
        let mut cmd = std::process::Command::new(path);
        if let Some(arg0) = args.next() {
            cmd.arg0(arg0);
        }
        cmd.args(args).exec()
    }

    // Keep the handoff to a child process within the grace period without
    // writing on every invocation.
    fn renew(file: &File, held: &Metadata) {
        if held
            .modified()
            .is_ok_and(|time| time.elapsed().is_ok_and(|age| age.as_secs() >= 3600))
        {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }

    fn lease(dir: &Path) -> Result<File> {
        let path = dir.join("lease");
        // A prune can unlink an old lease between open and lock. A new
        // one is protected by the grace period, so one retry suffices.
        for _ in 0..2 {
            let file = open(&path)?.context("cannot create image lease")?;
            shared(&file, &path)?;
            let held = file.metadata()?;
            if path.symlink_metadata().is_ok_and(|m| id(&m) == id(&held)) {
                anyhow::ensure!(
                    dir.symlink_metadata()?.is_dir(),
                    "expected an image directory"
                );
                renew(&file, &held);
                return Ok(file);
            }
        }
        anyhow::bail!("expired image lease")
    }

    fn owned(path: &Path) -> Option<Metadata> {
        let meta = path.symlink_metadata().ok()?;
        (meta.uid() == unsafe { libc::geteuid() }).then_some(meta)
    }

    fn private(dir: &Path) -> Option<Metadata> {
        owned(dir).filter(|m| m.is_dir() && m.mode() & 0o077 == 0)
    }

    fn source(dir: &Path) -> Option<(PathBuf, SystemTime)> {
        let pinned = private(dir)?.modified().ok()?;
        let link = dir.join("source");
        if !owned(&link)?.is_symlink() {
            return None;
        }
        let path = fs::read_link(link).ok()?;
        path.is_absolute().then_some((path, pinned))
    }

    // An old spelling can identify a previous compiler invocation. Only
    // the current image is ever used to launch Jato's helpers.
    struct Images<'a> {
        root: &'a Path,
        public: PathBuf,
        running: (u64, u64),
        lease: (u64, u64),
    }

    impl Images<'_> {
        fn current() -> Option<Images<'static>> {
            let guard = GUARD.get()?;
            Self::for_image(guard.image.as_ref()?, id(&guard.file.metadata().ok()?))
        }

        fn for_image(image: &'static Path, lease: (u64, u64)) -> Option<Images<'static>> {
            let dir = image.parent()?;
            let root = dir.parent()?;
            let (public, _) = source(dir)?;
            let installed = crate::roots::startup_jato_paths().first()?;
            let running = id(&fs::metadata("/proc/self/exe").ok()?);
            if private(root).is_none()
                || (installed != image && installed != &public)
                || id(&owned(image)?) != running
            {
                return None;
            }
            Some(Images {
                root,
                public,
                running,
                lease,
            })
        }

        fn check(&self, image: &Path) -> Option<(Metadata, SystemTime)> {
            let dir = image.parent()?;
            let name = dir.file_name()?.to_str()?;
            let (dev, ino) = name.split_once('-')?;
            let dev = u64::from_str_radix(dev, 16).ok()?;
            let ino = u64::from_str_radix(ino, 16).ok()?;
            if (dev, ino) == self.running
                || name != format!("{dev:x}-{ino:x}")
                || dir.parent()? != self.root
                || !image.ends_with("jato")
            {
                return None;
            }
            let (public, pinned) = source(dir)?;
            if public != self.public {
                return None;
            }
            // A hard link proves its original identity. An EXDEV copy's
            // name describes the source inode, which we can no longer check.
            let file = owned(image)?;
            if !file.is_file() || file.mode() & 0o100 == 0 || id(&file) != (dev, ino) {
                return None;
            }
            let lease = owned(&dir.join("lease"))?;
            (lease.is_file() && lease.nlink() == 1 && id(&lease) != self.lease)
                .then_some((lease, pinned))
        }

        fn retained(&self) -> Vec<(SystemTime, SystemTime, PathBuf)> {
            let Ok(entries) = fs::read_dir(self.root) else {
                return Vec::new();
            };
            entries
                .take(4096)
                .flatten()
                .filter_map(|entry| {
                    let image = entry.path().join("jato");
                    let (lease, installed) = self.check(&image)?;
                    Some((installed, lease.modified().unwrap_or(installed), image))
                })
                .collect()
        }

        fn recent(&self) -> Vec<PathBuf> {
            // An upgrade lookup can renew several old leases. That must
            // not push the last installation out of the search. Pinning
            // creates the directory entries, renewing only touches the
            // lease file. Both times rank candidates, neither proves a hit.
            let mut retained = self.retained();
            retained.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.2.cmp(&a.2)));
            let mut found: Vec<_> = retained
                .iter()
                .take(8)
                .map(|(_, _, path)| path.clone())
                .collect();
            retained.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
            for (_, _, image) in retained.into_iter().take(8) {
                if !found.contains(&image) {
                    found.push(image);
                }
            }
            found
        }

        fn hold(&self, image: &Path) -> Option<File> {
            let (before, _) = self.check(image)?;
            // Pin the name with O_PATH before opening a lock descriptor.
            // Even if a name was swapped, closing an O_PATH descriptor
            // cannot release the running process's POSIX lease.
            let path = File::from(
                rustix::fs::open(
                    image.with_file_name("lease"),
                    rustix::fs::OFlags::PATH
                        | rustix::fs::OFlags::NOFOLLOW
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                )
                .ok()?,
            );
            if id(&path.metadata().ok()?) != id(&before) {
                return None;
            }
            let file = File::open(format!("/proc/self/fd/{}", path.as_raw_fd())).ok()?;
            crate::ofd_lock::fcntl_ofd_type(&file, libc::F_OFD_SETLK, libc::F_RDLCK as _, 0)
                .ok()?;
            let held = file.metadata().ok()?;
            if id(&held) != id(&self.check(image)?.0) {
                return None;
            }
            renew(&file, &held);
            Some(file)
        }
    }

    // A live script supervisor runs through the image leased by the
    // outer supervisor. It has no install lock of its own. Verify that
    // image and its lease before considering any other name.
    fn script_installation() -> Option<(&'static Path, Images<'static>)> {
        let image = crate::roots::startup_jato_paths().first()?;
        let held = owned(&image.with_file_name("lease"))?;
        if !image.ends_with("jato") || !held.is_file() || held.nlink() != 1 {
            return None;
        }
        Some((image, Images::for_image(image, id(&held))?))
    }

    pub(crate) fn script_image() -> Option<&'static Path> {
        script_installation().map(|(image, _)| image)
    }

    pub(crate) fn previous_for_script(
        mut matches: impl FnMut(&Path) -> bool,
    ) -> Option<(PathBuf, File)> {
        let (_, images) = script_installation()?;
        for prior in images.recent() {
            if matches(&prior)
                && let Some(lease) = images.hold(&prior)
            {
                return Some((prior, lease));
            }
        }
        None
    }

    pub(crate) fn previous_images() -> Vec<PathBuf> {
        Images::current().map(|i| i.recent()).unwrap_or_default()
    }

    // An old compiler can still name the first installation that warmed
    // a checkout. It cannot be republished under a different environment.
    // Once per supervisor, try the retained images from the same bounded
    // directory scan. Only matching launch environments need a lease.
    pub(crate) fn compiler_images() -> Vec<PathBuf> {
        let Some(images) = Images::current() else {
            return Vec::new();
        };
        let mut retained = images.retained();
        retained.sort_unstable_by(|a, b| b.cmp(a));
        retained.into_iter().map(|(_, _, path)| path).collect()
    }

    pub(crate) fn hold_previous(path: &Path) -> Option<File> {
        Images::current()?.hold(path)
    }

    fn digest(path: &Path) -> io::Result<blake3::Hash> {
        Ok(blake3::Hasher::new()
            .update_reader(File::open(path)?)?
            .finalize())
    }

    // Only used on EXDEV. A copy cannot keep the original inode from
    // being recycled, so distinguish images by the digest as well.
    fn copied(images: &Path, name: &str) -> Result<(PathBuf, File)> {
        let source = Path::new("/proc/self/exe");
        let hash = digest(source)?;
        let dir = images.join(format!("{name}-{hash}"));
        let file = lease(&dir)?;
        let image = dir.join("jato");
        if !image.try_exists()? {
            let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
            io::copy(&mut File::open(source)?, &mut tmp)?;
            tmp.as_file()
                .set_permissions(Permissions::from_mode(0o500))?;
            // Close the writer before publication so concurrent startups
            // can exec immediately. Check the winning copy in either case.
            if let Err(e) = tmp.into_temp_path().persist_noclobber(&image)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
        anyhow::ensure!(
            image.symlink_metadata()?.is_file() && digest(&image)? == hash,
            "different executable at {}",
            image.display()
        );
        Ok((image, file))
    }

    fn pin(images: &Path, installed: &Path, running: &Metadata) -> Result<(PathBuf, File)> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(images)?;
        let images = images.canonicalize()?;
        // A re-exec after a cross-device copy already
        // runs from an image. Acquire our own lease before the parent exits.
        if let Some(dir) = installed.parent()
            && dir.parent() == Some(&images)
            && installed.ends_with("jato")
        {
            return Ok((installed.to_owned(), lease(dir)?));
        }

        // A hard link keeps the inode alive and keeps the observer's
        // executable identity check valid without re-exec or hashing.
        let name = format!("{:x}-{:x}", running.dev(), running.ino());
        let dir = images.join(&name);
        let file = lease(&dir)?;
        let image = dir.join("jato");
        match fs::hard_link(installed, &image) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => return copied(&images, &name),
            Err(e) => return Err(e.into()),
        }
        let pinned = image.symlink_metadata()?;
        anyhow::ensure!(
            pinned.is_file() && id(&pinned) == id(running),
            "wrong executable image"
        );
        rustix::fs::accessat(
            rustix::fs::CWD,
            &image,
            rustix::fs::Access::EXEC_OK,
            rustix::fs::AtFlags::EACCESS,
        )?;
        Ok((image, file))
    }

    pub(super) fn admit(state: &Path) -> Result<Option<Guard>> {
        // execve can load the old image while the installer has the write
        // lock. Only dispatch with the image at the path after admission.
        let Some(installed) = crate::roots::startup_jato_paths().first() else {
            return Ok(None);
        };
        let running = fs::metadata("/proc/self/exe")?;
        let current = installed.metadata().with_context(|| {
            format!(
                "checking the installed Jato at {} after admission",
                installed.display()
            )
        })?;
        if id(&running) != id(&current) {
            return Err(reexec(installed)).context("starting the installed Jato after upgrade");
        }
        // On read-only or noexec homes and unmanaged installations that
        // cannot be pinned, keep the shared install lock as before.
        let (image, file) = match pin(&state.join("images"), installed, &running) {
            Ok(pair) => pair,
            Err(e) => {
                crate::command::log("install", format!("keeping install lock: {e:#}"));
                return Ok(None);
            }
        };
        if image != *installed {
            // Remember the public spelling for later commands launched via
            // the image. Never follow this link to start a helper.
            let _ = symlink(installed, image.with_file_name("source"));
            if id(&image.metadata()?) != id(&running) {
                // The observer compares executable identities. The supervisor
                // and its wrappers must both be running the verified copy.
                let error = reexec(&image);
                crate::command::log("install", format!("keeping install lock: {error}"));
                return Ok(None);
            }
        }
        Ok(Some(Guard {
            file,
            image: Some(image),
        }))
    }

    #[test]
    fn only_previous_images_of_this_installation_can_be_held() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("images");
        let public = tmp.path().join("installed");
        let mut paths = Vec::new();
        for age in 0..21 {
            fs::write(&public, b"program").unwrap();
            fs::set_permissions(&public, Permissions::from_mode(0o700)).unwrap();
            let (path, lease) = pin(&root, &public, &public.metadata().unwrap()).unwrap();
            symlink(&public, path.with_file_name("source")).unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(age);
            File::open(path.parent().unwrap())
                .unwrap()
                .set_modified(when)
                .unwrap();
            lease.set_modified(when).unwrap();
            paths.push(path);
            fs::remove_file(&public).unwrap();
        }
        let current = paths.pop().unwrap();
        let images = Images {
            root: current.parent().unwrap().parent().unwrap(),
            public,
            running: id(&current.metadata().unwrap()),
            lease: id(&current.with_file_name("lease").metadata().unwrap()),
        };
        assert!(images.hold(&current).is_none());
        paths.reverse();
        assert_eq!(images.recent(), paths[..8]);
        // Simulate another checkout reusing eight earlier images.
        // The most recent install still has to be reachable as well.
        for (i, path) in paths.iter().rev().take(8).enumerate() {
            File::open(path.with_file_name("lease"))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(50 + i as u64))
                .unwrap();
        }
        assert_eq!(images.recent(), [&paths[..8], &paths[12..]].concat());
        let old = &paths[0];
        let held = images.hold(old).unwrap();
        let writer = File::options()
            .write(true)
            .open(old.with_file_name("lease"))
            .unwrap();
        let prune =
            || crate::ofd_lock::fcntl_ofd_type(&writer, libc::F_OFD_SETLK, libc::F_WRLCK as _, 0);
        assert!(prune().is_err());
        drop(held);
        prune().unwrap();
        assert!(images.hold(old).is_none());
        drop(writer);
        let link = old.with_file_name("source");
        fs::remove_file(&link).unwrap();
        symlink("/somewhere/else", &link).unwrap();
        assert!(images.hold(old).is_none());
        fs::rename(&paths[1], &paths[2]).unwrap();
        assert!(images.hold(&paths[2]).is_none());
        let lease = paths[3].with_file_name("lease");
        fs::remove_file(&lease).unwrap();
        symlink(current.with_file_name("lease"), &lease).unwrap();
        assert!(images.hold(&paths[3]).is_none());
    }

    #[test]
    fn cross_device_images_are_verified_and_reused_by_children() {
        let tmp = tempfile::tempdir().unwrap();
        let running = fs::metadata("/proc/self/exe").unwrap();
        let images = tmp.path().join("images");
        // Linking the procfs symlink itself into the temp directory gets
        // EXDEV even on a machine with only one writable filesystem.
        let (image, file) = pin(&images, Path::new("/proc/self/exe"), &running).unwrap();
        assert_ne!(id(&image.metadata().unwrap()), id(&running));
        assert_eq!(
            digest(&image).unwrap(),
            digest(Path::new("/proc/self/exe")).unwrap()
        );
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        drop(file);
        let (child, file) = pin(&images, &image, &image.metadata().unwrap()).unwrap();
        assert_eq!(child, image);
        assert!(file.metadata().unwrap().modified().unwrap() > std::time::SystemTime::UNIX_EPOCH);
        drop(file);
        fs::remove_file(&image).unwrap();
        fs::write(&image, "different").unwrap();
        assert!(pin(&images, Path::new("/proc/self/exe"), &running).is_err());
    }
}

pub fn enter() -> Result<()> {
    let Some(home) = std::env::home_dir().filter(|p| p.is_absolute()) else {
        return Ok(());
    };
    let path = home.join(".local/state/jato/install.lock");
    let Some(file) = open(&path).with_context(|| format!("opening {}", path.display()))? else {
        return Ok(());
    };
    shared(&file, &path)?;
    #[cfg(target_os = "linux")]
    let pinned = linux::admit(path.parent().unwrap())?;
    #[cfg(not(target_os = "linux"))]
    let pinned = None;
    // With a leased image, drop the account-wide lock here.
    GUARD
        .set(pinned.unwrap_or(Guard { file, image: None }))
        .expect("one install lock per command");
    Ok(())
}

/// When Cargo takes over this process, retain its lock through exec. A
/// forked compiler or detached test child cannot retain a POSIX lock after
/// the owning process exits. During Jato's own spawns the fd is CLOEXEC.
pub fn retain_for_exec() -> io::Result<()> {
    if let Some(Guard { file, .. }) = GUARD.get()
        && unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
