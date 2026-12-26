//! Worktree overlays for direct diagnostics and tests. Hold the same OFD
//! byte throughout use and cleanup, including for concurrent temporary runs.
//! A process ID cannot identify an owner in another PID namespace.
use crate::ofd_lock::{OfdLock, key_offset};
use crate::roots::Roots;
use crate::scan::Digest;
use crate::sweep;
use anyhow::{Result, bail, ensure};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub(crate) fn tracks_unused_externs(args: &[Vec<u8>]) -> bool {
    // The force-warn flag survives in older plans even though the
    // corresponding JSON reporting mode was lost.
    args.iter().any(|arg| {
        matches!(
            arg.as_slice(),
            b"--force-warn=unused_crate_dependencies" | b"--force-warn=unused-crate-dependencies"
        ) || arg.starts_with(b"--json=unused-externs")
    }) || args.windows(2).any(|a| {
        a[0] == b"--force-warn"
            && matches!(
                a[1].as_slice(),
                b"unused_crate_dependencies" | b"unused-crate-dependencies"
            )
    })
}

pub(crate) fn unused_extern_mode(raw_args: &[std::ffi::OsString], i: usize) -> Option<Vec<u8>> {
    // Cargo collects dependency usage across units. Its JSON mode
    // can silence a forced unused_crate_dependencies warning for
    // just this crate. Keep that choice when replacing the other
    // output formatting flags, including for the option probe.
    let flag = raw_args[i].to_str()?;
    let modes = if flag == "--json" {
        raw_args.get(i + 1)?.to_str()?
    } else {
        flag.strip_prefix("--json=")?
    };
    modes
        .split(',')
        .find(|m| matches!(*m, "unused-externs" | "unused-externs-silent"))
        .map(|mode| format!("--json={mode}").into_bytes())
}

/// Each direct compiler result has small structured metadata. Keep the
/// original diagnostic stream as bytes, outside the JSON, so that a large
/// warning does not become thousands of decimal numbers. Check the kind,
/// lengths and digest before trusting either part.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectRecord {
    Metadata,
    Verdict,
    TestUnit,
}

/// Repeated hits only need an approximate last use for eviction. Use the
/// timestamp from the opened record, never as evidence of a valid hit.
pub(crate) struct RecordUse<'a> {
    path: &'a Path,
    modified: Option<SystemTime>,
}

impl RecordUse<'_> {
    pub fn refresh(self, max_age: Duration) {
        // These settings are constant for the command. A wide check can
        // hit two records per crate on several worker threads.
        static RETENTION: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
            sweep::incremental_grace()
                .min(sweep::incremental_max_age().unwrap_or(Duration::MAX))
                .min(sweep::sweep_interval())
        });
        self.refresh_at(SystemTime::now(), max_age.min(*RETENTION));
    }

    fn refresh_at(self, now: SystemTime, retention: Duration) {
        let recent = self.modified.and_then(|t| now.duration_since(t).ok());
        let window = Duration::from_secs(10).min(retention / 4);
        if !recent.is_some_and(|age| age < window) {
            crate::cas::touch_path_now(self.path);
        }
    }
}

impl DirectRecord {
    const LIMIT: usize = 16 << 20;

