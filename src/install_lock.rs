//! Coordinate the managed installer with builds using this account, even
//! when their targets and caches differ.
use anyhow::{Context, Result};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::OnceLock;

// POSIX locks belong to the process. Opening and closing a second descriptor
// for the same file would release the first lock. Keep one until exit.
static GUARD: OnceLock<File> = OnceLock::new();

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

pub fn enter() -> Result<()> {
    let Some(home) = std::env::home_dir().filter(|p| p.is_absolute()) else {
        return Ok(());
    };
    let path = home.join(".local/state/jato/install.lock");
    let Some(file) = open(&path).with_context(|| format!("opening {}", path.display()))? else {
        return Ok(());
    };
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
    GUARD.set(file).expect("one install lock per command");

    // execve can load the old image while the installer has the write lock.
    // After admission, dispatch only with the image now at the install path.
    #[cfg(target_os = "linux")]
    if let Some(installed) = crate::roots::own_jato_paths().first() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::process::CommandExt;
        let running = std::fs::metadata("/proc/self/exe")?;
        let current = installed.metadata().with_context(|| {
            format!(
                "checking the installed Jato at {} after admission",
                installed.display()
            )
        })?;
        if (running.dev(), running.ino()) != (current.dev(), current.ino()) {
            let mut args = std::env::args_os();
            let mut cmd = std::process::Command::new(installed);
            if let Some(arg0) = args.next() {
                cmd.arg0(arg0);
            }
            return Err(cmd.args(args).exec()).context("starting the installed Jato after upgrade");
        }
    }
    Ok(())
}

/// When Cargo takes over this process, retain its lock through exec. A
/// forked compiler or detached test child cannot retain a POSIX lock after
/// the owning process exits. During Jato's own spawns the fd is CLOEXEC.
pub fn retain_for_exec() -> io::Result<()> {
    if let Some(file) = GUARD.get()
        && unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) } == -1
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
