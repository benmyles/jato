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
  jato managed [--shared] dev [CARGO BUILD ARGS...]    Fast development build
  jato managed [--shared] [dev] build|check|clippy|test|run|bench [CARGO ARGS...]
  jato managed cargo [+TOOLCHAIN] COMMAND [ARGS...]
  jato managed diag [OPTIONS] [FILES...]   Check through Cargo in a private target
  jato managed path      Print this checkout's private target directory
  jato managed clean     Remove its working files, keeping cached results

With --shared, self-contained projects see fixed workspace and output names
in a private Linux mount namespace. Use the same option for run and test.
Each command starts with an empty private target. A matching build restores
from the cache. On an edit Cargo plans the build and Jato reuses individual
compiler results. Cargo runs programs and tests live.
JATO_MANAGED=1 selects this policy for ordinary build commands. Omit
--target-dir. The private target takes precedence over build directories
set in the environment and Cargo configuration.
";

/// Cargo always owns the plan on a miss. A command that executes user
/// code can still reuse the compilers Cargo starts to build that code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reuse {
    Live,
    Compilers,
    BuildAndCompilers,
}

impl Reuse {
    fn for_command(args: &[OsString], at: usize, name: &str) -> Result<Self> {
        let only_builds = match name {
            "test" | "t" | "bench" => args[at + 1..]
                .iter()
                .take_while(|a| *a != "--")
                .any(|a| a == "--no-run"),
            "run" | "r" => false,
            _ => true,
        };
        if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
            || crate::caller_wraps_rustc(args, &env::current_dir()?)
        {
            Ok(Self::Live)
        } else if only_builds
            && env::var_os("JATO_WHOLE_BUILDS").is_none_or(|v| v != "0")
            && !crate::requires_original_command(args, at, name)
        {
            Ok(Self::BuildAndCompilers)
        } else {
            Ok(Self::Compilers)
        }
    }
}