    fn magic(self) -> &'static [u8; 4] {
        match self {
            Self::Metadata => b"JDM1",
            Self::Verdict => b"JDV1",
            Self::TestUnit => b"JTU1",
        }
    }

    pub fn encode(self, meta: &impl serde::Serialize, stderr: &[u8]) -> Option<Vec<u8>> {
        // Stop an oversized serialization before allocating the full result.
        struct Limited {
            bytes: Vec<u8>,
            limit: usize,
        }
        impl io::Write for Limited {
            fn write(&mut self, part: &[u8]) -> io::Result<usize> {
                if part.len() > self.limit - self.bytes.len() {
                    return Err(io::Error::other("direct record too large"));
                }
                self.bytes.extend_from_slice(part);
                Ok(part.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        if stderr.len() > Self::LIMIT - 40 || (self == Self::Metadata && !stderr.is_empty()) {
            return None;
        }
        let mut record = Limited {
            bytes: Vec::with_capacity(512),
            limit: Self::LIMIT - 32 - stderr.len(),
        };
        record.bytes.extend_from_slice(self.magic());
        record.bytes.extend_from_slice(&[0; 4]);
        serde_json::to_writer(&mut record, meta).ok()?;
        let mut bytes = record.bytes;
        let len = (bytes.len() - 8) as u32;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        bytes.extend_from_slice(stderr);
        let digest = blake3::hash(&bytes);
        bytes.extend_from_slice(digest.as_bytes());
        if self != Self::Metadata {
            zstd::bulk::compress(&bytes, 1).ok()
        } else {
            Some(bytes)
        }
    }

    pub fn load<T: serde::de::DeserializeOwned>(
        self,
        path: &Path,
    ) -> Option<(T, Vec<u8>, RecordUse<'_>)> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let file_meta = file.metadata().ok()?;
        let max = if self != Self::Metadata {
            zstd::zstd_safe::compress_bound(Self::LIMIT)
        } else {
            Self::LIMIT
        };
        if !file_meta.is_file() || file_meta.len() > max as u64 {
            return None;
        }
        let mut bytes = vec![0u8; file_meta.len() as usize];
        file.read_exact(&mut bytes).ok()?;
        if file.read(&mut [0u8]).ok()? != 0 {
            return None;
        }
        if self != Self::Metadata {
            bytes = crate::wire::decompress_record(&bytes, Self::LIMIT).ok()?;
        }
        let (payload, digest) = bytes.split_last_chunk::<32>()?;
        let (header, body) = payload.split_first_chunk::<8>()?;
        if &header[..4] != self.magic() || blake3::hash(payload).as_bytes() != digest {
            return None;
        }
        let len = u32::from_le_bytes(header[4..].try_into().ok()?) as usize;
        let (metadata, stderr) = body.split_at_checked(len)?;
        if self == Self::Metadata && !stderr.is_empty() {
            return None;
        }
        let meta = serde_json::from_slice(metadata).ok()?;
        let access = RecordUse {
            path,
            modified: file_meta.modified().ok(),
        };
        let n = stderr.len();
        // Keep the decompression allocation for a long warning stream.
        // Most hits have no diagnostics, so don't keep a large metadata
        // buffer alive until the last worker reports.
        if n >= 4096 && n >= bytes.len() / 2 {
            bytes.copy_within(8 + len..8 + len + n, 0);
            bytes.truncate(n);
            Some((meta, bytes, access))
        } else {
            Some((meta, stderr.to_vec(), access))
        }
    }
}

/// Both direct paths cache the name rustc chose for one subdirectory of
/// incremental/. Check it before using it for staging or cleanup.
pub(crate) struct IncIdentity {
    pub dir_name: String,
    pub header: Vec<u8>,
    pub mark: [u8; 8],
}

impl IncIdentity {
    /// Direct diagnostics and tests need the same crate directory name,
    /// header and options mark checks. Only the base rustc command differs.
    pub fn probe(scratch: &Path, compiler: impl Fn() -> Command) -> Option<Self> {
        let dirs = crate::command::run_mark_probes(scratch, |dir, other| {
            Self::prepare_command(dir, other, compiler())
        })?;
        Self::from_probes(dirs)
    }

    pub(crate) fn prepare_command(dir: &Path, other: bool, mut cmd: Command) -> Option<Command> {
        let state = dir.join("state");
        fs::create_dir_all(&state).ok()?;
        if other {
            cmd.arg("--remap-path-prefix=/nonexistent/jato/probe=/nowhere");
        }
        cmd.arg("--out-dir")
            .arg(dir.join("out"))
            .arg("-C")
            .arg(format!("incremental={}", state.display()));
        Some(cmd)
    }

    pub(crate) fn from_probes([same, other]: [PathBuf; 2]) -> Option<Self> {
        let read = |dir: PathBuf| {
            let mut dirs = fs::read_dir(dir.join("state"))
                .ok()?
                .flatten()
                .filter(|e| e.path().is_dir());
            let entry = dirs.next()?;
            if dirs.next().is_some() {
                return None;
            }
            let dir_name = entry.file_name().to_str()?.to_owned();
            let (_, _, sess) = crate::diag::newest_completed_session(&entry.path())?;
            let mut start = vec![0u8; 7 + 255 + 8];
            let n = fs::File::open(sess.join("dep-graph.bin"))
                .ok()?
                .read(&mut start)
                .ok()?;
            start.truncate(n);
            Some((dir_name, start))
        };
        let (dir_name, same) = read(same)?;
        let (other_dir, other) = read(other)?;
        let (header, mark) = crate::command::state_header(&same)?;
        let (other_header, other_mark) = crate::command::state_header(&other)?;
        if dir_name != other_dir || header != other_header || mark == other_mark {
            return None;
        }
        Some(Self {
            dir_name,
            header: header.to_vec(),
            mark: mark.try_into().ok()?,
        })
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 4 {
            return None;
        }
        let dlen = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        let rest = bytes.get(2..)?;
        let dir_name = std::str::from_utf8(rest.get(..dlen)?).ok()?.to_owned();
        if dir_name.as_bytes().contains(&0)
            || Path::new(&dir_name).file_name() != Some(OsStr::new(&dir_name))
        {
            return None;
        }
        let (header, mark) = crate::command::decode_options_mark(rest.get(dlen..)?)?;
        Some(Self {
            dir_name,
            header,
            mark,
        })
    }

    pub fn encode(&self) -> Option<Vec<u8>> {
        let dbytes = self.dir_name.as_bytes();
        if dbytes.len() > u16::MAX as usize || self.header.len() > u16::MAX as usize {
            return None;
        }
        let mut buf = Vec::with_capacity(4 + dbytes.len() + self.header.len() + 8);
        buf.extend_from_slice(&(dbytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(dbytes);
        buf.extend_from_slice(&(self.header.len() as u16).to_le_bytes());
        buf.extend_from_slice(&self.header);
        buf.extend_from_slice(&self.mark);
        Some(buf)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Pool {
    pub folder: &'static str,
    pub locks: &'static str,
    pub domain: &'static str,
    pub max_dirs: usize,
    pub max_age: Duration,
    pub inc_bytes: u64,
    pub cache_bytes: u64,
    pub prune_shared: fn(&Path, SystemTime, Duration),
}

pub(crate) struct Overlay {
    pub dir: PathBuf,
    _lock: OfdLock,
    ephemeral: bool,
    pub previous_deps: Option<PathBuf>,
    _tidying: Option<Tidying>,
}

/// What a pool tidies while whoever took an overlay from it goes on.
struct Tidying {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Tidying {
    /// None where the system has no thread to give. What is left to do
    /// waits for the next one then.
    fn start(tidy: impl FnOnce(&AtomicBool) + Send + 'static) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("jato-tidy".to_owned())
            .spawn(move || tidy(&told))
            .ok()?;
        Some(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Tidying {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if self.ephemeral {
            let _ = fs::remove_dir_all(&self.dir);
        } else if let Some(dir) = &self.previous_deps {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && sweep::is_real_dir(path) => Ok(()),
        result => result,
    }
}

/// The directory that stays between a checkout's commands. Compilers fill it
/// like a target directory, so a new one gets a tree of its own.
pub(crate) fn ensure_tree(path: &Path) -> io::Result<()> {
    if fs::create_dir(path).is_ok() {
        crate::own_tree::settle(path);
    }
    ensure_dir(path)
}

/// Prepare a clean compiler search directory under the live overlay lock.
/// A warm leaf verdict often leaves the directory completely empty. Keep
/// that directory and propagate cleanup errors before rustc can use it.
pub(crate) fn reset_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path)?;
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        fs::remove_dir_all(path)?;
        fs::create_dir(path)?;
    }
    Ok(())
}

/// What a directory is called once nobody goes by it. Its files go when
/// there is time, and whoever finds the name may take them away.
const PUT_ASIDE: &str = "gone-";

pub(crate) fn is_put_aside(name: &str) -> bool {
    name.strip_prefix(PUT_ASIDE)
        .is_some_and(|rest| hex_name(rest, 32))
}

/// Take a directory out of the way with one change to the filesystem. An
/// overlay is a tree of its own, and nothing can be moved out of one: the
/// new name is beside the old one.
fn put_aside(dir: &Path) -> io::Result<PathBuf> {
    let first = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for i in 0..32 {
        let to = dir.with_file_name(format!("{PUT_ASIDE}{:032x}", first + i));
        match fs::symlink_metadata(&to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            _ => continue,
        }
        fs::rename(dir, &to)?;
        return Ok(to);
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Whoever tidies beside a command stops with it, and gives the filesystem
/// a rest after each large file. Btrfs gives the space of files back while
/// everybody else who changes one waits: at four times this pace a command
/// started meanwhile stood still for four seconds. None: tidying is all
/// there is to do.
#[derive(Clone, Copy)]
struct Beside<'a>(Option<&'a AtomicBool>);

impl Beside<'_> {
    const BYTES_A_MILLISECOND: u64 = 512 << 10;

    fn is_over(self) -> bool {
        self.0.is_some_and(|stop| stop.load(Ordering::Relaxed))
    }

    fn rest_after(self, bytes: u64) {
        if self.0.is_none() {
            return;
        }
        let until = Instant::now() + Duration::from_millis(bytes / Self::BYTES_A_MILLISECOND);
        while !self.is_over() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(Duration::from_millis(20)));
        }
    }
}

/// Remove a directory that was put aside, one file at a time, as long as
/// there is time. Whoever comes next goes on with what is left, and two may
/// do so at once.
fn remove_put_aside(dir: &Path, beside: Beside<'_>) -> io::Result<()> {
    let gone = |result: io::Result<()>| match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        if beside.is_over() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_put_aside(&entry.path(), beside)?;
        } else {
            let bytes = entry.metadata().map_or(0, |meta| meta.len());
            gone(fs::remove_file(entry.path()))?;
            beside.rest_after(bytes);
        }
    }
    gone(fs::remove_dir(dir))
}

/// What was put aside in an overlay and is still there.
fn put_aside_in(overlay: &Path) -> Vec<PathBuf> {
    [overlay.to_owned(), overlay.join("inc")]
        .iter()
        .filter(|dir| sweep::is_real_dir(dir))
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|entry| entry.file_name().to_str().is_some_and(is_put_aside))
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// `reset_dir`, with what the directory held put aside.
fn empty_dir(path: &Path) -> io::Result<()> {
    ensure_dir(path)?;
    if fs::read_dir(path)?.next().transpose()?.is_some() {
        put_aside(path)?;
        fs::create_dir(path)?;
    }
    Ok(())
}

enum Dependencies<'a> {
    Reset,
    Quarantine,
    Run(&'a [PathBuf]),
}

// Only the direct run uses a directory made entirely of links to
// verified local libraries. An extra entry could change rustc's search.
fn run_libraries(deps: &Path, libraries: &[PathBuf]) -> Result<()> {
    let mut expected = HashMap::with_capacity(libraries.len());
    for path in libraries {
        let Some(name) = path.file_name() else {
            bail!("missing library name");
        };
        ensure!(
            expected.insert(name, path.as_os_str()).is_none(),
            "duplicate library name"
        );
    }
    let mut matches = || -> io::Result<bool> {
        let dir = crate::target_cleanup::Directory::open(deps)?;
        // Removing each match bounds the scan to libraries.len() + 1.
        for entry in dir.entries()? {
            let entry = entry?;
            let Some(target) = expected.remove(entry.file_name().as_os_str()) else {
                return Ok(false);
            };
            if !entry.file_type()?.is_symlink() || entry.path().read_link()?.as_os_str() != target {
                return Ok(false);
            }
        }
        Ok(expected.is_empty() && dir.still_named(deps))
    };
    if matches().unwrap_or(false) {
        return Ok(());
    }
    reset_dir(deps)?;
    for path in libraries {
        std::os::unix::fs::symlink(path, deps.join(path.file_name().unwrap()))?;
    }
    Ok(())
}

pub(crate) struct GeneratedFile<'a> {
    pub rel: &'a Path,
    pub digest: Digest,
    pub rlib_digest: Option<Digest>,
    pub size: u64,
    pub mode: u32,
}

/// Cargo forwards ordinary caller variables even where the original source
/// did not read them. An edit can introduce env! or option_env! anywhere.
/// Pass these from the current invocation, never save a copy of the caller's
/// environment in a shared compiler plan.
fn inherited() -> &'static crate::manifest::Env {
    static ENV: std::sync::OnceLock<crate::manifest::Env> = std::sync::OnceLock::new();
    ENV.get_or_init(|| {
        crate::command::own_environment()
            .filter(|(name, _)| {
                // An enclosing test can have binary names of its own.
                // Paths Cargo injects for this project override them below.
                ordinary(name.as_bytes()) || name.as_bytes().starts_with(b"CARGO_BIN_EXE_")
            })
            .collect()
    })
}

// A compiler plan records Cargo's controls and package metadata. Pass
// application variables through from the current caller, including names
// under prefixes also used by tools. A recipe key alone does not say
// that Cargo supplied a variable or that it is absent at runtime.
pub(crate) fn ordinary(k: &[u8]) -> bool {
    !matches!(
        k,
        b"CARGO"
            | b"CARGO_HOME"
            | b"CARGO_INCREMENTAL"
            | b"CARGO_PRIMARY_PACKAGE"
            | b"CARGO_TARGET_TMPDIR"
            | b"CARGO_BIN_NAME"
            | b"CARGO_CRATE_NAME"
            | b"CARGO_MAKEFLAGS"
            | b"CARGO_ENCODED_RUSTFLAGS"
            | b"OUT_DIR"
            | b"RUSTC"
            | b"RUSTC_WRAPPER"
            | b"RUSTC_WORKSPACE_WRAPPER"
            | b"RUSTFLAGS"
            | b"RUSTDOC"
            | b"RUSTDOCFLAGS"
            | b"RUST_RECURSION_COUNT"
            | b"RUSTUP_HOME"
            | b"RUSTUP_TOOLCHAIN"
            | b"RUSTUP_TOOLCHAIN_SOURCE"
            | b"CLIPPY_ARGS"
            | b"LD_LIBRARY_PATH"
            | b"LD_PRELOAD"
            | b"HOME"
            | b"PATH"
            | b"MAKEFLAGS"
            | b"MFLAGS"
            | b"JATO_SESSION"
            | b"JATO_NOTES_TO"
            | b"JATO_SCRIPT_BIN"
            | b"JATO_SCRIPT_TARGET"
            | b"JATO_SCRIPT_DIRECT"
            | b"JATO_STATE_DIR"
    ) && !crate::tests_cache::dispatch_field(k)
        && !crate::direct_exec::cargo_runtime_env(k)
}

pub(crate) const PRIMARY: &[u8] = b"CARGO_PRIMARY_PACKAGE";

/// What Cargo starts in front of the compiler for the crates of the
/// workspace, by its settings or the environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WorkspaceWrapper {
    #[default]
    None,
    /// Clippy's own driver, so that every build lints.
    Clippy,
    Other,
}

impl WorkspaceWrapper {
    /// Clippy's driver is known by its name where the search path finds it
    /// beside the `cargo-clippy` that a check by Clippy would start.
    fn of(driver: &OsStr) -> Self {
        if driver.is_empty() {
            return Self::None;
        }
        let found = |name: &str| crate::tools::find(name, &std::env::var_os("PATH")?);
        let named = Path::new(driver);
        let driver = if named == Path::new("clippy-driver") {
            found("clippy-driver")
        } else {
            named.is_absolute().then(|| named.to_owned())
        };
        let beside = found("cargo-clippy").map(|path| path.with_file_name("clippy-driver"));
        if driver.is_some() && driver == beside {
            Self::Clippy
        } else {
            Self::Other
        }
    }
}

#[derive(Default)]
pub(crate) struct CargoConfig {
    pub target_dir: bool,
    pub workspace_wrapper: WorkspaceWrapper,
    pub digest: Digest,
    // Configured replacements need the same source checks as path
    // dependencies declared by the workspace itself.
    pub local_paths: Vec<PathBuf>,
}

pub(crate) fn patch_paths(base: &Path, config: &toml::Table, paths: &mut Vec<PathBuf>) {
    if let Some(patches) = config.get("patch").and_then(toml::Value::as_table) {
        for registry in patches.values().filter_map(toml::Value::as_table) {
            for package in registry.values() {
                if let Some(path) = package.get("path").and_then(toml::Value::as_str) {
                    paths.push(base.join(path));
                }
            }
        }
    }
}

