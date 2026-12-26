//! A managed target is a disposable materialization, never the evidence for
//! a hit. Only complete manifests in the object store can supply a build.
//! The previous successful materialization is retained for rollback. Cargo
//! sees the same absolute name on every invocation, including a cache miss.
use crate::{CargoOptions, command};
use anyhow::{Context, Result, bail, ensure};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn active() -> bool {
    env::var_os("JATO_MANAGED").is_some_and(|v| v == "1")
}

pub const HELP: &str = "\
Usage
  jato managed [dev] build|check|clippy|test|run|bench [CARGO ARGS...]
  jato managed cargo [+TOOLCHAIN] COMMAND [ARGS...]
  jato managed path      Print this checkout's private target directory
  jato managed clean     Remove its working files, keeping cached results

Each command starts with an empty private target. A matching build restores
from the cache. Cargo plans an edit and runs programs and tests live.
JATO_MANAGED=1 selects this policy for ordinary build commands. Omit
--target-dir. The private target takes precedence over build directories
set in the environment and Cargo configuration.
";

fn workspace(args: &[OsString]) -> Result<PathBuf> {
    let cwd = env::current_dir()?;
    let mut start = cwd.clone();
    let mut words = args.iter().take_while(|a| *a != "--");
    while let Some(word) = words.next() {
        let mut fields = word.as_bytes().splitn(2, |b| *b == b'=');
        let option = fields.next().unwrap_or_default();
        let value = fields.next().map(OsStr::from_bytes);
        match option {
            b"--target-dir" | b"--artifact-dir" | b"--out-dir" | b"-C" => {
                bail!(
                    "managed builds own their output directory. Omit {}",
                    word.to_string_lossy()
                );
            }
            b"--manifest-path" => {
                let path = value
                    .or_else(|| words.next().map(OsString::as_os_str))
                    .context("--manifest-path needs a file")?;
                start = cwd.join(path);
                start.pop();
            }
            b"--config" => {
                let entry = value
                    .or_else(|| words.next().map(OsString::as_os_str))
                    .and_then(OsStr::to_str)
                    .context("managed builds need an inline --config setting")?;
                let table = entry
                    .parse::<toml::Table>()
                    .context("managed builds need an inline --config setting")?;
                ensure!(
                    !table.contains_key("include")
                        && table.get("build").is_none_or(|b| {
                            ["build-dir", "target-dir", "artifact-dir"]
                                .iter()
                                .all(|k| b.get(k).is_none())
                        }),
                    "a --config override could redirect managed outputs"
                );
            }
            _ => {}
        }
    }
    Ok(crate::roots::workspace_above(&start)
        .unwrap_or(start)
        .canonicalize()?)
}

