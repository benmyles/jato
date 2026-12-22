//! Shared `rust-analyzer` LSP multiplexer and transparent shim.
//!
//! Coding agents and editors often launch one `rust-analyzer` process per
//! session or git worktree, multiplying memory use by 20x+ because every
//! process loads `sysroot`, hundreds of dependency crates, and proc-macro
//! servers independently and keeps them resident forever while idle.
//!
//! `jato rust-analyzer` (and the optional `rust-analyzer` PATH shim installed
//! with `jato rust-analyzer shim install`) fixes this transparently:
//! - Clients in the same workspace or in sibling git worktrees of the same
//!   repository share one `rust-analyzer` backend (grouped by git common dir
//!   and toolchain), multiplexing LSP request IDs, document open/change/close
//!   refcounts, and worktree-scoped URI filtering (`publishDiagnostics`,
//!   `workspace/symbol`, `references`, `definition`, etc.).
//! - Backends start lazily on first document open or semantic query (0 B RAM
//!   while a session has only sent `initialize`), hibernate transparently when
//!   idle (preserving client connections and open document buffers, waking
//!   seamlessly on the next request), and respect a total RSS budget with LRU
//!   eviction.
//! - Each shared backend applies memory-conscious defaults (`numThreads`,
//!   `cachePriming.enable = false`, `procMacro.processes = 1`, `lru.capacity`,
//!   `MALLOC_ARENA_MAX = 2`, and a shared per-repo `cargo.targetDir` outside
//!   worktrees) while preserving explicit client settings and passing non-LSP
//!   CLI invocations straight through to the real `rust-analyzer`.

use crate::cas::{cache_dir, parse_size};
use crate::roots;
use crate::target_cleanup::Directory;
use crate::wire;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[path = "ra_view.rs"]
mod view;

#[path = "ra_cli.rs"]
mod cli;

pub use cli::{cli_def, cli_hover, cli_refs, cli_symbols};

pub const HELP: &str = "\
Usage
  jato rust-analyzer [LSP_FLAGS...]           Run as an LSP proxy sharing backends
  jato rust-analyzer status [--json]          Show shared backends and RSS (--json lists clients and held files)
  jato rust-analyzer stop                     Stop the shared daemon and all backends
  jato rust-analyzer shim install [--dir DIR] Install a transparent rust-analyzer shim
  jato rust-analyzer shim uninstall [--dir DIR]
                                              Remove the shim and restore any rustup link
  jato rust-analyzer shim status              Show active rust-analyzer shim status

Instant CLI queries (reuse the same warm rust-analyzer daemon):
  jato diag [OPTIONS] [FILE...]               Instant file/workspace diagnostics
  jato def <FILE:LINE:COL> [--type|--impl]    Go to definition / type / implementation
  jato refs <FILE:LINE:COL> [--no-decl]       Find all references
  jato hover <FILE:LINE:COL>                  Show type signature and docs
  jato symbols [FILE | --query QUERY]         List document or workspace symbols

Non-LSP rust-analyzer flags and subcommands (--version, analysis-stats, parse,
etc.) pass straight through to the real rust-analyzer binary.

Environment
  JATO_RA_MEMORY          Total RSS budget across backends (default: 25% RAM, 4–32 GiB; 0 disables)
  JATO_RA_MAX_BACKENDS    Max concurrent rust-analyzer processes (default: 8; 0 unlimited)
  JATO_RA_MAX_WORKTREES   Max workspaces per shared backend before sharding (default: 6; 0 unlimited)
  JATO_RA_IDLE_SECS       Idle seconds before hibernating a worktree/backend (default: 1800; 0 disables)
  JATO_RA_SHARE_WORKTREES 1 (default) shares one backend across git worktrees of a repo; 0 isolates
  JATO_RA_LAZY            1 (default) defers spawning until first file open/query; 0 spawns on init
  JATO_RA_THREADS         Worker threads per backend (default: 4–8)
  JATO_RA_PRIME           0 (default) disables eager cache priming; 1 enables it
  JATO_RA_PROC_MACROS     proc-macro-srv processes per backend (default: 1)
  JATO_RA_LRU             Syntax tree LRU capacity per backend (default: 128)
  JATO_RA_TARGET_DIR      1 (default) shares per-repo cargo.targetDir; 0 disables; or custom path
  JATO_RA_CACHE           1 (default) wires RUSTC_WRAPPER=jato & JATO_CACHE_DIR into backends; 0 disables
  JATO_RA_SEED            1 (default) pre-seeds an empty shared cargo.targetDir from Jato's cache; 0 disables
  JATO_RA_CHECK_JATO      1 (default) routes checkOnSave through `jato check --message-format=json`; 0 disables
  JATO_RA_CHECK_ON_SAVE   0 or 1 to override rust-analyzer checkOnSave
  JATO_RA_SYSTEMD_SCOPE   1 (default) runs daemon in its own transient systemd user scope when available; 0 disables
  JATO_RUST_ANALYZER      Explicit path to the real rust-analyzer binary
  JATO_RA_PASSTHROUGH=1   Bypass multiplexing and exec the real rust-analyzer directly
";

const TICK_INTERVAL: Duration = Duration::from_secs(1);
const RSS_REFRESH_TICKS: u64 = 5;
const RA_SWEEP_FIRST_TICK: u64 = 60;
const RA_SWEEP_TICKS: u64 = 600;
const RETRY_DELAY: Duration = Duration::from_millis(300);
const MAX_CONTENT_MODIFIED_RETRIES: u8 = 12;
const WORKSPACE_READY_WAIT: Duration = Duration::from_secs(25);
const WORKSPACE_BUSY_READY_WAIT: Duration = Duration::from_secs(120);
const FOLDER_BATCH_DELAY: Duration = Duration::from_millis(60);
const TOOLCHAIN_CACHE_TTL: Duration = Duration::from_secs(60);
const ORPHAN_BACKEND_GRACE: Duration = Duration::from_secs(60);
const EMPTY_DAEMON_GRACE: Duration = Duration::from_secs(30);
const MAX_LSP_MESSAGE: usize = 64 << 20;
const MAX_LSP_HEADERS: usize = 32;
const MAX_LSP_HEADER_LINE: usize = 8192;
const MAX_CLIENT_NOTIFS: usize = 256;
const MAX_CLIENT_RESPONSES: usize = 8192;
const SYNTAX_CACHE_MAX: usize = 512;

// ---- CLI entrypoints -------------------------------------------------------

/// Invoked via symlink/binary named `rust-analyzer`. Completely transparent:
/// never intercepts Jato management subcommands.
pub fn shim_main(args: &[OsString]) -> Result<i32> {
    if passthrough_requested() || !is_lsp_invocation(args) {
        return exec_real_ra(args);
    }
    run_proxy(args)
}

/// Invoked explicitly as `jato rust-analyzer [args...]`.
pub fn main(args: &[OsString]) -> Result<i32> {
    match args.first().and_then(|a| a.to_str()) {
        Some("-h" | "--help" | "help") => {
            print!("{HELP}");
            return Ok(0);
        }
        Some("status") if args.len() == 1 || args[1..] == ["--json"] => {
            return cmd_status(args.len() == 2);
        }
        Some("stop") if args.len() == 1 => return cmd_stop(),
        Some("shim") => return cmd_shim(&args[1..]),
        Some("__daemon") if args.len() == 1 => return run_daemon(),
        _ => (),
    }
    if passthrough_requested() || !is_lsp_invocation(args) {
        return exec_real_ra(args);
    }
    run_proxy(args)
}

fn passthrough_requested() -> bool {
    env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        || env::var_os("JATO_RA_PASSTHROUGH").is_some_and(|v| v == "1")
}

/// True when `args` only contain LSP-mode flags accepted by `rust-analyzer`
/// (no subcommands like `parse`/`analysis-stats`, no `--version`/`--help`,
/// and no `RUSTC_WRAPPER` compiler args).
fn is_lsp_invocation(args: &[OsString]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return false;
        };
        match s {
            "-v" | "--verbose" | "-q" | "--quiet" | "--no-log-buffering" => i += 1,
            "--log-file" if i + 1 < args.len() => i += 2,
            s if s.starts_with("--log-file=") => i += 1,
            // Repeated short flags like `-vv` or `-qq`.
            s if s.starts_with('-')
                && s.len() > 1
                && (s[1..].bytes().all(|b| b == b'v') || s[1..].bytes().all(|b| b == b'q')) =>
            {
                i += 1;
            }
            _ => return false,
        }
    }
    true
}

// ---- binary & toolchain resolution -----------------------------------------

fn is_self(path: &Path) -> bool {
    if fs::canonicalize(path)
        .ok()
        .is_some_and(|p| crate::roots::is_own_jato_path(&p))
    {
        return true;
    }
    if path.components().count() == 1
        && let Some(name) = path.to_str()
        && let Some(path_env) = env::var_os("PATH")
        && let Some(found) = crate::tools::find(name, &path_env)
    {
        return fs::canonicalize(&found)
            .ok()
            .is_some_and(|p| crate::roots::is_own_jato_path(&p));
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn is_rustup_symlink(path: &Path) -> bool {
    fs::read_link(path).ok().is_some_and(|target| {
        target
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name == "rustup")
    })
}

fn is_rustup_proxy(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if is_rustup_symlink(path) {
        return true;
    }
    let proxy = fs::metadata(path);
    let rustup = path.with_file_name("rustup");
    matches!((proxy, fs::metadata(rustup)), (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn find_rustup() -> Option<PathBuf> {
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let cand = dir.join("rustup");
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")))?;
    let cand = home.join("bin/rustup");
    is_executable_file(&cand).then_some(cand)
}

fn rustup_which(rustup: &Path, cwd: &Path, toolchain: Option<&str>, bin: &str) -> Option<PathBuf> {
    let mut cmd = Command::new(rustup);
    cmd.arg("which");
    // Always remove inherited RUSTUP_TOOLCHAIN so daemon startup env cannot
    // bleed across clients when `toolchain` is `None`.
    cmd.env_remove("RUSTUP_TOOLCHAIN");
    if let Some(tc) = toolchain {
        cmd.arg("--toolchain").arg(tc);
    }
    cmd.arg(bin)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let path = PathBuf::from(text.trim());
    (is_executable_file(&path) && !is_self(&path)).then_some(path)
}

/// Resolve the real `rust-analyzer` executable for `cwd`, skipping Jato's shim
/// and gracefully falling back to another installed rustup toolchain when a
/// workspace's pinned toolchain (e.g. a pinned nightly) omits `rust-analyzer`.
pub fn resolve_real_ra(cwd: &Path) -> Result<PathBuf> {
    let tc = env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|s| !s.trim().is_empty());
    resolve_real_ra_for(cwd, tc.as_deref())
}

fn resolve_real_ra_for(cwd: &Path, toolchain: Option<&str>) -> Result<PathBuf> {
    if let Some(explicit) = env::var_os("JATO_RUST_ANALYZER")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(&explicit);
        if is_executable_file(&p) && !is_self(&p) {
            return Ok(fs::canonicalize(&p).unwrap_or(p));
        }
        bail!("JATO_RUST_ANALYZER does not point to a valid rust-analyzer binary: {explicit:?}");
    }
    if let Some(rustup) = find_rustup() {
        if let Some(found) = rustup_which(&rustup, cwd, toolchain, "rust-analyzer") {
            return Ok(fs::canonicalize(&found).unwrap_or(found));
        }
        // Active toolchain lacks rust-analyzer (e.g., pinned nightly without the
        // rust-analyzer component): fall back to stable, then any installed toolchain.
        if let Some(found) = rustup_which(&rustup, cwd, Some("stable"), "rust-analyzer") {
            return Ok(fs::canonicalize(&found).unwrap_or(found));
        }
        if let Ok(out) = Command::new(&rustup)
            .args(["toolchain", "list"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let tc = line.split_whitespace().next().unwrap_or_default();
                if tc.is_empty() {
                    continue;
                }
                if let Some(found) = rustup_which(&rustup, cwd, Some(tc), "rust-analyzer") {
                    return Ok(fs::canonicalize(&found).unwrap_or(found));
                }
            }
        }
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let cand = dir.join("rust-analyzer");
            if is_executable_file(&cand) && !is_self(&cand) && !is_rustup_symlink(&cand) {
                return Ok(fs::canonicalize(&cand).unwrap_or(cand));
            }
        }
    }
    bail!(
        "could not find a real `rust-analyzer` binary (install with `rustup component add rust-analyzer` or set JATO_RUST_ANALYZER)"
    )
}

fn resolve_rustc_for(cwd: &Path, toolchain: Option<&str>) -> PathBuf {
    if let Some(rustup) = find_rustup()
        && let Some(found) = rustup_which(&rustup, cwd, toolchain, "rustc")
    {
        return fs::canonicalize(&found).unwrap_or(found);
    }
    env::var_os("PATH")
        .and_then(|p| crate::tools::find("rustc", &p))
        .and_then(|p| fs::canonicalize(&p).ok())
        .unwrap_or_default()
}

fn exec_real_ra(args: &[OsString]) -> Result<i32> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let real = resolve_real_ra(&cwd)?;
    let mut cmd = Command::new(&real);
    cmd.args(args).env("JATO_RA_PASSTHROUGH", "1");
    crate::command::passthrough(cmd)
}

// ---- shim installer --------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ShimState {
    path: PathBuf,
    previous_symlink: Option<PathBuf>,
}

// Keep the most recent installation in the original two fields so a
// previous installation remains restorable across an upgrade.
#[derive(Serialize, Deserialize)]
struct ShimBackups {
    #[serde(flatten)]
    latest: ShimState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<ShimState>,
}

fn load_shims(dir: &Directory) -> Result<Vec<ShimState>> {
    let Some(bytes) = read_state(&dir.anchored().join("shim.json")) else {
        return Ok(Vec::new());
    };
    let ShimBackups {
        latest,
        mut earlier,
    } = serde_json::from_slice(&bytes).context("reading the previous rust-analyzer links")?;
    earlier.push(latest);
    Ok(earlier)
}

fn store_shims(dir: &Directory, saved: &[ShimState]) -> Result<()> {
    if let Some((latest, earlier)) = saved.split_last() {
        let state = ShimBackups {
            latest: latest.clone(),
            earlier: earlier.to_vec(),
        };
        crate::diag::write_atomic_bytes(
            &dir.anchored().join("shim.json"),
            &serde_json::to_vec_pretty(&state)?,
        )
        .context("saving the previous rust-analyzer links")?;
    } else {
        dir.remove_file(Path::new("shim.json"))?;
    }
    Ok(())
}

fn shim_dest(dest: &Path) -> io::Result<PathBuf> {
    let parent = dest.parent().unwrap_or(Path::new("."));
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Ok(fs::canonicalize(parent)?.join("rust-analyzer"))
}

fn ra_state_dir(cache: &Path) -> io::Result<Directory> {
    fs::create_dir_all(cache.join("rust-analyzer"))?;
    Directory::in_cache(cache, "rust-analyzer")
}

// A daemon and a backend can reuse a log name across restarts. Never
// truncate it before checking that it is a private regular file. The
// startup lock also has to stay on the same inode between launches.
fn open_daemon_file(dir: &Directory, name: &str) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.anchored().join(name))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(io::Error::other("expected a private analyzer file"));
    }
    Ok(file)
}

fn read_state(path: &Path) -> Option<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_LSP_MESSAGE as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(meta.len() + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == meta.len()).then_some(bytes)
}

fn cargo_bin_dir() -> Option<PathBuf> {
    env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")))
        .map(|h| h.join("bin"))
}

fn local_bin_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(|h| Path::new(&h).join(".local/bin"))
}

fn atomic_symlink(target: &Path, dest: &Path) -> Result<()> {
    let parent = dest.parent().context("destination has no parent")?;
    fs::create_dir_all(parent)?;
    tempfile::Builder::new()
        .prefix(".jato-ra-shim-")
        .make_in(parent, |tmp| std::os::unix::fs::symlink(target, tmp))
        .context("creating temporary rust-analyzer shim")?
        .persist(dest)
        .with_context(|| format!("installing symlink at {}", dest.display()))?;
    Ok(())
}

fn first_ra_on_path() -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let cand = dir.join("rust-analyzer");
        if fs::symlink_metadata(&cand).is_ok() && is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

const SHIM_HELP: &str = "\
Usage
  jato rust-analyzer shim install [--dir DIR]   Install a transparent rust-analyzer shim
  jato rust-analyzer shim uninstall [--dir DIR] Remove the shim and restore any rustup link
  jato rust-analyzer shim status                Show active rust-analyzer shim status
";

fn cmd_shim(args: &[OsString]) -> Result<i32> {
    let sub = args.first().and_then(|a| a.to_str());
    if matches!(sub, Some("-h" | "--help" | "help"))
        || args.iter().any(|a| a == "-h" || a == "--help")
    {
        print!("{SHIM_HELP}");
        return Ok(0);
    }
    let mut explicit_dir: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].to_str() {
            Some("--dir") if i + 1 < args.len() => {
                explicit_dir = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            Some(s) if s.starts_with("--dir=") => {
                explicit_dir = Some(PathBuf::from(&s["--dir=".len()..]));
                i += 1;
            }
            other => bail!("unknown shim argument: {other:?}"),
        }
    }
    match sub {
        Some("install") => shim_install(explicit_dir.as_deref()),
        Some("uninstall") => shim_uninstall(explicit_dir.as_deref()),
        Some("status") | None => shim_status(),
        Some(other) => {
            bail!("unknown shim subcommand `{other}` (expected install|uninstall|status)")
        }
    }
}

fn shim_install(explicit_dir: Option<&Path>) -> Result<i32> {
    let own = env::current_exe().and_then(fs::canonicalize)?;
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let real = resolve_real_ra(&cwd)?;

    let dest = if let Some(dir) = explicit_dir {
        dir.join("rust-analyzer")
    } else if let Some(first) = first_ra_on_path() {
        if is_self(&first) || is_rustup_symlink(&first) {
            first
        } else if let Some(cbin) = cargo_bin_dir()
            && fs::symlink_metadata(cbin.join("rust-analyzer"))
                .ok()
                .is_some_and(|_| is_rustup_symlink(&cbin.join("rust-analyzer")))
        {
            cbin.join("rust-analyzer")
        } else {
            local_bin_dir()
                .context("HOME is not set; pass --dir DIR")?
                .join("rust-analyzer")
        }
    } else if let Some(cbin) = cargo_bin_dir()
        && cbin.is_dir()
    {
        cbin.join("rust-analyzer")
    } else {
        local_bin_dir()
            .context("HOME is not set; pass --dir DIR")?
            .join("rust-analyzer")
    };

    let dir = ra_state_dir(&cache_dir()?)?;
    let lock = open_daemon_file(&dir, "shim.lock")?;
    lock.lock()?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let dest = shim_dest(&dest)?;
    let mut previous_symlink = None;
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.is_symlink() && is_self(&dest) {
            atomic_symlink(&own, &dest)?;
            println!(
                "rust-analyzer shim already installed at {} -> {}",
                dest.display(),
                own.display()
            );
            println!("delegating to {}", real.display());
            return Ok(0);
        }
        if meta.file_type().is_symlink() {
            previous_symlink = Some(fs::read_link(&dest)?);
        } else {
            bail!(
                "refusing to overwrite non-symlink file at {} (pass --dir DIR to install elsewhere)",
                dest.display()
            );
        }
    }

    let mut saved = load_shims(&dir)?;
    saved.retain(|s| s.path != dest);
    saved.push(ShimState {
        path: dest.clone(),
        previous_symlink: previous_symlink.clone(),
    });
    store_shims(&dir, &saved)?;
    if let Err(e) = atomic_symlink(&own, &dest) {
        saved.pop();
        store_shims(&dir, &saved)?;
        return Err(e);
    }

    println!(
        "Installed rust-analyzer shim at {} -> {}",
        dest.display(),
        own.display()
    );
    if let Some(prev) = previous_symlink {
        println!(
            "Replaced symlink to {} (uninstall restores it automatically)",
            prev.display()
        );
    }
    println!("Real rust-analyzer: {}", real.display());
    if let Some(active) = first_ra_on_path()
        && !is_self(&active)
    {
        println!(
            "Note: {} appears earlier on PATH; place {} before it to intercept `rust-analyzer`.",
            active.display(),
            dest.parent().unwrap_or(Path::new("")).display()
        );
    }
    Ok(0)
}

fn shim_uninstall(explicit_dir: Option<&Path>) -> Result<i32> {
    let dir = ra_state_dir(&cache_dir()?)?;
    let lock = open_daemon_file(&dir, "shim.lock")?;
    lock.lock()?;
    let mut saved = load_shims(&dir)?;
    let target = explicit_dir
        .map(|d| d.join("rust-analyzer"))
        .or_else(|| saved.last().map(|s| s.path.clone()))
        .or_else(|| first_ra_on_path().filter(|p| is_self(p)))
        .or_else(|| {
            cargo_bin_dir()
                .map(|d| d.join("rust-analyzer"))
                .filter(|p| is_self(p))
        })
        .or_else(|| {
            local_bin_dir()
                .map(|d| d.join("rust-analyzer"))
                .filter(|p| is_self(p))
        });

    let Some(dest) = target else {
        println!("No jato rust-analyzer shim found.");
        return Ok(0);
    };
    let dest = match shim_dest(&dest) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => dest,
        Err(e) => return Err(e.into()),
    };
    let index = saved.iter().position(|s| s.path == dest);
    match fs::symlink_metadata(&dest) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            println!("No rust-analyzer shim present at {}.", dest.display());
            if let Some(i) = index {
                saved.remove(i);
                store_shims(&dir, &saved)?;
            }
            return Ok(0);
        }
        Err(e) => return Err(e.into()),
        Ok(m) if m.is_symlink() && is_self(&dest) => (),
        _ => bail!(
            "{} does not point to this jato binary; leaving it untouched",
            dest.display()
        ),
    }

    let restore = if let Some(i) = index {
        saved.remove(i).previous_symlink
    } else {
        dest.parent()
            .filter(|p| p.join("rustup").is_file())
            .map(|_| PathBuf::from("rustup"))
    };

    if let Some(prev) = restore {
        atomic_symlink(&prev, &dest)?;
        println!(
            "Removed rust-analyzer shim and restored {} -> {}",
            dest.display(),
            prev.display()
        );
    } else {
        fs::remove_file(&dest)?;
        println!("Removed rust-analyzer shim at {}", dest.display());
    }
    if index.is_some() {
        store_shims(&dir, &saved)?;
    }
    Ok(0)
}

fn shim_status() -> Result<i32> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let active = first_ra_on_path();
    match &active {
        Some(p) if is_self(p) => {
            println!("Shim       active at {}", p.display());
        }
        Some(p) => {
            println!("Shim       not active (PATH resolves to {})", p.display());
        }
        None => {
            println!("Shim       not installed (no rust-analyzer on PATH)");
        }
    }
    match resolve_real_ra(&cwd) {
        Ok(real) => println!("Backend    {}", real.display()),
        Err(e) => println!("Backend    unavailable ({e})"),
    }
    Ok(0)
}

// ---- socket address, daemon discovery, status & stop -----------------------

fn daemon_socket_name(cache: &Path) -> String {
    let canon = fs::canonicalize(cache).unwrap_or_else(|_| cache.to_path_buf());
    let uid = unsafe { libc::geteuid() };
    let mut h = blake3::Hasher::new_derive_key("jato rust-analyzer daemon v1");
    h.update(&uid.to_le_bytes());
    h.update(canon.as_os_str().as_bytes());
    format!("jato-ra-{}", &h.finalize().to_hex()[..16])
}