/// The settings under which Jato can do what Cargo would.
///
/// Cargo passes rustc as argv[1] of a workspace wrapper. Its
/// options, environment and other effects belong to Cargo's
/// invocation. Prepending an overlay search path can even turn
/// the first argument into a flag for a different program.
pub(crate) fn direct_config(cwd: &Path) -> Option<CargoConfig> {
    cargo_config(cwd).filter(|config| config.workspace_wrapper == WorkspaceWrapper::None)
}

/// The same for a check by Clippy or without it. `cargo clippy` puts its
/// own driver where a workspace wrapper would be, whatever the settings
/// and the environment say.
pub(crate) fn check_config(cwd: &Path, clippy: bool) -> Option<CargoConfig> {
    cargo_config(cwd).filter(|config| clippy || config.workspace_wrapper == WorkspaceWrapper::None)
}

/// The same for starting a program that a recorded build has made. Clippy's
/// driver does nothing that a build which is up to date would do again.
pub(crate) fn launch_config(cwd: &Path) -> Option<CargoConfig> {
    cargo_config(cwd).filter(|config| config.workspace_wrapper != WorkspaceWrapper::Other)
}

/// Whether every check of the workspace is one by Clippy, because Cargo's
/// settings have its driver compile the workspace's crates.
pub(crate) fn always_lints(cwd: &Path) -> bool {
    cargo_config(cwd).is_some_and(|config| config.workspace_wrapper == WorkspaceWrapper::Clippy)
}

/// A configured primary marker can reach a dependency even when the
/// caller has no such variable. Leave precedence, includes and relative
/// values to Cargo, including for plans captured before this check.
pub(crate) fn cargo_config(cwd: &Path) -> Option<CargoConfig> {
    let mut workspace_wrapper = std::env::var_os("RUSTC_WORKSPACE_WRAPPER")
        .or_else(|| std::env::var_os("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"));
    let mut wrapper = crate::wrapper_override(&[], cwd);
    if wrapper == Some(true) {
        return None;
    }
    let mut flags = CargoConfig::default();
    let mut workspace = None;
    let mut hash = blake3::Hasher::new();
    for dir in crate::cargo_config_dirs(cwd) {
        let Some((name, text)) = crate::read_cargo_config(&dir).ok()? else {
            continue;
        };
        let config = text.parse::<toml::Table>().ok()?;
        wrapper = wrapper.or_else(|| crate::config_wrapper(&config, dir.parent().unwrap_or(cwd)));
        if config.contains_key("include") || wrapper == Some(true) {
            return None;
        }
        if workspace_wrapper.is_none()
            && let Some(driver) = config
                .get("build")
                .and_then(|build| build.get("rustc-workspace-wrapper"))
        {
            workspace_wrapper = Some(driver.as_str()?.into());
        }
        // Cargo resolves relative values from the configuration
        // location. A parent or Cargo home can change independently
        // of the two workspace files guarded by compiler plans.
        let root = workspace.get_or_insert_with(|| crate::roots::workspace_above(cwd));
        // Only workspace defaults are captured in plans. Leave the
        // precedence of settings from other directories to Cargo.
        if let Some(settings) = config.get("env") {
            let settings = settings.as_table()?;
            if settings.keys().any(|name| !ordinary(name.as_bytes()))
                || (!settings.is_empty() && root.as_ref()?.join(".cargo") != dir)
            {
                return None;
            }
        }
        let base = dir.parent().unwrap_or(cwd);
        patch_paths(base, &config, &mut flags.local_paths);
        if let Some(paths) = config.get("paths") {
            for value in paths.as_array()? {
                flags.local_paths.push(base.join(value.as_str()?));
            }
        }
        let path = dir.join(name);
        let location = root
            .as_ref()
            .and_then(|w| path.strip_prefix(w).ok())
            .unwrap_or(&path);
        crate::command::field(&mut hash, location.as_os_str().as_bytes());
        crate::command::field(&mut hash, text.as_bytes());
        flags.target_dir |= text.contains("target-dir") || text.contains("include");
    }
    flags.digest = *hash.finalize().as_bytes();
    flags.workspace_wrapper = workspace_wrapper
        .as_deref()
        .map_or(WorkspaceWrapper::None, WorkspaceWrapper::of);
    Some(flags)
}

/// The package selection can change between recording a unit and
/// compiling an edit. A build script's explicit value takes precedence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u8)]
pub(crate) enum PackageMarker {
    #[default]
    Legacy,
    Cargo,
    Observed,
    Script,
}

impl PackageMarker {
    pub fn capture(
        script: &crate::diag::BuildScriptMeta,
        manifest: &crate::manifest::Manifest,
    ) -> Self {
        if script.rustc_env_keys.contains(PRIMARY) {
            Self::Script
        } else if manifest.env.iter().any(|(name, _)| name == PRIMARY) {
            Self::Observed
        } else {
            Self::Cargo
        }
    }

    /// Apply the current selection before probing rustc or hashing a
    /// verdict. A change to an observed input also invalidates a clean
    /// dependency's artifact, even if its sources have not changed.
    pub fn select(self, vars: &mut Vec<(Vec<u8>, Vec<u8>)>, primary: bool) -> bool {
        if self == Self::Script {
            return false;
        }
        let old = vars.iter().position(|(k, _)| k == PRIMARY);
        let ambient = std::env::var_os("CARGO_PRIMARY_PACKAGE");
        let requested = if primary {
            Some(b"1".as_slice())
        } else {
            ambient.as_deref().map(OsStrExt::as_bytes)
        };
        if old.map(|i| vars[i].1.as_slice()) == requested {
            return false;
        }
        if let Some(i) = old {
            vars.remove(i);
        }
        if let Some(value) = requested {
            vars.push((PRIMARY.to_vec(), value.to_vec()));
            vars.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        }
        self == Self::Observed || (self == Self::Legacy && old.is_some())
    }
}

/// What an answer of a direct compiler goes by of its caller's environment:
/// the variables that compilers are known to read, as every compiler result
/// of the cache does. What else its source asks for the compiler lists
/// beside what it makes, and the answer keeps that (`asked_env`). The rest
/// is no condition. Some agents have a number of its own there for every
/// command they give, and none would be answered by what the one before it
/// had compiled.
pub(crate) fn hash_compiler_env(h: &mut blake3::Hasher, defaults: &[Vec<u8>]) {
    h.update(crate::command::DIRECT_PACKAGE_EPOCH);
    crate::command::hash_direct_paths(h);
    for (name, value) in inherited() {
        if crate::facts::keyed(name.as_bytes()) {
            crate::command::field(h, name.as_bytes());
            crate::command::field(h, value.as_bytes());
        }
    }
    if let Some(key) = crate::command::current_declared_env() {
        h.update(&key);
    }
    h.update(&(defaults.len() as u64).to_le_bytes());
    for name in defaults {
        crate::command::field(h, name);
    }
}

/// What the caller gives a direct compiler for a variable that a source
/// asks for. Only a digest is kept with an answer: it can be a secret.
pub(crate) fn asked_env(name: &[u8]) -> Option<Digest> {
    let value = inherited().get(OsStr::from_bytes(name))?;
    Some(blake3::derive_key(
        "jato variable asked for by a source v1",
        value.as_bytes(),
    ))
}

pub(crate) fn mentions_output_location(stderr: &[u8], roots: &[&Path]) -> bool {
    if stderr.is_empty() {
        return false;
    }
    // Diagnostics may be rendered text, JSON or both. A path in a
    // rendered source line is output too.
    roots.iter().any(|path| {
        let Some(name) = path.to_str() else {
            return true;
        };
        let found = |needle: &[u8]| memchr::memmem::find(stderr, needle).is_some();
        if found(name.as_bytes()) {
            return true;
        }
        if !name
            .bytes()
            .any(|byte| byte < 32 || matches!(byte, b'"' | b'\\'))
        {
            return false;
        }
        serde_json::to_vec(name).map_or(true, |s| found(&s[1..s.len() - 1]))
    })
}

/// Bind a direct compilation that used a path in its environment to
/// the two locations whose spellings the compiler plan can replace.
pub(crate) fn location(workspace: &Path, target: &Path) -> Digest {
    let mut h = blake3::Hasher::new_derive_key("jato direct output location v1");
    crate::command::field(&mut h, workspace.as_os_str().as_bytes());
    crate::command::field(&mut h, target.as_os_str().as_bytes());
    *h.finalize().as_bytes()
}

pub(crate) struct Setting<'a> {
    pub key: Vec<u8>,
    pub value: &'a OsStr,
    pub forced: bool,
}

/// Read the workspace settings which Cargo actually passed to the compiler.
/// Direct plans guard these bytes separately. Whole builds check Cargo's
/// observed configuration with the rest of their inputs.
pub(crate) fn workspace_env<'a>(
    work: &Path,
    job: &'a crate::command::Job,
    script: &std::collections::HashSet<Vec<u8>>,
    guards: Option<&[crate::diag::GuardFile]>,
    overrides: &mut Vec<Vec<u8>>,
) -> Option<Vec<Setting<'a>>> {
    // Caller variables can share a prefix with a control, but an
    // explicit override of a control itself has Cargo-specific precedence.
    // The primary package marker is handled by PackageMarker.
    if script.iter().any(|key| !ordinary(key) && key != PRIMARY) {
        return None;
    }
    let mut vars = Vec::new();
    for name in [".cargo/config", ".cargo/config.toml"] {
        let digest = if let Some(guards) = guards {
            let guard = guards.iter().find(|g| {
                g.rel_path == Path::new(name) && g.check == crate::diag::GuardCheck::Contents
            })?;
            if guard.digest.is_none() {
                continue;
            }
            guard.digest
        } else {
            None
        };
        const LIMIT: u64 = 1024 * 1024;
        let file = match fs::File::open(work.join(name)) {
            Ok(f) => f,
            Err(e) if digest.is_none() && e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let mut text = String::new();
        file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
        if text.len() as u64 > LIMIT
            || digest.is_some_and(|d| blake3::hash(text.as_bytes()).as_bytes() != &d)
        {
            return None;
        }
        let mut config = text.parse::<toml::Table>().ok()?;
        if config.contains_key("include") {
            let dir = work.join(".cargo");
            let own = Path::new(name).file_name()?.to_str()?;
            let (whole, taken) = crate::settings::followed(&dir, own, &text)?;
            // The files it takes in are guarded like the one that names them.
            let guarded = |file: &crate::settings::Taken| {
                guards.is_none_or(|guards| {
                    let path = Path::new(".cargo").join(&file.name);
                    guards.iter().any(|guard| {
                        guard.rel_path == path
                            && guard.check == crate::diag::GuardCheck::Contents
                            && guard.digest == file.digest
                    })
                })
            };
            if !taken.iter().all(guarded) {
                return None;
            }
            config = whole;
        }
        if let Some(settings) = config.get("env").and_then(toml::Value::as_table) {
            for (name, setting) in settings {
                let key = name.as_bytes();
                if !ordinary(key) {
                    return None;
                }
                if script.contains(key) {
                    continue;
                }
                let value = job.request.env.get(OsStr::new(name))?;
                let forced = setting.get("force").and_then(toml::Value::as_bool) == Some(true);
                let mut configured =
                    PathBuf::from(setting.get("value").unwrap_or(setting).as_str()?);
                if setting.get("relative").and_then(toml::Value::as_bool) == Some(true) {
                    configured = work.join(configured);
                }
                if value != configured.as_os_str() {
                    // A compiler that received the caller's override never
                    // saw the configured default. Do not save either value
                    // as a default. Guard the presence of the override
                    // when using the plan.
                    if forced || inherited().get(OsStr::new(name))? != value {
                        return None;
                    }
                    overrides.push(key.to_vec());
                    continue;
                }
                vars.push(Setting {
                    key: key.to_vec(),
                    value,
                    forced,
                });
            }
        }
        // Cargo prefers the extensionless file when both are present.
        break;
    }
    Some(vars)
}

