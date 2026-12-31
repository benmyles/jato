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
use std::sync::Arc;

pub(crate) mod environment;
mod export;
#[cfg(target_os = "linux")]
pub(crate) mod launch;
#[cfg(target_os = "linux")]
mod search_path;
pub(crate) mod snapshot;
mod state;
pub(crate) use export::{Destination, Export, Ready};
pub(crate) use state::Sessions;

pub(crate) fn active() -> bool {
    env::var_os("JATO_MANAGED").is_some_and(|v| v == "1")
}

/// Group successive snapshots for cleanup only. The exact recipe still
/// decides hits, including the project and toolchain environment.
/// A bind mount preserves the checkout's identity even when two worktrees
/// see the same path. Keep different Cargo selections independent.
pub(crate) fn build_history(job: &command::Job) -> Option<crate::scan::Digest> {
    let mut hash = blake3::Hasher::new_derive_key("jato dev build history v1");
    let cwd = &job.request.cwd;
    let meta = fs::metadata(cwd).ok()?;
    hash.update(&meta.dev().to_le_bytes());
    hash.update(&meta.ino().to_le_bytes());
    command::field(&mut hash, cwd.as_os_str().as_bytes());
    for arg in &job.request.args {
        command::field(&mut hash, arg.as_bytes());
    }
    Some(*hash.finalize().as_bytes())
}

/// Cargo always owns the plan on a miss. A command that executes user
/// code can still reuse the compilers Cargo starts to build that code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reuse {
    Live,
    Compilers,
    BuildAndCompilers,
}

impl Reuse {
    fn for_command(args: &[OsString], name: &str) -> Result<Self> {
        if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
            || crate::caller_wraps_rustc(args, &env::current_dir()?)
        {
            Ok(Self::Live)
        } else if crate::builds_only(name, args)
            && !crate::cargo_timings(args)
            && env::var_os("JATO_WHOLE_BUILDS").is_none_or(|v| v != "0")
        {
            Ok(Self::BuildAndCompilers)
        } else {
            Ok(Self::Compilers)
        }
    }
}