fn remove(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(dir),
        Ok(_) => fs::remove_file(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Keep the target beside the cache. The observer deliberately ignores
/// the cache itself. A private directory is installed with its identity
/// already in place. Never adopt an unmarked target or follow a substitute.
pub(crate) struct Checkout {
    root: PathBuf,
    lock: File,
}

impl Checkout {
    fn acquire(work: &Path) -> Result<Self> {
        let cache = crate::cache_dir()?;
        crate::cas::make_cache_dir(&cache)?;
        let cache = cache.canonicalize()?;
        ensure!(
            !work.starts_with(&cache),
            "managed sources cannot be inside the cache"
        );
        let mut hash = blake3::Hasher::new_derive_key("jato managed target v1");
        for p in [cache.as_path(), work] {
            command::field(&mut hash, p.as_os_str().as_bytes());
        }
        let id = hash.finalize().to_hex();
        let parent = cache.parent().context("cache directory needs a parent")?;
        let root = parent.join(format!(".jato-managed-{}", &id[..32]));
        if matches!(fs::symlink_metadata(&root), Err(ref e) if e.kind() == io::ErrorKind::NotFound)
        {
            let fresh = tempfile::Builder::new()
                .prefix(".jato-init-")
                .tempdir_in(parent)?;
            fs::set_permissions(
                fresh.path(),
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )?;
            let mut owner = File::create_new(fresh.path().join("owner"))?;
            owner.write_all(id.as_bytes())?;
            owner.sync_all()?;
            File::open(fresh.path())?.sync_all()?;
            match rustix::fs::renameat_with(
                rustix::fs::CWD,
                fresh.path(),
                rustix::fs::CWD,
                &root,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {
                    let _ = fresh.keep();
                }
                Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let lock = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&root)
            .with_context(|| format!("opening private target {}", root.display()))?;
        let meta = lock.metadata()?;
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "managed directory is not private: {}",
            root.display()
        );
        lock.lock()?;
        let current = fs::symlink_metadata(&root)?;
        ensure!(
            current.dev() == meta.dev() && current.ino() == meta.ino() && current.is_dir(),
            "managed directory changed while waiting for its lock"
        );
        let owner = root.join("owner");
        let key = fs::symlink_metadata(&owner)
            .with_context(|| format!("unrecognized managed directory {}", root.display()))?;
        ensure!(
            key.is_file() && key.len() == id.len() as u64 && fs::read(&owner)? == id.as_bytes(),
            "unrecognized managed directory {}",
            root.display()
        );
        let this = Self { root, lock };
        this.recover()?;
        Ok(this)
    }

    fn current(&self) -> PathBuf {
        self.root.join("current")
    }
    pub(crate) fn target(&self) -> PathBuf {
        self.current().join("target")
    }

    // A rename is the commit point. Before it, even if the supervisor
    // was killed, 'previous' says to discard the interrupted generation.
    fn recover(&self) -> Result<()> {
        let previous = self.root.join("previous");
        if previous.try_exists()? {
            ensure!(
                fs::symlink_metadata(&previous)?.is_dir(),
                "invalid managed backup"
            );
            remove(&self.current())?;
            fs::rename(previous, self.current())?;
            self.lock.sync_all()?;
        }
        remove(&self.root.join("retired"))?;
        Ok(())
    }

    fn begin(&self) -> Result<()> {
        let current = self.current();
        if !current.try_exists()? {
            fs::create_dir(&current)?;
        }
        ensure!(
            fs::symlink_metadata(&current)?.is_dir(),
            "invalid managed generation"
        );
        fs::rename(&current, self.root.join("previous"))?;
        self.lock.sync_all()?;
        fs::create_dir(&current)?;
        Ok(())
    }

    pub(crate) fn reset(&self) -> Result<()> {
        // An interrupted CAS restore may have staged siblings of target.
        remove(&self.current())?;
        fs::create_dir(self.current())?;
        Ok(())
    }

    fn commit(&self) -> Result<()> {
        let retired = self.root.join("retired");
        fs::rename(self.root.join("previous"), &retired)?;
        self.lock.sync_all()?;
        if let Err(e) = remove(&retired) {
            command::log("managed", format_args!("cleanup deferred: {e}"));
        }
        Ok(())
    }

    // On supervisor death an orphaned Cargo must finish using this
    // directory before recovery can take it away. Only pass the lock to
    // the writer, never to a separate command started by the supervisor.
    pub(crate) fn attach(&self, cmd: &mut Command) {
        let fd = self.lock.as_raw_fd();
        // SAFETY: the caller holds the lock until spawn returns. fcntl
        // is async-signal-safe and the descriptor belongs to this child.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

pub fn run(args: &[OsString], options: CargoOptions) -> Result<i32> {
    if args.is_empty() || matches!(args[0].to_str(), Some("help" | "--help" | "-h")) {
        return crate::say(HELP);
    }
    let args = args
        .strip_prefix(&[OsString::from("cargo")])
        .unwrap_or(args);
    let mut options = options;
    let args = if args.first().is_some_and(|a| a == "dev") {
        options.dev = true;
        &args[1..]
    } else {
        args
    };
    ensure!(
        env::var_os("JATO_SESSION").is_none(),
        "cannot start a managed build inside another build"
    );
    let work = workspace(args)?;
    let checkout = Checkout::acquire(&work)?;
    if args.len() == 1 && args[0] == "path" {
        let mut stdout = io::stdout().lock();
        stdout.write_all(checkout.target().as_os_str().as_bytes())?;
        stdout.write_all(b"\n")?;
        return Ok(0);
    }
    if args.len() == 1 && args[0] == "clean" {
        remove(&checkout.current())?;
        return Ok(0);
    }
    let (at, name) = crate::subcommand(args).context(HELP)?;
    let replay = match name {
        "build" | "b" | "check" | "c" | "clippy" => true,
        "test" | "t" | "bench" => args[..args.iter().position(|a| a == "--").unwrap_or(args.len())]
            .iter()
            .any(|a| a == "--no-run"),
        "run" | "r" => false,
        _ => bail!("{HELP}"),
    };
    crate::install_lock::enter()?;
    crate::why::begin(name);
    let mut cmd = crate::native_cargo(args, options)?;
    let wrap = !crate::caller_wraps_rustc(args, &env::current_dir()?)
        && !env::var_os("JATO_DISABLE").is_some_and(|v| v == "1");
    if wrap {
        cmd.env("RUSTC_WRAPPER", crate::install_lock::executable()?);
    }
    let target = checkout.target();
    cmd.env("CARGO_TARGET_DIR", &target)
        .env("CARGO_BUILD_TARGET_DIR", &target)
        .env("CARGO_BUILD_BUILD_DIR", &target);
    let exact = wrap && replay && !crate::requires_original_command(args, at, name);
    checkout.begin()?;
    let result = crate::session::managed(cmd, &checkout, exact);
    if matches!(result, Ok(0)) {
        checkout.commit()?;
    } else {
        checkout
            .recover()
            .context("restoring the previous managed build")?;
    }
    result
}