/// Keep Cargo-provided controls alongside the arguments. The live
/// caller and explicitly exported settings are applied separately.
pub(crate) fn plan_variable(kb: &[u8], value: &OsStr, roots: &Roots, observed: bool) -> bool {
    if kb.starts_with(b"CARGO_BIN_EXE_") {
        return roots.split(Path::new(value)).0 == crate::roots::TARGET;
    }
    let keep = kb == b"PATH"
        || kb == PRIMARY
        || kb == b"CARGO_INCREMENTAL"
        || kb == b"LD_LIBRARY_PATH"
        || kb == b"HOME"
        || crate::facts::keyed(kb)
        || observed;
    keep && !ordinary(kb)
        && !kb.starts_with(b"JATO_")
        && !matches!(
            kb,
            b"RUSTC_WRAPPER" | b"RUSTC_WORKSPACE_WRAPPER" | b"LD_PRELOAD" | b"CARGO_MAKEFLAGS"
        )
}

/// Only compare observed caller values with the current shell. Cargo's
/// metadata and a build script's exports are reproduced by the plan.
/// Script inputs are separately guarded even when their names coincide.
pub(crate) fn watched_env(
    roots: &Roots,
    manifest: &crate::manifest::Manifest,
    script: &std::collections::HashSet<Vec<u8>>,
    script_env: crate::diag::WatchedEnv,
) -> Option<crate::diag::WatchedEnv> {
    let mut watched: crate::diag::WatchedEnv = manifest
        .env
        .iter()
        .filter(|(key, _)| {
            let k = key.as_slice();
            let from_cargo = !ordinary(k)
                && (k.starts_with(b"CARGO_")
                    || k.starts_with(b"CLIPPY_")
                    || k.starts_with(b"RUSTC")
                    || matches!(k, b"CARGO" | b"OUT_DIR" | b"LD_LIBRARY_PATH" | b"PATH"));
            // Where a compiler was shown its target directory is nothing
            // the caller set.
            !from_cargo
                && !script.contains(k)
                && k != crate::manifest::MOUNT_AT
                && k != crate::manifest::WORK_AT
                && k != crate::manifest::SAID_ALIKE
                && k != crate::manifest::PRIMARY_ALIKE
        })
        // Compiler records store marked paths. Direct plans check the
        // literal caller environment, even at the original location.
        .map(|(name, value)| {
            let value = match value {
                Some(marked) => Some(roots.unmark(marked)?.into_owned()),
                None => None,
            };
            Some((name.clone(), value))
        })
        .collect::<Option<_>>()?;
    // Cargo supplies these two values to build scripts. Target
    // selection and the toolchain are part of the plan. A same-named
    // env! in the compiled crate still watches the caller above.
    watched.extend(script_env.into_iter().filter(|(name, value)| {
        !matches!(name.as_slice(), b"TARGET" | b"HOST") || value.is_none()
    }));
    Some(watched)
}

/// Capture values Cargo supplied to this compiler. The build script's
/// observed inputs and both workspace configuration files are guarded.
/// An unforced workspace setting is a default for later invocations.
/// Only retain a configured value if Cargo actually passed it to rustc.
pub(crate) fn supplied_env(
    work: &Path,
    job: &crate::command::Job,
    script: &std::collections::HashSet<Vec<u8>>,
    guards: &[crate::diag::GuardFile],
    env: &mut Vec<(Vec<u8>, Vec<u8>)>,
    watched: &mut crate::diag::WatchedEnv,
    overrides: &mut Vec<Vec<u8>>,
) -> Option<Vec<Vec<u8>>> {
    let mut defaults = Vec::new();
    let mut capture = |key: &[u8], value: &OsStr| {
        if !env.iter().any(|(name, _)| name == key) {
            env.push((key.to_vec(), job.roots.mark(value.as_bytes()).into_owned()));
        }
    };
    for key in script {
        if ordinary(key) {
            capture(key, job.request.env.get(OsStr::from_bytes(key))?);
        }
    }
    for setting in workspace_env(work, job, script, Some(guards), overrides)? {
        let key = setting.key;
        // An unchanged dependency may already have read this variable.
        // The file guards forced values. Guard a default against any
        // later caller override as well.
        let marked = job.roots.mark(setting.value.as_bytes());
        if watched
            .iter()
            .any(|(k, v)| k == &key && v.as_deref() != Some(marked.as_ref()))
        {
            return None;
        }
        if setting.forced {
            watched.retain(|(k, _)| k != &key);
        } else {
            for (k, expected) in watched.iter_mut() {
                if k == &key {
                    *expected = None;
                }
            }
            defaults.push(key.clone());
        }
        capture(&key, setting.value);
    }
    env.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    defaults.sort_unstable();
    Some(defaults)
}

/// An override is only available if the direct compiler will inherit it.
/// Validate uses that were actually observed separately in watched_env.
pub(crate) fn has_overrides(keys: &[Vec<u8>]) -> bool {
    keys.iter()
        .all(|k| inherited().contains_key(OsStr::from_bytes(k)))
}

/// Give rustc exactly the values it would see under Cargo. A crate
/// may use a generated path both for an include and as ordinary data.
pub(crate) fn compiler_env(
    cmd: &mut Command,
    env: &[(Vec<u8>, Vec<u8>)],
    defaults: &[Vec<u8>],
    live: &Roots,
) {
    let caller = inherited();
    cmd.envs(caller);
    for (key, marked) in env {
        if defaults.contains(key) && caller.contains_key(OsStr::from_bytes(key)) {
            continue;
        }
        let original = live.unmark(marked);
        cmd.env(
            OsStr::from_bytes(key),
            OsStr::from_bytes(original.as_deref().unwrap_or(marked)),
        );
    }
}

/// A bind can fail in pre_exec even after the initial mount probe
/// succeeded. Distinguish that failure from timeouts and compiler exits.
#[derive(Debug)]
pub(crate) struct CompilerStart(pub &'static str);

impl std::fmt::Display for CompilerStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// An edit may start using a generated sibling absent from the old plan.
/// Stop at the first entry the staged tree would hide. This visits at
/// most the staged names plus one and never reads an untracked file.
fn covers_live_entries(live: &Path, staged: &Path) -> io::Result<bool> {
    let mut dirs = vec![(live.to_owned(), staged.to_owned())];
    while let Some((src, dst)) = dirs.pop() {
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let copy = dst.join(entry.file_name());
            let copied = copy.symlink_metadata()?;
            if kind.is_dir() && copied.is_dir() {
                dirs.push((entry.path(), copy));
            } else if !kind.is_file() || !copied.is_file() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(crate) const OUT_DIR_UNAVAILABLE: &str = "could not preserve the original OUT_DIR";

/// Several plans can use the same directory, each reading a different
/// subset. Check coverage only after all of them have staged their files.
pub(crate) fn out_dir_bindings(
    cache: &Path,
    generated: HashMap<&Path, Vec<usize>>,
    live: &Path,
    overlay: &Path,
) -> Result<HashMap<usize, (PathBuf, PathBuf)>, &'static str> {
    let mut bindings = HashMap::new();
    for (out, plans) in generated {
        let pair = out_dir_binding(cache, out, live, overlay)?;
        for idx in plans {
            bindings.insert(idx, pair.clone());
        }
    }
    Ok(bindings)
}

/// Present verified private files at Cargo's actual OUT_DIR in the
/// compiler's mount namespace. Never create a missing mount point in
/// the live target, follow a symlink beneath it or cover the target root.
fn out_dir_binding(
    cache: &Path,
    rel: &Path,
    live: &Path,
    overlay: &Path,
) -> Result<(PathBuf, PathBuf), &'static str> {
    if !rel.ends_with("out") || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(OUT_DIR_UNAVAILABLE);
    }
    let directory = |base: &Path| {
        let path = base.canonicalize().ok()?.join(rel);
        (path.is_dir() && path.canonicalize().ok()? == path).then_some(path)
    };
    let staged = directory(overlay).ok_or(OUT_DIR_UNAVAILABLE)?;
    let original = directory(live).ok_or(OUT_DIR_UNAVAILABLE)?;
    if !covers_live_entries(&original, &staged).unwrap_or(false) {
        return Err("private OUT_DIR would hide an existing entry");
    }
    crate::mount::available(cache).ok_or(OUT_DIR_UNAVAILABLE)?;
    Ok((staged, original))
}