// Keep Cargo's spelling for manifest paths in the export report. Only the
// checkout lock and private storage need the canonical workspace location.
pub(crate) fn workspace(args: &[OsString], managed: bool) -> Result<PathBuf> {
    let mut cwd = env::current_dir()?;
    let mut manifest = None;
    let mut words = args.iter().take_while(|a| *a != "--");
    while let Some(word) = words.next() {
        let (option, value) = crate::cargo_option(word);
        match option {
            b"--target-dir" | b"--artifact-dir" | b"--out-dir" | b"-C" if managed => {
                bail!(
                    "jato dev owns its output directory. Omit {} or use jato cargo",
                    word.to_string_lossy()
                );
            }
            b"--manifest-path" => {
                manifest = Some(PathBuf::from(
                    value
                        .or_else(|| words.next().map(OsString::as_os_str))
                        .context("--manifest-path needs a file")?,
                ));
            }
            b"-C" => {
                let path = value
                    .or_else(|| words.next().map(OsString::as_os_str))
                    .context("-C needs a directory")?;
                cwd = cwd.join(path);
            }
            b"--target-dir" | b"--artifact-dir" | b"--out-dir" | b"--config" if !managed => {
                if value.is_none() {
                    words.next();
                }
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
    let start = if let Some(path) = manifest {
        let parent = cwd.join(&path).parent().unwrap_or(&cwd).to_owned();
        // Cargo scripts never belong to an enclosing workspace.
        if path.extension().is_some_and(|ext| ext == "rs") {
            return Ok(parent);
        }
        parent
    } else {
        cwd
    };
    Ok(crate::roots::workspace_above(&start).unwrap_or(start))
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
    pub(crate) root: PathBuf,
    lock: File,
    view: Option<PathBuf>,
    pub(crate) export: Option<Export>,
    pub(crate) direct: Option<Ready>,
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
            export: None,
            direct: None,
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

    fn build_dir_config(&self, path: &str) -> Result<OsString> {
        if !path.contains(['{', '}']) {
            let value = toml::Value::String(path.to_owned());
            return Ok(format!("--config=build.build-dir={value}").into());
        }
        // Cargo expands braces in build-dir before resolving a relative
        // path from the config file's grandparent. Keep the literal prefix
        // in the filename, leaving only Jato's own names in the setting.
        let parent = self
            .root
            .parent()
            .context("managed target needs a parent")?;
        let relative = Path::new(path).strip_prefix(parent)?;
        let config = self.root.join("build-dir.toml");
        let setting = format!("build.build-dir='{}'\n", relative.display());
        if !fs::read(&config).is_ok_and(|old| old == setting.as_bytes()) {
            let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
            file.write_all(setting.as_bytes())?;
            file.persist(&config)?;
        }
        Ok(format!("--config={}", config.display()).into())
    }

    /// Bind the generation's *parent of target* so target can still be
    /// installed by rename on an exact hit. Both the observer and Cargo
    /// enter this view. Nothing is translated after a hit. Even a macro
    /// taking a hash of its working directory sees exactly the same path.
    fn share(&mut self, work: &Path) -> Result<()> {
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
        if !crate::mount::can_enter(&plan) {
            command::log(
                "dev",
                "namespaces unavailable, building at the checkout's own path",
            );
            return Ok(());
        }
        // SAFETY: run before starting the command or any of its workers.
        // The namespace and current directory last until this process exits.
        unsafe { plan.enter() }.context("entering the private dev workspace")?;
        self.view = Some(build);
        Ok(())
    }

    // A rename is the commit point. Before it, even if the supervisor
    // was killed, 'previous' says to discard the interrupted generation.
    fn recover(&self) -> Result<()> {
        let previous = self.root.join("previous");
        let retired = self.root.join("retired");
        let interrupted = previous.try_exists()? || retired.try_exists()?;
        match fs::symlink_metadata(&previous) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
            Ok(meta) => {
                ensure!(meta.is_dir(), "invalid managed backup");
                snapshot::remove_generation(&self.current())?;
                fs::rename(previous, self.current())?;
                self.lock.sync_all()?;
            }
        }
        if interrupted {
            Sessions::open(&self.root).sweep();
        }
        snapshot::remove_generation(&retired)?;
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
            snapshot::remove_child(&entry?.path())?;
        }
        Ok(())
    }

    fn commit(&self, sessions: &Sessions) -> Result<()> {
        sessions.publish(&self.current())?;
        let retired = self.root.join("retired");
        fs::rename(self.root.join("previous"), &retired)?;
        self.lock.sync_all()?;
        sessions.sweep();
        if let Err(e) = snapshot::remove_generation(&retired) {
            command::log("managed", format_args!("cleanup deferred: {e}"));
        }
        Ok(())
    }

    // On supervisor death an orphaned Cargo must finish using this
    // directory before recovery can take it away. Only pass the lock to
    // the writer, never to a separate command started by the supervisor.
    pub(crate) fn attach(&self, cmd: &mut Command) -> Result<()> {
        if let Some(export) = &self.export {
            cmd.stdout(export.messages.try_clone()?);
        }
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
        Ok(())
    }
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
            // Reported paths and explicitly selected manifests must remain
            // usable after the command exits.
            matches!(
                crate::cargo_option(a).0,
                b"--message-format" | b"--manifest-path" | b"--timings"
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

pub(crate) fn development(
    args: &[OsString],
    options: CargoOptions,
    share: bool,
    export: Option<PathBuf>,
    tests: Option<crate::test_history::Runtime>,
) -> Result<i32> {
    ensure!(
        env::var_os("JATO_SESSION").is_none(),
        "cannot start a managed build inside another build"
    );
    let report_workspace = workspace(args, true)?;
    let work = report_workspace.canonicalize()?;
    let mut checkout = Checkout::acquire(&work)?;
    // Open the spool after the lock Cargo inherits. Moving the lock to a
    // different descriptor renumbers Cargo's jobserver in every compiler's
    // environment, even for crates unaffected by this build selection.
    let name = args[0].to_str().context("expected a Cargo action")?;
    checkout.export = export
        .map(|dir| Export::open(dir, name, Some(report_workspace)))
        .transpose()?;
    let sessions = Arc::new(Sessions::open(&checkout.root));
    crate::why::begin(name);
    let result = (|| {
        checkout.begin()?;
        if share && let Some(root) = shared_checkout(&work, args) {
            checkout.share(&root)?;
        }
        // An explicit manifest prevents a shared checkout. Otherwise Cargo
        // sees manifests under the view's spelling, not the original path.
        if checkout.view.is_some()
            && let Some(export) = &mut checkout.export
        {
            export.workspace_in_view()?;
        }
        // Pin the outer Cargo's intermediate files even when a settings
        // file redirects build.build-dir. Exporting it would also force
        // nested Cargos with their own --target-dir to share one build lock.
        let target = checkout.target();
        let mut outer = args.to_vec();
        if checkout.export.is_some() {
            // This JSON stays inside the checkout lock. Cargo's public
            // --message-format output still uses the caller's paths.
            Export::request(&mut outer);
        }
        if let Some(path) = target.to_str() {
            outer.insert(1, checkout.build_dir_config(path)?);
        }
        let reuse = Reuse::for_command(args, name)?;
        // An unmarked target cannot use the managed supervisor. Supply test
        // settings through Cargo's runner in that case, as for a live run.
        let plain_tests = tests.is_some()
            && (reuse == Reuse::Live
                || !crate::observe::available()
                || crate::roots::Root::target(&target).is_none());
        let tests = match tests {
            Some(settings) if plain_tests => {
                settings.plain(&mut outer)?;
                None
            }
            tests => tests,
        };
        let mut cmd = crate::native_cargo(&outer, options)?;
        cmd.env("CARGO_TARGET_DIR", &target)
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR");
        if target.to_str().is_none() {
            // TOML cannot represent this path. Keep the private directory.
            cmd.env("CARGO_BUILD_BUILD_DIR", &target);
        }
        if checkout.view.is_some() {
            cmd.env("PWD", env::current_dir()?);
            cmd.env_remove("OLDPWD");
        }
        if reuse != Reuse::Live {
            let executable = crate::install_lock::executable()?;
            cmd.env("RUSTC_WRAPPER", &executable);
            // A compile-only test never invokes a runner. Adding our own
            // here would make the build depend on the test history switch.
            if name == "test" && !crate::builds_only(name, args) && !plain_tests {
                crate::test_history::offer(&mut cmd, args, &executable, tests)?;
            }
        }
        let status = crate::session::managed(cmd, &mut checkout, reuse, Arc::clone(&sessions))?;
        if status == 0
            && let Some(ready) = checkout.direct.take()
        {
            // Nothing was put in the new generation. Keep the previous
            // target and its incremental index together, under the lock.
            checkout.recover()?;
            ready.publish()?;
            return Ok(status);
        }
        if status != 0
            && let Some(export) = &checkout.export
        {
            let _ = export.relay_verbose();
        }
        if status == 0 {
            let ready = checkout
                .export
                .as_ref()
                .map(|e| e.stage(Some(&target)))
                .transpose()?;
            checkout.commit(&sessions)?;
            if let Some(ready) = ready {
                ready.publish()?;
            }
        }
        Ok(status)
    })();
    if !matches!(result, Ok(0)) {
        checkout
            .recover()
            .context("restoring the previous managed build")?;
    }
    result
}