fn workspace(args: &[OsString], shared: bool) -> Result<PathBuf> {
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
                ensure!(
                    !shared || !Path::new(path).is_absolute(),
                    "use a workspace-relative --manifest-path with --shared"
                );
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
    view: Option<PathBuf>,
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
            // Isolate directory updates from other checkouts once. Both
            // generations and staging trees live on this same filesystem.
            crate::own_tree::settle(fresh.path());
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
        if let Err(error) = lock.try_lock() {
            if let std::fs::TryLockError::Error(error) = error {
                return Err(error.into());
            }
            // A program launched inside this build can ask Jato to build
            // again. Its parent cannot finish until that program returns.
            for entry in fs::read_dir("/proc/self/fd")?.flatten() {
                if entry.file_name() != OsStr::new(&lock.as_raw_fd().to_string())
                    && fs::metadata(entry.path())
                        .is_ok_and(|m| m.dev() == meta.dev() && m.ino() == meta.ino())
                {
                    bail!("this process already holds the managed checkout lock");
                }
            }
            command::log("managed", "waiting for another writer in this checkout");
            lock.lock()?;
        }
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
        let this = Self {
            root,
            lock,
            view: None,
        };
        this.recover()?;
        Ok(this)
    }

    fn current(&self) -> PathBuf {
        self.root.join("current")
    }
    pub(crate) fn physical_target(&self) -> PathBuf {
        self.current().join("target")
    }

    pub(crate) fn target(&self) -> PathBuf {
        self.view
            .as_ref()
            .map_or_else(|| self.physical_target(), |dir| dir.join("target"))
    }

    /// Bind the generation's *parent of target* so target can still be
    /// installed by rename on an exact hit. Both the observer and Cargo
    /// enter this view. Nothing is translated after a hit. Even a macro
    /// taking a hash of its working directory sees exactly the same path.
    fn share(&mut self, work: &Path, automatic: bool) -> Result<()> {
        use crate::mount::{Plan, Shown};
        use std::os::unix::fs::DirBuilderExt;
        let cache = crate::cache_dir()?.canonicalize()?;
        ensure!(
            !cache.starts_with(work),
            "put JATO_CACHE_DIR outside the workspace for --shared"
        );
        ensure!(
            env::var_os("JATO_CACHE_DIR")
                .is_none_or(|p| p.is_empty() || Path::new(&p).is_absolute()),
            "use an absolute JATO_CACHE_DIR for --shared"
        );
        let cwd = env::current_dir()?;
        ensure!(cwd.starts_with(work), "start --shared inside the workspace");
        let name = blake3::hash(cache.as_os_str().as_bytes()).to_hex();
        let root = self
            .root
            .with_file_name(format!(".jato-view-{}", &name[..32]));
        let source = root.join("work");
        let build = root.join("build");
        for dir in [&root, &source, &build] {
            if let Err(e) = fs::DirBuilder::new().mode(0o700).create(dir)
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
            let meta = fs::symlink_metadata(dir)?;
            ensure!(
                meta.is_dir()
                    && meta.uid() == unsafe { libc::geteuid() }
                    && meta.mode() & 0o077 == 0,
                "invalid shared mountpoint {}",
                dir.display()
            );
        }
        let plan = Plan::shown(
            &self.current(),
            &build,
            Shown {
                real: work,
                mp: &source,
                cwd: &cwd,
            },
        )?;
        if automatic && !crate::mount::can_enter(&plan) {
            command::log(
                "dev",
                "namespaces unavailable, building at the checkout's own path",
            );
            return Ok(());
        }
        // SAFETY: run before starting the command or any of its workers.
        // The namespace and current directory last until this process exits.
        unsafe { plan.enter() }
            .context("managed --shared needs Linux user and mount namespaces")?;
        self.view = Some(build);
        Ok(())
    }

    // A rename is the commit point. Before it, even if the supervisor
    // was killed, 'previous' says to discard the interrupted generation.
    fn recover(&self) -> Result<()> {
        let previous = self.root.join("previous");
        match fs::symlink_metadata(&previous) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(meta) => {
                ensure!(meta.is_dir(), "invalid managed backup");
                remove(&self.current())?;
                fs::rename(previous, self.current())?;
                self.lock.sync_all()?;
            }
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
        // Cargo creates target and its tag inside the observed execution.
        fs::create_dir(&current)?;
        Ok(())
    }

    pub(crate) fn reset(&self) -> Result<()> {
        // An interrupted CAS restore may have staged siblings of target.
        for entry in fs::read_dir(self.current())? {
            remove(&entry?.path())?;
        }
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

pub(crate) fn supports(name: &str) -> bool {
    matches!(
        name,
        "build" | "b" | "check" | "c" | "clippy" | "test" | "t" | "bench" | "run" | "r"
    )
}

/// A Git checkout gets the same view from its first build. Carry the
/// enclosing repository too, including sibling crates and its settings.
/// If moving it would change Cargo's inherited configuration, stay here.
fn shared_checkout(work: &Path, args: &[OsString]) -> Option<PathBuf> {
    let root = work.ancestors().find(|p| p.join(".git").exists())?;
    let cache = crate::cache_dir().ok()?.canonicalize().ok()?;
    if !cfg!(target_os = "linux")
        || !env::current_dir().ok()?.starts_with(root)
        || cache.starts_with(root)
        || env::var_os("JATO_CACHE_DIR")
            .is_some_and(|s| !s.is_empty() && Path::new(&s).is_relative())
        || args.iter().take_while(|a| *a != "--").any(|a| {
            // Machine-readable paths and explicitly selected manifests
            // must remain usable after the command exits.
            matches!(
                a.as_bytes().split(|b| *b == b'=').next(),
                Some(b"--message-format" | b"--manifest-path")
            )
        })
    {
        return None;
    }
    let git = root.join(".git");
    if !git.is_dir() {
        let link = fs::read_to_string(git).ok()?;
        if !Path::new(link.trim().strip_prefix("gitdir:")?.trim()).is_absolute() {
            return None;
        }
    }
    let above = root.parent()?;
    let view = cache.parent()?;
    for parent in above.ancestors().chain(view.ancestors()) {
        if above.starts_with(parent) && view.starts_with(parent) {
            continue;
        }
        for name in [
            ".cargo/config",
            ".cargo/config.toml",
            "rust-toolchain",
            "rust-toolchain.toml",
        ] {
            if parent.join(name).try_exists().ok()? {
                return None;
            }
        }
    }
    Some(root.into())
}

pub fn run(args: &[OsString], options: CargoOptions) -> Result<i32> {
    run_with(args, options, false)
}

pub(crate) fn development(args: &[OsString], options: CargoOptions, share: bool) -> Result<i32> {
    run_with(args, options, share)
}

fn run_with(args: &[OsString], options: CargoOptions, automatic: bool) -> Result<i32> {
    if args.is_empty() || matches!(args[0].to_str(), Some("help" | "--help" | "-h")) {
        return crate::say(HELP);
    }
    if args[0] == "diag" {
        crate::install_lock::enter()?;
        return crate::diag::cli_diag(&args[1..]);
    }
    let shared = args[0] == "--shared";
    let args = &args[usize::from(shared)..];
    let args = if args.first().is_some_and(|a| a == "cargo") {
        &args[1..]
    } else {
        args
    };
    let mut options = options;
    let args = if args.first().is_some_and(|a| a == "dev") {
        options.dev = true;
        &args[1..]
    } else {
        args
    };
    let default_build = options
        .dev
        .then(|| crate::dev::default_build(args))
        .flatten();
    let args = default_build.as_deref().unwrap_or(args);
    ensure!(
        env::var_os("JATO_SESSION").is_none(),
        "cannot start a managed build inside another build"
    );
    let work = workspace(args, shared)?;
    let mut checkout = Checkout::acquire(&work)?;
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
    ensure!(supports(name), "{HELP}");
    crate::install_lock::enter()?;
    crate::why::begin(name);
    if args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--help" || a == "-h")
    {
        return command::passthrough(crate::native_cargo(args, options)?);
    }
    let result = (|| {
        checkout.begin()?;
        if shared {
            checkout.share(&work, false)?;
        } else if automatic && let Some(root) = shared_checkout(&work, args) {
            checkout.share(&root, true)?;
        }
        let mut cmd = crate::native_cargo(args, options)?;
        if checkout.view.is_some() {
            cmd.env("PWD", env::current_dir()?);
            if automatic {
                cmd.env_remove("OLDPWD");
            }
        }
        let reuse = Reuse::for_command(args, at, name)?;
        if reuse != Reuse::Live {
            cmd.env("RUSTC_WRAPPER", crate::install_lock::executable()?);
        }
        let target = checkout.target();
        cmd.env("CARGO_TARGET_DIR", &target)
            .env("CARGO_BUILD_TARGET_DIR", &target)
            .env("CARGO_BUILD_BUILD_DIR", &target);
        crate::session::managed(cmd, &checkout, reuse)
    })();
    if matches!(result, Ok(0)) {
        checkout.commit()?;
    } else {
        checkout
            .recover()
            .context("restoring the previous managed build")?;
    }
    result
}