/// Covering OUT_DIR with a private copy hides even the siblings that
/// passed verification in the real target. Complete the directory after
/// all plans have staged their missing files, regardless of visit order.
/// Copy only observed inputs. Never link the live target into the overlay.
pub(crate) fn complete_out_dir<'a>(
    out: &Path,
    inputs: impl Iterator<Item = GeneratedFile<'a>>,
    live: &Path,
    overlay: &Path,
    restored: &mut HashMap<PathBuf, Digest>,
) -> Result<bool, PathBuf> {
    if !restored.keys().any(|p| p.starts_with(out)) {
        return Ok(false);
    }
    for input in inputs.filter(|i| i.rel.starts_with(out)) {
        let rel = input.rel;
        let expected = input.rlib_digest.unwrap_or(input.digest);
        if let Some(&known) = restored.get(rel) {
            if known != expected {
                return Err(rel.to_owned());
            }
            continue;
        }
        if out.as_os_str().is_empty()
            || !rel.components().all(|c| matches!(c, Component::Normal(_)))
            || !copy_generated(&input, &live.join(rel), &overlay.join(rel)).unwrap_or(false)
        {
            return Err(rel.to_owned());
        }
        restored.insert(rel.to_owned(), expected);
    }
    Ok(true)
}

fn copy_generated(input: &GeneratedFile<'_>, src: &Path, dest: &Path) -> io::Result<bool> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() != input.size {
        return Ok(false);
    }
    fs::create_dir_all(dest.parent().unwrap())?;
    let mut copy = fs::File::create_new(dest)?;
    if crate::cas::clone_file(&file, &copy).is_err() {
        io::copy(&mut file.take(input.size), &mut copy)?;
    }
    let (digest, stamp, _) = crate::scan::digest_file(dest, &[])?;
    if stamp.size != input.size || digest != input.digest {
        return Ok(false);
    }
    copy.set_permissions(fs::Permissions::from_mode(input.mode & 0o777))?;
    Ok(true)
}

fn mark(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn last_use(dir: &Path) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(dir.join(".last-used")).ok()?;
    if !meta.is_file() {
        return None;
    }
    meta.modified().ok()
}

/// The file that holds the list of a workspace's targets.
pub(crate) const INVENTORY: &str = "inventory";

/// When that list was written, for a directory that holds nothing else: a
/// recorded build writes one for a checkout in which no check ever ran.
fn listed_alone(dir: &Path) -> Option<SystemTime> {
    let mut entries = fs::read_dir(dir).ok()?;
    let entry = entries.next()?.ok()?;
    let meta = entry.metadata().ok()?;
    if entries.next().is_some() || entry.file_name() != INVENTORY || !meta.is_file() {
        return None;
    }
    meta.modified().ok()
}

pub(crate) fn hex_name(name: &str, len: usize) -> bool {
    name.len() == len && name.bytes().all(|c| c.is_ascii_hexdigit())
}

/// How many times as long as between two looks at all overlays one that was
/// swept is left alone.
const SELDOM: u32 = 12;

impl Pool {
    fn try_lock(&self, cache: &Path, name: &str) -> Result<Option<OfdLock>> {
        OfdLock::try_lock(cache, self.locks, key_offset(self.domain, name.as_bytes()))
    }

    pub fn acquire(&self, cache: &Path, name: &str) -> Result<Overlay> {
        self.prepare(cache, name, Dependencies::Reset)
    }

    pub fn acquire_for_test(&self, cache: &Path, name: &str) -> Result<Overlay> {
        self.prepare(cache, name, Dependencies::Quarantine)
    }

    pub(crate) fn acquire_for_run(
        &self,
        cache: &Path,
        name: &str,
        libraries: &[PathBuf],
    ) -> Result<Overlay> {
        self.prepare(cache, name, Dependencies::Run(libraries))
    }