fn daemon_addr(cache: &Path) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(daemon_socket_name(cache).as_bytes())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Handshake {
    Status,
    Stop,
    DirtyBuffers {
        workspace: PathBuf,
    },
    Lsp {
        cwd: PathBuf,
        pid: u32,
        #[serde(default)]
        overrides: ClientEnvOverrides,
        #[serde(default)]
        cli: bool,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ClientEnvOverrides {
    share_worktrees: Option<bool>,
    #[serde(default)]
    max_worktrees: Option<usize>,
    lazy: Option<bool>,
    threads: Option<usize>,
    prime: Option<bool>,
    proc_macros: Option<usize>,
    lru: Option<usize>,
    target_dir: Option<String>,
    check_on_save: Option<bool>,
    #[serde(default)]
    cache: Option<bool>,
    #[serde(default)]
    seed: Option<bool>,
    #[serde(default)]
    check_via_jato: Option<bool>,
    rustup_toolchain: Option<String>,
    rust_analyzer_bin: Option<PathBuf>,
    rustc: Option<PathBuf>,
}

impl ClientEnvOverrides {
    fn from_env() -> Self {
        let parse_bool = |k: &str| {
            env::var(k).ok().and_then(|v| match v.trim() {
                "1" | "true" | "yes" => Some(true),
                "0" | "false" | "no" => Some(false),
                _ => None,
            })
        };
        let parse_usize = |k: &str| env::var(k).ok().and_then(|v| v.trim().parse().ok());
        Self {
            share_worktrees: parse_bool("JATO_RA_SHARE_WORKTREES"),
            max_worktrees: parse_usize("JATO_RA_MAX_WORKTREES"),
            lazy: parse_bool("JATO_RA_LAZY"),
            threads: parse_usize("JATO_RA_THREADS"),
            prime: parse_bool("JATO_RA_PRIME"),
            proc_macros: parse_usize("JATO_RA_PROC_MACROS"),
            lru: parse_usize("JATO_RA_LRU"),
            target_dir: env::var("JATO_RA_TARGET_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            check_on_save: parse_bool("JATO_RA_CHECK_ON_SAVE"),
            cache: parse_bool("JATO_RA_CACHE"),
            seed: parse_bool("JATO_RA_SEED"),
            check_via_jato: parse_bool("JATO_RA_CHECK_JATO"),
            rustup_toolchain: env::var("RUSTUP_TOOLCHAIN")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            rustc: env::var_os("RUSTC").filter(|v| !v.is_empty()).map(|v| {
                let path = PathBuf::from(v);
                if path.components().count() == 1 {
                    path.to_str()
                        .and_then(|name| crate::tools::find(name, &env::var_os("PATH")?))
                        .unwrap_or(path)
                } else {
                    env::current_dir().map_or_else(|_| path.clone(), |cwd| cwd.join(&path))
                }
            }),
            rust_analyzer_bin: env::var_os("JATO_RUST_ANALYZER")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DaemonStatus {
    pid: u32,
    uptime_secs: u64,
    memory_budget_bytes: u64,
    max_backends: usize,
    idle_secs: u64,
    total_rss_bytes: u64,
    clients_connected: usize,
    clients_active: usize,
    clients_dormant: usize,
    backends_reused: u64,
    backends_hibernated: u64,
    backends_evicted: u64,
    #[serde(default)]
    requests_coalesced: u64,
    #[serde(default)]
    cache_hits: u64,
    #[serde(default)]
    backends_seeded: u64,
    #[serde(default)]
    seeded_files_total: u64,
    #[serde(default)]
    cli_queries: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    clients: Option<Vec<ClientStatus>>,
    backends: Vec<BackendStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ClientStatus {
    id: ClientId,
    pid: u32,
    kind: String,
    cwd: PathBuf,
    active: bool,
    backend_id: Option<BackendId>,
    workspace_root: Option<PathBuf>,
    documents: Vec<DocumentStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DocumentStatus {
    uri: String,
    path: Option<PathBuf>,
    dirty: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackendStatus {
    id: u64,
    pid: u32,
    group: PathBuf,
    ra_bin: PathBuf,
    target_dir: Option<PathBuf>,
    rss_bytes: u64,
    quiescent: bool,
    #[serde(default)]
    waiting_diagnostics: usize,
    #[serde(default)]
    waiting_navigation: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    analysis_error: Option<String>,
    idle_secs: u64,
    active_clients: usize,
    open_docs: usize,
    #[serde(default)]
    cache_backed: bool,
    #[serde(default)]
    check_via_jato: bool,
    #[serde(default)]
    seeded_files: usize,
    workspaces: Vec<PathBuf>,
}

fn connect_existing(cache: &Path) -> Option<UnixStream> {
    let addr = daemon_addr(cache).ok()?;
    let stream = UnixStream::connect_addr(&addr).ok()?;
    // Authenticate the daemon peer UID (`SO_PEERCRED`) before sending any
    // handshake or workspace source contents over the abstract Unix socket.
    if !wire::same_user(&stream) {
        return None;
    }
    Some(stream)
}

fn try_spawn_daemon_in_systemd_scope(exe: &Path, cache: &Path, log: Option<File>) -> Option<Child> {
    if env::var("JATO_RA_SYSTEMD_SCOPE").as_deref() == Ok("0") {
        return None;
    }
    let has_bus = env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty());
    let uid = unsafe { libc::geteuid() };
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")));
    let bus_socket = runtime_dir.join("bus");
    if !has_bus && !bus_socket.exists() {
        return None;
    }
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        "--description=Jato shared rust-analyzer daemon",
        "--",
    ])
    .arg(exe)
    .args(["rust-analyzer", "__daemon"])
    .env("JATO_CACHE_DIR", cache)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(log.map_or_else(Stdio::null, Stdio::from));
    if env::var_os("XDG_RUNTIME_DIR").is_none_or(|v| v.is_empty()) && bus_socket.exists() {
        cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().ok()
}

fn spawn_daemon_direct(exe: &Path, cache: &Path, log: Option<File>) -> Result<()> {
    let mut cmd = Command::new(exe);
    cmd.args(["rust-analyzer", "__daemon"])
        .env("JATO_CACHE_DIR", cache)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log.map_or_else(Stdio::null, Stdio::from));
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().context("spawning jato rust-analyzer daemon")?;
    Ok(())
}

fn connect_or_start_daemon(cache: &Path) -> Result<UnixStream> {
    connect_or_start_daemon_until(cache, Instant::now() + Duration::from_secs(10))
}

fn connect_or_start_daemon_until(cache: &Path, deadline: Instant) -> Result<UnixStream> {
    if let Some(stream) = connect_existing(cache) {
        return Ok(stream);
    }
    let dir = ra_state_dir(cache)?;
    let lock_file = open_daemon_file(&dir, "daemon.lock")?;
    loop {
        match lock_file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    bail!("timed out waiting for jato rust-analyzer daemon startup lock");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e).context("locking rust-analyzer daemon"),
        }
    }
    if let Some(stream) = connect_existing(cache) {
        return Ok(stream);
    }

    let exe = own_jato_exe().context("locating current jato binary")?;
    let open_log = || open_daemon_file(&dir, "daemon.log").ok();
    let mut scoped_child = try_spawn_daemon_in_systemd_scope(&exe, cache, open_log());
    if scoped_child.is_none() {
        spawn_daemon_direct(&exe, cache, open_log())?;
    }

    while Instant::now() < deadline {
        if let Some(stream) = connect_existing(cache) {
            return Ok(stream);
        }
        if let Some(child) = scoped_child.as_mut()
            && child.try_wait().ok().flatten().is_some()
        {
            scoped_child = None;
            spawn_daemon_direct(&exe, cache, open_log())?;
        }
        thread::sleep(Duration::from_millis(20));
    }
    bail!(
        "timed out waiting for jato rust-analyzer daemon (see {})",
        cache.join("rust-analyzer/daemon.log").display()
    )
}

/// Query any running `jato rust-analyzer` daemon for unsaved dirty editor
/// buffers inside `workspace`. Never starts the daemon if one is not already
/// running (~0.1 ms no-op when no editor is connected).
pub(crate) fn dirty_editor_buffers(cache: &Path, workspace: &Path) -> BTreeMap<PathBuf, String> {
    let Some(mut stream) = connect_existing(cache) else {
        return BTreeMap::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let Ok(req) = serde_json::to_vec(&Handshake::DirtyBuffers {
        workspace: workspace.to_path_buf(),
    }) else {
        return BTreeMap::new();
    };
    if wire::send(&mut stream, &req).is_err() {
        return BTreeMap::new();
    }
    let Ok(reply) = wire::receive(&mut stream) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&reply).unwrap_or_default()
}

fn cmd_status(json_out: bool) -> Result<i32> {
    let cache = cache_dir()?;
    let Some(mut stream) = connect_existing(&cache) else {
        if json_out {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"running": false}))?
            );
        } else {
            println!("Daemon     not running");
            let _ = shim_status();
        }
        return Ok(0);
    };
    let req = serde_json::to_vec(&Handshake::Status)?;
    wire::send(&mut stream, &req)?;
    let reply = wire::receive(&mut stream)?;
    let status: DaemonStatus = serde_json::from_slice(&reply)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(0);
    }
    let mib = |b: u64| format!("{:.1} MiB", b as f64 / 1048576.0);
    println!("Daemon     pid {}, up {} s", status.pid, status.uptime_secs);
    println!(
        "Clients    {} connected ({} active, {} dormant/hibernated)",
        status.clients_connected, status.clients_active, status.clients_dormant
    );
    println!(
        "Memory     {} across {} backend(s) (budget {}, max {})",
        mib(status.total_rss_bytes),
        status.backends.len(),
        if status.memory_budget_bytes == 0 {
            "unlimited".to_owned()
        } else {
            mib(status.memory_budget_bytes)
        },
        if status.max_backends == 0 {
            "unlimited".to_owned()
        } else {
            status.max_backends.to_string()
        }
    );
    println!(
        "Sharing    {} shared attaches, {} coalesced, {} cache hits, {} CLI queries, {} seeded ({} files), {} hibernated, {} evicted (idle {} s)",
        status.backends_reused,
        status.requests_coalesced,
        status.cache_hits,
        status.cli_queries,
        status.backends_seeded,
        status.seeded_files_total,
        status.backends_hibernated,
        status.backends_evicted,
        status.idle_secs
    );
    for b in &status.backends {
        let mut tags = Vec::new();
        if b.cache_backed {
            tags.push("cache");
        }
        if b.check_via_jato {
            tags.push("jato-check");
        }
        let state = if b.pid == 0 {
            "seeding"
        } else if b.analysis_error.is_some() {
            "analysis failed"
        } else if b.quiescent {
            "ready"
        } else {
            "loading"
        };
        let extra = if tags.is_empty() && b.seeded_files == 0 {
            String::new()
        } else {
            let mut parts: Vec<String> = tags.into_iter().map(str::to_owned).collect();
            if b.seeded_files > 0 {
                parts.push(format!("seeded={}", b.seeded_files));
            }
            format!(" [{}]", parts.join(","))
        };
        println!(
            "  #{} pid={} rss={} clients={} docs={} {}{} group={}",
            b.id,
            b.pid,
            mib(b.rss_bytes),
            b.active_clients,
            b.open_docs,
            state,
            extra,
            b.group.display()
        );
        if b.waiting_navigation > 0 {
            println!(
                "    {} navigation requests waiting for workspace analysis",
                b.waiting_navigation
            );
        }
        if b.waiting_diagnostics > 0 {
            println!(
                "    {} diagnostic requests waiting for workspace analysis",
                b.waiting_diagnostics
            );
        }
        if let Some(error) = &b.analysis_error {
            println!("    {error}");
        }
        for ws in &b.workspaces {
            println!("      workspace {}", ws.display());
        }
    }
    let _ = shim_status();
    Ok(0)
}

fn cmd_stop() -> Result<i32> {
    let cache = cache_dir()?;
    let Some(mut stream) = connect_existing(&cache) else {
        println!("jato rust-analyzer daemon is not running.");
        return Ok(0);
    };
    let req = serde_json::to_vec(&Handshake::Stop)?;
    wire::send(&mut stream, &req)?;
    let _ = wire::receive(&mut stream);
    println!("Stopped jato rust-analyzer daemon.");
    Ok(0)
}

// ---- thin stdio <-> Unix socket LSP proxy ----------------------------------

fn run_proxy(_args: &[OsString]) -> Result<i32> {
    crate::install_lock::enter()?;
    let cache = cache_dir()?;
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let handshake = Handshake::Lsp {
        cwd,
        pid: std::process::id(),
        overrides: ClientEnvOverrides::from_env(),
        cli: false,
    };
    let hs_bytes = serde_json::to_vec(&handshake)?;

    // Retry briefly if the daemon was shutting down right as we connected.
    let mut stream = None;
    let mut last_err = None;
    for _ in 0..10 {
        match connect_or_start_daemon(&cache) {
            Ok(mut s) => {
                if wire::send(&mut s, &hs_bytes).is_ok() && wire::receive(&mut s).is_ok() {
                    stream = Some(s);
                    break;
                }
                last_err = Some(anyhow::anyhow!("daemon closed before handshake ack"));
            }
            Err(e) => last_err = Some(e),
        }
        thread::sleep(Duration::from_millis(50));
    }
    let stream = match stream {
        Some(s) => s,
        None => return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("connect failed"))),
    };

    let mut reader = stream.try_clone()?;
    let mut writer = stream;

    let stdin_to_sock = thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 32 * 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if writer.write_all(&buf[..n]).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            }
        }
        let _ = writer.shutdown(std::net::Shutdown::Write);
    });

    let mut stdout = io::stdout().lock();
    let mut buf = [0u8; 32 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                    break;
                }
            }
        }
    }
    // Do not block forever on `stdin_to_sock.join()`: if the daemon stopped
    // while the client's stdin pipe is still open, exiting promptly lets the
    // editor/agent detect EOF and respawn cleanly.
    drop(stdin_to_sock);
    Ok(0)
}

// ---- LSP framing, URI helpers, git common dir, and document sync -----------

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> io::Result<usize> {
    buf.clear();
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Ok(buf.len());
        }
        if let Some(pos) = memchr::memchr(b'\n', avail) {
            let take = pos + 1;
            if buf.len() + take > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "LSP header line exceeds limit",
                ));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(buf.len());
        }
        let take = avail.len();
        if buf.len() + take > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LSP header line exceeds limit",
            ));
        }
        buf.extend_from_slice(avail);
        reader.consume(take);
    }
}

fn read_lsp_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut raw_line = Vec::with_capacity(128);
    let mut saw_header = false;
    let mut header_count = 0usize;
    loop {
        let n = read_bounded_line(reader, &mut raw_line, MAX_LSP_HEADER_LINE)?;
        if n == 0 {
            return if saw_header {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated LSP header",
                ))
            } else {
                Ok(None)
            };
        }
        saw_header = true;
        let line = std::str::from_utf8(&raw_line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        header_count += 1;
        if header_count > MAX_LSP_HEADERS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many LSP headers",
            ));
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            let v = v.trim();
            content_length = if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                v.parse::<usize>().ok()
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid Content-Length header",
                ));
            };
        }
    }
    let len = content_length
        .filter(|&l| l <= MAX_LSP_MESSAGE)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing/invalid Content-Length")
        })?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let msg: Value =
        serde_json::from_slice(&body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if !msg.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LSP JSON-RPC payload must be an object",
        ));
    }
    Ok(Some(msg))
}

fn encode_lsp_message(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).unwrap_or_default();
    let mut out = Vec::with_capacity(body.len() + 32);
    let _ = write!(out, "Content-Length: {}\r\n\r\n", body.len());
    out.extend_from_slice(&body);
    out
}

fn path_to_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{b:02X}"));
        }
    }
    out
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest
        .strip_prefix("localhost")
        .filter(|r| r.starts_with('/'))
        .unwrap_or(rest);
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            if let Ok(val) = u8::from_str_radix(hex, 16) {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(OsStr::from_bytes(&out)))
}

fn uri_in_root(uri: &str, root_uri: &str) -> bool {
    let root = if root_uri.len() > "file:///".len() {
        root_uri.trim_end_matches('/')
    } else {
        root_uri
    };
    if !uri.contains('%')
        && !root.contains('%')
        && !uri.starts_with("file://localhost/")
        && !root.starts_with("file://localhost/")
    {
        if root == "file:///" {
            return uri.starts_with("file:///");
        }
        return uri == root
            || (uri.starts_with(root)
                && uri.as_bytes().get(root.len()).is_some_and(|&b| b == b'/'));
    }
    match (uri_to_path(uri), uri_to_path(root)) {
        (Some(p), Some(r)) => p.starts_with(r),
        _ => {
            uri == root
                || (uri.starts_with(root)
                    && uri.as_bytes().get(root.len()).is_some_and(|&b| b == b'/'))
        }
    }
}

/// Find the git common directory shared by a repo and all its git worktrees.
/// Returns `None` if `dir` is not inside a git repository.
pub(crate) fn git_common_dir(dir: &Path) -> Option<PathBuf> {
    for anc in dir.ancestors() {
        let dot_git = anc.join(".git");
        let Ok(meta) = fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some(fs::canonicalize(&dot_git).unwrap_or(dot_git));
        }
        if meta.is_file()
            && let Ok(text) = fs::read_to_string(&dot_git)
            && let Some(raw) = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("gitdir:"))
                .map(str::trim)
        {
            let gitdir = if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                anc.join(raw)
            };
            let common = fs::read_to_string(gitdir.join("commondir"))
                .ok()
                .map(|c| {
                    let c = c.trim();
                    if Path::new(c).is_absolute() {
                        PathBuf::from(c)
                    } else {
                        gitdir.join(c)
                    }
                })
                .unwrap_or(gitdir);
            return Some(fs::canonicalize(&common).unwrap_or(common));
        }
    }
    None
}

/// Convert an LSP UTF-16 `(line, character)` position to a UTF-8 byte offset.
fn lsp_pos_to_byte(text: &str, target_line: u64, target_utf16: u64) -> usize {
    let mut offset = 0usize;
    for (line, chunk) in text.split_inclusive('\n').enumerate() {
        if line as u64 == target_line {
            let without_lf = chunk.strip_suffix('\n').unwrap_or(chunk);
            let line_str = without_lf.strip_suffix('\r').unwrap_or(without_lf);
            let mut utf16 = 0u64;
            for (byte_idx, ch) in line_str.char_indices() {
                if utf16 >= target_utf16 {
                    return offset + byte_idx;
                }
                utf16 += ch.len_utf16() as u64;
            }
            return offset + line_str.len();
        }
        offset += chunk.len();
    }
    text.len()
}

/// Apply LSP `contentChanges` to an in-memory document buffer.
fn apply_content_changes(text: &mut String, changes: &[Value]) {
    for ch in changes {
        let Some(new_text) = ch.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Some(range) = ch.get("range") else {
            text.clear();
            text.push_str(new_text);
            continue;
        };
        let (Some(sl), Some(sc), Some(el), Some(ec)) = (
            range.pointer("/start/line").and_then(Value::as_u64),
            range.pointer("/start/character").and_then(Value::as_u64),
            range.pointer("/end/line").and_then(Value::as_u64),
            range.pointer("/end/character").and_then(Value::as_u64),
        ) else {
            continue;
        };
        let start = lsp_pos_to_byte(text, sl, sc);
        let end = lsp_pos_to_byte(text, el, ec).max(start);
        text.replace_range(start..end, new_text);
    }
}

fn deep_merge(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(k) {
                    Some(existing) => deep_merge(existing, v),
                    None => {
                        b.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (slot, val) => *slot = val.clone(),
    }
}

fn config_section(cfg: &Value, section: Option<&str>) -> Value {
    let Some(section) = section else {
        return cfg.clone();
    };
    let trimmed = section
        .strip_prefix("rust-analyzer.")
        .or_else(|| (section == "rust-analyzer").then_some(""));
    let Some(path) = trimmed else {
        return Value::Null;
    };
    if path.is_empty() {
        return cfg.clone();
    }
    let mut cur = cfg;
    for part in path.split('.') {
        match cur.get(part) {
            Some(next) => cur = next,
            None => return Value::Null,
        }
    }
    cur.clone()
}

/// Filter LSP response values so worktree-shared backends never leak locations
/// or symbols belonging to a sibling worktree.
fn filter_response_for_workspace(method: &str, result: &mut Value, other_root_uris: &[String]) {
    if other_root_uris.is_empty() {
        return;
    }
    let is_sibling = |uri: &str| other_root_uris.iter().any(|r| uri_in_root(uri, r));
    match method {
        "workspace/symbol" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain(|item| {
                    item.pointer("/location/uri")
                        .and_then(Value::as_str)
                        .is_none_or(|u| !is_sibling(u))
                });
            }
        }
        "textDocument/references"
        | "textDocument/implementation"
        | "textDocument/definition"
        | "textDocument/declaration"
        | "textDocument/typeDefinition" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain(|item| {
                    let uri = item
                        .get("uri")
                        .or_else(|| item.get("targetUri"))
                        .and_then(Value::as_str);
                    uri.is_none_or(|u| !is_sibling(u))
                });
            }
        }
        "callHierarchy/incomingCalls" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain(|item| {
                    item.pointer("/from/uri")
                        .and_then(Value::as_str)
                        .is_none_or(|u| !is_sibling(u))
                });
            }
        }
        "callHierarchy/outgoingCalls" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain(|item| {
                    item.pointer("/to/uri")
                        .and_then(Value::as_str)
                        .is_none_or(|u| !is_sibling(u))
                });
            }
        }
        "typeHierarchy/supertypes" | "typeHierarchy/subtypes" => {
            if let Some(arr) = result.as_array_mut() {
                arr.retain(|item| {
                    item.get("uri")
                        .and_then(Value::as_str)
                        .is_none_or(|u| !is_sibling(u))
                });
            }
        }
        "textDocument/rename" => {
            if let Some(changes) = result.get_mut("changes").and_then(Value::as_object_mut) {
                changes.retain(|uri, _| !is_sibling(uri));
            }
            if let Some(doc_changes) = result
                .get_mut("documentChanges")
                .and_then(Value::as_array_mut)
            {
                doc_changes.retain(|edit| {
                    let uri = edit
                        .pointer("/textDocument/uri")
                        .or_else(|| edit.get("uri"))
                        .or_else(|| edit.get("oldUri"))
                        .and_then(Value::as_str);
                    uri.is_none_or(|u| !is_sibling(u))
                });
            }
        }
        _ => (),
    }
}

// ---- /proc RSS & system memory helpers -------------------------------------

fn system_memory_bytes() -> u64 {
    let Ok(text) = fs::read_to_string("/proc/meminfo") else {
        return 16 << 30;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:")
            && let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
        {
            return kb * 1024;
        }
    }
    16 << 30
}

fn proc_rss_bytes(pid: u32) -> u64 {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:")
            && let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
        {
            return kb * 1024;
        }
    }
    0
}

/// Measure total RSS (main process + proc-macro-srv / helper children in the
/// same process group) for each tracked backend pid in one `/proc` pass.
fn measure_group_rss(pids: &[u32]) -> HashMap<u32, u64> {
    let targets: HashSet<u32> = pids.iter().copied().collect();
    let mut totals: HashMap<u32, u64> = pids.iter().map(|&p| (p, 0)).collect();
    let Ok(entries) = fs::read_dir("/proc") else {
        return totals;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        // After ')': state(0) ppid(1) pgrp(2)
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        let ppid = fields.next().and_then(|s| s.parse::<u32>().ok());
        let pgrp = fields.next().and_then(|s| s.parse::<u32>().ok());
        let owner = pgrp
            .filter(|g| targets.contains(g))
            .or_else(|| targets.contains(&pid).then_some(pid))
            .or_else(|| ppid.filter(|p| targets.contains(p)));
        if let Some(root) = owner {
            *totals.entry(root).or_insert(0) += proc_rss_bytes(pid);
        }
    }
    totals
}

// ---- capability probing & caching ------------------------------------------

fn caps_cache_path(cache: &Path, ra_bin: &Path) -> PathBuf {
    let mut h = blake3::Hasher::new_derive_key("jato ra caps v4");
    h.update(ra_bin.as_os_str().as_bytes());
    if let Ok(m) = fs::metadata(ra_bin) {
        h.update(&m.dev().to_le_bytes());
        h.update(&m.ino().to_le_bytes());
        h.update(&m.len().to_le_bytes());
        for value in [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()] {
            h.update(&value.to_le_bytes());
        }
    }
    cache
        .join("rust-analyzer")
        .join(format!("caps-{}.json", &h.finalize().to_hex()[..16]))
}

fn probe_ra_capabilities(cache_path: &Path, ra_bin: &Path) -> Result<Value> {
    let state = Directory::open(
        cache_path
            .parent()
            .context("missing analyzer state directory")?,
    )?;
    let dir = state.anchored();
    let path = dir.join(
        cache_path
            .file_name()
            .context("missing capabilities file name")?,
    );
    if let Some(bytes) = read_state(&path)
        && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
        && val.get("capabilities").is_some_and(Value::is_object)
    {
        return Ok(val);
    }

    // Process and client ids can collide across PID namespaces. The
    // held directory keeps cleanup on the private probe directory even
    // if the cache moves. Give the child a path that survives exec.
    let scratch = tempfile::Builder::new().prefix("probe-").tempdir_in(&dir)?;
    let empty = fs::canonicalize(scratch.path())?;

    let mut child = Command::new(ra_bin)
        .current_dir(&empty)
        .env("JATO_RA_PASSTHROUGH", "1")
        .env("MALLOC_ARENA_MAX", "2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("probing capabilities from {}", ra_bin.display()))?;
    let pgrp = child.id() as libc::pid_t;

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": std::process::id(),
            "rootUri": path_to_uri(&empty),
            "workspaceFolders": [],
            "capabilities": {
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true
                }
            }
        }
    });
    let _ = stdin.write_all(&encode_lsp_message(&init));
    let _ = stdin.flush();

    let mut result = None;
    while let Ok(Some(msg)) = read_lsp_message(&mut stdout) {
        if msg.get("id").and_then(Value::as_u64) == Some(1) {
            result = msg.get("result").cloned();
            break;
        }
    }
    let _ = stdin.write_all(&encode_lsp_message(&json!({
        "jsonrpc": "2.0", "method": "initialized", "params": {}
    })));
    let _ = stdin.write_all(&encode_lsp_message(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null
    })));
    let _ = stdin.flush();
    drop(stdin);
    unsafe {
        libc::kill(-pgrp, libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    let result = result.context("rust-analyzer did not return InitializeResult during probe")?;
    write_caps_cache(cache_path, &result);
    Ok(result)
}

fn write_caps_cache(cache_path: &Path, result: &Value) {
    if let Some(parent) = cache_path.parent()
        && let Some(name) = cache_path.file_name()
        && let Ok(dir) = Directory::open(parent)
        && let Ok(bytes) = serde_json::to_vec(result)
        && bytes.len() <= MAX_LSP_MESSAGE
    {
        let _ = crate::diag::write_atomic_bytes(&dir.anchored().join(name), &bytes);
    }
}

// ---- daemon configuration --------------------------------------------------

#[derive(Clone, Debug)]
struct DaemonConfig {
    cache_dir: PathBuf,
    target_root: PathBuf,
    memory_budget: u64,
    max_backends: usize,
    max_worktrees: usize,
    idle_timeout: Duration,
    share_worktrees: bool,
    lazy: bool,
    threads: usize,
    prime: bool,
    proc_macros: usize,
    lru_capacity: usize,
    shared_target_dir: Option<String>,
    check_on_save: Option<bool>,
    cache: bool,
    seed: bool,
    check_via_jato: bool,
}

#[derive(Clone, Debug)]
struct EffectiveRaConfig {
    target_dir: Option<PathBuf>,
    check_target_dir: Option<PathBuf>,
    cache_backed: bool,
    seed: bool,
    check_via_jato: bool,
    cargo_extra_env: BTreeMap<OsString, OsString>,
}

fn client_customized_cargo(client_opts: &Value) -> bool {
    let cargo_keys = [
        "features",
        "allFeatures",
        "noDefaultFeatures",
        "target",
        "allTargets",
        "extraArgs",
        "cfgs",
    ];
    client_opts
        .get("cargo")
        .and_then(Value::as_object)
        .is_some_and(|m| m.keys().any(|k| cargo_keys.contains(&k.as_str())))
}

fn client_customized_check(client_opts: &Value) -> bool {
    let custom_keys = [
        "overrideCommand",
        "command",
        "extraArgs",
        "features",
        "allFeatures",
        "allTargets",
        "targets",
        "workspace",
        "noDefaultFeatures",
        "invocationStrategy",
        "invocationLocation",
    ];
    let has_custom_check = client_opts
        .get("check")
        .and_then(Value::as_object)
        .is_some_and(|m| m.keys().any(|k| custom_keys.contains(&k.as_str())));
    let has_legacy_check = client_opts
        .get("checkOnSave")
        .and_then(Value::as_object)
        .is_some_and(|m| m.keys().any(|k| custom_keys.contains(&k.as_str())));
    has_custom_check || has_legacy_check || client_customized_cargo(client_opts)
}

fn ensure_object<'a>(val: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    if !val.is_object() {
        *val = Value::Object(Map::new());
    }
    let map = val.as_object_mut().unwrap();
    let entry = map
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().unwrap()
}

fn ensure_nested_object<'a>(
    map: &'a mut Map<String, Value>,
    key: &str,
) -> &'a mut Map<String, Value> {
    let entry = map
        .entry(key.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().unwrap()
}

/// Only the analyzer's own target tree is managed. A user-supplied
/// Cargo target elsewhere can intentionally be a symbolic link.
fn prepare_analyzer_target(root: &Path, target: &Path) -> io::Result<Option<Directory>> {
    let Ok(relative) = target.strip_prefix(root) else {
        fs::create_dir_all(target)?;
        return Ok(None);
    };
    fs::create_dir_all(root)?;
    let mut dir = Directory::open(root)?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::other("invalid analyzer target directory"));
        };
        let name = name
            .to_str()
            .ok_or_else(|| io::Error::other("invalid analyzer target name"))?;
        dir = if components.peek().is_none() {
            dir.child_or_create_tree(name)?
        } else {
            dir.child_or_create(name)?
        };
    }
    Ok(Some(dir))
}

fn sibling_check_target_dir(target_dir: &Path) -> PathBuf {
    let mut name = target_dir
        .file_name()
        .map(OsStr::to_os_string)
        .unwrap_or_else(|| OsString::from("ra-target"));
    name.push("-check");
    target_dir.with_file_name(name)
}