    fn prepare(&self, cache: &Path, name: &str, deps_mode: Dependencies<'_>) -> Result<Overlay> {
        ensure!(hex_name(name, 16), "invalid overlay key");
        let begun = Instant::now();
        let root = cache.join(self.folder);
        ensure_dir(&root)?;
        let mut overlay = if let Some(lock) = self.try_lock(cache, name)? {
            let dir = root.join(name);
            ensure_tree(&dir)?;
            Overlay {
                dir,
                _lock: lock,
                ephemeral: false,
                previous_deps: None,
                _tidying: None,
            }
        } else {
            self.temporary(cache, &root)?
        };
        mark(&overlay.dir.join(".last-used"))?;
        // Stale dependency metadata or a previously materialized target
        // can shadow the verified files in the user's real target.
        let deps = overlay.dir.join("deps");
        if matches!(deps_mode, Dependencies::Quarantine) && !overlay.ephemeral {
            // Quarantine all previous outputs under the overlay lock. Only
            // whole verified units can return to the new search directory.
            let previous = overlay.dir.join("previous-deps");
            match fs::symlink_metadata(&previous) {
                Ok(meta) if meta.is_dir() => drop(put_aside(&previous)?),
                Ok(_) => bail!("invalid previous dependency directory"),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            if sweep::is_real_dir(&deps) && fs::read_dir(&deps)?.next().transpose()?.is_some() {
                fs::rename(&deps, &previous)?;
                overlay.previous_deps = Some(previous);
            }
        }
        match deps_mode {
            Dependencies::Run(libraries) => run_libraries(&deps, libraries)?,
            _ => empty_dir(&deps)?,
        }
        let target = overlay.dir.join("target");
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => drop(put_aside(&target)?),
            Ok(_) => bail!("invalid overlay target at {}", target.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for subdir in ["inc", "cache"] {
            ensure_dir(&overlay.dir.join(subdir))?;
        }
        if !overlay.ephemeral {
            let now = SystemTime::now();
            self.sweep_one(&overlay.dir, now);
            // Nobody has to wait until what the last command left is
            // gone and the other checkouts' overlays are looked at.
            let gone = put_aside_in(&overlay.dir);
            let due = self.prune_due(&root, now);
            if due || !gone.is_empty() {
                let (pool, cache, name) = (*self, cache.to_owned(), name.to_owned());
                overlay._tidying = Tidying::start(move |stop| {
                    for dir in gone {
                        let _ = remove_put_aside(&dir, Beside(Some(stop)));
                    }
                    if due {
                        pool.tidy(&cache, Some(&name), Beside(Some(stop)));
                    }
                });
            }
        }
        let taken = begun.elapsed();
        if taken >= Duration::from_millis(100) {
            crate::command::log(
                "overlay",
                format_args!("taken folder={} ms={}", self.folder, taken.as_millis()),
            );
        }
        Ok(overlay)
    }

    fn prune_due(&self, root: &Path, now: SystemTime) -> bool {
        sweep::overlay_sweep_due(root, sweep::sweep_interval().min(self.max_age), now)
    }

    fn temporary(&self, cache: &Path, root: &Path) -> Result<Overlay> {
        // Time selects a candidate. The lock and exclusive mkdir establish
        // ownership even if two machines choose the same candidate.
        let first = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        for i in 0..32 {
            let name = format!("tmp-v2-{:032x}", first + i);
            let Some(lock) = self.try_lock(cache, &name)? else {
                continue;
            };
            let dir = root.join(name);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(Overlay {
                        dir,
                        _lock: lock,
                        ephemeral: true,
                        previous_deps: None,
                        _tidying: None,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("could not reserve a temporary {} overlay", self.folder)
    }

    /// Put aside what an overlay holds too much of. Little of it changes
    /// from one command to the next, and all of its directories are read.
    fn sweep_one(&self, dir: &Path, now: SystemTime) {
        if !sweep::overlay_sweep_due(dir, sweep::sweep_interval() * SELDOM, now) {
            return;
        }
        let grace = sweep::incremental_grace();
        let max_age = sweep::incremental_max_age();
        // A library and its tests have state of their own.
        let keep = 2 * usize::from(sweep::keep_incremental() > 0);
        if keep > 0 || max_age.is_some() {
            sweep::sweep_incremental_dir_at(
                &dir.join("inc"),
                keep,
                grace,
                max_age,
                Some(self.inc_bytes),
                now,
                |dir| put_aside(dir).map(drop),
            );
            sweep::sweep_overlay_cache_at(
                &dir.join("cache"),
                keep.max(1),
                grace,
                max_age,
                self.cache_bytes,
                now,
            );
        }
        let _ = mark(&dir.join(".last-swept"));
    }

    /// The next user resets these search paths before running rustc.
    /// Reclaim them early only under the same lock as that user. Keep
    /// empty directories, reusable outputs and incremental state.
    fn release_search_dirs(&self, dir: &Path) -> bool {
        let mut reclaimed = false;
        for name in ["deps", "target", "meta"] {
            if name == "meta" && self.folder != "direct-test" {
                continue;
            }
            let path = dir.join(name);
            if sweep::is_real_dir(&path)
                && fs::read_dir(&path)
                    .is_ok_and(|mut entries| matches!(entries.next(), Some(Ok(_))))
                && put_aside(&path).is_ok()
            {
                reclaimed = true;
            }
        }
        reclaimed
    }

    /// Explicit maintenance passes None and can run before the next interval.
    /// Automatic callers skip scanning the shared shards on every request.
    pub fn prune(&self, cache: &Path, current: Option<&str>) {
        self.tidy(cache, current, Beside(None));
    }

    fn tidy(&self, cache: &Path, current: Option<&str>, beside: Beside<'_>) {
        let root = cache.join(self.folder);
        let now = SystemTime::now();
        let due = || current.is_none() || self.prune_due(&root, now);
        if !sweep::is_real_dir(&root) || !due() {
            return;
        }
        let Ok(Some(_scan)) = self.try_lock(cache, "prune") else {
            return;
        };
        if !due() {
            return;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            return;
        };
        // The others need not look as well, and whoever has to stop in the
        // middle of it leaves the rest to the next.
        let _ = mark(&root.join(".last-swept"));
        let remove = |dir: &Path| {
            // Without its mark an overlay is nobody's and would stay.
            // Nothing is left of the name before any of its files goes.
            if let Ok(gone) = put_aside(dir) {
                let _ = remove_put_aside(&gone, beside);
            }
        };
        let mut persistent = Vec::new();
        for entry in entries.flatten() {
            if beside.is_over() {
                return;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if current == Some(&name) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let dir = entry.path();
            if name
                .strip_prefix("tmp-v2-")
                .is_some_and(|key| hex_name(key, 32))
            {
                if let Ok(Some(_lock)) = self.try_lock(cache, &name)
                    && sweep::is_real_dir(&dir)
                    && last_use(&dir).is_some()
                {
                    remove(&dir);
                }
            } else if is_put_aside(&name) {
                let _ = remove_put_aside(&dir, beside);
            } else if hex_name(&name, 16) {
                if let Some(used) = last_use(&dir) {
                    persistent.push((used, name, dir));
                } else if let Some(listed) = listed_alone(&dir)
                    && now.duration_since(listed).unwrap_or_default() >= self.max_age
                    && let Ok(Some(_lock)) = self.try_lock(cache, &name)
                    && sweep::is_real_dir(&dir)
                    && last_use(&dir).is_none()
                    && listed_alone(&dir) == Some(listed)
                {
                    remove(&dir);
                }
            }
            // Old tmp-<pid>-<serial> overlays have no lock we can verify.
        }
        persistent.sort_by_key(|row| std::cmp::Reverse(row.0));
        let budget = self.max_dirs.saturating_sub(usize::from(current.is_some()));
        // Start with the oldest eligible overlay. An automatic pass
        // only takes on one additional tree of scratch files.
        let mut reclaimed = false;
        let grace = sweep::incremental_grace();
        let interval = sweep::sweep_interval() * SELDOM;
        for (idx, (used, name, dir)) in persistent.into_iter().enumerate().rev() {
            if beside.is_over() {
                return;
            }
            let idle = now.duration_since(used).unwrap_or_default();
            let expired = idx >= budget || idle >= self.max_age;
            // Whoever uses an overlay sweeps it.
            if !expired && (idle < grace || !sweep::overlay_sweep_due(&dir, interval, now)) {
                continue;
            }
            let Ok(Some(lock)) = self.try_lock(cache, &name) else {
                continue;
            };
            // It could have been selected or replaced after the directory scan.
            if !sweep::is_real_dir(&dir) || last_use(&dir) != Some(used) {
                continue;
            }
            if expired {
                remove(&dir);
                continue;
            }
            if current.is_none() || !reclaimed {
                reclaimed |= self.release_search_dirs(&dir);
            }
            self.sweep_one(&dir, now);
            // Without the overlay its owner would compile from nothing.
            drop(lock);
            for gone in put_aside_in(&dir) {
                let _ = remove_put_aside(&gone, beside);
            }
        }
        let shared = root.join("shared");
        if sweep::is_real_dir(&shared) {
            (self.prune_shared)(&shared, now, self.max_age);
        }
    }
}

/// File accesses from an invocation outside Cargo's supervisor.
pub(crate) struct CompilerReads<'a> {
    cache: &'a Path,
    session: Option<crate::observe::Session>,
}

impl<'a> CompilerReads<'a> {
    pub fn new(cache: &'a Path) -> Self {
        Self {
            cache,
            session: None,
        }
    }

    pub fn spawn(&mut self, cmd: &mut Command) -> io::Result<std::process::Child> {
        use crate::observe;
        if !observe::available() {
            return cmd.spawn();
        }
        let mut ignore = vec![self.cache.to_path_buf()];
        ignore.extend(crate::roots::own_jato_paths().iter().cloned());
        let cfg = observe::Config {
            predecessors: None,
            recheck: None,
            roots: Roots::default(),
            test_event_limit: None,
            fast: observe::fast_library(self.cache),
            ignore,
            unlisted: Vec::new(),
            state: None,
            programs_in: None,
            vouched: Default::default(),
            mount: None,
            shown: None,
        };
        let (child, session) = observe::spawn(cmd, cfg)?;
        self.session = Some(session);
        Ok(child)
    }
    pub fn finish(&mut self) -> Option<crate::observe::Report> {
        self.session.take().map(crate::observe::Session::finish)
    }
}

impl Drop for CompilerReads<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const NAME: &str = "0123456789abcdef";

    #[test]
    fn direct_records_check_kind_length_and_contents_before_replaying_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let diagnostics = b"warning\n\0\xff\n".repeat(16384);
        let meta = [7u32, 8, 9];
        for kind in [DirectRecord::TestUnit, DirectRecord::Verdict] {
            let bytes = kind.encode(&meta, &diagnostics).unwrap();
            assert!(bytes.len() < diagnostics.len() / 4);
            fs::write(&path, &bytes).unwrap();
            let (got, raw, _) = kind.load::<[u32; 3]>(&path).unwrap();
            assert_eq!(got, meta);
            assert_eq!(raw, diagnostics);
            assert!(DirectRecord::Metadata.load::<[u32; 3]>(&path).is_none());

            for index in [0, 7, 8, bytes.len() / 2, bytes.len() - 1] {
                let mut bad = bytes.clone();
                bad[index] ^= 1;
                fs::write(&path, bad).unwrap();
                assert!(kind.load::<[u32; 3]>(&path).is_none());
            }
            fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
            assert!(kind.load::<[u32; 3]>(&path).is_none());
        }
        let kind = DirectRecord::Metadata;
        assert!(kind.encode(&meta, b"unexpected").is_none());
        let mut record = kind.encode(&meta, &[]).unwrap();
        fs::write(&path, &record).unwrap();
        let (loaded, raw, _) = kind.load::<[u32; 3]>(&path).unwrap();
        assert_eq!(loaded, meta);
        assert!(raw.is_empty());
        assert!(DirectRecord::TestUnit.load::<[u32; 3]>(&path).is_none());
        let link = dir.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(kind.load::<[u32; 3]>(&link).is_none());
        // Even a checksummed header cannot authorize a read outside the payload.
        record[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        record.truncate(record.len() - 32);
        record.extend_from_slice(blake3::hash(&record).as_bytes());
        fs::write(&path, record).unwrap();
        assert!(kind.load::<[u32; 3]>(&path).is_none());
    }

    #[test]
    fn direct_records_coalesce_recent_hits_but_refresh_old_or_uncertain_times() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let age = Duration::from_secs;
        let now = SystemTime::UNIX_EPOCH + age(1_000_000);
        let old = now - age(1);
        for kind in [
            DirectRecord::Verdict,
            DirectRecord::Metadata,
            DirectRecord::TestUnit,
        ] {
            fs::write(&path, kind.encode(&(), &[]).unwrap()).unwrap();
            let reset = || fs::File::open(&path).unwrap().set_modified(old).unwrap();
            let modified = || fs::metadata(&path).unwrap().modified().unwrap();
            let read = || kind.load::<()>(&path).unwrap().2;

            reset();
            read().refresh_at(now, age(3600));
            assert_eq!(modified(), old);
            for (at, ttl) in [
                (old + age(10), 3600),
                (now, 4),
                (now, 0),
                (old - age(1), 3600),
            ] {
                reset();
                read().refresh_at(at, age(ttl));
                assert!(modified() > now);
            }
            reset();
            RecordUse {
                path: &path,
                modified: None,
            }
            .refresh_at(now, age(3600));
            assert!(modified() > now);
        }
    }

    #[test]
    fn direct_records_bound_file_and_decoded_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        fs::File::create(&path)
            .unwrap()
            .set_len((2 * DirectRecord::LIMIT) as u64)
            .unwrap();
        for kind in [
            DirectRecord::TestUnit,
            DirectRecord::Metadata,
            DirectRecord::Verdict,
        ] {
            assert!(kind.load::<()>(&path).is_none());
        }
        let full = vec![1; DirectRecord::LIMIT - 40];
        assert!(DirectRecord::Verdict.encode(&(), &full).is_none());
        let excess = vec![0; DirectRecord::LIMIT + 1];
        assert!(DirectRecord::TestUnit.encode(&(), &excess).is_none());
        fs::write(&path, zstd::bulk::compress(&excess, 1).unwrap()).unwrap();
        for kind in [DirectRecord::Verdict, DirectRecord::TestUnit] {
            assert!(kind.load::<()>(&path).is_none());
        }
    }

    #[test]
    fn cached_incremental_name_must_be_a_single_directory_entry() {
        for name in [
            "", ".", "..", "/tmpname", "path/", "a/b", "../other", "a\0b",
        ] {
            let bad = IncIdentity {
                dir_name: name.to_owned(),
                header: b"RSIC\x01\x00\x00".to_vec(),
                mark: [0; 8],
            };
            assert!(
                IncIdentity::decode(&bad.encode().unwrap()).is_none(),
                "{name:?}"
            );
        }
    }

    #[test]
    fn compiler_mark_identity_rejects_inconsistent_version_lengths() {
        let mut identity = IncIdentity {
            dir_name: "demo-123".into(),
            header: b"RSIC\x01\x00\x03abc".to_vec(),
            mark: *b"12345678",
        };
        assert!(IncIdentity::decode(&identity.encode().unwrap()).is_some());
        for len in [2, 4] {
            identity.header[6] = len;
            assert!(IncIdentity::decode(&identity.encode().unwrap()).is_none());
        }
    }

    #[test]
    fn compiler_environment_keeps_the_live_spelling_of_generated_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let roots = |dir| Roots {
            work: None,
            target: crate::roots::Root::target(dir),
        };
        let live = roots(&target);
        let out = Path::new("debug/build/app-123/out");
        let rel = out.join("data");
        let path = target.join(&rel);
        let prefix = target.join("debug/build/app-123/out-other/data");
        let list = format!("{}:{}", path.display(), prefix.display());
        let env = [
            ("OUT_DIR", target.join(out)),
            ("FILE", path.clone()),
            ("SIBLING", target.join(out).join("unread")),
            ("OTHER", prefix.clone()),
            ("LIST", PathBuf::from(&list)),
        ]
        .map(|(key, value)| {
            (
                key.as_bytes().to_vec(),
                live.mark_os(value.as_os_str()).into_owned(),
            )
        });
        let mut cmd = Command::new("rustc");
        compiler_env(&mut cmd, &env, &[], &live);
        let vars: HashMap<_, _> = cmd.get_envs().map(|(k, v)| (k, v.unwrap())).collect();
        assert_eq!(vars[OsStr::new("OUT_DIR")], target.join(out).as_os_str());
        assert_eq!(vars[OsStr::new("FILE")], target.join(&rel).as_os_str());
        assert_eq!(
            vars[OsStr::new("SIBLING")],
            target.join(out).join("unread").as_os_str()
        );
        assert_eq!(vars[OsStr::new("OTHER")], prefix.as_os_str());
        assert_eq!(vars[OsStr::new("LIST")], OsStr::new(&list));
    }

    #[test]
    fn binding_never_hides_extra_siblings_or_follows_target_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let overlay = temp.path().join("overlay");
        let out = Path::new("pkg/out");
        let bind = |rel| out_dir_binding(temp.path(), rel, &live, &overlay);
        for root in [&live, &overlay] {
            fs::create_dir_all(root.join(out).join("sub")).unwrap();
            fs::write(root.join(out).join("sub/known"), "known").unwrap();
        }
        fs::write(overlay.join(out).join("missing"), "restored").unwrap();
        assert!(covers_live_entries(&live.join(out), &overlay.join(out)).unwrap());
        let extra = live.join(out).join("sub/new");
        fs::write(&extra, "new").unwrap();
        assert_eq!(
            bind(out).unwrap_err(),
            "private OUT_DIR would hide an existing entry"
        );
        fs::remove_file(&extra).unwrap();
        symlink("known", &extra).unwrap();
        fs::write(overlay.join(out).join("sub/new"), "file").unwrap();
        assert!(!covers_live_entries(&live.join(out), &overlay.join(out)).unwrap());
        symlink("pkg", live.join("alias")).unwrap();
        symlink("pkg", overlay.join("alias")).unwrap();
        for path in ["", "pkg", "pkg/../pkg/out", "alias/out", "absent/out"] {
            assert_eq!(bind(Path::new(path)).unwrap_err(), OUT_DIR_UNAVAILABLE);
        }
        assert!(!live.join("absent").exists());
    }

    #[test]
    fn redirected_out_dir_copies_only_verified_siblings_and_rejects_conflicts() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let live = temp.path().join("live");
        let overlay = temp.path().join("overlay");
        let out = Path::new("debug/build/app-123/out");
        let rel = out.join("live.rs");
        let source = live.join(&rel);
        fs::create_dir_all(live.join(out)).unwrap();
        fs::write(&source, "good").unwrap();
        fs::write(live.join(out).join("other"), "unobserved").unwrap();
        let mut restored = HashMap::new();
        let fill = |restored: &mut HashMap<_, _>, path: &Path, value: &[u8]| {
            let file = GeneratedFile {
                rel: path,
                digest: *blake3::hash(value).as_bytes(),
                rlib_digest: None,
                size: 4,
                mode: 0o640,
            };
            complete_out_dir(out, std::iter::once(file), &live, &overlay, restored)
        };
        assert!(!fill(&mut restored, &rel, b"good").unwrap());
        assert!(!overlay.exists());
        restored.insert(out.join("missing.rs"), [1; 32]);
        assert!(fill(&mut restored, &rel, b"good").unwrap());
        let copy = overlay.join(&rel);
        assert_eq!(fs::read(&copy).unwrap(), b"good");
        assert_ne!(
            copy.metadata().unwrap().ino(),
            source.metadata().unwrap().ino()
        );
        assert_eq!(copy.metadata().unwrap().mode() & 0o777, 0o640);
        assert!(!overlay.join(out).join("other").exists());
        assert!(fill(&mut restored, &rel, b"evil").is_err());
        assert!(fill(&mut restored, &out.join("../escape"), b"good").is_err());
        let linked = out.join("link.rs");
        symlink(&source, live.join(&linked)).unwrap();
        assert!(fill(&mut restored, &linked, b"good").is_err());
        fs::write(&source, "evil").unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"good");
        fs::remove_file(copy).unwrap();
        restored.remove(&rel);
        assert!(fill(&mut restored, &rel, b"good").is_err());
        assert!(!restored.contains_key(&rel));
    }

    #[test]
    fn only_exact_run_library_links_survive_overlay_reuse() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempfile::tempdir()?;
        let cache = tmp.path();
        let pool = crate::direct_test::overlays();
        let libraries = [cache.join("liba.rlib"), cache.join("liba.rmeta")];
        for path in &libraries {
            fs::write(path, b"live")?;
        }
        let acquire = || pool.acquire_for_run(cache, NAME, &libraries);
        let first = acquire()?;
        let deps = first.dir.join("deps");
        let a = deps.join("liba.rlib");
        let b = deps.join("liba.rmeta");
        let original = fs::File::open(&deps)?;
        // Another caller gets its own temporary directory under contention.
        let other = acquire()?;
        assert_ne!(other.dir, first.dir);
        assert_eq!(other.dir.join("deps/liba.rlib").read_link()?, libraries[0]);
        drop(other);
        drop(first);
        drop(acquire()?);
        assert_eq!(original.metadata()?.ino(), deps.metadata()?.ino());

        let reset = || -> Result<()> {
            let before = fs::File::open(&deps)?;
            let current = acquire()?;
            assert_eq!(current.dir.join("deps"), deps);
            assert_ne!(before.metadata()?.ino(), deps.metadata()?.ino());
            assert_eq!(fs::read_dir(&deps)?.count(), 2);
            assert_eq!(a.read_link()?.as_os_str(), libraries[0].as_os_str());
            assert_eq!(b.read_link()?.as_os_str(), libraries[1].as_os_str());
            Ok(())
        };
        symlink(&libraries[0], deps.join("extra.rmeta"))?;
        reset()?;
        fs::remove_file(&a)?;
        symlink(&libraries[1], &a)?;
        reset()?;
        // Even a different spelling of the same referent must be replaced.
        fs::remove_file(&a)?;
        symlink(cache.join("./liba.rlib"), &a)?;
        reset()?;
        fs::remove_file(&a)?;
        fs::write(&a, b"live")?;
        reset()?;
        fs::remove_file(&b)?;
        reset()?;
        assert!(
            pool.acquire_for_run(
                cache,
                NAME,
                &[libraries[0].clone(), cache.join("other/liba.rlib")]
            )
            .is_err()
        );
        assert_eq!(fs::read(&libraries[0])?, b"live");
        let clean = pool.acquire(cache, NAME)?;
        assert!(fs::read_dir(clean.dir.join("deps"))?.next().is_none());
        Ok(())
    }

    #[test]
    fn warm_overlay_reuses_empty_deps_and_clears_stale_search_paths() {
        use std::os::unix::fs::MetadataExt;

        let tmp = tempfile::tempdir().unwrap();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let acquire = || pool.acquire(tmp.path(), NAME);
            let overlay = acquire().unwrap();
            let deps = overlay.dir.join("deps");
            let target = overlay.dir.join("target");
            let inc = overlay.dir.join("inc/session");
            let cache = overlay.dir.join("cache/kept");
            fs::write(&inc, b"state").unwrap();
            fs::write(&cache, b"kept").unwrap();
            let original = fs::File::open(&deps).unwrap();
            drop(overlay);

            let overlay = acquire().unwrap();
            assert_eq!(
                original.metadata().unwrap().ino(),
                deps.metadata().unwrap().ino()
            );
            fs::create_dir(deps.join("old")).unwrap();
            fs::write(deps.join("old/stale.rmeta"), b"stale").unwrap();
            fs::create_dir(&target).unwrap();
            fs::write(target.join("stale.rlib"), b"stale").unwrap();
            drop(overlay);

            let overlay = acquire().unwrap();
            assert!(fs::read_dir(&deps).unwrap().next().is_none());
            assert!(!target.exists());
            assert!(inc.is_file() && cache.is_file());
            // An obstruction must stop the fast path instead of silently
            // keeping part of an old target in the compiler search path.
            fs::write(&target, b"obstruction").unwrap();
            drop(overlay);
            assert!(acquire().is_err());
            assert!(target.is_file());
        }
    }

    #[test]
    fn prune_obeys_overlay_locks_and_leaves_unowned_directories_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            let mut normal = pool.acquire(cache, NAME).unwrap();
            // While its thread looks at the others, nobody else does.
            normal._tidying = None;
            let mut other = pool.acquire(cache, NAME).unwrap();
            let third = pool.acquire(cache, NAME).unwrap();
            assert_ne!(other.dir, normal.dir);
            assert_ne!(third.dir, other.dir);
            let live_path = third.dir.clone();
            let abandoned = other.dir.clone();
            let owned = normal.dir.clone();
            let unmarked = root.join("0000000000000001");
            let legacy = root.join("tmp-2147483646-0");
            let foreign = root.join("my-files");
            for dir in [&unmarked, &legacy, &foreign] {
                fs::create_dir(dir).unwrap();
            }
            mark(&foreign.join(".last-used")).unwrap();
            pool.max_age = Duration::ZERO;
            pool.prune(cache, None);
            assert!(normal.dir.is_dir() && other.dir.is_dir() && third.dir.is_dir());

            // Simulate a crashed process by releasing the lock without cleanup.
            other.ephemeral = false;
            drop(other);
            drop(third);
            assert!(!live_path.exists());
            assert!(abandoned.exists());
            pool.prune(cache, None);
            assert!(!abandoned.exists());
            assert!(owned.is_dir());
            drop(normal);
            pool.prune(cache, None);
            assert!(!owned.exists());
            assert!(legacy.is_dir() && unmarked.is_dir() && foreign.is_dir());
        }
    }

    fn long_ago(path: &Path) {
        fs::File::create(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let begun = Instant::now();
        while !done() {
            assert!(begun.elapsed() < Duration::from_secs(60), "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_command_gets_empty_search_dirs_and_the_old_files_go_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let first = pool.acquire(cache, NAME).unwrap();
            let dir = first.dir.clone();
            fs::write(dir.join("deps/dep.rmeta"), b"old").unwrap();
            fs::create_dir_all(dir.join("target/debug/deps")).unwrap();
            fs::write(dir.join("target/debug/deps/lib.rlib"), b"old").unwrap();
            // As if a command had been killed in the middle of it.
            let left = dir.join(format!("{PUT_ASIDE}{:032x}", 7));
            let state = dir.join(format!("inc/{PUT_ASIDE}{:032x}", 8));
            for gone in [&left, &state] {
                fs::create_dir_all(gone.join("s-1")).unwrap();
                fs::write(gone.join("s-1/dep-graph.bin"), b"old").unwrap();
            }
            drop(first);
            let next = pool.acquire(cache, NAME).unwrap();
            assert_eq!(next.dir, dir);
            assert_eq!(fs::read_dir(dir.join("deps")).unwrap().count(), 0);
            assert!(!dir.join("target").exists());
            wait_until("what was put aside stays", || put_aside_in(&dir).is_empty());
            assert!(!left.exists() && !state.exists());
        }
    }

    #[test]
    fn what_there_was_no_time_for_is_left_to_the_next() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("overlay");
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/file"), b"old").unwrap();
        let gone = put_aside(&dir).unwrap();
        assert!(!dir.exists() && is_put_aside(gone.file_name().unwrap().to_str().unwrap()));
        let over = AtomicBool::new(true);
        let error = remove_put_aside(&gone, Beside(Some(&over))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(gone.join("a/b/file").is_file());
        over.store(false, Ordering::Relaxed);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| remove_put_aside(&gone, Beside(Some(&over))).unwrap());
            }
        });
        assert!(!gone.exists());
    }

    #[test]
    fn only_idle_overlays_are_looked_through_and_seldom() {
        if sweep::sweep_interval().is_zero() || sweep::incremental_grace().is_zero() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let mut pool = crate::diag::OVERLAYS;
        pool.max_age = Duration::MAX;
        let root = cache.join(pool.folder);
        let (busy, idle) = (root.join(NAME), root.join("1111111111111111"));
        let state = |dir: &Path| dir.join("inc/crate_a-0000000000001");
        for dir in [&busy, &idle] {
            let session = state(dir).join("s-1-2-hash");
            fs::create_dir_all(&session).unwrap();
            long_ago(&session.join("dep-graph.bin"));
            long_ago(&state(dir).join("s-1-2.lock"));
            for note in crate::diag::INC_NOTES {
                long_ago(&state(dir).join(note));
            }
            for dir in [&session, &state(dir)] {
                fs::File::open(dir)
                    .unwrap()
                    .set_modified(SystemTime::UNIX_EPOCH)
                    .unwrap();
            }
        }
        mark(&busy.join(".last-used")).unwrap();
        long_ago(&idle.join(".last-used"));
        pool.prune(cache, None);
        assert!(state(&busy).exists());
        assert!(!state(&idle).exists() && put_aside_in(&idle).is_empty());
        assert!(!busy.join(".last-swept").exists());
        // The state that comes now stays for a while, however old it is.
        fs::rename(state(&busy), state(&idle)).unwrap();
        pool.prune(cache, None);
        assert!(state(&idle).exists());
        long_ago(&idle.join(".last-swept"));
        pool.prune(cache, None);
        assert!(!state(&idle).exists());
    }

    #[test]
    fn whoever_takes_an_overlay_has_the_others_tidied_beside_the_command() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            pool.max_age = Duration::from_secs(3600);
            let root = cache.join(pool.folder);
            let other = root.join("1111111111111111");
            fs::create_dir_all(other.join("inc")).unwrap();
            long_ago(&other.join(".last-used"));
            // An overlay whose removal was broken off has no mark.
            let begun = root.join(format!("{PUT_ASIDE}{:032x}", 9));
            fs::create_dir_all(begun.join("inc")).unwrap();
            let held = pool.acquire(cache, NAME).unwrap();
            wait_until("an expired overlay stays", || {
                !other.exists() && !begun.exists()
            });
            assert!(held.dir.is_dir());
        }
    }

    #[test]
    fn idle_search_dirs_are_reclaimed_only_under_their_overlay_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let outside = cache.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"outside").unwrap();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            pool.max_age = Duration::MAX;
            let owner = pool.acquire(cache, NAME).unwrap();
            let dir = owner.dir.clone();
            let deps = dir.join("deps/dep.rmeta");
            let state = dir.join("inc/keep");
            let saved = dir.join("cache/keep");
            for file in [&deps, &state, &saved] {
                fs::write(file, b"data").unwrap();
            }
            symlink(&outside, dir.join("target")).unwrap();
            fs::create_dir(dir.join("meta")).unwrap();
            fs::write(dir.join("meta/temp"), b"scratch").unwrap();
            for stamp in [".last-used", ".last-swept"] {
                fs::File::create(dir.join(stamp))
                    .unwrap()
                    .set_modified(SystemTime::UNIX_EPOCH)
                    .unwrap();
            }

            pool.prune(cache, None);
            assert!(deps.is_file());
            drop(owner);
            pool.prune(cache, None);
            assert!(!deps.exists());
            assert!(dir.join("target").is_symlink());
            assert!(outside.join("keep").is_file());
            assert_eq!(dir.join("meta/temp").exists(), pool.folder == "diag");
            assert!(state.is_file() && saved.is_file());

            fs::remove_file(dir.join("target")).unwrap();
            let owner = pool.acquire(cache, NAME).unwrap();
            let target = dir.join("target");
            fs::create_dir(&target).unwrap();
            fs::write(target.join("temp"), b"scratch").unwrap();
            drop(owner);
            pool.prune(cache, None);
            if !sweep::incremental_grace().is_zero() {
                assert!(target.join("temp").is_file());
            }
            fs::File::create(dir.join(".last-used"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            fs::File::create(dir.join(".last-swept"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            pool.prune(cache, None);
            assert!(!target.exists());
        }
    }

    #[test]
    fn a_list_of_targets_without_an_overlay_goes_when_it_is_old() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let mut pool = crate::diag::OVERLAYS;
        pool.max_age = Duration::from_secs(3600);
        let root = cache.join(pool.folder);
        let listed = |name: &str, more: Option<&str>, age: u64| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(INVENTORY), b"packages").unwrap();
            if let Some(more) = more {
                fs::write(dir.join(more), b"else").unwrap();
            }
            fs::File::open(dir.join(INVENTORY))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
            dir
        };
        let old = listed(NAME, None, 7200);
        let fresh = listed("1111111111111111", None, 60);
        let more = listed("2222222222222222", Some("else"), 7200);
        let used = listed("3333333333333333", Some(".last-used"), 7200);
        let named_otherwise = listed("list", None, 7200);
        let in_use = listed("4444444444444444", None, 7200);
        let lock = pool.try_lock(cache, "4444444444444444").unwrap().unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"packages").unwrap();
        let link = root.join("5555555555555555");
        fs::create_dir(&link).unwrap();
        symlink(&outside, link.join(INVENTORY)).unwrap();
        pool.prune(cache, None);
        assert!(!old.exists());
        for dir in [&fresh, &more, &used, &named_otherwise, &in_use, &link] {
            assert!(dir.join(INVENTORY).exists(), "{dir:?}");
        }
        drop(lock);
        pool.prune(cache, None);
        assert!(!in_use.exists() && fresh.exists());
        // Nothing is left under another name either.
        assert_eq!(
            fs::read_dir(&root)
                .unwrap()
                .flatten()
                .filter(|entry| is_put_aside(&entry.file_name().to_string_lossy()))
                .count(),
            0
        );
    }

    #[test]
    fn automatic_search_dir_cleanup_takes_one_idle_overlay_oldest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let mut pool = crate::diag::OVERLAYS;
        pool.max_age = Duration::MAX;
        let root = cache.join(pool.folder);
        let names = [NAME, "1111111111111111", "2222222222222222"];
        for (i, name) in names.iter().enumerate() {
            let dir = root.join(name);
            fs::create_dir_all(dir.join("deps")).unwrap();
            fs::write(dir.join("deps/stale.rmeta"), b"old").unwrap();
            fs::File::create(dir.join(".last-used"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(i as u64))
                .unwrap();
        }
        pool.prune(cache, Some(NAME));
        let stale = |n: usize| root.join(names[n]).join("deps/stale.rmeta").exists();
        assert!(stale(0) && !stale(1) && stale(2));
    }

    #[test]
    fn warm_requests_skip_global_scan_and_explicit_maintenance_still_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            drop(pool.acquire(cache, NAME).unwrap());
            let other = root.join("1111111111111111");
            fs::create_dir(&other).unwrap();
            fs::File::create(other.join(".last-used"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            if !sweep::sweep_interval().is_zero() && !pool.max_age.is_zero() {
                drop(pool.acquire(cache, NAME).unwrap());
                assert!(other.exists());
            }
            let scan = pool.try_lock(cache, "prune").unwrap().unwrap();
            pool.prune(cache, None);
            assert!(other.exists());
            drop(scan);
            pool.prune(cache, None);
            assert!(!other.exists());
        }
    }

    #[test]
    fn only_the_locked_test_overlay_can_reuse_previous_units() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        let pool = crate::direct_test::overlays();
        let first = pool.acquire_for_test(cache, NAME).unwrap();
        assert!(first.previous_deps.is_none());
        let root = first.dir.clone();
        let saved = root.join("deps/kept");
        fs::write(&saved, b"owned").unwrap();
        let other = pool.acquire_for_test(cache, NAME).unwrap();
        assert_ne!(other.dir, root);
        assert!(other.previous_deps.is_none());
        assert!(saved.is_file());
        drop(first);
        let second = pool.acquire_for_test(cache, NAME).unwrap();
        let previous = second.previous_deps.as_ref().unwrap().clone();
        assert_eq!(fs::read(previous.join("kept")).unwrap(), b"owned");
        assert!(!saved.exists());
        drop(second);
        assert!(!previous.exists());
        let preserved = other.dir.join("deps");
        fs::write(preserved.join("protected"), b"keep").unwrap();
        symlink(&preserved, &previous).unwrap();
        assert!(pool.acquire_for_test(cache, NAME).is_err());
        assert_eq!(fs::read(preserved.join("protected")).unwrap(), b"keep");
    }

    #[test]
    fn overlay_pruning_does_not_follow_links_or_consume_unrecognized_names() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path();
        for mut pool in [crate::diag::OVERLAYS, crate::direct_test::overlays()] {
            let root = cache.join(pool.folder);
            let safe = root.join("other");
            fs::create_dir_all(&safe).unwrap();
            symlink(&safe, root.join(NAME)).unwrap();
            assert!(pool.acquire(cache, NAME).is_err());
            assert!(!safe.join(".last-used").exists());
            let shared = root.join("shared");
            fs::create_dir(&shared).unwrap();
            symlink(&safe, shared.join("ab")).unwrap();
            let item = |shard: &Path, key: &str| {
                let path = shard.join(key);
                if pool.folder == "diag" {
                    let file = path.with_extension("rmeta");
                    fs::write(&file, b"data").unwrap();
                    file
                } else {
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("unit.meta"), b"data").unwrap();
                    path
                }
            };
            let linked = item(&safe, &"ab".repeat(32));
            let shard = shared.join("cd");
            fs::create_dir(&shard).unwrap();
            let foreign = item(&shard, "unrelated");
            let managed = item(&shard, &"cd".repeat(32));
            pool.max_age = Duration::ZERO;
            pool.prune(cache, None);
            assert!(!managed.exists());
            assert!(linked.exists() && foreign.exists());
        }
    }
}