fn own_jato_exe() -> Option<PathBuf> {
    let exe = crate::install_lock::executable().ok()?;
    let raw = exe.to_string_lossy();
    if let Some(stripped) = raw.strip_suffix(" (deleted)") {
        let p = PathBuf::from(stripped);
        if is_executable_file(&p) {
            return Some(fs::canonicalize(&p).unwrap_or(p));
        }
        return None;
    }
    let canon = fs::canonicalize(&exe).unwrap_or(exe);
    is_executable_file(&canon).then_some(canon)
}

impl DaemonConfig {
    fn from_env(cache_dir: PathBuf) -> Self {
        let cpus = thread::available_parallelism().map_or(8, |n| n.get());
        let default_threads = (cpus / 4).clamp(4, 16);
        let ram = system_memory_bytes();
        let default_mem = (ram * 3 / 8).clamp(4 << 30, 96 << 30);
        let default_max_backends = ((ram >> 30) / 8).clamp(4, 32) as usize;

        let memory_budget = match env::var("JATO_RA_MEMORY") {
            Ok(v) if v.trim() == "0" => 0,
            Ok(v) if !v.trim().is_empty() => parse_size(v.trim()).unwrap_or(default_mem),
            _ => default_mem,
        };
        let max_backends = env::var("JATO_RA_MAX_BACKENDS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(default_max_backends);
        let max_worktrees = env::var("JATO_RA_MAX_WORKTREES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(6);
        let idle_secs = env::var("JATO_RA_IDLE_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1800);
        let parse_bool = |k: &str, default: bool| {
            env::var(k)
                .ok()
                .and_then(|v| match v.trim() {
                    "1" | "true" | "yes" => Some(true),
                    "0" | "false" | "no" => Some(false),
                    _ => None,
                })
                .unwrap_or(default)
        };
        let target_root = crate::sweep::ra_target_root(&cache_dir);
        Self {
            cache_dir,
            target_root,
            memory_budget,
            max_backends,
            max_worktrees,
            idle_timeout: Duration::from_secs(idle_secs),
            share_worktrees: parse_bool("JATO_RA_SHARE_WORKTREES", true),
            lazy: parse_bool("JATO_RA_LAZY", true),
            threads: env::var("JATO_RA_THREADS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(default_threads),
            prime: parse_bool("JATO_RA_PRIME", false),
            proc_macros: env::var("JATO_RA_PROC_MACROS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(1),
            lru_capacity: env::var("JATO_RA_LRU")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|&n| n > 0)
                .unwrap_or(128),
            shared_target_dir: env::var("JATO_RA_TARGET_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            check_on_save: env::var("JATO_RA_CHECK_ON_SAVE")
                .ok()
                .and_then(|v| match v.trim() {
                    "1" | "true" | "yes" => Some(true),
                    "0" | "false" | "no" => Some(false),
                    _ => None,
                }),
            cache: parse_bool("JATO_RA_CACHE", true),
            seed: parse_bool("JATO_RA_SEED", true),
            check_via_jato: parse_bool("JATO_RA_CHECK_JATO", true),
        }
    }

    fn backend_target_dir(
        &self,
        group: &Path,
        rustc_bin: &Path,
        workspace_root: &Path,
        ov: &ClientEnvOverrides,
        shard: u32,
    ) -> Option<PathBuf> {
        let setting = ov
            .target_dir
            .as_deref()
            .or(self.shared_target_dir.as_deref());
        match setting.map(str::trim) {
            Some("0" | "false" | "off") => None,
            Some("1" | "true" | "on") | None => {
                let mut h = blake3::Hasher::new_derive_key("jato ra target v1");
                h.update(group.as_os_str().as_bytes());
                h.update(&[0]);
                h.update(rustc_bin.as_os_str().as_bytes());
                let hex = h.finalize().to_hex();
                let name = if shard == 0 {
                    hex[..16].to_owned()
                } else {
                    format!("{}-s{shard}", &hex[..16])
                };
                Some(self.target_root.join(name))
            }
            Some(custom) => {
                let p = PathBuf::from(custom);
                let resolved = if p.is_absolute() {
                    p
                } else {
                    workspace_root.join(p)
                };
                if shard == 0 {
                    Some(resolved)
                } else {
                    let mut name = resolved
                        .file_name()
                        .unwrap_or_else(|| OsStr::new("target"))
                        .to_os_string();
                    name.push(format!("-s{shard}"));
                    Some(resolved.with_file_name(name))
                }
            }
        }
    }

    fn merged_ra_settings(
        &self,
        group: &Path,
        rustc_bin: &Path,
        workspace_root: &Path,
        client_opts: &Value,
        ov: &ClientEnvOverrides,
        shard: u32,
    ) -> (Value, EffectiveRaConfig) {
        self.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            workspace_root,
            client_opts,
            ov,
            own_jato_exe().as_deref(),
            shard,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn merged_ra_settings_with_exe(
        &self,
        group: &Path,
        rustc_bin: &Path,
        workspace_root: &Path,
        client_opts: &Value,
        ov: &ClientEnvOverrides,
        jato_exe: Option<&Path>,
        shard: u32,
    ) -> (Value, EffectiveRaConfig) {
        let threads = ov.threads.unwrap_or(self.threads);
        let prime = ov.prime.unwrap_or(self.prime);
        let proc_macros = ov.proc_macros.unwrap_or(self.proc_macros);
        let lru = ov.lru.unwrap_or(self.lru_capacity);
        let check_on_save = ov.check_on_save.or(self.check_on_save);
        let target_dir = self.backend_target_dir(group, rustc_bin, workspace_root, ov, shard);
        let cache_wanted = ov.cache.unwrap_or(self.cache) && jato_exe.is_some();

        let mut base = json!({
            // rust-analyzer 1.100 classifies unresolved names (E0425) and
            // associated items (E0599) as experimental. Editor overrides
            // are merged below, and default editor and CLI sessions can share.
            "diagnostics": { "experimental": { "enable": true } },
            "numThreads": threads,
            "cachePriming": {
                "enable": prime,
                "numThreads": threads
            },
            "procMacro": {
                "processes": proc_macros
            },
            "lru": {
                "capacity": lru
            }
        });
        if let Some(ref dir) = target_dir {
            base["cargo"] = json!({ "targetDir": dir.to_string_lossy() });
        }
        if cache_wanted && let Some(exe) = jato_exe {
            let cargo = ensure_object(&mut base, "cargo");
            let extra = ensure_nested_object(cargo, "extraEnv");
            extra.insert(
                "RUSTC_WRAPPER".to_owned(),
                Value::String(exe.to_string_lossy().into_owned()),
            );
            extra.insert(
                "JATO_CACHE_DIR".to_owned(),
                Value::String(self.cache_dir.to_string_lossy().into_owned()),
            );
        }
        if let Some(cos) = check_on_save {
            base["checkOnSave"] = Value::Bool(cos);
        }
        // Client explicit initializationOptions take precedence over Jato's
        // default tuning, while explicit per-run JATO_RA_* env vars win over both.
        if client_opts.is_object() {
            deep_merge(&mut base, client_opts);
        }
        if let Some(t) = ov.threads {
            base["numThreads"] = json!(t);
            base["cachePriming"]["numThreads"] = json!(t);
        }
        if let Some(p) = ov.prime {
            base["cachePriming"]["enable"] = Value::Bool(p);
        }
        if let Some(pm) = ov.proc_macros {
            base["procMacro"]["processes"] = json!(pm);
        }
        if let Some(l) = ov.lru {
            base["lru"]["capacity"] = json!(l);
        }
        if let Some(cos) = ov.check_on_save {
            base["checkOnSave"] = Value::Bool(cos);
        }
        if ov.cache == Some(true)
            && let Some(exe) = jato_exe
        {
            let cargo = ensure_object(&mut base, "cargo");
            let extra = ensure_nested_object(cargo, "extraEnv");
            extra.insert(
                "RUSTC_WRAPPER".to_owned(),
                Value::String(exe.to_string_lossy().into_owned()),
            );
            extra.insert(
                "JATO_CACHE_DIR".to_owned(),
                Value::String(self.cache_dir.to_string_lossy().into_owned()),
            );
        }

        // Determine effective cargo.targetDir after client overrides.
        // Note: `cargo.targetDir: true` tells rust-analyzer to use a subdir
        // inside Cargo's target dir, which we leave untouched rather than
        // aliasing onto Jato's shared target dir.
        let effective_target_dir = match base.pointer("/cargo/targetDir") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                let p = PathBuf::from(s);
                Some(if p.is_absolute() {
                    p
                } else {
                    workspace_root.join(p)
                })
            }
            Some(Value::Bool(_)) => None,
            _ => target_dir,
        };

        // Compute effective_cache_backed AFTER client overrides so overriding
        // `cargo.extraEnv.RUSTC_WRAPPER` disables seeding and jato-check too.
        let effective_cache_backed = cache_wanted
            && jato_exe.is_some_and(|exe| {
                base.pointer("/cargo/extraEnv/RUSTC_WRAPPER")
                    .and_then(Value::as_str)
                    .is_some_and(|w| Path::new(w) == exe)
            });

        // Collect effective `cargo.extraEnv` string values for seed compatibility.
        let mut cargo_extra_env = BTreeMap::new();
        if let Some(compiler) = &ov.rustc {
            cargo_extra_env.insert(OsString::from("RUSTC"), compiler.as_os_str().into());
        }
        let mut custom_cache_dir = false;
        if let Some(extra) = base.pointer("/cargo/extraEnv").and_then(Value::as_object) {
            for (k, v) in extra {
                if let Some(val) = v.as_str() {
                    if k == "JATO_CACHE_DIR" && Path::new(val) != self.cache_dir {
                        custom_cache_dir = true;
                    }
                    cargo_extra_env.insert(OsString::from(k), OsString::from(val));
                }
            }
        }

        // Route checkOnSave through `jato check --workspace --all-targets --message-format=json`
        // into an isolated sibling `-check` target dir (so Jato restores never race
        // with rust-analyzer's own direct `cargo` build-script/proc-macro runs).
        let check_on_save_disabled = base.get("checkOnSave") == Some(&Value::Bool(false))
            || base.pointer("/checkOnSave/enable") == Some(&Value::Bool(false));
        let client_has_override = client_opts.pointer("/check/overrideCommand").is_some()
            || client_opts
                .pointer("/checkOnSave/overrideCommand")
                .is_some();
        let check_target_dir = effective_target_dir
            .as_deref()
            .map(sibling_check_target_dir);
        let want_check_jato =
            effective_cache_backed && ov.check_via_jato.unwrap_or(self.check_via_jato);
        // Without a dedicated target dir, only inject check.overrideCommand if
        // the user explicitly forced JATO_RA_CHECK_JATO=1 (avoids contending
        // with the workspace's primary `target/` by default).
        let target_ok_for_check = check_target_dir.is_some() || ov.check_via_jato == Some(true);
        let allow_override = want_check_jato
            && target_ok_for_check
            && !check_on_save_disabled
            && !client_has_override
            && (ov.check_via_jato == Some(true) || !client_customized_check(client_opts));

        let mut check_via_jato_active = false;
        if allow_override && let Some(exe) = jato_exe {
            let has_cargo_target_env = base.pointer("/cargo/extraEnv/CARGO_TARGET_DIR").is_some();
            let check = ensure_object(&mut base, "check");
            check.insert(
                "overrideCommand".to_owned(),
                json!([
                    exe.to_string_lossy(),
                    "check",
                    "--workspace",
                    "--all-targets",
                    "--message-format=json"
                ]),
            );
            if let Some(ref dir) = check_target_dir {
                let has_check_target_env = check
                    .get("extraEnv")
                    .and_then(|v| v.get("CARGO_TARGET_DIR"))
                    .is_some();
                if !has_cargo_target_env && !has_check_target_env {
                    let extra = ensure_nested_object(check, "extraEnv");
                    extra.insert(
                        "CARGO_TARGET_DIR".to_owned(),
                        Value::String(dir.to_string_lossy().into_owned()),
                    );
                }
            }
            check_via_jato_active = true;
        }

        let seed_enabled = effective_cache_backed
            && ov.seed.unwrap_or(self.seed)
            && effective_target_dir.is_some()
            && !custom_cache_dir
            && !client_customized_cargo(client_opts);

        let effective = EffectiveRaConfig {
            target_dir: effective_target_dir,
            check_target_dir: check_via_jato_active.then_some(check_target_dir).flatten(),
            cache_backed: effective_cache_backed,
            seed: seed_enabled,
            check_via_jato: check_via_jato_active,
            cargo_extra_env,
        };
        (base, effective)
    }
}

// ---- daemon actor state ----------------------------------------------------

type ClientId = u64;
type BackendId = u64;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BackendKey {
    group: PathBuf,
    caps_path: PathBuf,
    ra_bin: PathBuf,
    rustc_bin: PathBuf,
    settings_hash: [u8; 32],
    shard: u32,
}

fn settings_fingerprint(ra_settings: &Value, effective: &EffectiveRaConfig) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("jato ra settings v1");
    if let Ok(bytes) = serde_json::to_vec(ra_settings) {
        h.update(&bytes);
    }
    h.update(&[
        u8::from(effective.cache_backed),
        u8::from(effective.check_via_jato),
    ]);
    if let Some(ref dir) = effective.target_dir {
        h.update(dir.as_os_str().as_bytes());
    }
    *h.finalize().as_bytes()
}

/// Owns a spawned `rust-analyzer` child process group and guarantees it is
/// killed and reaped on drop even if a queued `BackendSpawned` event is
/// discarded during daemon shutdown.
struct ManagedChild {
    child: Option<Child>,
    pid: u32,
}

impl ManagedChild {
    fn new(child: Child) -> Self {
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
        }
    }

    fn take(&mut self) -> Option<Child> {
        self.child.take()
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pgrp = self.pid as libc::pid_t;
            unsafe {
                libc::kill(-pgrp, libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Clone, Debug)]
struct ClientDoc {
    version: Option<i64>,
    disk_stamp: Option<crate::observe::Stamp>,
    language_id: String,
    text: Arc<String>,
    digest: [u8; 32],
    dirty: bool,
}

struct ClientOutQueue {
    responses: VecDeque<Vec<u8>>,
    notifications: VecDeque<Vec<u8>>,
    closed: bool,
}

/// Non-blocking, two-lane outbound writer for one LSP client.
///
/// RPC responses (`id` present) take priority and are never crowded out by
/// unsolicited server notifications (`publishDiagnostics`, `$/progress`),
/// while notifications are capped to keep memory bounded even if a client is
/// `SIGSTOP`ped or slow to read stdout.
struct ClientWriter {
    inner: Arc<(Mutex<ClientOutQueue>, Condvar)>,
}

impl ClientWriter {
    fn spawn(mut stream: UnixStream) -> Self {
        let inner = Arc::new((
            Mutex::new(ClientOutQueue {
                responses: VecDeque::new(),
                notifications: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker = Arc::clone(&inner);
        thread::spawn(move || {
            let (lock, cv) = &*worker;
            loop {
                let frame = {
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(f) = q.responses.pop_front() {
                            break Some(f);
                        }
                        if q.closed {
                            break None;
                        }
                        if let Some(f) = q.notifications.pop_front() {
                            break Some(f);
                        }
                        q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let Some(bytes) = frame else {
                    break;
                };
                if stream.write_all(&bytes).is_err() || stream.flush().is_err() {
                    let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                    q.closed = true;
                    q.responses.clear();
                    q.notifications.clear();
                    break;
                }
            }
        });
        Self { inner }
    }

    fn send(&self, msg: &Value) {
        let is_response = msg.get("id").is_some();
        let frame = encode_lsp_message(msg);
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        if is_response {
            if q.responses.len() >= MAX_CLIENT_RESPONSES {
                q.closed = true;
                q.responses.clear();
                q.notifications.clear();
                cv.notify_one();
                return;
            }
            q.responses.push_back(frame);
        } else {
            while q.notifications.len() >= MAX_CLIENT_NOTIFS {
                q.notifications.pop_front();
            }
            q.notifications.push_back(frame);
        }
        cv.notify_one();
    }

    fn close(&self) {
        let (lock, cv) = &*self.inner;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        cv.notify_one();
    }
}

impl Drop for ClientWriter {
    fn drop(&mut self) {
        self.close();
    }
}

fn folder_root(path: PathBuf) -> PathBuf {
    let path = fs::canonicalize(&path).unwrap_or(path);
    roots::workspace_above(&path)
        .map(|root| fs::canonicalize(&root).unwrap_or(root))
        .unwrap_or(path)
}

#[derive(Default)]
struct ExtraFolders {
    // Keep the registration even if its symlink later disappears or moves.
    // Several member URIs can subscribe one client to the same workspace.
    aliases: HashMap<String, PathBuf>,
    roots: HashMap<PathBuf, String>,
}

impl ExtraFolders {
    fn update(&mut self, primary: &Path, removed: &[Value], added: &[Value]) {
        for folder in removed {
            if let Some(uri) = folder.get("uri").and_then(Value::as_str) {
                // Unknown registrations own nothing. Resolving them now could
                // remove a different alias or even a different workspace.
                self.aliases.remove(uri);
            }
        }
        for folder in added {
            if let Some(uri) = folder.get("uri").and_then(Value::as_str)
                && let Some(path) = uri_to_path(uri)
            {
                self.aliases.insert(uri.to_owned(), folder_root(path));
            }
        }
        self.roots.clear();
        for root in self.aliases.values() {
            if root != primary {
                self.roots
                    .entry(root.clone())
                    .or_insert_with(|| path_to_uri(root));
            }
        }
    }
}

struct ClientState {
    id: ClientId,
    pid: u32,
    cwd: PathBuf,
    overrides: ClientEnvOverrides,
    is_cli: bool,
    tx: ClientWriter,
    workspace_root: Option<PathBuf>,
    workspace_uri: Option<String>,
    extra_folders: ExtraFolders,
    backend_key: Option<BackendKey>,
    backend_id: Option<BackendId>,
    init_options: Value,
    supports_progress: bool,
    initialized: bool,
    /// Active means this client currently holds a lease on its backend + workspace.
    /// Dormant means either it hasn't sent a file/query yet or it was hibernated.
    active: bool,
    last_activity: Instant,
    open_docs: HashMap<String, ClientDoc>,
    /// Requests queued while this client waits for `initialize` or backend wake.
    waiting_init_req: Option<Value>,
}

impl ClientState {
    fn send(&self, msg: &Value) {
        self.tx.send(msg);
    }

    // Only queued CLI requests need stage updates. Older clients ignore
    // these notifications. A timeout may outlive the daemon in a build job.
    fn query_stage(&self, msg: &Value, stage: &str) {
        if self.is_cli
            && let Some(id) = msg.get("id")
        {
            self.send(&json!({
                "jsonrpc":"2.0","method":"jato/queryStage",
                "params":{"id":id, "stage":stage}
            }));
        }
    }

    fn owns_folder(&self, path: &Path) -> bool {
        self.workspace_root.as_deref() == Some(path) || self.extra_folders.roots.contains_key(path)
    }

    fn matches_uri(&self, uri: &str) -> bool {
        self.open_docs.contains_key(uri)
            || self
                .workspace_uri
                .as_deref()
                .is_some_and(|root| uri_in_root(uri, root))
            || self
                .extra_folders
                .roots
                .values()
                .any(|root| uri_in_root(uri, root))
    }
}

fn active_roots(clients: &HashMap<ClientId, ClientState>, bid: BackendId) -> HashSet<&Path> {
    let mut roots = HashSet::new();
    for client in clients
        .values()
        .filter(|c| c.active && c.backend_id == Some(bid))
    {
        roots.extend(client.workspace_root.as_deref());
        roots.extend(client.extra_folders.roots.keys().map(PathBuf::as_path));
    }
    roots
}

struct BackendDoc {
    holders: HashSet<ClientId>,
    // After a buffer switch or reopen, a push with no version cannot be
    // attributed, even if the backend has since returned to the same text.
    ambiguous_pushes: bool,
    text: Arc<String>,
    digest: [u8; 32],
}

/// The server can send diagnostics for unopened files, but only open
/// documents have a server-side version. Empty diagnostic lists clear a
/// client's existing errors and need the same checks as nonempty lists.
fn current_push(doc: Option<&BackendDoc>, revision: u64, version: Option<&Value>) -> bool {
    match version {
        Some(v) => doc.is_some() && v.as_u64() == Some(revision),
        None => doc.is_none_or(|d| !d.ambiguous_pushes),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CoalesceKey {
    workspace_root: Option<PathBuf>,
    method: String,
    params_json: String,
    target_fp: Option<FileFingerprint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FileFingerprint {
    Open([u8; 32]),
    Disk {
        mtime_ns: i128,
        ctime_ns: i128,
        len: u64,
        ino: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SyntaxCacheKey {
    method: String,
    uri: String,
    params_json: String,
    fingerprint: FileFingerprint,
}

struct RequestWaiter {
    buffers: view::Buffers,
    char_col: Option<u32>,
    // Only editors with their own copy supplied positions in that text.
    editor_open: bool,
    client_id: ClientId,
    client_req_id: Value,
    cancelled: bool,
}

struct InFlightRequest {
    method: String,
    original_msg: Value,
    retries_left: u8,
    generation: u64,
    analysis_generation: u64,
    target_uri: Option<String>,
    target_doc_rev: u64,
    target_open_digest: Option<[u8; 32]>,
    coalesce_key: Option<CoalesceKey>,
    syntax_key: Option<SyntaxCacheKey>,
    waiters: Vec<RequestWaiter>,
}

impl InFlightRequest {
    fn all_cancelled(&self) -> bool {
        self.waiters.iter().all(|w| w.cancelled)
    }
}

/// Keep the caller's original coordinates bound to its own text, even
/// when startup drains straight into a wait for workspace readiness.
struct ClientMessage {
    client_id: ClientId,
    msg: Value,
    expected_doc: Option<(String, [u8; 32])>,
}

impl ClientMessage {
    fn new(client: &ClientState, msg: Value) -> Self {
        Self {
            client_id: client.id,
            expected_doc: Self::expected_doc(client.is_cli, &msg, &client.open_docs),
            msg,
        }
    }

    fn expected_doc(
        is_cli: bool,
        msg: &Value,
        docs: &HashMap<String, ClientDoc>,
    ) -> Option<(String, [u8; 32])> {
        if is_cli
            || msg.get("id").is_none()
            || !is_coalesceable_read_method(msg["method"].as_str()?)
        {
            return None;
        }
        let uri = msg.pointer("/params/textDocument/uri")?.as_str()?;
        let doc = docs.get(uri)?;
        Some((uri.to_owned(), doc.digest))
    }

    fn matches_id(&self, cid: ClientId, id: &Value) -> bool {
        self.client_id == cid && self.msg.get("id") == Some(id)
    }

    fn resume(&self, clients: &HashMap<ClientId, ClientState>) -> bool {
        let Some(client) = clients.get(&self.client_id) else {
            return false;
        };
        if let Some((uri, digest)) = &self.expected_doc
            && client.open_docs.get(uri).map(|d| d.digest) != Some(*digest)
        {
            client.send(&content_modified(self.msg["id"].clone()));
            return false;
        }
        client.query_stage(&self.msg, "query");
        true
    }
}

struct QueuedReadyMsg {
    request: ClientMessage,
    workspace_root: PathBuf,
    needs_analysis: bool,
    retries_left: u8,
}

struct BackendState {
    id: BackendId,
    key: BackendKey,
    child: Option<Child>,
    pid: u32,
    cancelled: Arc<AtomicBool>,
    setup_handle: Option<thread::JoinHandle<()>>,
    tx: Sender<Vec<u8>>,
    target_dir: Option<PathBuf>,
    ra_settings: Value,
    cache_backed: bool,
    check_via_jato: bool,
    seeded_files: usize,
    cli_warmed: bool,
    init_result: Option<Value>,
    ready: bool,
    quiescent: bool,
    analysis_generation: u64,
    analysis_error: Option<String>,
    generation: u64,
    loaded_folders: HashMap<PathBuf, FolderState>,
    /// Sibling worktree folders queued so startup and warm bursts send
    /// one coalesced `workspace/didChangeWorkspaceFolders` notification.
    pending_added_folders: Vec<(PathBuf, String)>,
    folder_flush_scheduled: bool,
    open_docs: HashMap<String, BackendDoc>,
    // Also the versions sent to the backend. Keep counting through close
    // and reopen so a late push cannot match a new copy of the same file.
    doc_revisions: HashMap<String, u64>,
    next_req_id: u64,
    next_retry_token: u64,
    in_flight: HashMap<u64, InFlightRequest>,
    /// Requests waiting for a `-32801` backoff retry (visible to cancel/evict/exit).
    retrying: HashMap<u64, InFlightRequest>,
    /// Bounded 100%-sound single-file syntax response cache (`documentSymbol`,
    /// `foldingRange`, `selectionRange`) keyed by content/stat fingerprint.
    syntax_cache: HashMap<SyntaxCacheKey, Value>,
    syntax_cache_order: VecDeque<SyntaxCacheKey>,
    /// Raw already-transformed frames (didOpen/didChange/didClose/didChangeWorkspaceFolders)
    /// queued while waiting for the backend's `initialize` response.
    pending_raw: VecDeque<Value>,
    /// Client messages queued while waiting for the backend's `initialize` response.
    pending_init: VecDeque<ClientMessage>,
    /// Semantic queries held briefly while a newly-added worktree finishes `cargo metadata`.
    pending_folder_ready: VecDeque<QueuedReadyMsg>,
    last_activity: Instant,
    rss_bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Registration {
    /// Part of initialize. Even a first idle notification belongs to this root.
    Initial,
    /// Waiting for a batched didChangeWorkspaceFolders.
    Pending,
    /// The backend may still be reporting on a previous set of folders.
    Added,
}

struct FolderState {
    uri: String,
    added_at: Instant,
    registration: Registration,
    saw_busy: bool,
    ready: bool,
    last_active: Instant,
}

impl FolderState {
    fn is_ready_or_timed_out(&self) -> bool {
        if self.ready {
            return true;
        }
        if self.registration == Registration::Pending {
            return false;
        }
        let limit = if self.saw_busy {
            WORKSPACE_BUSY_READY_WAIT
        } else {
            WORKSPACE_READY_WAIT
        };
        self.added_at.elapsed() >= limit
    }
}

impl BackendState {
    fn doc_rev(&self, uri: &str) -> u64 {
        self.doc_revisions.get(uri).copied().unwrap_or_default()
    }

    fn document_changed(&mut self, uri: &str) -> u64 {
        self.generation += 1;
        if let Some(rev) = self.doc_revisions.get_mut(uri) {
            *rev += 1;
            *rev
        } else {
            self.doc_revisions.insert(uri.to_owned(), 1);
            1
        }
    }

    fn mark_loading(&mut self) {
        if self.quiescent {
            self.analysis_generation += 1;
            self.generation += 1;
            self.quiescent = false;
        }
    }

    // A pending addition blocks CLI analysis, but if it loses its last
    // owner before dispatch the backend will never send a new idle status.
    fn is_quiescent(&self) -> bool {
        self.quiescent && self.pending_added_folders.is_empty()
    }

    fn can_query(&self, root: &Path, needs_analysis: bool) -> bool {
        if needs_analysis {
            // An empty result during a workspace reload can look like a
            // successful search. The CLI deadline bounds this wait.
            self.is_quiescent()
                && (self.analysis_error.is_some()
                    || self.loaded_folders.get(root).is_some_and(|f| f.ready))
        } else {
            self.loaded_folders
                .get(root)
                .is_none_or(FolderState::is_ready_or_timed_out)
        }
    }

    /// Changing any attached document or workspace can cancel queries
    /// from every client on this backend. Idle maintenance waits for all.
    fn has_pending_work(&self) -> bool {
        !self.ready
            || !self.in_flight.is_empty()
            || !self.retrying.is_empty()
            || !self.pending_folder_ready.is_empty()
            || !self.pending_init.is_empty()
            || !self.pending_added_folders.is_empty()
    }

    fn send(&self, msg: &Value) {
        let _ = self.tx.send(encode_lsp_message(msg));
    }

    fn other_root_uris(&self, client: Option<&ClientState>) -> Vec<String> {
        self.loaded_folders
            .iter()
            .filter(|(p, _)| !client.is_some_and(|c| c.owns_folder(p)))
            .map(|(_, f)| f.uri.clone())
            .collect()
    }

    fn file_fingerprint(&self, uri: &str) -> Option<FileFingerprint> {
        if let Some(doc) = self.open_docs.get(uri) {
            return Some(FileFingerprint::Open(doc.digest));
        }
        let path = uri_to_path(uri)?;
        let meta = fs::metadata(&path).ok()?;
        use std::os::unix::fs::MetadataExt;
        Some(FileFingerprint::Disk {
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
            len: meta.len(),
            ino: meta.ino(),
        })
    }

    fn syntax_cache_key(
        &self,
        method: &str,
        msg: &Value,
        editor: Option<&ClientDoc>,
    ) -> Option<SyntaxCacheKey> {
        if !matches!(
            method,
            "textDocument/documentSymbol"
                | "textDocument/foldingRange"
                | "textDocument/selectionRange"
        ) {
            return None;
        }
        let uri = msg
            .pointer("/params/textDocument/uri")
            .and_then(Value::as_str)?;
        let fingerprint = match editor {
            Some(doc) => FileFingerprint::Open(doc.digest),
            None => self.file_fingerprint(uri)?,
        };
        let params_json = serde_json::to_string(msg.get("params").unwrap_or(&Value::Null)).ok()?;
        Some(SyntaxCacheKey {
            method: method.to_owned(),
            uri: uri.to_owned(),
            params_json,
            fingerprint,
        })
    }

    fn insert_syntax_cache(&mut self, key: SyntaxCacheKey, result: Value) {
        if let Some(slot) = self.syntax_cache.get_mut(&key) {
            *slot = result;
            return;
        }
        while self.syntax_cache.len() >= SYNTAX_CACHE_MAX {
            if let Some(oldest) = self.syntax_cache_order.pop_front() {
                self.syntax_cache.remove(&oldest);
            } else {
                break;
            }
        }
        self.syntax_cache_order.push_back(key.clone());
        self.syntax_cache.insert(key, result);
    }
}

fn is_semantic_navigation(method: &str) -> bool {
    matches!(
        method,
        "textDocument/hover"
            | "textDocument/definition"
            | "textDocument/typeDefinition"
            | "textDocument/declaration"
            | "textDocument/implementation"
            | "textDocument/references"
            | "workspace/symbol"
    )
}

fn is_diagnostic_request(method: &str) -> bool {
    matches!(
        method,
        "textDocument/diagnostic" | "rust-analyzer/viewFileText"
    )
}

fn needs_workspace_analysis(method: &str) -> bool {
    is_semantic_navigation(method) || is_diagnostic_request(method)
}

fn is_coalesceable_read_method(method: &str) -> bool {
    is_semantic_navigation(method)
        || matches!(
            method,
            "textDocument/documentSymbol"
                | "textDocument/foldingRange"
                | "textDocument/selectionRange"
                | "textDocument/diagnostic"
        )
}

fn content_modified(id: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32801,"message":"document changed during the query"}})
}

// Even a retriggerable ServerCancelled cannot authorize replaying a write.
fn retry_read(method: &str, retries_left: u8, reply: &Value) -> bool {
    if retries_left == 0 || !is_coalesceable_read_method(method) {
        return false;
    }
    match reply.pointer("/error/code").and_then(Value::as_i64) {
        Some(-32801) => true,
        Some(-32802) => reply.pointer("/error/data/retriggerRequest") == Some(&Value::Bool(true)),
        _ => false,
    }
}

enum DaemonEvent {
    NewLspClient {
        pid: u32,
        cwd: PathBuf,
        overrides: ClientEnvOverrides,
        cli: bool,
        stream: UnixStream,
    },
    StatusRequest(UnixStream),
    StopRequest(UnixStream),
    DirtyBuffersRequest(PathBuf, UnixStream),
    ClientMessage(ClientId, Value),
    ClientDisconnected(ClientId),
    CapsProbed {
        caps_path: PathBuf,
        result: Result<Value, String>,
    },
    BackendSpawned {
        bid: BackendId,
        child: ManagedChild,
        seeded_files: usize,
    },
    BackendMessage(BackendId, Value),
    BackendExited(BackendId),
    FireRetry(BackendId, u64),
    FlushAddedFolders(BackendId),
    Tick,
    SignalStop,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ToolchainCacheKey {
    workspace_root: PathBuf,
    rustup_toolchain: Option<String>,
    explicit_ra: Option<PathBuf>,
    explicit_rustc: Option<PathBuf>,
}

struct CachedToolchain {
    ra_bin: PathBuf,
    rustc_bin: PathBuf,
    stamp: (Option<FileFingerprint>, Option<FileFingerprint>),
    cached_at: Instant,
}

fn path_stat_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = fs::metadata(path).ok()?;
    use std::os::unix::fs::MetadataExt;
    Some(FileFingerprint::Disk {
        mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
        ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        len: meta.len(),
        ino: meta.ino(),
    })
}

fn toolchain_file_stamp(ws: &Path) -> (Option<FileFingerprint>, Option<FileFingerprint>) {
    (
        path_stat_fingerprint(&ws.join("rust-toolchain.toml")),
        path_stat_fingerprint(&ws.join("rust-toolchain")),
    )
}

struct Daemon {
    cfg: DaemonConfig,
    tx: Sender<DaemonEvent>,
    started_at: Instant,
    next_client_id: ClientId,
    next_backend_id: BackendId,
    clients: HashMap<ClientId, ClientState>,
    backends: HashMap<BackendId, BackendState>,
    backend_by_key: HashMap<BackendKey, BackendId>,
    caps_cache: HashMap<PathBuf, Value>,
    /// Coalesces concurrent cold capability probes per `rust-analyzer` binary.
    probing_caps: HashMap<PathBuf, Vec<ClientId>>,
    /// Avoids spawning `rustup which` on every client `initialize`.
    toolchain_cache: HashMap<ToolchainCacheKey, CachedToolchain>,
    empty_since: Option<Instant>,
    backends_reused: u64,
    backends_hibernated: u64,
    backends_evicted: u64,
    requests_coalesced: u64,
    cache_hits: u64,
    backends_seeded: u64,
    seeded_files_total: u64,
    cli_queries: u64,
    tick_count: u64,
    sweep_busy: Arc<AtomicBool>,
    shutdown: bool,
    stop_reply: Option<UnixStream>,
}

impl Daemon {
    fn new(cfg: DaemonConfig, tx: Sender<DaemonEvent>) -> Self {
        Self {
            cfg,
            tx,
            started_at: Instant::now(),
            next_client_id: 1,
            next_backend_id: 1,
            clients: HashMap::new(),
            backends: HashMap::new(),
            backend_by_key: HashMap::new(),
            caps_cache: HashMap::new(),
            probing_caps: HashMap::new(),
            toolchain_cache: HashMap::new(),
            empty_since: None,
            backends_reused: 0,
            backends_hibernated: 0,
            backends_evicted: 0,
            requests_coalesced: 0,
            cache_hits: 0,
            backends_seeded: 0,
            seeded_files_total: 0,
            cli_queries: 0,
            tick_count: 0,
            sweep_busy: Arc::new(AtomicBool::new(false)),
            shutdown: false,
            stop_reply: None,
        }
    }

    fn handle(&mut self, ev: DaemonEvent) {
        match ev {
            DaemonEvent::NewLspClient {
                pid,
                cwd,
                overrides,
                cli,
                stream,
            } => self.on_new_client(pid, cwd, overrides, cli, stream),
            DaemonEvent::StatusRequest(stream) => self.on_status(stream),
            DaemonEvent::DirtyBuffersRequest(workspace, stream) => {
                self.on_dirty_buffers(&workspace, stream)
            }
            DaemonEvent::StopRequest(stream) => {
                self.stop_reply = Some(stream);
                self.shutdown = true;
            }
            DaemonEvent::ClientMessage(cid, msg) => self.on_client_message(cid, msg),
            DaemonEvent::ClientDisconnected(cid) => self.on_client_disconnected(cid),
            DaemonEvent::CapsProbed { caps_path, result } => self.on_caps_probed(caps_path, result),
            DaemonEvent::BackendSpawned {
                bid,
                child,
                seeded_files,
            } => self.on_backend_spawned(bid, child, seeded_files),
            DaemonEvent::BackendMessage(bid, msg) => self.on_backend_message(bid, msg),
            DaemonEvent::BackendExited(bid) => self.on_backend_exited(bid),
            DaemonEvent::FireRetry(bid, token) => self.on_fire_retry(bid, token),
            DaemonEvent::FlushAddedFolders(bid) => self.flush_added_folders(bid),
            DaemonEvent::Tick => self.on_tick(),
            DaemonEvent::SignalStop => {
                self.shutdown = true;
            }
        }
    }

    fn resolve_toolchain(
        &mut self,
        workspace_root: &Path,
        overrides: &ClientEnvOverrides,
    ) -> Result<(PathBuf, PathBuf)> {
        let key = ToolchainCacheKey {
            workspace_root: workspace_root.to_path_buf(),
            rustup_toolchain: overrides.rustup_toolchain.clone(),
            explicit_ra: overrides.rust_analyzer_bin.clone(),
            explicit_rustc: overrides.rustc.clone(),
        };
        let stamp = toolchain_file_stamp(workspace_root);
        if let Some(entry) = self.toolchain_cache.get(&key)
            && entry.stamp == stamp
            && entry.cached_at.elapsed() < TOOLCHAIN_CACHE_TTL
        {
            return Ok((entry.ra_bin.clone(), entry.rustc_bin.clone()));
        }
        let tc = overrides.rustup_toolchain.as_deref();
        let ra_bin = if let Some(explicit) = overrides.rust_analyzer_bin.as_deref() {
            fs::canonicalize(explicit).unwrap_or_else(|_| explicit.to_path_buf())
        } else {
            resolve_real_ra_for(workspace_root, tc)?
        };
        // A concrete compiler supplied by the caller already identifies
        // its toolchain. Asking rustup here may install an unrelated one
        // from rust-toolchain.toml and stalls every client of this daemon.
        let rustc_bin = match overrides.rustc.as_ref() {
            Some(path) if !is_rustup_proxy(path) => path.clone(),
            _ => resolve_rustc_for(workspace_root, tc),
        };
        self.toolchain_cache.insert(
            key,
            CachedToolchain {
                ra_bin: ra_bin.clone(),
                rustc_bin: rustc_bin.clone(),
                stamp,
                cached_at: Instant::now(),
            },
        );
        Ok((ra_bin, rustc_bin))
    }

    fn on_new_client(
        &mut self,
        pid: u32,
        cwd: PathBuf,
        overrides: ClientEnvOverrides,
        cli: bool,
        mut stream: UnixStream,
    ) {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        if wire::send(
            &mut stream,
            br#"{"ok":true,"document_views":1,"editor_snapshots":true}"#,
        )
        .is_err()
        {
            return;
        }
        let _ = stream.set_write_timeout(None);
        self.empty_since = None;
        let id = self.next_client_id;
        self.next_client_id += 1;

        let Ok(read_stream) = stream.try_clone() else {
            return;
        };
        let out_tx = ClientWriter::spawn(stream);

        let ev_tx = self.tx.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(read_stream);
            while let Ok(Some(msg)) = read_lsp_message(&mut reader) {
                if ev_tx.send(DaemonEvent::ClientMessage(id, msg)).is_err() {
                    break;
                }
            }
            let _ = ev_tx.send(DaemonEvent::ClientDisconnected(id));
        });

        self.clients.insert(
            id,
            ClientState {
                id,
                pid,
                cwd,
                overrides,
                is_cli: cli,
                tx: out_tx,
                workspace_root: None,
                workspace_uri: None,
                extra_folders: ExtraFolders::default(),
                backend_key: None,
                backend_id: None,
                init_options: Value::Object(Map::new()),
                supports_progress: false,
                initialized: false,
                active: false,
                last_activity: Instant::now(),
                open_docs: HashMap::new(),
                waiting_init_req: None,
            },
        );
    }

    fn on_dirty_buffers(&self, workspace: &Path, mut stream: UnixStream) {
        let canon_ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let mut out: BTreeMap<PathBuf, String> = BTreeMap::new();
        for client in self.clients.values().filter(|c| !c.is_cli) {
            for (uri, doc) in &client.open_docs {
                if !doc.dirty {
                    continue;
                }
                let Some(path) = uri_to_path(uri) else {
                    continue;
                };
                let canon = fs::canonicalize(&path).unwrap_or(path);
                if !canon.starts_with(&canon_ws) {
                    continue;
                }
                // Re-check disk stamp so buffers already saved to disk are
                // never misreported as dirty.
                if view::matching_stamp(uri, &doc.text).is_some() {
                    continue;
                }
                out.insert(canon, (*doc.text).clone());
            }
        }
        if let Ok(bytes) = serde_json::to_vec(&out) {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = wire::send(&mut stream, &bytes);
        }
    }

    fn on_status(&mut self, mut stream: UnixStream) {
        self.refresh_rss();
        let now = Instant::now();
        let active_clients = self.clients.values().filter(|c| c.active).count();
        let mut backends = Vec::new();
        let mut total_rss = 0u64;
        for b in self.backends.values() {
            total_rss += b.rss_bytes;
            let count = self
                .clients
                .values()
                .filter(|c| c.active && c.backend_id == Some(b.id))
                .count();
            let mut workspaces: Vec<PathBuf> = b.loaded_folders.keys().cloned().collect();
            workspaces.sort();
            let mut waiting_navigation = 0;
            let mut waiting_diagnostics = 0;
            for item in b.pending_folder_ready.iter().filter(|q| q.needs_analysis) {
                if item.request.msg["method"]
                    .as_str()
                    .is_some_and(is_diagnostic_request)
                {
                    waiting_diagnostics += 1;
                } else {
                    waiting_navigation += 1;
                }
            }
            backends.push(BackendStatus {
                id: b.id,
                pid: b.pid,
                group: b.key.group.clone(),
                ra_bin: b.key.ra_bin.clone(),
                target_dir: b.target_dir.clone(),
                rss_bytes: b.rss_bytes,
                quiescent: b.is_quiescent(),
                waiting_diagnostics,
                waiting_navigation,
                analysis_error: b.analysis_error.clone(),
                idle_secs: now.saturating_duration_since(b.last_activity).as_secs(),
                active_clients: count,
                open_docs: b.open_docs.len(),
                cache_backed: b.cache_backed,
                check_via_jato: b.check_via_jato,
                seeded_files: b.seeded_files,
                workspaces,
            });
        }
        backends.sort_by_key(|b| b.id);
        let mut clients: Vec<_> = self
            .clients
            .values()
            .map(|c| {
                let mut documents: Vec<_> = c
                    .open_docs
                    .iter()
                    .map(|(uri, d)| DocumentStatus {
                        uri: uri.clone(),
                        path: uri_to_path(uri),
                        dirty: d.dirty,
                    })
                    .collect();
                documents.sort_by(|a, b| a.uri.cmp(&b.uri));
                ClientStatus {
                    id: c.id,
                    pid: c.pid,
                    kind: if c.is_cli { "cli" } else { "editor" }.into(),
                    cwd: c.cwd.clone(),
                    active: c.active,
                    backend_id: c.backend_id,
                    workspace_root: c.workspace_root.clone(),
                    documents,
                }
            })
            .collect();
        clients.sort_by_key(|c| c.id);
        let status = DaemonStatus {
            pid: std::process::id(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            memory_budget_bytes: self.cfg.memory_budget,
            max_backends: self.cfg.max_backends,
            idle_secs: self.cfg.idle_timeout.as_secs(),
            total_rss_bytes: total_rss,
            clients: Some(clients),
            clients_connected: self.clients.len(),
            clients_active: active_clients,
            clients_dormant: self.clients.len().saturating_sub(active_clients),
            backends_reused: self.backends_reused,
            backends_hibernated: self.backends_hibernated,
            backends_evicted: self.backends_evicted,
            requests_coalesced: self.requests_coalesced,
            cache_hits: self.cache_hits,
            backends_seeded: self.backends_seeded,
            seeded_files_total: self.seeded_files_total,
            cli_queries: self.cli_queries,
            backends,
        };
        if let Ok(bytes) = serde_json::to_vec(&status) {
            let _ = wire::send(&mut stream, &bytes);
        }
    }

    fn on_client_message(&mut self, cid: ClientId, msg: Value) {
        let now = Instant::now();
        if let Some(c) = self.clients.get_mut(&cid) {
            c.last_activity = now;
        } else {
            return;
        }
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        let has_id = msg.get("id").is_some();

        match method.as_deref() {
            Some("initialize") => {
                self.on_client_initialize(cid, msg);
                return;
            }
            Some("initialized") => {
                if let Some(c) = self.clients.get_mut(&cid) {
                    c.initialized = true;
                }
                return;
            }
            Some("shutdown") => {
                self.detach_client_from_backend(cid, false);
                if let Some(req_id) = msg.get("id")
                    && let Some(c) = self.clients.get(&cid)
                {
                    c.send(&json!({"jsonrpc":"2.0","id":req_id,"result":null}));
                }
                return;
            }
            Some("exit") => {
                self.on_client_disconnected(cid);
                return;
            }
            Some("$/cancelRequest") => {
                self.on_client_cancel(cid, &msg);
                return;
            }
            Some("$/setTrace") => return,
            // Client response to a server request (we handle server requests directly).
            None if has_id => return,
            _ => (),
        }

        // Reject requests sent before `initialize` per LSP spec (-32002).
        if self
            .clients
            .get(&cid)
            .is_some_and(|c| c.backend_key.is_none())
        {
            if let Some(req_id) = msg.get("id").cloned()
                && let Some(c) = self.clients.get(&cid)
            {
                c.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32002, "message": "server not initialized" }
                }));
            }
            return;
        }

        // Apply folder removals and document changes before a dormant
        // client can reattach its workspaces and replay its buffers.
        self.update_client_shadow(cid, method.as_deref(), &msg);

        // `didClose` on a dormant client needs no backend wake.
        if method.as_deref() == Some("textDocument/didClose")
            && self.clients.get(&cid).is_some_and(|c| !c.active)
        {
            return;
        }

        // Ensure backend is running and this client's workspace is attached.
        let Some((bid, just_woke)) = self.ensure_client_active(cid) else {
            if let Some(req_id) = msg.get("id").cloned()
                && let Some(c) = self.clients.get(&cid)
            {
                c.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32603, "message": "failed to start rust-analyzer backend" }
                }));
            }
            return;
        };

        // Only the daemon's batched, deduplicated roots reach the backend.
        if method.as_deref() == Some("workspace/didChangeWorkspaceFolders") {
            return;
        }

        // When waking a dormant client, `replay_client_docs` has already synced
        // the up-to-date `didOpen`/`didChange` buffer to the backend — do not
        // double-apply incremental edits.
        if just_woke
            && matches!(
                method.as_deref(),
                Some("textDocument/didOpen" | "textDocument/didChange")
            )
        {
            return;
        }

        if self.clients.get(&cid).is_some_and(|c| c.is_cli) && has_id {
            self.cli_queries += 1;
        }

        self.dispatch_to_backend(bid, ClientMessage::new(&self.clients[&cid], msg));
    }

    fn on_client_initialize(&mut self, cid: ClientId, msg: Value) {
        let Some(req_id) = msg.get("id").cloned() else {
            return;
        };
        if self
            .clients
            .get(&cid)
            .is_some_and(|c| c.backend_key.is_some())
        {
            if let Some(c) = self.clients.get(&cid) {
                c.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32600, "message": "server already initialized" }
                }));
            }
            return;
        }
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let (cwd, overrides) = {
            let Some(c) = self.clients.get(&cid) else {
                return;
            };
            (c.cwd.clone(), c.overrides.clone())
        };

        let raw_root = params
            .pointer("/workspaceFolders/0/uri")
            .and_then(Value::as_str)
            .and_then(uri_to_path)
            .or_else(|| {
                params
                    .get("rootUri")
                    .and_then(Value::as_str)
                    .and_then(uri_to_path)
            })
            .or_else(|| {
                params
                    .get("rootPath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| cwd.clone());

        let workspace_root = folder_root(raw_root);
        let workspace_uri = path_to_uri(&workspace_root);

        let (ra_bin, rustc_bin) = match self.resolve_toolchain(&workspace_root, &overrides) {
            Ok(pair) => pair,
            Err(e) => {
                if let Some(c) = self.clients.get(&cid) {
                    c.send(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32603, "message": format!("{e:#}") }
                    }));
                }
                return;
            }
        };
        let share_worktrees = overrides
            .share_worktrees
            .unwrap_or(self.cfg.share_worktrees);
        let group = if share_worktrees {
            git_common_dir(&workspace_root).unwrap_or_else(|| workspace_root.clone())
        } else {
            workspace_root.clone()
        };
        let init_options = params
            .get("initializationOptions")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Map::new()));
        let (eff_settings, eff_cfg) = self.cfg.merged_ra_settings(
            &group,
            &rustc_bin,
            &workspace_root,
            &init_options,
            &overrides,
            0,
        );
        let settings_hash = settings_fingerprint(&eff_settings, &eff_cfg);
        let caps_path = caps_cache_path(&self.cfg.cache_dir, &ra_bin);
        let key = BackendKey {
            group,
            caps_path: caps_path.clone(),
            ra_bin: ra_bin.clone(),
            rustc_bin,
            settings_hash,
            shard: 0,
        };
        let supports_progress = params
            .pointer("/capabilities/window/workDoneProgress")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let lazy = overrides.lazy.unwrap_or(self.cfg.lazy);

        let mut extra_folders = ExtraFolders::default();
        if let Some(folders) = params.get("workspaceFolders").and_then(Value::as_array)
            && let Some((_, extras)) = folders.split_first()
        {
            extra_folders.update(&workspace_root, &[], extras);
        }

        let is_cli = self.clients.get(&cid).is_some_and(|c| c.is_cli);
        let max_worktrees = overrides.max_worktrees.unwrap_or(self.cfg.max_worktrees);
        if let Some(c) = self.clients.get_mut(&cid) {
            c.workspace_root = Some(workspace_root.clone());
            c.workspace_uri = Some(workspace_uri);
            c.extra_folders = extra_folders;
            c.backend_key = Some(key.clone());
            c.init_options = init_options;
            c.supports_progress = supports_progress;
        }

        // Fast path 1: an active compatible backend already has InitializeResult!
        if let Some(bid) =
            self.find_compatible_backend(&key, &workspace_root, is_cli, max_worktrees)
            && let Some(res) = self.backends.get(&bid).and_then(|b| b.init_result.clone())
        {
            self.caps_cache.insert(caps_path, res.clone());
            if !lazy {
                let _ = self.ensure_client_active(cid);
            }
            if let Some(c) = self.clients.get(&cid) {
                c.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": res }));
            }
            return;
        }

        // Fast path 2: lazy mode (default) — answer initialize immediately with
        // cached capabilities and keep RAM at 0 B until first file open/query!
        if lazy {
            if let Some(res) = self.caps_cache.get(&caps_path).cloned() {
                if let Some(c) = self.clients.get(&cid) {
                    c.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": res }));
                }
                return;
            }
            if let Some(c) = self.clients.get_mut(&cid) {
                c.waiting_init_req = Some(req_id);
            }
            let already_probing = if let Some(waiters) = self.probing_caps.get_mut(&caps_path) {
                waiters.push(cid);
                true
            } else {
                self.probing_caps.insert(caps_path.clone(), vec![cid]);
                false
            };
            if !already_probing {
                let tx = self.tx.clone();
                thread::spawn(move || {
                    let result =
                        probe_ra_capabilities(&caps_path, &ra_bin).map_err(|e| format!("{e:#}"));
                    let _ = tx.send(DaemonEvent::CapsProbed { caps_path, result });
                });
            }
            return;
        }

        // Eager mode (`JATO_RA_LAZY=0`): start backend right away and reply once initialized.
        if let Some(c) = self.clients.get_mut(&cid) {
            c.waiting_init_req = Some(req_id);
        }
        if self.ensure_client_active(cid).is_none()
            && let Some(c) = self.clients.get_mut(&cid)
            && let Some(req_id) = c.waiting_init_req.take()
        {
            c.send(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32603, "message": "failed to start rust-analyzer backend" }
            }));
        }
    }

    fn on_caps_probed(&mut self, caps_path: PathBuf, result: Result<Value, String>) {
        let waiters = self.probing_caps.remove(&caps_path).unwrap_or_default();
        match result {
            Ok(caps) => {
                self.caps_cache.insert(caps_path, caps.clone());
                for cid in waiters {
                    if let Some(c) = self.clients.get_mut(&cid)
                        && let Some(req_id) = c.waiting_init_req.take()
                    {
                        c.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": caps }));
                    }
                }
            }
            Err(err) => {
                for cid in waiters {
                    if let Some(c) = self.clients.get_mut(&cid)
                        && let Some(req_id) = c.waiting_init_req.take()
                    {
                        c.send(&json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32603, "message": err }
                        }));
                    }
                }
            }
        }
    }

    fn update_client_shadow(&mut self, cid: ClientId, method: Option<&str>, msg: &Value) {
        let Some(c) = self.clients.get_mut(&cid) else {
            return;
        };
        match method {
            Some("workspace/didChangeWorkspaceFolders") => {
                let Some(primary) = c.workspace_root.as_deref() else {
                    return;
                };
                // Start the idle grace period at removal, even if the
                // client's last other activity was much earlier.
                if c.active
                    && let Some(b) = c.backend_id.and_then(|id| self.backends.get_mut(&id))
                {
                    for root in c.extra_folders.roots.keys() {
                        if let Some(folder) = b.loaded_folders.get_mut(root) {
                            folder.last_active = c.last_activity;
                        }
                    }
                }
                let folders = |key: &str| {
                    msg["params"]["event"][key]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                };
                c.extra_folders
                    .update(primary, folders("removed"), folders("added"));
            }
            Some("textDocument/didOpen") => {
                if let (Some(uri), Some(text)) = (
                    msg.pointer("/params/textDocument/uri")
                        .and_then(Value::as_str),
                    msg.pointer("/params/textDocument/text")
                        .and_then(Value::as_str),
                ) {
                    let language_id = msg
                        .pointer("/params/textDocument/languageId")
                        .and_then(Value::as_str)
                        .unwrap_or("rust")
                        .to_owned();
                    let disk_stamp = (!c.is_cli)
                        .then(|| view::matching_stamp(uri, text))
                        .flatten();
                    c.open_docs.insert(
                        uri.to_owned(),
                        ClientDoc {
                            version: msg
                                .pointer("/params/textDocument/version")
                                .and_then(Value::as_i64),
                            disk_stamp,
                            language_id,
                            dirty: !c.is_cli && disk_stamp.is_none(),
                            text: Arc::new(text.to_owned()),
                            digest: *blake3::hash(text.as_bytes()).as_bytes(),
                        },
                    );
                }
            }
            Some("textDocument/didChange") => {
                if let (Some(uri), Some(changes)) = (
                    msg.pointer("/params/textDocument/uri")
                        .and_then(Value::as_str),
                    msg.pointer("/params/contentChanges")
                        .and_then(Value::as_array),
                ) && let Some(doc) = c.open_docs.get_mut(uri)
                {
                    doc.version = msg
                        .pointer("/params/textDocument/version")
                        .and_then(Value::as_i64);
                    apply_content_changes(Arc::make_mut(&mut doc.text), changes);
                    doc.digest = *blake3::hash(doc.text.as_bytes()).as_bytes();
                    doc.disk_stamp = view::matching_stamp(uri, &doc.text);
                    doc.dirty = !c.is_cli && doc.disk_stamp.is_none();
                }
            }
            Some("textDocument/didSave") => {
                if let Some(doc) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .and_then(|u| c.open_docs.get_mut(u))
                {
                    if let Some(text) = msg.pointer("/params/text").and_then(Value::as_str) {
                        doc.text = Arc::new(text.to_owned());
                        doc.digest = *blake3::hash(text.as_bytes()).as_bytes();
                    }
                    doc.disk_stamp = None;
                    doc.dirty = false;
                }
            }
            Some("textDocument/didClose") => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    c.open_docs.remove(uri);
                }
            }
            _ => (),
        }
    }

    fn ensure_client_active(&mut self, cid: ClientId) -> Option<(BackendId, bool)> {
        let c = self.clients.get(&cid)?;
        let primary = c.workspace_root.as_ref()?;
        if c.active
            && let Some(bid) = c.backend_id
            && let Some(b) = self.backends.get_mut(&bid)
        {
            let now = Instant::now();
            b.last_activity = now;
            if let Some(f) = b.loaded_folders.get_mut(primary) {
                f.last_active = now;
            }
            let mut missing = Vec::new();
            for (root, uri) in &c.extra_folders.roots {
                if let Some(f) = b.loaded_folders.get_mut(root) {
                    f.last_active = now;
                } else {
                    missing.push((root.clone(), uri.clone()));
                }
            }
            if !missing.is_empty() {
                self.queue_backend_folders(bid, missing);
            }
            return Some((bid, false));
        }

        // Reuse a compatible backend for this repo group, or shard/spawn a new one.
        let key = c.backend_key.clone()?;
        let ws_root = primary.clone();
        let ws_uri = c.workspace_uri.clone()?;
        let extra_folders = c.extra_folders.roots.clone();
        let init_opts = c.init_options.clone();
        let overrides = c.overrides.clone();
        let is_cli = c.is_cli;
        let max_worktrees = overrides.max_worktrees.unwrap_or(self.cfg.max_worktrees);
        let (bid, spawned) = if let Some(bid) =
            self.find_compatible_backend(&key, &ws_root, is_cli, max_worktrees)
        {
            self.backends_reused += 1;
            (bid, false)
        } else {
            self.enforce_capacity_before_spawn();
            let shard = self.next_free_shard(&key);
            let spawn_key = BackendKey { shard, ..key };
            let bid =
                self.spawn_backend(spawn_key.clone(), &ws_root, &ws_uri, &init_opts, &overrides)?;
            if let Some(c) = self.clients.get_mut(&cid) {
                c.backend_key = Some(spawn_key);
            }
            (bid, true)
        };

        if let Some(c) = self.clients.get_mut(&cid) {
            c.backend_id = Some(bid);
            c.active = true;
            if let Some(b) = self.backends.get(&bid) {
                c.backend_key = Some(b.key.clone());
            }
        }
        if is_cli && let Some(b) = self.backends.get_mut(&bid) {
            b.cli_warmed = true;
        }

        // Ensure this client's primary workspace (when reusing) and any extra
        // workspace folders are loaded in the shared backend.
        let mut folders_to_ensure: Vec<(PathBuf, String)> = Vec::new();
        if !spawned {
            folders_to_ensure.push((ws_root, ws_uri));
        }
        folders_to_ensure.extend(extra_folders);
        self.queue_backend_folders(bid, folders_to_ensure);

        // Replay any open documents this dormant/hibernated client already holds
        // (both when attaching to an existing backend and when waking a fresh one).
        self.replay_client_docs(bid, cid);
        Some((bid, true))
    }

    fn queue_backend_folders(&mut self, bid: BackendId, folders: Vec<(PathBuf, String)>) {
        let schedule_flush = {
            let Some(b) = self.backends.get_mut(&bid) else {
                return;
            };
            let now = Instant::now();
            let mut added_any = false;
            for (path, uri) in folders {
                if !b.loaded_folders.contains_key(&path) {
                    b.loaded_folders.insert(
                        path.clone(),
                        FolderState {
                            uri: uri.clone(),
                            added_at: now,
                            registration: Registration::Pending,
                            saw_busy: false,
                            ready: false,
                            last_active: now,
                        },
                    );
                    b.pending_added_folders.push((path, uri));
                    b.generation += 1;
                    b.last_activity = now;
                    added_any = true;
                }
            }
            if added_any && b.ready && !b.folder_flush_scheduled {
                b.folder_flush_scheduled = true;
                true
            } else {
                false
            }
        };
        if schedule_flush {
            let tx = self.tx.clone();
            thread::spawn(move || {
                thread::sleep(FOLDER_BATCH_DELAY);
                let _ = tx.send(DaemonEvent::FlushAddedFolders(bid));
            });
        }
    }

    fn flush_added_folders(&mut self, bid: BackendId) {
        let Some(b) = self.backends.get_mut(&bid) else {
            return;
        };
        b.folder_flush_scheduled = false;
        if !b.ready || b.pending_added_folders.is_empty() {
            return;
        }
        let now = Instant::now();
        let owned = active_roots(&self.clients, bid);
        let mut added = Vec::new();
        for (path, uri) in b.pending_added_folders.drain(..) {
            if !owned.contains(path.as_path()) {
                b.loaded_folders.remove(&path);
                continue;
            }
            if let Some(f) = b.loaded_folders.get_mut(&path) {
                f.registration = Registration::Added;
                f.added_at = now;
                f.saw_busy = false;
                f.ready = false;
                let name = path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .unwrap_or("workspace");
                added.push(json!({ "uri": uri, "name": name }));
            }
        }
        if added.is_empty() {
            self.flush_ready_queue(bid);
            return;
        }
        b.mark_loading();
        b.send(&json!({
            "jsonrpc": "2.0",
            "method": "workspace/didChangeWorkspaceFolders",
            "params": { "event": { "added": added, "removed": [] } }
        }));
    }

    /// Find an existing live backend compatible with `(base_key, ws_root)`.
    ///
    /// - CLI navigation clients (`is_cli == true`) attach to ANY compatible
    ///   `(group, ra_bin, rustc_bin)` backend regardless of `checkOnSave` /
    ///   `settings_hash` so CLI queries never spawn a duplicate multi-GiB
    ///   backend alongside an editor.
    /// - Any backend that already has `ws_root` loaded is always preferred
    ///   (even if at `max_worktrees`), avoiding redundant workspace loads.
    /// - Otherwise, pick the least-loaded compatible shard below `max_worktrees`
    ///   (`0` = unlimited). Returns `None` when all shards are full so the
    ///   caller spawns a fresh shard (`<hash>-s<N>`).
    fn find_compatible_backend(
        &self,
        base_key: &BackendKey,
        ws_root: &Path,
        is_cli: bool,
        max_worktrees: usize,
    ) -> Option<BackendId> {
        let matches = |b: &BackendState| -> bool {
            b.key.group == base_key.group
                && b.key.ra_bin == base_key.ra_bin
                && b.key.caps_path == base_key.caps_path
                && b.key.rustc_bin == base_key.rustc_bin
                && (is_cli || b.key.settings_hash == base_key.settings_hash)
        };
        // Priority 1: already has `ws_root` loaded (prefer exact settings match).
        if let Some((&bid, _)) = self
            .backends
            .iter()
            .filter(|(_, b)| matches(b) && b.loaded_folders.contains_key(ws_root))
            .min_by_key(|(bid, b)| {
                (
                    u8::from(b.key.settings_hash != base_key.settings_hash),
                    b.key.shard,
                    **bid,
                )
            })
        {
            return Some(bid);
        }
        // Priority 2: compatible backend with room under `max_worktrees`.
        self.backends
            .iter()
            .filter(|(_, b)| {
                matches(b) && (max_worktrees == 0 || b.loaded_folders.len() < max_worktrees)
            })
            .min_by_key(|(bid, b)| {
                (
                    u8::from(b.key.settings_hash != base_key.settings_hash),
                    b.loaded_folders.len(),
                    b.key.shard,
                    **bid,
                )
            })
            .map(|(&bid, _)| bid)
    }

    fn next_free_shard(&self, base_key: &BackendKey) -> u32 {
        let mut shard = 0u32;
        while self.backend_by_key.contains_key(&BackendKey {
            shard,
            ..base_key.clone()
        }) {
            shard = shard.saturating_add(1);
        }
        shard
    }

    fn spawn_backend(
        &mut self,
        key: BackendKey,
        initial_ws: &Path,
        initial_uri: &str,
        client_opts: &Value,
        overrides: &ClientEnvOverrides,
    ) -> Option<BackendId> {
        let bid = self.next_backend_id;
        self.next_backend_id += 1;

        let (ra_settings, effective) = self.cfg.merged_ra_settings(
            &key.group,
            &key.rustc_bin,
            initial_ws,
            client_opts,
            overrides,
            key.shard,
        );
        let target_dir = effective.target_dir.clone();

        let mut cmd = Command::new(&key.ra_bin);
        cmd.current_dir(initial_ws)
            .env("JATO_RA_PASSTHROUGH", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0);
        if env::var_os("MALLOC_ARENA_MAX").is_none() {
            cmd.env("MALLOC_ARENA_MAX", "2");
        }
        if effective.cache_backed
            && let Some(exe) = own_jato_exe()
        {
            cmd.env("RUSTC_WRAPPER", &exe)
                .env("JATO_CACHE_DIR", &self.cfg.cache_dir);
        } else if env::var_os("RUSTC_WRAPPER").is_some_and(|w| is_self(Path::new(&w))) {
            cmd.env_remove("RUSTC_WRAPPER");
        }
        if let Some(compiler) = &overrides.rustc {
            cmd.env("RUSTC", compiler);
        } else {
            cmd.env_remove("RUSTC");
        }
        if let Some(tc) = overrides.rustup_toolchain.as_deref() {
            cmd.env("RUSTUP_TOOLCHAIN", tc);
        } else {
            cmd.env_remove("RUSTUP_TOOLCHAIN");
        }

        let (out_tx, out_rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let setup_cancelled = Arc::clone(&cancelled);
        let ev_tx = self.tx.clone();
        let cache_dir = self.cfg.cache_dir.clone();
        let ws_for_seed = initial_ws.to_path_buf();
        let target_for_seed = target_dir.clone();
        let target_root_for_origin = self.cfg.target_root.clone();
        let origin_for_target = key.group.clone();
        let check_target_to_create = effective.check_target_dir.clone();
        let seed_enabled = effective.seed;
        let rustup_tc = overrides.rustup_toolchain.clone();
        let cargo_extra_env = effective.cargo_extra_env.clone();
        let ra_bin_for_log = key.ra_bin.clone();

        struct SetupExitGuard {
            ev_tx: Sender<DaemonEvent>,
            bid: BackendId,
            armed: bool,
        }
        impl Drop for SetupExitGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = self.ev_tx.send(DaemonEvent::BackendExited(self.bid));
                }
            }
        }

        let setup_handle = thread::spawn(move || {
            let mut exit_guard = SetupExitGuard {
                ev_tx: ev_tx.clone(),
                bid,
                armed: true,
            };
            if setup_cancelled.load(Ordering::Acquire) {
                exit_guard.armed = false;
                return;
            }
            let mut seeded_files = 0usize;
            for target in [&target_for_seed, &check_target_to_create]
                .into_iter()
                .flatten()
            {
                let opened = match prepare_analyzer_target(&target_root_for_origin, target) {
                    Ok(dir) => dir,
                    Err(e) => {
                        eprintln!(
                            "jato rust-analyzer: cannot prepare {}: {e}",
                            target.display()
                        );
                        return;
                    }
                };
                if target_for_seed.as_ref() == Some(target) && seed_enabled {
                    match crate::command::seed_target_for_workspace(
                        &cache_dir,
                        &ws_for_seed,
                        target,
                        rustup_tc.as_deref(),
                        &cargo_extra_env,
                        &setup_cancelled,
                    ) {
                        Ok(n) => seeded_files = n,
                        Err(e) => {
                            eprintln!("jato rust-analyzer: pre-seed skipped: {e:#}");
                        }
                    }
                }
                if let Some(dir) = opened {
                    if !dir.still_named(target) {
                        eprintln!("jato rust-analyzer: target moved during startup");
                        return;
                    }
                    crate::sweep::write_ra_origin(&dir, &origin_for_target);
                }
            }
            if setup_cancelled.load(Ordering::Acquire) {
                exit_guard.armed = false;
                return;
            }

            let stderr = Directory::in_cache(&cache_dir, "rust-analyzer")
                .and_then(|dir| open_daemon_file(&dir, &format!("backend-{bid}.log")))
                .and_then(|file| {
                    file.set_len(0)?;
                    Ok(file)
                })
                .map_or_else(|_| Stdio::null(), Stdio::from);
            cmd.stderr(stderr);
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!(
                        "jato rust-analyzer: failed to spawn {}: {e}",
                        ra_bin_for_log.display()
                    );
                    return;
                }
            };
            let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                let _guard = ManagedChild::new(child);
                return;
            };
            let managed = ManagedChild::new(child);
            if setup_cancelled.load(Ordering::Acquire) {
                exit_guard.armed = false;
                drop(managed);
                return;
            }

            // Send `BackendSpawned` strictly before starting the stdout reader so
            // the daemon always receives `BackendSpawned` ahead of any `BackendMessage`
            // or `BackendExited` on the FIFO event channel. `ManagedChild` guarantees
            // `-pgrp` is killed and reaped even if `ev_tx` is dropped or unread.
            if ev_tx
                .send(DaemonEvent::BackendSpawned {
                    bid,
                    child: managed,
                    seeded_files,
                })
                .is_err()
            {
                exit_guard.armed = false;
                return;
            }
            exit_guard.armed = false;

            thread::spawn(move || {
                for bytes in out_rx {
                    if stdin.write_all(&bytes).is_err() || stdin.flush().is_err() {
                        break;
                    }
                }
            });

            let read_tx = ev_tx.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(msg)) = read_lsp_message(&mut reader) {
                    if read_tx.send(DaemonEvent::BackendMessage(bid, msg)).is_err() {
                        break;
                    }
                }
                let _ = read_tx.send(DaemonEvent::BackendExited(bid));
            });
        });

        let now = Instant::now();
        let mut loaded_folders = HashMap::new();
        loaded_folders.insert(
            initial_ws.to_path_buf(),
            FolderState {
                uri: initial_uri.to_owned(),
                added_at: now,
                registration: Registration::Initial,
                saw_busy: false,
                ready: false,
                last_active: now,
            },
        );

        let name = initial_ws
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("workspace");
        // Note: intentionally do NOT advertise `textDocument.diagnostic` here.
        // Advertising pull diagnostics makes rust-analyzer suppress native
        // `textDocument/publishDiagnostics` pushes for push-only editors, while
        // rust-analyzer still answers explicit `textDocument/diagnostic` pull
        // requests from `jato diag` without it.
        let init_msg = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": initial_uri,
                "workspaceFolders": [{ "uri": initial_uri, "name": name }],
                "capabilities": {
                    "workspace": {
                        "workspaceFolders": true,
                        "configuration": true,
                        "symbol": { "dynamicRegistration": false }
                    },
                    "textDocument": {
                        "synchronization": { "didSave": true },
                        "hover": { "contentFormat": ["markdown", "plaintext"] },
                        "definition": { "linkSupport": true },
                        "typeDefinition": { "linkSupport": true },
                        "implementation": { "linkSupport": true },
                        "references": {},
                        "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                        "completion": { "completionItem": { "snippetSupport": true } },
                        "publishDiagnostics": {}
                    },
                    "window": { "workDoneProgress": true },
                    "experimental": { "serverStatusNotification": true }
                },
                "initializationOptions": ra_settings
            }
        });

        let backend = BackendState {
            id: bid,
            key: key.clone(),
            child: None,
            pid: 0,
            cancelled,
            setup_handle: Some(setup_handle),
            tx: out_tx,
            target_dir,
            ra_settings,
            cache_backed: effective.cache_backed,
            check_via_jato: effective.check_via_jato,
            seeded_files: 0,
            cli_warmed: false,
            init_result: None,
            ready: false,
            quiescent: false,
            analysis_generation: 0,
            analysis_error: None,
            generation: 0,
            loaded_folders,
            pending_added_folders: Vec::new(),
            folder_flush_scheduled: false,
            open_docs: HashMap::new(),
            doc_revisions: HashMap::new(),
            next_req_id: 2,
            next_retry_token: 1,
            in_flight: HashMap::new(),
            retrying: HashMap::new(),
            syntax_cache: HashMap::new(),
            syntax_cache_order: VecDeque::new(),
            pending_raw: VecDeque::new(),
            pending_init: VecDeque::new(),
            pending_folder_ready: VecDeque::new(),
            last_activity: now,
            rss_bytes: 0,
        };
        backend.send(&init_msg);
        self.backends.insert(bid, backend);
        self.backend_by_key.insert(key, bid);
        Some(bid)
    }

    fn on_backend_spawned(
        &mut self,
        bid: BackendId,
        mut managed: ManagedChild,
        seeded_files: usize,
    ) {
        if let Some(b) = self.backends.get_mut(&bid) {
            let now = Instant::now();
            b.pid = managed.pid;
            b.child = managed.take();
            b.seeded_files = seeded_files;
            b.setup_handle = None;
            b.last_activity = now;
            for folder in b.loaded_folders.values_mut() {
                if !folder.ready {
                    folder.added_at = now;
                }
            }
            if seeded_files > 0 {
                self.backends_seeded += 1;
                self.seeded_files_total += seeded_files as u64;
            }
        }
        // If `bid` was stopped/evicted before its setup thread finished, dropping
        // `managed` here immediately SIGKILLs `-pgrp` and waits on the child.
    }

    fn replay_client_docs(&mut self, bid: BackendId, cid: ClientId) {
        let uris: Vec<_> = self.clients[&cid].open_docs.keys().cloned().collect();
        for uri in uris {
            self.sync_doc_open_to_backend(bid, cid, &uri);
        }
    }

    fn dirty_editor(&self, bid: BackendId, uri: &str) -> Option<&ClientDoc> {
        let b = self.backends.get(&bid)?;
        let current = b.open_docs.get(uri);
        self.clients
            .values()
            .filter(|c| !c.is_cli && c.backend_key.as_ref() == Some(&b.key))
            .filter_map(|c| Some((c, c.open_docs.get(uri)?)))
            .filter(|(_, doc)| doc.dirty)
            .min_by_key(|(c, d)| (!c.active, !current.is_some_and(|v| v.text == d.text), c.id))
            .map(|(_, doc)| doc)
    }

    fn sync_doc_open_to_backend(&mut self, bid: BackendId, cid: ClientId, uri: &str) {
        let Some(c) = self.clients.get(&cid) else {
            return;
        };
        let Some(own) = c.open_docs.get(uri) else {
            return;
        };
        let chosen = if c.is_cli {
            self.dirty_editor(bid, uri).unwrap_or(own)
        } else {
            own
        };
        let text = Arc::clone(&chosen.text);
        let digest = chosen.digest;
        let language_id = chosen.language_id.clone();
        let Some(b) = self.backends.get_mut(&bid) else {
            return;
        };
        if let Some(existing) = b.open_docs.get_mut(uri) {
            existing.holders.insert(cid);
            if existing.text != text {
                existing.ambiguous_pushes = true;
                existing.text = Arc::clone(&text);
                existing.digest = digest;
                let version = b.document_changed(uri);
                let change = json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/didChange",
                    "params": {
                        "textDocument": { "uri": uri, "version": version },
                        "contentChanges": [{ "text": text.as_str() }]
                    }
                });
                if b.ready {
                    b.send(&change);
                } else {
                    b.pending_raw.push_back(change);
                }
            }
            return;
        }
        let mut holders = HashSet::new();
        holders.insert(cid);
        let version = b.document_changed(uri);
        b.open_docs.insert(
            uri.to_owned(),
            BackendDoc {
                holders,
                ambiguous_pushes: version != 1,
                text: Arc::clone(&text),
                digest,
            },
        );
        let open = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version,
                    "text": text.as_str()
                }
            }
        });
        if b.ready {
            b.send(&open);
        } else {
            b.pending_raw.push_back(open);
        }
    }

    fn dispatch_to_backend(&mut self, bid: BackendId, mut request: ClientMessage) {
        let cid = request.client_id;
        let msg = &mut request.msg;
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);
        let client_root = self
            .clients
            .get(&cid)
            .and_then(|c| c.workspace_root.clone());

        // Document lifecycle messages use backend-side refcounting & monotonic versions.
        match method.as_deref() {
            Some("textDocument/didOpen") => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    self.sync_doc_open_to_backend(bid, cid, uri);
                }
                return;
            }
            Some("textDocument/didChange") => {
                let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    return;
                };
                let full_text = self
                    .clients
                    .get(&cid)
                    .and_then(|c| c.open_docs.get(&uri))
                    .map(|d| (Arc::clone(&d.text), d.digest));
                if let Some(b) = self.backends.get_mut(&bid)
                    && let Some(doc) = b.open_docs.get_mut(&uri)
                {
                    let previous = doc.digest;
                    let shared = doc.holders.len() > 1;
                    if let Some((full, digest)) = full_text {
                        doc.text = full;
                        doc.digest = digest;
                    } else if let Some(changes) = msg
                        .pointer("/params/contentChanges")
                        .and_then(Value::as_array)
                    {
                        apply_content_changes(Arc::make_mut(&mut doc.text), changes);
                        doc.digest = *blake3::hash(doc.text.as_bytes()).as_bytes();
                    }
                    doc.ambiguous_pushes |= shared && doc.digest != previous;
                    let full = shared.then(|| Arc::clone(&doc.text));
                    let version = b.document_changed(&uri);
                    let forward = if let Some(text) = full {
                        json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/didChange",
                            "params": {
                                "textDocument": { "uri": uri, "version": version },
                                "contentChanges": [{ "text": text.as_str() }]
                            }
                        })
                    } else {
                        if let Some(td) = msg.pointer_mut("/params/textDocument") {
                            td["version"] = json!(version);
                        }
                        request.msg
                    };
                    if b.ready {
                        b.send(&forward);
                    } else {
                        b.pending_raw.push_back(forward);
                    }
                }
                return;
            }
            Some("textDocument/didClose") => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                {
                    self.release_doc_holder(bid, cid, &uri);
                }
                return;
            }
            Some("textDocument/didSave") => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    self.sync_doc_open_to_backend(bid, cid, uri);
                }
                if let Some(b) = self.backends.get_mut(&bid) {
                    b.generation += 1;
                }
            }
            Some("workspace/didChangeWatchedFiles" | "workspace/didChangeConfiguration") => {
                if let Some(b) = self.backends.get_mut(&bid) {
                    b.generation += 1;
                }
            }
            _ => (),
        }

        let Some(b) = self.backends.get_mut(&bid) else {
            return;
        };
        b.last_activity = Instant::now();
        if let Some(ws) = client_root.as_ref()
            && let Some(folder) = b.loaded_folders.get_mut(ws)
        {
            folder.last_active = Instant::now();
        }

        if !b.ready {
            self.clients[&cid].query_stage(msg, "startup");
            b.pending_init.push_back(request);
            return;
        }

        self.send_request(bid, request, MAX_CONTENT_MODIFIED_RETRIES);
    }

    /// A CLI invocation temporarily holds disk snapshots for editor-open
    /// files in its workspace. Keep dirty editor text even across hibernation.
    /// The editor's own copy is restored when the CLI releases its lease.
    fn cli_buffers(&mut self, bid: BackendId, cid: ClientId) -> view::Buffers {
        let cli = &self.clients[&cid];
        let key = cli.backend_key.as_ref();
        let mut siblings = BTreeMap::new();
        for editor in self
            .clients
            .values()
            .filter(|c| !c.is_cli && c.backend_key.as_ref() == key)
        {
            for (uri, doc) in &editor.open_docs {
                if (editor.active || doc.dirty)
                    && cli.matches_uri(uri)
                    && !cli.open_docs.contains_key(uri)
                {
                    siblings.entry(uri.clone()).or_insert_with(|| doc.clone());
                }
            }
        }
        for (uri, editor) in siblings {
            let dirty = self.dirty_editor(bid, &uri);
            if dirty.is_none()
                && editor.disk_stamp.is_some()
                && self.backends[&bid]
                    .open_docs
                    .get(&uri)
                    .is_some_and(|d| d.text == editor.text)
                && uri_to_path(&uri)
                    .and_then(|p| fs::metadata(p).ok())
                    .map(|m| crate::observe::Stamp::of(&m))
                    == editor.disk_stamp
            {
                continue;
            }
            let disk = view::disk_text(&uri);
            if dirty.is_none()
                && self.backends[&bid]
                    .open_docs
                    .get(&uri)
                    .is_none_or(|d| Some(d.text.as_str()) == disk.as_deref())
            {
                continue;
            }
            // An unsaved new file may exist only in its editor.
            if disk.is_none() && dirty.is_none() {
                continue;
            }
            let text = disk.unwrap_or_default();
            self.clients.get_mut(&cid).unwrap().open_docs.insert(
                uri,
                ClientDoc {
                    version: None,
                    language_id: editor.language_id,
                    disk_stamp: None,
                    digest: *blake3::hash(text.as_bytes()).as_bytes(),
                    text: Arc::new(text),
                    dirty: false,
                },
            );
        }
        let mut selected = view::Buffers::new();
        let docs: Vec<_> = self.clients[&cid].open_docs.keys().cloned().collect();
        for uri in docs {
            self.sync_doc_open_to_backend(bid, cid, &uri);
            let own = &self.clients[&cid].open_docs[&uri];
            if let Some(d) = self.backends[&bid].open_docs.get(&uri)
                && d.text != own.text
            {
                selected.insert(uri, Arc::clone(&d.text));
            }
        }
        selected
    }

    fn send_request(&mut self, bid: BackendId, request: ClientMessage, retries_left: u8) {
        let cid = request.client_id;
        let msg = &request.msg;
        let Some(client_req_id) = msg.get("id").cloned() else {
            if let Some(b) = self.backends.get(&bid) {
                b.send(msg);
            }
            return;
        };
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let workspace_root = self
            .clients
            .get(&cid)
            .and_then(|c| c.workspace_root.clone());

        let is_cli = self.clients[&cid].is_cli;
        if is_cli && method == "jato/editorSnapshots" {
            let buffers = self.cli_buffers(bid, cid);
            // Escaped JSON can use six bytes per byte of document text.
            let bytes = buffers
                .iter()
                .map(|(uri, text)| uri.len() + text.len() + 8)
                .sum::<usize>();
            let reply = if bytes > MAX_LSP_MESSAGE / 8 {
                json!({"error":{"code":-32002,"message":"editor snapshots exceed the compiler verification limit"}})
            } else {
                let views: BTreeMap<_, _> = buffers
                    .iter()
                    .map(|(uri, text)| (uri, text.as_str()))
                    .collect();
                json!({"result":views})
            };
            let mut reply = reply;
            reply["id"] = client_req_id;
            reply["jsonrpc"] = json!("2.0");
            self.clients[&cid].send(&reply);
            return;
        }
        let needs_analysis = is_cli && needs_workspace_analysis(&method);
        let b = self.backends.get_mut(&bid).unwrap();
        if let Some(root) = workspace_root.as_ref() {
            if !b.can_query(root, needs_analysis) {
                self.clients[&cid].query_stage(msg, "workspace");
                b.pending_folder_ready.push_back(QueuedReadyMsg {
                    request,
                    workspace_root: root.clone(),
                    needs_analysis,
                    retries_left,
                });
                return;
            }
            if needs_analysis && let Some(reason) = &b.analysis_error {
                self.clients[&cid].send(&json!({
                    "jsonrpc": "2.0", "id": client_req_id,
                    "error": {"code": -32001, "message": format!("rust-analyzer workspace analysis failed: {reason}")}
                }));
                return;
            }
        }
        let buffers = if is_cli && is_coalesceable_read_method(&method) {
            self.cli_buffers(bid, cid)
        } else {
            view::Buffers::new()
        };
        // CLI columns count Unicode characters. Translate using the exact
        // text selected for this dispatch, including on ContentModified retries.
        let mut msg = request.msg;
        let char_col = msg
            .as_object_mut()
            .and_then(|m| m.remove("jatoCharacterColumn"))
            .and_then(|n| n.as_u64())
            .and_then(|n| u32::try_from(n).ok());
        let target_uri = request.expected_doc.map(|(uri, _)| uri).or_else(|| {
            msg.pointer("/params/textDocument/uri")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let uri = target_uri.as_deref();
        if is_cli
            && let Some(col) = char_col
            && let Some(doc) = uri.and_then(|u| self.backends[&bid].open_docs.get(u))
            && let Some(line) = msg
                .pointer("/params/position/line")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        {
            let (_, utf16) = cli::char_pos_to_lsp(&doc.text, line.saturating_add(1), col);
            msg["params"]["position"]["character"] = json!(utf16);
        }
        // A syntax hit needs only this editor's text. Leave the backend
        // alone so another holder can finish a query on its own version.
        let editor = uri
            .filter(|_| !is_cli)
            .and_then(|u| self.clients[&cid].open_docs.get(u));
        let syntax_key = self.backends[&bid].syntax_cache_key(&method, &msg, editor);
        if let Some(ref sk) = syntax_key
            && let Some(cached) = self
                .backends
                .get(&bid)
                .and_then(|b| b.syntax_cache.get(sk))
                .cloned()
        {
            self.cache_hits += 1;
            let now = Instant::now();
            if let Some(b) = self.backends.get_mut(&bid) {
                b.last_activity = now;
            }
            if let Some(c) = self.clients.get_mut(&cid) {
                c.last_activity = now;
                let mut reply = json!({"jsonrpc":"2.0","id":client_req_id,"result":cached});
                view::annotate(&mut reply, uri, &buffers, false);
                c.send(&reply);
            }
            return;
        }

        // A different editor may have selected its copy of the same URI.
        // Restore ours before fingerprinting or joining any pending read.
        let editor_open = editor.is_some();
        if let (Some(uri), Some(own)) = (uri, editor)
            && self.backends[&bid].open_docs.get(uri).is_none_or(|d| {
                !d.holders.contains(&cid)
                    || d.text != own.text
                    || d.holders
                        .iter()
                        .any(|h| self.clients.get(h).is_some_and(|c| c.is_cli))
            })
        {
            self.sync_doc_open_to_backend(bid, cid, uri);
        }

        let waiter = RequestWaiter {
            buffers,
            char_col,
            editor_open,
            client_id: cid,
            client_req_id,
            cancelled: false,
        };
        // Coalesce identical reads on the same backend generation and file fingerprint.
        let coalesce_key = is_coalesceable_read_method(&method).then(|| {
            let params_json = serde_json::to_string(msg.get("params").unwrap_or(&Value::Null))
                .unwrap_or_default();
            let target_fp = uri.and_then(|u| self.backends[&bid].file_fingerprint(u));
            CoalesceKey {
                workspace_root,
                method: method.clone(),
                params_json,
                target_fp,
            }
        });
        if let Some(ref ck) = coalesce_key
            && let Some(b) = self.backends.get_mut(&bid)
        {
            let cur_gen = b.generation;
            let attached = b
                .in_flight
                .values_mut()
                .chain(b.retrying.values_mut())
                .find(|req| {
                    req.generation == cur_gen
                        && !req.all_cancelled()
                        && req.coalesce_key.as_ref() == Some(ck)
                });
            if let Some(existing) = attached {
                // Joining a newer request must not replenish a waiter's retry budget.
                existing.retries_left = existing.retries_left.min(retries_left);
                existing.waiters.push(waiter);
                self.requests_coalesced += 1;
                return;
            }
        }

        let Some(b) = self.backends.get_mut(&bid) else {
            return;
        };
        let backend_id = b.next_req_id;
        b.next_req_id += 1;
        let original_msg = msg.clone();
        msg["id"] = json!(backend_id);
        let generation = b.generation;
        b.in_flight.insert(
            backend_id,
            InFlightRequest {
                method,
                original_msg,
                retries_left,
                generation,
                analysis_generation: b.analysis_generation,
                target_doc_rev: uri.map_or(0, |u| b.doc_rev(u)),
                target_open_digest: uri.and_then(|u| b.open_docs.get(u)).map(|d| d.digest),
                target_uri,
                coalesce_key,
                syntax_key,
                waiters: vec![waiter],
            },
        );
        b.send(&msg);
    }

    fn release_doc_holder(&mut self, bid: BackendId, cid: ClientId, uri: &str) {
        let remaining_holder = {
            let Some(b) = self.backends.get_mut(&bid) else {
                return;
            };
            match b.open_docs.get_mut(uri) {
                Some(doc) => {
                    doc.holders.remove(&cid);
                    if doc.holders.is_empty() {
                        b.open_docs.remove(uri);
                        b.document_changed(uri);
                        let close = json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/didClose",
                            "params": { "textDocument": { "uri": uri } }
                        });
                        if b.ready {
                            b.send(&close);
                        } else {
                            b.pending_raw.push_back(close);
                        }
                        return;
                    }
                    doc.holders.iter().copied().min_by_key(|h| {
                        let c = &self.clients[h];
                        let priority = if c.open_docs.get(uri).is_some_and(|d| d.dirty) {
                            0
                        } else if c.is_cli {
                            1
                        } else {
                            2
                        };
                        (priority, *h)
                    })
                }
                None => return,
            }
        };
        if let Some(other) = remaining_holder {
            self.sync_doc_open_to_backend(bid, other, uri);
        }
    }

    fn on_client_cancel(&mut self, cid: ClientId, msg: &Value) {
        let Some(cancel_id) = msg.pointer("/params/id") else {
            return;
        };
        let Some(bid) = self.clients.get(&cid).and_then(|c| c.backend_id) else {
            return;
        };
        let Some(b) = self.backends.get_mut(&bid) else {
            return;
        };
        let mut to_cancel_backend = Vec::new();
        for (&backend_id, req) in &mut b.in_flight {
            for w in &mut req.waiters {
                if w.client_id == cid && &w.client_req_id == cancel_id {
                    w.cancelled = true;
                }
            }
            if req.all_cancelled() {
                to_cancel_backend.push(backend_id);
            }
        }
        for req in b.retrying.values_mut() {
            for w in &mut req.waiters {
                if w.client_id == cid && &w.client_req_id == cancel_id {
                    w.cancelled = true;
                }
            }
        }
        b.retrying.retain(|_, req| !req.all_cancelled());
        b.pending_init.retain(|q| !q.matches_id(cid, cancel_id));
        b.pending_folder_ready
            .retain(|q| !q.request.matches_id(cid, cancel_id));
        for backend_id in to_cancel_backend {
            b.send(&json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": { "id": backend_id }
            }));
        }
    }

    fn detach_client_from_backend(&mut self, cid: ClientId, keep_docs: bool) {
        let (bid, uris): (Option<BackendId>, Vec<String>) = match self.clients.get_mut(&cid) {
            Some(c) => {
                c.active = false;
                let bid = c.backend_id;
                let uris = c.open_docs.keys().cloned().collect();
                if !keep_docs {
                    c.open_docs.clear();
                }
                (bid, uris)
            }
            None => return,
        };
        if let Some(bid) = bid {
            for uri in uris {
                self.release_doc_holder(bid, cid, &uri);
            }
            if let Some(b) = self.backends.get_mut(&bid) {
                b.pending_init.retain(|q| q.client_id != cid);
                b.pending_folder_ready
                    .retain(|q| q.request.client_id != cid);
                for req in b.in_flight.values_mut().chain(b.retrying.values_mut()) {
                    for w in &mut req.waiters {
                        if w.client_id == cid {
                            w.cancelled = true;
                        }
                    }
                }
                b.retrying.retain(|_, req| !req.all_cancelled());
            }
        }
    }

    fn on_client_disconnected(&mut self, cid: ClientId) {
        self.detach_client_from_backend(cid, false);
        self.clients.remove(&cid);
        if self.clients.is_empty() && self.backends.is_empty() {
            self.empty_since.get_or_insert_with(Instant::now);
        }
    }

    fn publish_diagnostics(&self, bid: BackendId, mut msg: Value) {
        let Some(b) = self.backends.get(&bid) else {
            return;
        };
        let Some(params) = msg.get_mut("params").and_then(Value::as_object_mut) else {
            return;
        };
        let Some(uri) = params.get("uri").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };
        let version = params.remove("version").filter(|v| !v.is_null());
        let doc = b.open_docs.get(&uri);
        if !current_push(doc, b.doc_rev(&uri), version.as_ref()) {
            return;
        }

        // Another editor in this workspace may have no buffer at all.
        // Only send it the backend's open text if that text is on disk.
        // Perform the bounded comparison lazily, at most once per push.
        let mut on_disk = None;
        for c in self.clients.values() {
            if !c.active || c.backend_id != Some(bid) || !c.matches_uri(&uri) {
                continue;
            }
            let client_version = match (doc, c.open_docs.get(&uri)) {
                (Some(d), Some(own)) if d.holders.contains(&c.id) && d.text == own.text => {
                    own.version
                }
                (_, Some(_)) => continue,
                (Some(d), None) => {
                    let matches = on_disk
                        .get_or_insert_with(|| view::matching_stamp(&uri, &d.text).is_some());
                    if !*matches {
                        continue;
                    }
                    None
                }
                (None, None) => None,
            };
            // ClientWriter serializes immediately. Reuse the diagnostics
            // payload, stripping the per-client version before the next send.
            if let Some(v) = client_version.filter(|_| version.is_some()) {
                msg["params"]["version"] = json!(v);
                c.send(&msg);
                msg["params"].as_object_mut().unwrap().remove("version");
            } else {
                c.send(&msg);
            }
        }
    }

    fn on_backend_message(&mut self, bid: BackendId, mut msg: Value) {
        let has_id = msg.get("id").is_some();
        let method = msg.get("method").and_then(Value::as_str).map(str::to_owned);

        // Case 1: Backend response to our `initialize` (id == 1) or a proxied client request.
        if has_id && method.is_none() {
            let Some(backend_req_id) = msg.get("id").and_then(Value::as_u64) else {
                return;
            };
            if backend_req_id == 1 {
                self.on_backend_initialized(bid, msg);
                return;
            }
            let Some(mut req) = self
                .backends
                .get_mut(&bid)
                .and_then(|b| b.in_flight.remove(&backend_req_id))
            else {
                return;
            };
            req.waiters
                .retain(|w| !w.cancelled && self.clients.contains_key(&w.client_id));
            if req.waiters.is_empty() {
                return;
            }
            // A digest alone misses A -> B -> A. The backend could have
            // answered from B at any time while this read was outstanding.
            let switched = req
                .target_uri
                .as_deref()
                .is_some_and(|uri| self.backends[&bid].doc_rev(uri) != req.target_doc_rev);
            if switched && msg.get("result").is_some() && is_coalesceable_read_method(&req.method) {
                msg = content_modified(json!(backend_req_id));
            }
            // A CLI reply must describe the same text used to translate its
            // positions, including when an editor changed while RA answered.
            if msg.get("result").is_some()
                && let Some(b) = self.backends.get(&bid)
                && b.generation != req.generation
                && req
                    .waiters
                    .iter()
                    .any(|w| self.clients.get(&w.client_id).is_some_and(|c| c.is_cli))
            {
                let changed_origin = req
                    .coalesce_key
                    .as_ref()
                    .and_then(|k| k.target_fp.as_ref())
                    .zip(req.target_uri.as_deref())
                    .is_some_and(|(fp, u)| b.file_fingerprint(u).as_ref() != Some(fp));
                let changed_buffer = req.waiters.iter().any(|w| {
                    w.buffers
                        .iter()
                        .any(|(u, text)| b.open_docs.get(u).is_none_or(|d| d.text != *text))
                        || (req.method == "textDocument/diagnostic"
                            && self.clients.get(&w.client_id).is_some_and(|c| {
                                c.is_cli
                                    && c.open_docs.iter().any(|(uri, input)| {
                                        let selected = w.buffers.get(uri).unwrap_or(&input.text);
                                        b.open_docs.get(uri).is_none_or(|doc| doc.text != *selected)
                                    })
                            }))
                });
                let reloaded = needs_workspace_analysis(&req.method)
                    && (req.analysis_generation != b.analysis_generation
                        || !b.is_quiescent()
                        || b.analysis_error.is_some());
                if reloaded || changed_origin || changed_buffer || req.method == "workspace/symbol"
                {
                    msg = content_modified(json!(backend_req_id));
                }
            }
            if retry_read(&req.method, req.retries_left, &msg) {
                req.retries_left -= 1;
                if let Some(b) = self.backends.get_mut(&bid) {
                    let token = b.next_retry_token;
                    b.next_retry_token += 1;
                    b.retrying.insert(token, req);
                    let tx = self.tx.clone();
                    thread::spawn(move || {
                        thread::sleep(RETRY_DELAY);
                        let _ = tx.send(DaemonEvent::FireRetry(bid, token));
                    });
                }
                return;
            }
            // Cache 100%-sound single-file syntax results when non-empty, no
            // error occurred, and the file fingerprint is unchanged.
            if !switched
                && msg.get("error").is_none()
                && let Some(ref sk) = req.syntax_key
                && let Some(res) = msg.get("result")
                && !res.is_null()
                && !res.as_array().is_some_and(Vec::is_empty)
                && let Some(b) = self.backends.get_mut(&bid)
                && b.file_fingerprint(&sk.uri).as_ref() == Some(&sk.fingerprint)
            {
                b.insert_syntax_cache(sk.clone(), res.clone());
            }

            let now = Instant::now();
            if let Some(b) = self.backends.get_mut(&bid) {
                b.last_activity = now;
            }
            for w in req.waiters {
                let mut reply = msg.clone();
                let other_roots = self
                    .backends
                    .get(&bid)
                    .map(|b| b.other_root_uris(self.clients.get(&w.client_id)))
                    .unwrap_or_default();
                if let Some(res) = reply.get_mut("result") {
                    filter_response_for_workspace(&req.method, res, &other_roots);
                }
                view::annotate(
                    &mut reply,
                    req.target_uri.as_deref(),
                    &w.buffers,
                    req.method == "textDocument/diagnostic",
                );
                reply["id"] = w.client_req_id;
                if let Some(c) = self.clients.get_mut(&w.client_id) {
                    c.last_activity = now;
                    c.send(&reply);
                }
            }
            return;
        }

        // Case 2: Server-to-client request (`id` + `method`).
        if has_id && let Some(ref m) = method {
            let srv_id = msg.get("id").cloned().unwrap();
            let reply = if m == "workspace/configuration" {
                let cfg = self
                    .backends
                    .get(&bid)
                    .map(|b| b.ra_settings.clone())
                    .unwrap_or(Value::Null);
                let items = msg
                    .pointer("/params/items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let values: Vec<Value> = items
                    .iter()
                    .map(|item| config_section(&cfg, item.get("section").and_then(Value::as_str)))
                    .collect();
                json!({ "jsonrpc": "2.0", "id": srv_id, "result": values })
            } else {
                json!({ "jsonrpc": "2.0", "id": srv_id, "result": null })
            };
            if let Some(b) = self.backends.get(&bid) {
                b.send(&reply);
            }
            return;
        }

        // Case 3: Server-to-client notification.
        match method.as_deref() {
            Some("experimental/serverStatus") => {
                let quiescent = msg
                    .pointer("/params/quiescent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(b) = self.backends.get_mut(&bid) {
                    let was_busy = !b.quiescent;
                    let error = (msg.pointer("/params/health").and_then(Value::as_str)
                        == Some("error"))
                    .then(|| {
                        msg.pointer("/params/message")
                            .and_then(Value::as_str)
                            .unwrap_or("workspace failed to load")
                            .to_owned()
                    });
                    if b.analysis_error != error {
                        b.analysis_generation += 1;
                        b.generation += 1;
                        b.analysis_error = error;
                    }
                    if quiescent {
                        b.quiescent = true;
                    } else {
                        b.mark_loading();
                    }
                    if !quiescent {
                        for folder in b.loaded_folders.values_mut() {
                            if folder.registration != Registration::Pending && !folder.ready {
                                folder.saw_busy = true;
                            }
                        }
                    } else {
                        for folder in b.loaded_folders.values_mut() {
                            if b.ready
                                && folder.registration != Registration::Pending
                                && !folder.ready
                                && (folder.registration == Registration::Initial
                                    || folder.saw_busy
                                    || (was_busy
                                        && folder.added_at.elapsed() >= Duration::from_millis(250)))
                            {
                                folder.ready = true;
                            }
                        }
                    }
                }
                if quiescent {
                    self.flush_ready_queue(bid);
                }
            }
            Some("textDocument/publishDiagnostics") => self.publish_diagnostics(bid, msg),
            Some("$/progress") => {
                if msg.pointer("/params/value/kind").and_then(Value::as_str) == Some("begin")
                    && let Some(b) = self.backends.get_mut(&bid)
                {
                    for folder in b.loaded_folders.values_mut() {
                        if folder.registration != Registration::Pending && !folder.ready {
                            folder.saw_busy = true;
                        }
                    }
                }
                for c in self.clients.values() {
                    if c.active && c.backend_id == Some(bid) && c.supports_progress {
                        c.send(&msg);
                    }
                }
            }
            _ => {
                for c in self.clients.values() {
                    if c.active && c.backend_id == Some(bid) {
                        c.send(&msg);
                    }
                }
            }
        }
    }

    fn on_backend_initialized(&mut self, bid: BackendId, msg: Value) {
        let Some(res) = msg.get("result").cloned() else {
            let err = msg.get("error").cloned().unwrap_or_else(|| {
                json!({ "code": -32603, "message": "rust-analyzer backend failed to initialize" })
            });
            let pending = self
                .backends
                .get_mut(&bid)
                .map(|b| b.pending_init.drain(..).collect::<Vec<_>>())
                .unwrap_or_default();
            for q in pending {
                if let Some(req_id) = q.msg.get("id").cloned()
                    && let Some(c) = self.clients.get(&q.client_id)
                {
                    c.send(&json!({ "jsonrpc": "2.0", "id": req_id, "error": err }));
                }
            }
            for c in self.clients.values_mut() {
                if c.backend_id == Some(bid)
                    && let Some(req_id) = c.waiting_init_req.take()
                {
                    c.send(&json!({ "jsonrpc": "2.0", "id": req_id, "error": err }));
                }
            }
            self.stop_backend(bid, false);
            return;
        };
        let (caps_path, pending_raw, pending) = {
            let Some(b) = self.backends.get_mut(&bid) else {
                return;
            };
            b.init_result = Some(res.clone());
            b.ready = true;
            b.send(&json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }));
            let pending_raw: Vec<_> = b.pending_raw.drain(..).collect();
            let pending: Vec<_> = b.pending_init.drain(..).collect();
            (b.key.caps_path.clone(), pending_raw, pending)
        };
        // Coalesce all worktree folders attached during backend startup
        // into ONE `workspace/didChangeWorkspaceFolders` notification before
        // replaying queued `didOpen` frames!
        self.flush_added_folders(bid);
        if let Some(b) = self.backends.get(&bid) {
            for raw in pending_raw {
                b.send(&raw);
            }
        }
        write_caps_cache(&caps_path, &res);
        self.caps_cache.insert(caps_path, res.clone());

        // Reply to any eager clients waiting for `initialize`.
        let waiting: Vec<ClientId> = self
            .clients
            .values()
            .filter(|c| c.backend_id == Some(bid) && c.waiting_init_req.is_some())
            .map(|c| c.id)
            .collect();
        for cid in waiting {
            if let Some(c) = self.clients.get_mut(&cid)
                && let Some(req_id) = c.waiting_init_req.take()
            {
                c.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": res }));
            }
        }

        // Flush messages queued before backend initialization finished.
        for queued in pending {
            if queued.resume(&self.clients) {
                self.dispatch_to_backend(bid, queued);
            }
        }
    }

    fn flush_ready_queue(&mut self, bid: BackendId) {
        let Some(b) = self.backends.get_mut(&bid) else {
            return;
        };
        let mut ready = Vec::new();
        for item in std::mem::take(&mut b.pending_folder_ready) {
            if b.can_query(&item.workspace_root, item.needs_analysis) {
                ready.push(item);
            } else {
                b.pending_folder_ready.push_back(item);
            }
        }
        for item in ready {
            if item.request.resume(&self.clients) {
                self.send_request(bid, item.request, item.retries_left);
            }
        }
    }

    fn on_fire_retry(&mut self, bid: BackendId, token: u64) {
        let Some(mut req) = self
            .backends
            .get_mut(&bid)
            .and_then(|b| b.retrying.remove(&token))
        else {
            return;
        };
        req.waiters
            .retain(|w| !w.cancelled && self.clients.contains_key(&w.client_id));
        if req.waiters.is_empty() {
            return;
        }
        for waiter in req.waiters {
            // A different holder can switch the backend while the caller's
            // coordinates stay valid. Reject a caller's own edit or close.
            let client = &self.clients[&waiter.client_id];
            if waiter.editor_open
                && req
                    .target_uri
                    .as_ref()
                    .and_then(|uri| client.open_docs.get(uri))
                    .map(|doc| doc.digest)
                    != req.target_open_digest
            {
                client.send(&content_modified(waiter.client_req_id));
                continue;
            }
            let mut msg = req.original_msg.clone();
            msg["id"] = waiter.client_req_id;
            if let Some(col) = waiter.char_col {
                msg["jatoCharacterColumn"] = json!(col);
            }
            self.send_request(bid, ClientMessage::new(client, msg), req.retries_left);
        }
    }

    fn on_backend_exited(&mut self, bid: BackendId) {
        let Some(mut b) = self.backends.remove(&bid) else {
            return;
        };
        b.cancelled.store(true, Ordering::Release);
        if self.backend_by_key.get(&b.key) == Some(&bid) {
            self.backend_by_key.remove(&b.key);
        }
        // Reap any orphaned proc-macro-srv / cargo children in the crashed
        // backend's process group BEFORE `wait()` reaps `b.pid` (so the PGID
        // cannot be reused and shared `target_dir` locks release immediately).
        if let Some(mut child) = b.child.take() {
            let pgrp = b.pid as libc::pid_t;
            unsafe {
                libc::kill(-pgrp, libc::SIGKILL);
            }
            let _ = child.wait();
        }

        // Fail any in-flight or retrying requests cleanly so clients never hang.
        for req in b.in_flight.into_values().chain(b.retrying.into_values()) {
            for w in req.waiters {
                if !w.cancelled
                    && let Some(c) = self.clients.get(&w.client_id)
                {
                    c.send(&json!({
                        "jsonrpc": "2.0",
                        "id": w.client_req_id,
                        "error": { "code": -32603, "message": "rust-analyzer backend exited unexpectedly" }
                    }));
                }
            }
        }
        for q in b
            .pending_folder_ready
            .into_iter()
            .map(|item| item.request)
            .chain(b.pending_init)
        {
            if let Some(req_id) = q.msg.get("id").cloned()
                && let Some(c) = self.clients.get(&q.client_id)
            {
                c.send(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": { "code": -32603, "message": "rust-analyzer backend exited unexpectedly" }
                }));
            }
        }
        // Mark attached clients dormant so their next request transparently spawns a new backend.
        for c in self.clients.values_mut() {
            if c.backend_id == Some(bid) {
                c.active = false;
                c.backend_id = None;
                if let Some(req_id) = c.waiting_init_req.take() {
                    c.send(&json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32603, "message": "rust-analyzer backend exited during initialize" }
                    }));
                }
            }
        }
        if self.clients.is_empty() && self.backends.is_empty() {
            self.empty_since.get_or_insert_with(Instant::now);
        }
    }

    fn stop_backend(
        &mut self,
        bid: BackendId,
        counted_as_eviction: bool,
    ) -> Option<thread::JoinHandle<()>> {
        let mut b = self.backends.remove(&bid)?;
        b.cancelled.store(true, Ordering::Release);
        if self.backend_by_key.get(&b.key) == Some(&bid) {
            self.backend_by_key.remove(&b.key);
        }
        if counted_as_eviction {
            self.backends_evicted += 1;
        } else {
            self.backends_hibernated += 1;
        }
        for c in self.clients.values_mut() {
            if c.backend_id == Some(bid) {
                c.active = false;
                c.backend_id = None;
            }
        }
        if b.child.is_some() {
            b.send(
                &json!({ "jsonrpc": "2.0", "id": b.next_req_id, "method": "shutdown", "params": null }),
            );
            b.send(&json!({ "jsonrpc": "2.0", "method": "exit", "params": null }));
        }
        drop(b.tx);
        let setup_handle = b.setup_handle.take();
        let Some(mut child) = b.child.take() else {
            return setup_handle;
        };
        let pid = b.pid;
        Some(thread::spawn(move || {
            let pgrp = pid as libc::pid_t;
            let deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            unsafe {
                libc::kill(-pgrp, libc::SIGTERM);
            }
            let term_deadline = Instant::now() + Duration::from_millis(300);
            while Instant::now() < term_deadline {
                if matches!(child.try_wait(), Ok(Some(_))) && unsafe { libc::kill(-pgrp, 0) } != 0 {
                    return;
                }
                thread::sleep(Duration::from_millis(25));
            }
            unsafe {
                libc::kill(-pgrp, libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            for _ in 0..20 {
                if unsafe { libc::kill(-pgrp, 0) } != 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }))
    }

    fn shutdown_all_backends(&mut self) {
        let ids: Vec<BackendId> = self.backends.keys().copied().collect();
        let handles: Vec<_> = ids
            .into_iter()
            .filter_map(|bid| self.stop_backend(bid, false))
            .collect();
        for h in handles {
            let _ = h.join();
        }
    }

    fn refresh_rss(&mut self) {
        let pids: Vec<u32> = self
            .backends
            .values()
            .map(|b| b.pid)
            .filter(|&p| p != 0)
            .collect();
        let measured = measure_group_rss(&pids);
        for b in self.backends.values_mut() {
            if let Some(&rss) = measured.get(&b.pid) {
                b.rss_bytes = rss;
            }
        }
    }

    fn enforce_capacity_before_spawn(&mut self) {
        if self.cfg.max_backends == 0 || self.backends.len() < self.cfg.max_backends {
            return;
        }
        if let Some(victim) = self.pick_eviction_victim() {
            self.stop_backend(victim, true);
        }
    }

    fn pick_eviction_victim(&self) -> Option<BackendId> {
        // Fair-share eviction across repo groups when `max_backends` or
        // `memory_budget` is maxed out:
        // 1. Never evict a backend that is still seeding/initializing or has
        //    in-flight, retrying, or queued requests.
        // 2. Always prefer backends with zero active clients.
        // 3. Among backends with the same active state, prefer reclaiming a
        //    surplus shard from a repo group holding multiple backends before
        //    evicting another repository's sole backend, breaking ties by
        //    oldest `last_activity`.
        let mut group_counts: HashMap<&Path, usize> = HashMap::new();
        for b in self.backends.values() {
            *group_counts.entry(b.key.group.as_path()).or_default() += 1;
        }
        self.backends
            .values()
            .filter(|b| b.pid != 0 && !b.has_pending_work())
            .min_by_key(|b| {
                let active = self
                    .clients
                    .values()
                    .filter(|c| c.active && c.backend_id == Some(b.id))
                    .count();
                let surplus = group_counts
                    .get(b.key.group.as_path())
                    .copied()
                    .unwrap_or(1)
                    > 1;
                (active > 0, !surplus, b.last_activity)
            })
            .map(|b| b.id)
    }

    fn on_tick(&mut self) {
        let now = Instant::now();
        self.tick_count += 1;

        // 1. Flush any workspace-ready queues whose safety timeout has elapsed.
        let bids: Vec<BackendId> = self.backends.keys().copied().collect();
        for bid in bids {
            self.flush_ready_queue(bid);
        }

        // 2. Hibernate idle clients (keeping their sockets and open_docs alive!),
        //    leave the shared workspace intact while any client has pending work.
        if !self.cfg.idle_timeout.is_zero() {
            let idle_clients: Vec<ClientId> = self
                .clients
                .values()
                .filter(|c| {
                    c.active
                        && c.backend_id
                            .and_then(|bid| self.backends.get(&bid))
                            .is_none_or(|b| !b.has_pending_work())
                        && now.saturating_duration_since(c.last_activity) >= self.cfg.idle_timeout
                })
                .map(|c| c.id)
                .collect();
            for cid in idle_clients {
                self.detach_client_from_backend(cid, true);
            }
        }

        // 3. Remove unused sibling worktrees from multi-worktree backends and
        //    hibernate backends with zero active clients past idle grace.
        let mut to_stop = Vec::new();
        for (&bid, b) in &mut self.backends {
            if b.has_pending_work() {
                continue;
            }
            let active_ws = active_roots(&self.clients, bid);

            if active_ws.is_empty() {
                if b.pid == 0 {
                    continue;
                }
                let grace = if self.clients.values().any(|c| c.backend_id == Some(bid)) {
                    if self.cfg.idle_timeout.is_zero() {
                        continue;
                    }
                    self.cfg.idle_timeout
                } else if b.cli_warmed {
                    if self.cfg.idle_timeout.is_zero() {
                        ORPHAN_BACKEND_GRACE
                    } else {
                        self.cfg.idle_timeout
                    }
                } else if self.cfg.idle_timeout.is_zero() {
                    ORPHAN_BACKEND_GRACE
                } else {
                    self.cfg.idle_timeout.min(ORPHAN_BACKEND_GRACE)
                };
                if now.saturating_duration_since(b.last_activity) >= grace {
                    to_stop.push(bid);
                }
                continue;
            }

            // If a backend has >1 loaded folders, unload idle folders that no active
            // client currently uses.
            if b.ready && b.loaded_folders.len() > 1 {
                let folder_grace = if self.cfg.idle_timeout.is_zero() {
                    ORPHAN_BACKEND_GRACE
                } else if b.cli_warmed {
                    self.cfg.idle_timeout
                } else {
                    self.cfg.idle_timeout.min(ORPHAN_BACKEND_GRACE)
                };
                let stale: Vec<(PathBuf, String)> = b
                    .loaded_folders
                    .iter()
                    .filter(|(p, f)| {
                        !active_ws.contains(p.as_path())
                            && (!p.exists()
                                || now.saturating_duration_since(f.last_active) >= folder_grace)
                    })
                    .map(|(p, f)| (p.clone(), f.uri.clone()))
                    .collect();
                if !stale.is_empty() {
                    let mut removed = Vec::new();
                    for (path, uri) in stale {
                        b.loaded_folders.remove(&path);
                        let name = path
                            .file_name()
                            .and_then(OsStr::to_str)
                            .unwrap_or("workspace");
                        removed.push(json!({ "uri": uri, "name": name }));
                    }
                    b.send(&json!({
                        "jsonrpc": "2.0",
                        "method": "workspace/didChangeWorkspaceFolders",
                        "params": { "event": { "added": [], "removed": removed } }
                    }));
                }
            }
        }
        for bid in to_stop {
            self.stop_backend(bid, false);
        }

        // 4. Periodically refresh RSS and enforce memory & max-backend budgets via LRU eviction.
        if self.tick_count.is_multiple_of(RSS_REFRESH_TICKS)
            || (self.cfg.max_backends > 0 && self.backends.len() > self.cfg.max_backends)
        {
            self.refresh_rss();
            if self.cfg.memory_budget > 0 {
                while self.backends.len() > 1 {
                    let total: u64 = self.backends.values().map(|b| b.rss_bytes).sum();
                    if total <= self.cfg.memory_budget {
                        break;
                    }
                    let Some(victim) = self.pick_eviction_victim() else {
                        break;
                    };
                    self.stop_backend(victim, true);
                }
            }
        }
        if self.cfg.max_backends > 0 {
            while self.backends.len() > self.cfg.max_backends {
                let Some(victim) = self.pick_eviction_victim() else {
                    break;
                };
                self.stop_backend(victim, true);
            }
        }

        // 5. Periodically sweep stale incremental dirs and abandoned shared
        //    target directories in `<cache>-ra-targets` on a background thread.
        if (self.tick_count == RA_SWEEP_FIRST_TICK
            || self.tick_count.is_multiple_of(RA_SWEEP_TICKS))
            && self
                .sweep_busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            let busy = Arc::clone(&self.sweep_busy);
            let cache_dir = self.cfg.cache_dir.clone();
            let mut active_targets: HashSet<PathBuf> = HashSet::new();
            for b in self.backends.values() {
                if let Some(dir) = &b.target_dir {
                    active_targets.insert(dir.clone());
                    active_targets.insert(sibling_check_target_dir(dir));
                }
            }
            thread::spawn(move || {
                struct Reset(Arc<AtomicBool>);
                impl Drop for Reset {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _reset = Reset(busy);
                let (summary, per_target) =
                    crate::sweep::sweep_ra_targets_with_report(&cache_dir, &active_targets);
                if let Ok(mut store) = crate::cas::Store::open_at(cache_dir.clone()) {
                    if summary.removed_dirs > 0 || summary.targets_removed > 0 {
                        store.count(
                            "incremental_swept_dirs",
                            summary.removed_dirs + summary.targets_removed,
                        );
                        store.count("incremental_swept_bytes", summary.reclaimed_bytes);
                    }
                    for (target_dir, rem_dirs, rem_bytes) in per_target {
                        store.record_target_incremental(&target_dir, rem_dirs, rem_bytes);
                    }
                    store.flush();
                }
            });
        }

        // 6. Auto-exit when no clients and no backends remain past empty grace.
        if self.clients.is_empty() && self.backends.is_empty() {
            let since = *self.empty_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= EMPTY_DAEMON_GRACE {
                self.shutdown = true;
            }
        } else {
            self.empty_since = None;
        }
    }
}

fn run_daemon() -> Result<i32> {
    crate::install_lock::enter()?;
    let cache = cache_dir()?;
    ra_state_dir(&cache)?;
    let addr = daemon_addr(&cache)?;
    let listener = match UnixListener::bind_addr(&addr) {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(0),
        Err(e) => return Err(e).context("binding rust-analyzer daemon socket"),
    };

    let (tx, rx): (Sender<DaemonEvent>, Receiver<DaemonEvent>) = mpsc::channel();
    let cfg = DaemonConfig::from_env(cache);

    // Accept connections and verify peer UID (`SO_PEERCRED`) before dispatching.
    let accept_tx = tx.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let Some(pid) = wire::same_user_pid(&stream) else {
                continue;
            };
            let ev_tx = accept_tx.clone();
            thread::spawn(move || {
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let Ok(bytes) = wire::receive(&mut stream) else {
                    return;
                };
                let _ = stream.set_read_timeout(None);
                let Ok(hs) = serde_json::from_slice::<Handshake>(&bytes) else {
                    return;
                };
                let event = match hs {
                    Handshake::Status => DaemonEvent::StatusRequest(stream),
                    Handshake::Stop => DaemonEvent::StopRequest(stream),
                    Handshake::DirtyBuffers { workspace } => {
                        DaemonEvent::DirtyBuffersRequest(workspace, stream)
                    }
                    Handshake::Lsp {
                        cwd,
                        overrides,
                        cli,
                        ..
                    } => DaemonEvent::NewLspClient {
                        pid,
                        cwd,
                        overrides,
                        cli,
                        stream,
                    },
                };
                let _ = ev_tx.send(event);
            });
        }
    });

    // Periodic maintenance ticker (RSS checks, idle hibernation, LRU eviction).
    let tick_tx = tx.clone();
    thread::spawn(move || {
        loop {
            thread::sleep(TICK_INTERVAL);
            if tick_tx.send(DaemonEvent::Tick).is_err() {
                break;
            }
        }
    });

    let sig_tx = tx.clone();
    let _ = ctrlc::set_handler(move || {
        let _ = sig_tx.send(DaemonEvent::SignalStop);
    });

    let mut daemon = Daemon::new(cfg, tx);
    for event in &rx {
        daemon.handle(event);
        if daemon.shutdown {
            break;
        }
    }
    // Join all backend shutdown/setup threads first, then drain any queued
    // `BackendSpawned` events so `ManagedChild::drop` reaps every child before
    // acknowledging `jato rust-analyzer stop`.
    daemon.shutdown_all_backends();
    while let Ok(ev) = rx.try_recv() {
        drop(ev);
    }
    if let Some(mut stream) = daemon.stop_reply.take() {
        let _ = wire::send(&mut stream, br#"{"ok":true}"#);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzer_target_setup_checks_links_before_seeding() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cache-ra-targets");
        let private = tmp.path().join("separate");
        fs::create_dir(&private).unwrap();
        symlink(&private, &root).unwrap();
        let target = root.join("0123456789abcdef");
        assert!(prepare_analyzer_target(&root, &target).is_err());
        fs::remove_file(&root).unwrap();
        fs::create_dir(&root).unwrap();
        symlink(&private, &target).unwrap();
        assert!(prepare_analyzer_target(&root, &target).is_err());
        assert!(prepare_analyzer_target(&root, &root.join("../separate")).is_err());
        assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
        let owned = root.join("0123456789abcdef-check");
        let opened = prepare_analyzer_target(&root, &owned).unwrap().unwrap();
        fs::rename(&owned, root.join("moved")).unwrap();
        symlink(&private, &owned).unwrap();
        crate::sweep::write_ra_origin(&opened, tmp.path());
        assert!(!private.join(".jato-ra-origin").exists());
        assert!(root.join("moved/.jato-ra-origin").exists());
        let custom = tmp.path().join("my-target");
        symlink(private, &custom).unwrap();
        assert!(prepare_analyzer_target(&root, &custom).unwrap().is_none());
    }

    #[test]
    fn analyzer_private_files_refuse_aliases() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = ra_state_dir(tmp.path()).unwrap();
        let other = tmp.path().join("outside");
        fs::write(&other, "keep").unwrap();
        symlink(&other, dir.anchored().join("daemon.log")).unwrap();
        fs::hard_link(&other, dir.anchored().join("backend-1.log")).unwrap();
        assert!(open_daemon_file(&dir, "daemon.log").is_err());
        assert!(open_daemon_file(&dir, "backend-1.log").is_err());
        assert!(open_daemon_file(&dir, "daemon.lock").is_ok());
        let alias = tmp.path().join("alt");
        fs::create_dir_all(&alias).unwrap();
        symlink(tmp.path(), alias.join("rust-analyzer")).unwrap();
        assert!(ra_state_dir(&alias).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"keep");
    }

    #[test]
    fn analyzer_state_shim_leaves_an_existing_temporary_name_alone() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp
            .path()
            .join(format!(".jato-ra-shim-{}", std::process::id()));
        fs::write(&old, "keep").unwrap();
        let dest = temp.path().join("rust-analyzer");
        atomic_symlink(Path::new("jato"), &dest).unwrap();
        assert_eq!(fs::read_link(dest).unwrap(), Path::new("jato"));
        assert_eq!(fs::read(old).unwrap(), b"keep");
    }

    #[test]
    fn analyzer_state_capability_write_does_not_follow_a_previous_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = caps_cache_path(tmp.path(), Path::new("unused"));
        let outside = tmp.path().join("outside");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&outside, "keep").unwrap();
        let old = path.with_extension(format!("{}-5.tmp", std::process::id()));
        std::os::unix::fs::symlink(&outside, &old).unwrap();
        let caps = json!({"capabilities": {"definitionProvider": true}});
        write_caps_cache(&path, &caps);
        assert_eq!(fs::read(outside).unwrap(), b"keep");
        assert!(old.is_symlink());
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
            caps
        );
    }

    #[test]
    fn analyzer_state_probe_never_cleans_an_existing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("rust-analyzer");
        let old = root.join(format!("probe-{}-7", std::process::id()));
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("saved"), "keep").unwrap();
        assert!(
            probe_ra_capabilities(&root.join("caps-test.json"), &tmp.path().join("missing"))
                .is_err()
        );
        assert_eq!(fs::read(old.join("saved")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn analyzer_state_rejects_a_linked_capabilities_record() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("absent");
        let path = caps_cache_path(tmp.path(), &exe);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let other = tmp.path().join("other");
        fs::write(&other, r#"{"capabilities":{"referencesProvider":false}}"#).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(probe_ra_capabilities(&path, &exe).is_err());
    }

    #[test]
    fn analyzer_state_capabilities_distinguish_a_replaced_program() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("rust-analyzer");
        fs::write(&bin, "version 1").unwrap();
        let before = caps_cache_path(tmp.path(), &bin);
        let stamp = bin.metadata().unwrap().modified().unwrap();
        let new = tmp.path().join("replacement");
        fs::write(&new, "version 2").unwrap();
        File::open(&new).unwrap().set_modified(stamp).unwrap();
        fs::rename(&new, &bin).unwrap();
        assert_ne!(before, caps_cache_path(tmp.path(), &bin));
    }

    #[test]
    fn concrete_client_compilers_select_separate_toolchains() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        let rustup = cwd.join("rustup");
        let proxy = cwd.join("rustc");
        fs::write(&rustup, "").unwrap();
        fs::hard_link(&rustup, &proxy).unwrap();
        assert!(is_rustup_proxy(&proxy));
        let (tx, _) = mpsc::channel();
        let mut daemon = Daemon::new(DaemonConfig::from_env(cwd.join("cache")), tx);
        for name in ["compiler-one", "compiler-two"] {
            let compiler = cwd.join(name);
            fs::write(&compiler, "").unwrap();
            let overrides = ClientEnvOverrides {
                rustc: Some(compiler.clone()),
                rust_analyzer_bin: Some(cwd.join("analyzer")),
                ..Default::default()
            };
            assert_eq!(
                daemon.resolve_toolchain(cwd, &overrides).unwrap().1,
                compiler
            );
        }
        assert_eq!(daemon.toolchain_cache.len(), 2);
    }

    #[test]
    fn classifies_lsp_vs_cli_invocations() {
        let os = |s: &[&str]| s.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_lsp_invocation(&os(&[])));
        assert!(is_lsp_invocation(&os(&["-v", "--no-log-buffering"])));
        assert!(is_lsp_invocation(&os(&[
            "--log-file",
            "/tmp/ra.log",
            "-vv"
        ])));
        assert!(is_lsp_invocation(&os(&["--log-file=/tmp/ra.log"])));

        assert!(!is_lsp_invocation(&os(&["--version"])));
        assert!(!is_lsp_invocation(&os(&["-V"])));
        assert!(!is_lsp_invocation(&os(&["--help"])));
        assert!(!is_lsp_invocation(&os(&["--print-config-schema"])));
        assert!(!is_lsp_invocation(&os(&["analysis-stats", "."])));
        assert!(!is_lsp_invocation(&os(&["rustc", "--crate-name", "foo"])));
    }

    #[test]
    fn round_trips_file_uris_and_matches_workspace_boundaries() {
        let p = Path::new("/home/ben/my repo/src/main#1.rs");
        let uri = path_to_uri(p);
        assert_eq!(uri, "file:///home/ben/my%20repo/src/main%231.rs");
        assert_eq!(uri_to_path(&uri).as_deref(), Some(p));

        assert!(uri_in_root(
            "file:///home/ben/src/olo/crates/app/src/lib.rs",
            "file:///home/ben/src/olo"
        ));
        assert!(!uri_in_root(
            "file:///home/ben/src/olo-other/src/lib.rs",
            "file:///home/ben/src/olo"
        ));
    }

    #[test]
    fn diagnostics_require_the_current_backend_revision() {
        let mut doc = BackendDoc {
            holders: HashSet::from([1]),
            text: Arc::new("A".to_owned()),
            digest: *blake3::hash(b"A").as_bytes(),
            ambiguous_pushes: false,
        };
        assert!(current_push(None, 4, None));
        assert!(!current_push(None, 4, Some(&json!(4))));
        assert!(current_push(Some(&doc), 4, None));
        for version in [json!(3), json!(5), json!(-1), json!("4"), json!(4.5)] {
            assert!(!current_push(Some(&doc), 4, Some(&version)));
        }
        doc.ambiguous_pushes = true;
        assert!(!current_push(Some(&doc), 4, None));
        assert!(current_push(Some(&doc), 4, Some(&json!(4))));
    }

    #[test]
    fn queued_reads_bind_only_the_callers_own_open_document() {
        let uri = "file:///src/lib.rs";
        let doc = ClientDoc {
            version: None,
            disk_stamp: None,
            language_id: "rust".to_owned(),
            text: Arc::new("old".to_owned()),
            digest: *blake3::hash(b"old").as_bytes(),
            dirty: true,
        };
        let expected = Some((uri.to_owned(), doc.digest));
        let docs = HashMap::from([(uri.to_owned(), doc)]);
        let read =
            json!({"id":"7","method":"textDocument/hover","params":{"textDocument":{"uri":uri}}});
        let capture = |msg: &Value| ClientMessage::expected_doc(false, msg, &docs);
        assert_eq!(capture(&read), expected);
        assert_eq!(ClientMessage::expected_doc(true, &read, &docs), None);
        assert_eq!(
            ClientMessage::expected_doc(false, &read, &HashMap::new()),
            None
        );

        let mut request = ClientMessage {
            client_id: 1,
            msg: read,
            expected_doc: expected,
        };
        assert!(request.matches_id(1, &json!("7")));
        assert!(!request.matches_id(2, &json!("7")));
        assert!(!request.matches_id(1, &json!(7)));
        request.msg["method"] = json!("workspace/executeCommand");
        assert_eq!(capture(&request.msg), None);
        request.msg["method"] = json!("textDocument/hover");
        request.msg.as_object_mut().unwrap().remove("id");
        assert_eq!(capture(&request.msg), None);
        assert!(!request.matches_id(1, &Value::Null));
    }

    #[test]
    fn only_bounded_read_requests_can_retry_a_document_change() {
        let modified = content_modified(json!(17));
        let cancelled = json!({"error":{"code":-32802,"data":{"retriggerRequest":true}}});
        for method in [
            "textDocument/documentSymbol",
            "textDocument/foldingRange",
            "textDocument/selectionRange",
            "textDocument/hover",
            "textDocument/diagnostic",
        ] {
            assert!(retry_read(method, 1, &modified));
            assert!(retry_read(method, 1, &cancelled));
            assert!(!retry_read(method, 0, &modified));
            assert!(!retry_read(method, 0, &cancelled));
            assert!(!retry_read(method, 1, &json!({"error":{"code":-32802}})));
        }
        for method in [
            "workspace/executeCommand",
            "textDocument/rename",
            "custom/request",
        ] {
            assert!(!retry_read(method, MAX_CONTENT_MODIFIED_RETRIES, &modified));
            assert!(!retry_read(
                method,
                MAX_CONTENT_MODIFIED_RETRIES,
                &cancelled
            ));
        }
    }

    #[test]
    fn applies_lsp_utf16_incremental_and_full_text_changes() {
        let mut text = String::from("fn main() {\n    let s = \"🦀\";\n}\n");
        // Replace "🦀" (UTF-16 length 2 at col 13..15) with "ok"
        apply_content_changes(
            &mut text,
            &[json!({
                "range": {
                    "start": { "line": 1, "character": 13 },
                    "end": { "line": 1, "character": 15 }
                },
                "text": "ok"
            })],
        );
        assert_eq!(text, "fn main() {\n    let s = \"ok\";\n}\n");

        // Full replacement
        apply_content_changes(&mut text, &[json!({ "text": "fn x() {}\n" })]);
        assert_eq!(text, "fn x() {}\n");
    }

    #[test]
    fn filters_sibling_worktree_uris_while_preserving_own_and_external() {
        let others = vec!["file:///wt/b".to_owned()];
        let mut syms = json!([
            { "name": "Foo", "location": { "uri": "file:///wt/a/src/lib.rs" } },
            { "name": "Foo", "location": { "uri": "file:///wt/b/src/lib.rs" } },
            { "name": "Bar", "location": { "uri": "file:///home/ben/.cargo/registry/src/x/lib.rs" } }
        ]);
        filter_response_for_workspace("workspace/symbol", &mut syms, &others);
        assert_eq!(syms.as_array().unwrap().len(), 2);
        assert_eq!(syms[0]["location"]["uri"], "file:///wt/a/src/lib.rs");
        assert_eq!(
            syms[1]["location"]["uri"],
            "file:///home/ben/.cargo/registry/src/x/lib.rs"
        );

        let mut refs = json!([
            { "uri": "file:///wt/a/src/lib.rs" },
            { "uri": "file:///wt/b/src/lib.rs" },
            { "uri": "file:///wt/b-extra/src/lib.rs" }
        ]);
        filter_response_for_workspace("textDocument/references", &mut refs, &others);
        assert_eq!(refs.as_array().unwrap().len(), 2);
        assert_eq!(refs[1]["uri"], "file:///wt/b-extra/src/lib.rs");
    }

    #[test]
    fn finds_shared_git_common_dir_across_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("repo");
        let wt = tmp.path().join("wt1");
        fs::create_dir_all(main.join(".git/worktrees/wt1")).unwrap();
        fs::create_dir_all(&wt).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/wt1").display()),
        )
        .unwrap();
        fs::write(main.join(".git/worktrees/wt1/commondir"), "../..\n").unwrap();

        assert_eq!(git_common_dir(&main), git_common_dir(&wt));
        assert!(git_common_dir(&wt).is_some());
    }

    #[test]
    fn merges_and_queries_rust_analyzer_config_sections() {
        let mut base = json!({
            "numThreads": 4,
            "cachePriming": { "enable": false, "numThreads": 4 },
            "cargo": { "targetDir": "/tmp/shared" }
        });
        let client = json!({
            "cargo": { "features": "all" },
            "checkOnSave": false
        });
        deep_merge(&mut base, &client);
        assert_eq!(
            config_section(&base, Some("rust-analyzer.cargo.targetDir")),
            json!("/tmp/shared")
        );
        assert_eq!(
            config_section(&base, Some("rust-analyzer.cargo.features")),
            json!("all")
        );
        assert_eq!(
            config_section(&base, Some("rust-analyzer.checkOnSave")),
            json!(false)
        );
        assert_eq!(config_section(&base, Some("rust-analyzer")), base);
    }

    #[test]
    fn cache_backed_settings_wire_wrapper_and_check_override_respecting_client_opts() {
        let cfg = DaemonConfig {
            cache_dir: PathBuf::from("/tmp/jato-cache"),
            target_root: PathBuf::from("/tmp/jato-cache-ra-targets"),
            memory_budget: 4 << 30,
            max_backends: 8,
            max_worktrees: 6,
            idle_timeout: Duration::from_secs(600),
            share_worktrees: true,
            lazy: true,
            threads: 4,
            prime: false,
            proc_macros: 1,
            lru_capacity: 128,
            shared_target_dir: None,
            check_on_save: None,
            cache: true,
            seed: true,
            check_via_jato: true,
        };
        let group = Path::new("/repo/.git");
        let rustc_bin = Path::new("/usr/bin/rustc");
        let ws = Path::new("/repo");
        let exe = Path::new("/home/ben/.cargo/bin/jato");

        // 1. Default config wires RUSTC_WRAPPER, JATO_CACHE_DIR, check.overrideCommand,
        //    and an isolated sibling `-check` target dir for checkOnSave.
        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({}),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        assert!(eff.cache_backed);
        assert!(eff.seed);
        assert!(eff.check_via_jato);
        let tdir = eff.target_dir.as_ref().unwrap();
        let check_dir = eff.check_target_dir.as_ref().unwrap();
        assert_ne!(tdir, check_dir);
        assert!(check_dir.to_string_lossy().ends_with("-check"));
        assert_eq!(
            settings.pointer("/cargo/extraEnv/RUSTC_WRAPPER"),
            Some(&json!("/home/ben/.cargo/bin/jato"))
        );
        assert_eq!(
            settings.pointer("/cargo/extraEnv/JATO_CACHE_DIR"),
            Some(&json!("/tmp/jato-cache"))
        );
        assert_eq!(
            settings.pointer("/check/overrideCommand"),
            Some(&json!([
                "/home/ben/.cargo/bin/jato",
                "check",
                "--workspace",
                "--all-targets",
                "--message-format=json"
            ]))
        );
        assert_eq!(
            settings.pointer("/check/extraEnv/CARGO_TARGET_DIR"),
            Some(&json!(check_dir.to_string_lossy()))
        );

        // 2. Client customizing check.command (clippy) or cargo.features / cargo.target
        //    keeps client settings instead of forcing overrideCommand.
        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({ "check": { "command": "clippy" } }),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        assert!(eff.cache_backed);
        assert!(!eff.check_via_jato);
        assert!(settings.pointer("/check/overrideCommand").is_none());
        assert_eq!(settings.pointer("/check/command"), Some(&json!("clippy")));

        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({ "cargo": { "features": "all" } }),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        assert!(eff.cache_backed);
        assert!(!eff.seed);
        assert!(!eff.check_via_jato);
        assert!(settings.pointer("/check/overrideCommand").is_none());

        // 3. Client disabling checkOnSave (bool or legacy object) skips overrideCommand.
        for opt in [
            json!({ "checkOnSave": false }),
            json!({ "checkOnSave": { "enable": false } }),
        ] {
            let (settings, eff) = cfg.merged_ra_settings_with_exe(
                group,
                rustc_bin,
                ws,
                &opt,
                &ClientEnvOverrides::default(),
                Some(exe),
                0,
            );
            assert!(!eff.check_via_jato);
            assert!(settings.pointer("/check/overrideCommand").is_none());
        }

        // 4. JATO_RA_CACHE=0 or client overriding RUSTC_WRAPPER disables wrapper,
        //    seeding, and check override cleanly.
        let ov_off = ClientEnvOverrides {
            cache: Some(false),
            ..ClientEnvOverrides::default()
        };
        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({}),
            &ov_off,
            Some(exe),
            0,
        );
        assert!(!eff.cache_backed);
        assert!(!eff.seed);
        assert!(!eff.check_via_jato);
        assert!(settings.pointer("/cargo/extraEnv/RUSTC_WRAPPER").is_none());
        assert!(settings.pointer("/check/overrideCommand").is_none());

        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({ "cargo": { "extraEnv": { "RUSTC_WRAPPER": "sccache" } } }),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        assert!(!eff.cache_backed);
        assert!(!eff.seed);
        assert!(!eff.check_via_jato);
        assert!(settings.pointer("/check/overrideCommand").is_none());

        // 5. Client custom cargo.targetDir (relative resolved against ws, and boolean `true`).
        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({ "cargo": { "targetDir": "target/ra-custom" } }),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        assert_eq!(
            eff.target_dir.as_deref(),
            Some(Path::new("/repo/target/ra-custom"))
        );
        assert_eq!(
            settings.pointer("/check/extraEnv/CARGO_TARGET_DIR"),
            Some(&json!("/repo/target/ra-custom-check"))
        );

        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({ "cargo": { "targetDir": true } }),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        assert!(eff.target_dir.is_none());
        assert!(!eff.seed);
        assert!(!eff.check_via_jato);
        assert!(settings.pointer("/check/overrideCommand").is_none());

        // 6. Client passing `extraEnv: null` must not break JATO_RA_CACHE=1 injection.
        let ov_force = ClientEnvOverrides {
            cache: Some(true),
            ..ClientEnvOverrides::default()
        };
        let (settings, eff) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({ "cargo": { "extraEnv": null } }),
            &ov_force,
            Some(exe),
            0,
        );
        assert!(eff.cache_backed);
        assert_eq!(
            settings.pointer("/cargo/extraEnv/RUSTC_WRAPPER"),
            Some(&json!("/home/ben/.cargo/bin/jato"))
        );

        // 7. Shards > 0 get isolated `<hash>-s<N>` and `<hash>-s<N>-check` target dirs.
        let (_, eff0) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({}),
            &ClientEnvOverrides::default(),
            Some(exe),
            0,
        );
        let (_, eff1) = cfg.merged_ra_settings_with_exe(
            group,
            rustc_bin,
            ws,
            &json!({}),
            &ClientEnvOverrides::default(),
            Some(exe),
            1,
        );
        let t0 = eff0.target_dir.unwrap();
        let t1 = eff1.target_dir.unwrap();
        let c1 = eff1.check_target_dir.unwrap();
        assert_eq!(t1.to_string_lossy(), format!("{}-s1", t0.to_string_lossy()));
        assert_eq!(
            c1.to_string_lossy(),
            format!("{}-s1-check", t0.to_string_lossy())
        );
    }

    fn test_daemon() -> (Daemon, BackendKey) {
        let cfg = DaemonConfig {
            cache_dir: PathBuf::from("/tmp/jato-cache-shard-test"),
            target_root: PathBuf::from("/tmp/jato-cache-shard-test-ra-targets"),
            memory_budget: 4 << 30,
            max_backends: 8,
            max_worktrees: 2,
            idle_timeout: Duration::from_secs(600),
            share_worktrees: true,
            lazy: true,
            threads: 4,
            prime: false,
            proc_macros: 1,
            lru_capacity: 128,
            shared_target_dir: None,
            check_on_save: None,
            cache: true,
            seed: true,
            check_via_jato: true,
        };
        let (tx, _rx) = mpsc::channel();
        let daemon = Daemon::new(cfg, tx);
        let key_editor = BackendKey {
            caps_path: PathBuf::from("caps-test.json"),
            group: PathBuf::from("/repo/.git"),
            ra_bin: PathBuf::from("/usr/bin/rust-analyzer"),
            rustc_bin: PathBuf::from("/usr/bin/rustc"),
            settings_hash: [1u8; 32],
            shard: 0,
        };
        (daemon, key_editor)
    }

    fn make_backend(
        id: BackendId,
        key: BackendKey,
        folders: &[&str],
        last_activity: Instant,
    ) -> BackendState {
        let (out_tx, _out_rx) = mpsc::channel();
        let mut loaded_folders = HashMap::new();
        for f in folders {
            loaded_folders.insert(
                PathBuf::from(f),
                FolderState {
                    uri: format!("file://{f}"),
                    added_at: last_activity,
                    registration: Registration::Added,
                    saw_busy: false,
                    ready: true,
                    last_active: last_activity,
                },
            );
        }
        BackendState {
            id,
            key,
            child: None,
            pid: 40 + id as u32,
            cancelled: Arc::new(AtomicBool::new(false)),
            setup_handle: None,
            tx: out_tx,
            target_dir: None,
            ra_settings: json!({}),
            cache_backed: true,
            check_via_jato: true,
            seeded_files: 0,
            cli_warmed: false,
            init_result: None,
            ready: true,
            quiescent: true,
            analysis_generation: 1,
            analysis_error: None,
            generation: 1,
            loaded_folders,
            pending_added_folders: Vec::new(),
            folder_flush_scheduled: false,
            open_docs: HashMap::new(),
            doc_revisions: HashMap::new(),
            next_req_id: 2,
            next_retry_token: 1,
            in_flight: HashMap::new(),
            retrying: HashMap::new(),
            syntax_cache: HashMap::new(),
            syntax_cache_order: VecDeque::new(),
            pending_raw: VecDeque::new(),
            pending_init: VecDeque::new(),
            pending_folder_ready: VecDeque::new(),
            last_activity,
            rss_bytes: 0,
        }
    }

    #[test]
    fn workspace_folder_aliases_use_registration_time_roots() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let primary = tmp.path().canonicalize().unwrap();
        let extra = primary.join("other");
        let member = extra.join("one");
        fs::create_dir_all(&member).unwrap();
        fs::write(extra.join("Cargo.toml"), "[workspace]").unwrap();
        fs::write(member.join("Cargo.toml"), "[package]").unwrap();
        let link = primary.join("member link");
        symlink(&member, &link).unwrap();

        let mut folders = ExtraFolders::default();
        let aliases = [
            json!({"uri":path_to_uri(&member)}),
            json!({"uri":path_to_uri(&link)}),
        ];
        let pinned = json!({"uri":path_to_uri(&primary)});
        folders.update(&primary, &[], &aliases);
        assert_eq!(folders.roots.len(), 1);
        assert!(folders.roots.contains_key(&extra));
        folders.update(&primary, &aliases[..1], std::slice::from_ref(&pinned));
        assert_eq!(folders.roots.len(), 1);
        assert!(folders.roots.contains_key(&extra));

        fs::remove_file(&link).unwrap();
        symlink(&primary, &link).unwrap();
        folders.update(&primary, &aliases[1..], &[]);
        assert!(folders.roots.is_empty());
        fs::remove_file(&link).unwrap();
        symlink(&member, &link).unwrap();
        folders.update(&primary, &[pinned], &aliases[1..]);
        assert!(folders.roots.contains_key(&extra));
        fs::remove_file(&link).unwrap();
        folders.update(&primary, &aliases[1..], &[]);
        assert!(folders.roots.is_empty());
    }

    #[test]
    fn workspace_folder_batches_and_idle_cleanup_check_live_owners() {
        let (mut daemon, key) = test_daemon();
        let primary = Path::new("/repo/wt1");
        let mut backend = make_backend(1, key.clone(), &["/repo/wt1"], Instant::now());
        let (tx, rx) = mpsc::channel();
        backend.tx = tx;
        // Drain manually, independently of the coalescing timer.
        backend.ready = false;
        daemon.backends.insert(1, backend);
        let _peers = [1, 2].map(|cid| {
            let (stream, peer) = UnixStream::pair().unwrap();
            daemon.on_new_client(
                0,
                primary.to_owned(),
                ClientEnvOverrides::default(),
                false,
                stream,
            );
            let c = daemon.clients.get_mut(&cid).unwrap();
            c.workspace_root = Some(primary.to_owned());
            c.workspace_uri = Some(path_to_uri(primary));
            c.backend_key = Some(key.clone());
            c.backend_id = Some(1);
            c.active = true;
            peer
        });
        let tmp = tempfile::tempdir().unwrap();
        let extra = tmp.path().canonicalize().unwrap();
        fs::write(extra.join("Cargo.toml"), "[workspace]").unwrap();
        let uri = path_to_uri(&extra);
        let event = |action: &str| {
            let mut msg = json!({"method":"workspace/didChangeWorkspaceFolders",
                "params":{"event":{"added":[],"removed":[]}}});
            msg["params"]["event"][action] = json!([{"uri":uri}]);
            msg
        };
        let next_event = || {
            let frame = rx.try_recv().unwrap();
            read_lsp_message(&mut frame.as_slice()).unwrap().unwrap()["params"]["event"].clone()
        };

        daemon.on_client_message(1, event("added"));
        assert!(!daemon.backends[&1].can_query(primary, true));
        daemon.on_client_message(1, event("removed"));
        daemon.backends.get_mut(&1).unwrap().ready = true;
        daemon.flush_added_folders(1);
        assert!(!daemon.backends[&1].loaded_folders.contains_key(&extra));
        assert!(daemon.backends[&1].can_query(primary, true));
        assert!(rx.try_recv().is_err());

        daemon.backends.get_mut(&1).unwrap().ready = false;
        daemon.on_client_message(1, event("added"));
        daemon.on_client_message(2, event("added"));
        daemon.on_client_message(1, event("removed"));
        daemon.backends.get_mut(&1).unwrap().ready = true;
        daemon.flush_added_folders(1);
        assert_eq!(next_event()["added"][0]["uri"], uri);
        let age = |daemon: &mut Daemon| {
            let folder = daemon
                .backends
                .get_mut(&1)
                .unwrap()
                .loaded_folders
                .get_mut(&extra)
                .unwrap();
            folder.last_active = Instant::now() - ORPHAN_BACKEND_GRACE - Duration::from_secs(1);
        };
        age(&mut daemon);
        daemon.on_tick();
        assert!(daemon.backends[&1].loaded_folders.contains_key(&extra));
        daemon.on_client_message(2, event("removed"));
        daemon.on_tick();
        assert!(rx.try_recv().is_err());
        age(&mut daemon);
        daemon.on_tick();
        assert_eq!(next_event()["removed"][0]["uri"], uri);
        assert!(!daemon.backends[&1].loaded_folders.contains_key(&extra));
        assert!(daemon.backends[&1].loaded_folders.contains_key(primary));

        // A hibernated client keeps its registrations, but a removal on
        // wake must take effect before it can enqueue the old root again.
        daemon.backends.get_mut(&1).unwrap().ready = false;
        daemon.on_client_message(1, event("added"));
        daemon.detach_client_from_backend(1, true);
        daemon.backends.get_mut(&1).unwrap().ready = true;
        daemon.flush_added_folders(1);
        assert!(daemon.clients[&1].owns_folder(&extra));
        assert!(!daemon.backends[&1].loaded_folders.contains_key(&extra));
        daemon.on_client_message(1, event("removed"));
        assert!(daemon.clients[&1].active);
        assert!(!daemon.clients[&1].owns_folder(&extra));
        assert!(daemon.backends[&1].pending_added_folders.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn backend_sharding_caps_worktrees_and_cli_unifies_check_on_save() {
        let (mut daemon, key_editor) = test_daemon();
        let key_cli = BackendKey {
            settings_hash: [2u8; 32],
            ..key_editor.clone()
        };
        let now = Instant::now();
        daemon
            .backends
            .insert(1, make_backend(1, key_editor.clone(), &["/repo/wt1"], now));
        daemon.backend_by_key.insert(key_editor.clone(), 1);

        // CLI with different settings_hash (e.g. checkOnSave=false) MUST attach
        // to the existing editor backend instead of spawning a duplicate.
        assert_eq!(
            daemon.find_compatible_backend(&key_cli, Path::new("/repo/wt1"), true, 2),
            Some(1)
        );
        assert_eq!(
            daemon.find_compatible_backend(&key_cli, Path::new("/repo/wt2"), true, 2),
            Some(1)
        );

        // Add a second worktree to shard 0 -> now at max_worktrees=2.
        daemon.backends.get_mut(&1).unwrap().loaded_folders.insert(
            PathBuf::from("/repo/wt2"),
            FolderState {
                uri: "file:///repo/wt2".into(),
                added_at: now,
                registration: Registration::Added,
                saw_busy: false,
                ready: true,
                last_active: now,
            },
        );
        // Existing worktrees still route to shard 0.
        assert_eq!(
            daemon.find_compatible_backend(&key_editor, Path::new("/repo/wt2"), false, 2),
            Some(1)
        );
        // A 3rd distinct worktree returns None -> triggers spawning shard 1.
        assert_eq!(
            daemon.find_compatible_backend(&key_editor, Path::new("/repo/wt3"), false, 2),
            None
        );
        assert_eq!(daemon.next_free_shard(&key_editor), 1);

        // Fair-share eviction: when repo A holds 2 shards and repo B holds 1
        // older sole shard, eviction reclaims repo A's surplus shard first so
        // repo A cannot starve repo B out of the daemon.
        let replaced = BackendKey {
            caps_path: PathBuf::from("caps-new-version.json"),
            ..key_editor.clone()
        };
        assert!(
            daemon
                .find_compatible_backend(&replaced, Path::new("/repo"), true, 0)
                .is_none()
        );
        let key_editor_s1 = BackendKey {
            shard: 1,
            ..key_editor.clone()
        };
        let key_other_repo = BackendKey {
            group: PathBuf::from("/other-repo/.git"),
            shard: 0,
            ..key_editor.clone()
        };
        daemon.backends.insert(
            2,
            make_backend(
                2,
                key_editor_s1.clone(),
                &["/repo/wt3"],
                now + Duration::from_secs(10),
            ),
        );
        daemon.backend_by_key.insert(key_editor_s1, 2);
        daemon.backends.insert(
            3,
            make_backend(
                3,
                key_other_repo.clone(),
                &["/other-repo"],
                now.checked_sub(Duration::from_secs(60)).unwrap_or(now),
            ),
        );
        daemon.backend_by_key.insert(key_other_repo, 3);
        // Repo A's older surplus shard (bid 1) is evicted before repo B's sole shard (bid 3).
        assert_eq!(daemon.pick_eviction_victim(), Some(1));
    }

    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn usize(&mut self, bound: usize) -> usize {
            if bound == 0 {
                0
            } else {
                (self.next() as usize) % bound
            }
        }
    }

    /// Reader that delivers at most `step` bytes per `read` to torture chunk boundaries.
    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        step: usize,
    }
    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rem = self.data.len().saturating_sub(self.pos);
            let n = rem.min(self.step).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn fuzz_lsp_framing_parser() {
        let mut rng = Rng::new(0xC0FF_EE12_3456_789A);

        // 1. Round-trip 500 randomized valid JSON-RPC objects across tiny chunk sizes.
        for i in 0..500u64 {
            let msg = json!({
                "jsonrpc": "2.0",
                "id": if i % 3 == 0 { json!(format!("str-{i}")) } else { json!(i) },
                "method": "textDocument/hover",
                "params": {
                    "text": format!("🦀 unicode {} {}", "x".repeat(rng.usize(256)), i),
                    "n": rng.next()
                }
            });
            let mut wire = encode_lsp_message(&msg);
            if i % 2 == 0 {
                // Inject extra benign header before Content-Length.
                let mut prefixed =
                    b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n".to_vec();
                prefixed.extend_from_slice(&wire);
                wire = prefixed;
            }
            let step = [1, 2, 3, 7, 19, 64][rng.usize(6)];
            let mut r = BufReader::with_capacity(
                step.max(1),
                ChunkedReader {
                    data: &wire,
                    pos: 0,
                    step,
                },
            );
            let parsed = read_lsp_message(&mut r).unwrap().unwrap();
            assert_eq!(parsed, msg);
            assert!(read_lsp_message(&mut r).unwrap().is_none());
        }

        // 2. Adversarial header & payload rejection (must never panic or OOM).
        let bad_cases: Vec<Vec<u8>> = vec![
            // Header flood (> MAX_LSP_HEADERS)
            format!(
                "{}Content-Length: 2\r\n\r\n{{}}",
                "X-Pad: a\r\n".repeat(MAX_LSP_HEADERS + 2)
            )
            .into_bytes(),
            // Overlong single header line (> MAX_LSP_HEADER_LINE)
            format!("X-Huge: {}\r\n\r\n", "A".repeat(MAX_LSP_HEADER_LINE + 64)).into_bytes(),
            // Huge Content-Length exceeding MAX_LSP_MESSAGE
            format!("Content-Length: {}\r\n\r\n{{}}", MAX_LSP_MESSAGE + 1).into_bytes(),
            // Signed / non-digit Content-Length
            b"Content-Length: +2\r\n\r\n{}".to_vec(),
            b"Content-Length: -1\r\n\r\n{}".to_vec(),
            b"Content-Length: abc\r\n\r\n{}".to_vec(),
            // Missing Content-Length
            b"Content-Type: text/plain\r\n\r\n{}".to_vec(),
            // Truncated header
            b"Content-Length: 2\r\n".to_vec(),
            // Truncated body
            b"Content-Length: 10\r\n\r\n{}".to_vec(),
            // Invalid UTF-8 in header
            vec![b'X', b':', 0xFF, b'\r', b'\n', b'\r', b'\n'],
            // Valid JSON but NOT a JSON-RPC object
            b"Content-Length: 4\r\n\r\nnull".to_vec(),
            b"Content-Length: 3\r\n\r\n123".to_vec(),
            b"Content-Length: 7\r\n\r\n[1,2,3]".to_vec(),
            b"Content-Length: 4\r\n\r\n\"hi\"".to_vec(),
        ];
        for case in bad_cases {
            let mut r = BufReader::new(case.as_slice());
            assert!(
                read_lsp_message(&mut r).is_err(),
                "expected error for {:?}",
                String::from_utf8_lossy(&case[..case.len().min(80)])
            );
        }

        // 3. Pure random byte fuzzing (1,000 arbitrary buffers must never panic).
        for _ in 0..1000 {
            let len = rng.usize(256);
            let mut raw = vec![0u8; len];
            for b in &mut raw {
                *b = (rng.next() & 0xFF) as u8;
            }
            let mut r = BufReader::new(raw.as_slice());
            let _ = read_lsp_message(&mut r);
        }
    }

    #[test]
    fn fuzz_lsp_utf16_content_changes_against_oracle() {
        // Independent UTF-16 oracle: splits on `\n`, strips optional trailing `\r`
        // for column indexing, replaces in UTF-16 code units, re-encodes UTF-8.
        fn oracle_pos(text: &str, target_line: usize, target_u16: usize) -> usize {
            let lines: Vec<&str> = text.split_inclusive('\n').collect();
            if target_line >= lines.len() {
                return text.len();
            }
            let prefix: usize = lines[..target_line].iter().map(|s| s.len()).sum();
            let raw = lines[target_line];
            let body = raw
                .strip_suffix('\n')
                .unwrap_or(raw)
                .strip_suffix('\r')
                .unwrap_or(raw.strip_suffix('\n').unwrap_or(raw));
            let mut u16_acc = 0usize;
            for (bidx, ch) in body.char_indices() {
                if u16_acc >= target_u16 {
                    return prefix + bidx;
                }
                u16_acc += ch.len_utf16();
            }
            prefix + body.len()
        }

        let atoms = [
            "a",
            "fn ",
            "let x = 1;",
            "é",
            "λ",
            "中",
            "—",
            "🦀",
            "𝄞",
            "👨‍👩‍👧",
            "\n",
            "\r\n",
            "",
        ];
        let mut rng = Rng::new(0xBAD5_EED0_CAFE_BABE);

        for _ in 0..600 {
            let mut doc = String::new();
            let n_atoms = rng.usize(18);
            for _ in 0..n_atoms {
                doc.push_str(atoms[rng.usize(atoms.len())]);
            }
            let mut oracle = doc.clone();

            let n_edits = 1 + rng.usize(10);
            for _ in 0..n_edits {
                let mode = rng.usize(10);
                let mut repl = String::new();
                for _ in 0..rng.usize(4) {
                    repl.push_str(atoms[rng.usize(atoms.len())]);
                }
                if mode == 0 {
                    // Full document replacement.
                    let change = vec![json!({ "text": repl })];
                    apply_content_changes(&mut doc, &change);
                    oracle = repl;
                } else {
                    let line_count = doc.split_inclusive('\n').count() + 2;
                    let sl = rng.usize(line_count);
                    let el = rng.usize(line_count);
                    let sc = rng.usize(24);
                    let ec = rng.usize(24);
                    let change = vec![json!({
                        "range": {
                            "start": { "line": sl, "character": sc },
                            "end": { "line": el, "character": ec }
                        },
                        "text": repl
                    })];
                    apply_content_changes(&mut doc, &change);
                    let s = oracle_pos(&oracle, sl, sc);
                    let e = oracle_pos(&oracle, el, ec).max(s);
                    oracle.replace_range(s..e, &repl);
                }
                assert_eq!(doc, oracle);
            }
        }
    }

    #[test]
    fn fuzz_uri_round_trip_and_workspace_filtering() {
        let segs = [
            "home",
            "ben",
            "my repo",
            "wt#1",
            "a%20b",
            "c?d=e",
            "日本語",
            "🦀rust",
            "foo+bar",
            "sub-dir_2.0~x",
        ];
        let mut rng = Rng::new(0x1337_BEEF_9876_5432);

        for _ in 0..500 {
            let depth = 1 + rng.usize(5);
            let mut p = PathBuf::from("/");
            for _ in 0..depth {
                p.push(segs[rng.usize(segs.len())]);
            }
            let uri = path_to_uri(&p);
            assert_eq!(uri_to_path(&uri).as_deref(), Some(p.as_path()), "uri={uri}");
            assert!(uri_in_root(&uri, &uri));

            let child = p.join("src/lib.rs");
            let child_uri = path_to_uri(&child);
            assert!(uri_in_root(&child_uri, &uri));
            assert!(uri_in_root(&child_uri, &format!("{uri}/")));
            // Lowercase percent-encoding must still match uppercase root URI.
            let lower_child = child_uri.to_ascii_lowercase();
            if !child
                .to_string_lossy()
                .chars()
                .any(|c| c.is_ascii_uppercase())
            {
                assert!(uri_in_root(&lower_child, &uri), "{lower_child} vs {uri}");
            }
            // localhost authority form must also match.
            let localhost_child = child_uri.replacen("file:///", "file://localhost/", 1);
            assert!(uri_in_root(&localhost_child, &uri));

            // Sibling prefix trap must NEVER match.
            let mut sib_os = p.into_os_string();
            sib_os.push("-other");
            let sib_uri = path_to_uri(&PathBuf::from(sib_os).join("src/lib.rs"));
            assert!(!uri_in_root(&sib_uri, &uri), "{sib_uri} vs {uri}");
        }

        // Malformed / edge URIs must never panic.
        for bad in [
            "",
            "http://example.com/a",
            "file://relative",
            "file:///a%2",
            "file:///a%ZZb",
            "file:///a%🦀",
            "file:///",
            "file://localhost/tmp/x",
        ] {
            let _ = uri_to_path(bad);
            let _ = uri_in_root(bad, "file:///tmp");
            let _ = uri_in_root("file:///tmp/a", bad);
        }

        // Filter stress test across all supported methods + arbitrary JSON shapes.
        let others = vec!["file:///wt/sib%201".to_owned(), "file:///wt/b".to_owned()];
        let mut rename = json!({
            "changes": {
                "file:///wt/a/src/lib.rs": [],
                "file:///wt/sib%201/src/lib.rs": [],
                "file:///wt/b/src/lib.rs": [],
                "file:///wt/b2/src/lib.rs": []
            },
            "documentChanges": [
                { "textDocument": { "uri": "file:///wt/a/src/lib.rs" }, "edits": [] },
                { "textDocument": { "uri": "file:///wt/b/src/lib.rs" }, "edits": [] },
                { "kind": "rename", "oldUri": "file:///wt/sib%201/old.rs", "newUri": "file:///wt/sib%201/new.rs" }
            ]
        });
        filter_response_for_workspace("textDocument/rename", &mut rename, &others);
        let ch = rename["changes"].as_object().unwrap();
        assert_eq!(ch.len(), 2);
        assert!(ch.contains_key("file:///wt/a/src/lib.rs"));
        assert!(ch.contains_key("file:///wt/b2/src/lib.rs"));
        assert_eq!(rename["documentChanges"].as_array().unwrap().len(), 1);

        for method in [
            "workspace/symbol",
            "textDocument/references",
            "textDocument/definition",
            "callHierarchy/incomingCalls",
            "callHierarchy/outgoingCalls",
            "typeHierarchy/subtypes",
            "textDocument/rename",
        ] {
            for shape in [Value::Null, json!(42), json!("x"), json!([]), json!({})] {
                let mut v = shape;
                filter_response_for_workspace(method, &mut v, &others);
            }
        }
    }

    #[test]
    fn shim_help_flags_succeed_without_touching_filesystem() {
        for args in [
            vec!["--help"],
            vec!["-h"],
            vec!["help"],
            vec!["install", "--help"],
            vec!["uninstall", "-h"],
            vec!["status", "--help"],
        ] {
            let os: Vec<OsString> = args.into_iter().map(OsString::from).collect();
            assert_eq!(cmd_shim(&os).unwrap(), 0, "args: {os:?}");
        }
        let bad = vec![OsString::from("bogus")];
        assert!(cmd_shim(&bad).is_err());
    }
}
