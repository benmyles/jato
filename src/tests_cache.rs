//! Parallel workspace tests and opt-in reuse of passing runs.
//!
//! When Cargo dispatches test binaries, it invokes `jato __test` as the
//! target runner, passing Cargo's environment,
//! working directory, binary path, and arguments. Tests run live by default.
//! With `JATO_CACHE_TESTS=1`, the caller declares that successful, effect-free
//! runs are repeatable given those inputs and the files, directory entries,
//! links and subprocesses observed during execution. Only such passing runs
//! can be replayed. Both modes support parallel workspace tests.
use crate::cas::Store;
use crate::command::{
    self, decode_detail, encode_detail, exit_code, field, harmless_socket, log, own_environment,
    umask,
};
use crate::manifest::{Env, Here, Input, Manifest, Place, State, path_dirs, which};
use crate::observe::{self, Kind, Report, Stamp};
use crate::roots::{self, Roots};
use crate::scan::Digest;
use crate::test_output::Printed;
use crate::wire::{self, Reader, Writer};
use anyhow::{Context, Result};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

use crate::command::TEST_EPOCH;
const TEST_STEM_BACKOFF_DEFAULT_SECS: u64 = 86_400;
const DONE: u8 = 0;
const DECLINE: u8 = 1;
const QUEUED: u8 = 2;
const RUN_SYNC: u8 = 3;

fn os(bytes: &[u8]) -> OsString {
    OsString::from_vec(bytes.to_vec())
}

fn address(name: &OsStr) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name.as_bytes())
}

/// Detect the target triple for `cargo test`: `--target`, `CARGO_BUILD_TARGET`,
/// or the host triple from `cargo -vV`.
fn target_triple(args: &[OsString]) -> Option<String> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut i = 0;
    let mut toolchain: Option<&OsStr> = None;
    while i < end {
        let a = args[i].to_str();
        match a {
            Some(s) if s.starts_with('+') && toolchain.is_none() => toolchain = Some(&args[i]),
            Some("--target") if i + 1 < end => {
                return args[i + 1].to_str().map(str::to_owned);
            }
            Some(s) if s.starts_with("--target=") => {
                return Some(s["--target=".len()..].to_owned());
            }
            _ => (),
        }
        i += 1;
    }
    if let Ok(target) = env::var("CARGO_BUILD_TARGET")
        && !target.trim().is_empty()
    {
        return Some(target.trim().to_owned());
    }
    if let Some(tc) = toolchain {
        return cargo_host_triple(Some(tc));
    }
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| cargo_host_triple(None)).clone()
}

fn cargo_host_triple(toolchain: Option<&OsStr>) -> Option<String> {
    cargo_says(toolchain, "-vV")?
        .lines()
        .find_map(|line| line.strip_prefix("host:"))
        .map(|s| s.trim().to_owned())
}

/// What the Cargo that would run here says of itself.
pub(crate) fn cargo_says(toolchain: Option<&OsStr>, asked: &str) -> Option<String> {
    let (cargo, unset_cargo) = crate::cargo_program().ok()?;
    let mut cmd = Command::new(cargo);
    if unset_cargo {
        cmd.env_remove("CARGO");
    }
    if let Some(tc) = toolchain {
        cmd.arg(tc);
    }
    let out = cmd
        .arg(asked)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn runner_env_name(triple: &str) -> String {
    let norm: String = triple
        .chars()
        .map(|c| {
            if c == '-' || c == '.' {
                '_'
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect();
    format!("CARGO_TARGET_{norm}_RUNNER")
}

/// Only step around a known cache launcher. An array already separates
/// arguments, so its first element may be a path containing spaces.
fn is_launcher_runner(program: &str) -> bool {
    Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| crate::LAUNCHERS.contains(&name))
}

fn config_needs_cargo_runner(text: &str, triple: Option<&str>) -> bool {
    // TOML keys can be quoted, dotted, or escaped. Let Cargo resolve
    // includes and ambiguous configurations before attempting any replay.
    if !text.contains("target") && !text.contains("include") && !text.contains('\\') {
        return false;
    }
    let Ok(config) = text.parse::<toml::Table>() else {
        return true;
    };
    // A configured build target can override the inferred host triple.
    if config.contains_key("include") || config.get("build").and_then(|v| v.get("target")).is_some()
    {
        return true;
    }
    let Some(targets) = config.get("target").and_then(toml::Value::as_table) else {
        return false;
    };
    targets.iter().any(|(name, settings)| {
        if triple.is_some_and(|triple| name != triple) && !name.starts_with("cfg(") {
            return false;
        }
        let Some(runner) = settings.get("runner") else {
            return false;
        };
        let program = match runner {
            toml::Value::String(s) => s.split_whitespace().next(),
            toml::Value::Array(args) => args.first().and_then(toml::Value::as_str),
            _ => None,
        };
        !program.is_some_and(is_launcher_runner)
    })
}

fn custom_runner_in_dir(dir: &Path, triple: Option<&str>) -> bool {
    match crate::read_cargo_config(dir) {
        Ok(Some((_, text))) => config_needs_cargo_runner(&text, triple),
        Ok(None) => false,
        Err(_) => true,
    }
}

fn has_custom_runner(args: &[OsString], triple: &str, runner_var: &str, cwd: &Path) -> bool {
    let mut args = args.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        let value = if arg == "--config" {
            args.next().and_then(|a| a.to_str())
        } else if let Some(rest) = arg.as_bytes().strip_prefix(b"--config=") {
            std::str::from_utf8(rest).ok()
        } else {
            continue;
        };
        let Some(value) = value else { return true };
        // Keep external configuration files with Cargo. Reading a named
        // pipe here could consume the only copy of its configuration.
        if !value.contains('=')
            || cwd.join(value).is_file()
            || config_needs_cargo_runner(value, Some(triple))
        {
            return true;
        }
    }
    if let Some(val) = env::var_os(runner_var) {
        return !val
            .to_str()
            .and_then(|s| s.split_whitespace().next())
            .is_some_and(is_launcher_runner);
    }
    crate::cargo_config_dirs(cwd).any(|dir| custom_runner_in_dir(&dir, Some(triple)))
}

/// True if test arguments after `--` include `--list` (enumeration only).
fn has_list_flag(args: &[OsString]) -> bool {
    let Some(dash) = args.iter().position(|a| a == "--") else {
        return false;
    };
    args[dash + 1..].iter().any(|a| a == "--list")
}

/// Per-project test concurrency settings read from `Cargo.toml`
/// (`[workspace.metadata.jato]` or `[package.metadata.jato]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProjectTestConfig {
    /// Maximum test binaries to run at once (`0` or `1` runs one at a time).
    parallel_tests: Option<usize>,
    /// Default `RUST_TEST_THREADS` per test binary (`0` leaves libtest's default).
    test_threads: Option<usize>,
}

impl ProjectTestConfig {
    fn or(self, fallback: Self) -> Self {
        Self {
            parallel_tests: self.parallel_tests.or(fallback.parallel_tests),
            test_threads: self.test_threads.or(fallback.test_threads),
        }
    }
}

/// Effective concurrency settings for a `jato test` invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TestConcurrency {
    /// `Some(n)` (`n >= 2`) runs up to `n` test binaries concurrently;
    /// `None` runs test binaries synchronously one at a time.
    parallel_workers: Option<usize>,
    rust_test_threads: TestThreads,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestThreads {
    Inherit,
    Set(usize),
    /// Used only in a pool worker and only if Cargo supplied no value.
    ParallelDefault(usize),
}

const MAX_EXPLICIT_PARALLEL_TESTS: usize = 64;

/// Locate an explicit `--manifest-path` (if passed) and the starting directory
/// for Cargo manifest discovery (honoring `-C` and `--manifest-path`).
fn manifest_location(args: &[OsString], cwd: &Path) -> (Option<PathBuf>, PathBuf) {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut base = cwd.to_path_buf();
    let mut manifest = None;
    let mut i = 0;
    while i < end {
        match args[i].to_str() {
            Some("-C") if i + 1 < end => {
                base = base.join(&args[i + 1]);
                i += 2;
                continue;
            }
            Some("--manifest-path") if i + 1 < end => {
                manifest = Some(base.join(&args[i + 1]));
                i += 2;
                continue;
            }
            Some(s) if s.starts_with("--manifest-path=") => {
                manifest = Some(base.join(&s["--manifest-path=".len()..]));
            }
            _ => (),
        }
        i += 1;
    }
    let start_dir = manifest
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or(base);
    let start_dir = fs::canonicalize(&start_dir).unwrap_or(start_dir);
    (manifest, start_dir)
}

/// Read the same TOML key forms as Cargo, including quoted keys that
/// contain literal dots. Those must never turn into nested settings.
fn parse_manifest_test_config(text: &str) -> (ProjectTestConfig, ProjectTestConfig) {
    if !text.contains("jato") && !text.contains('\\') {
        return Default::default();
    }
    let Ok(manifest) = text.parse::<toml::Table>() else {
        return Default::default();
    };
    let read = |section: &str| {
        let mut config = ProjectTestConfig::default();
        let Some(settings) = manifest
            .get(section)
            .and_then(|v| v.get("metadata"))
            .and_then(|v| v.get("jato"))
            .and_then(toml::Value::as_table)
        else {
            return config;
        };
        for (key, value) in settings {
            let slot = match key.as_str() {
                "parallel-tests" | "parallel_tests" => {
                    if value.as_bool() == Some(false) {
                        config.parallel_tests = Some(0);
                        continue;
                    }
                    &mut config.parallel_tests
                }
                "test-threads" | "test_threads" => &mut config.test_threads,
                _ => continue,
            };
            if let Some(n) = value.as_integer().and_then(|n| usize::try_from(n).ok()) {
                *slot = Some(n);
            } else {
                eprintln!(
                    "jato: ignoring invalid {section}.metadata.jato.{key} (expected a non-negative integer)"
                );
            }
        }
        config
    };
    (read("workspace"), read("package"))
}

/// Load project test concurrency configuration from the targeted package and
/// enclosing workspace `Cargo.toml`.
///
/// Precedence: member `[package.metadata.jato]` > workspace
/// `[workspace.metadata.jato]` > workspace `[package.metadata.jato]`.
fn load_project_test_config(args: &[OsString], cwd: &Path) -> ProjectTestConfig {
    let (explicit_manifest, start_dir) = manifest_location(args, cwd);
    let nearest_manifest = explicit_manifest.filter(|p| p.is_file()).or_else(|| {
        start_dir
            .ancestors()
            .map(|dir| dir.join("Cargo.toml"))
            .find(|p| p.is_file())
    });
    let workspace_manifest = roots::workspace_above(&start_dir).map(|dir| dir.join("Cargo.toml"));

    let mut member_cfg = ProjectTestConfig::default();
    let mut workspace_cfg = ProjectTestConfig::default();

    let same_file = |a: &Path, b: &Path| {
        a == b
            || fs::canonicalize(a)
                .ok()
                .zip(fs::canonicalize(b).ok())
                .is_some_and(|(ca, cb)| ca == cb)
    };

    if let Some(ws_path) = workspace_manifest.as_deref()
        && let Ok(text) = fs::read_to_string(ws_path)
    {
        let (ws, pkg) = parse_manifest_test_config(&text);
        workspace_cfg = ws.or(pkg);
    }

    if let Some(pkg_path) = nearest_manifest.as_deref()
        && workspace_manifest
            .as_deref()
            .is_none_or(|ws_path| !same_file(pkg_path, ws_path))
        && let Ok(text) = fs::read_to_string(pkg_path)
    {
        let (ws, pkg) = parse_manifest_test_config(&text);
        member_cfg = pkg.or(ws);
    }

    member_cfg.or(workspace_cfg)
}

fn parse_env_usize(name: &str, raw: Option<&OsStr>) -> Option<usize> {
    let raw = raw?;
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<usize>() {
        Ok(n) => Some(n),
        Err(_) => {
            eprintln!(
                "jato: ignoring invalid {name}={trimmed:?} (expected a non-negative integer)"
            );
            None
        }
    }
}

/// Inspect test-binary flags after `--` for streaming (`--nocapture`) and
/// explicit `--test-threads` settings.
fn cli_test_flags(args: &[OsString]) -> (bool, bool, bool) {
    let Some(dash) = args.iter().position(|a| a == "--") else {
        return (false, false, false);
    };
    let tail = &args[dash + 1..];
    let mut nocapture = false;
    let mut has_test_threads = false;
    let mut single_thread = false;
    for (i, arg) in tail.iter().enumerate() {
        let s = arg.to_str().unwrap_or_default();
        if s == "--nocapture" || s == "--no-capture" {
            nocapture = true;
        } else if let Some(val) = s.strip_prefix("--test-threads=") {
            has_test_threads = true;
            if val == "1" {
                single_thread = true;
            }
        } else if s == "--test-threads" {
            has_test_threads = true;
            if tail.get(i + 1).is_some_and(|v| v == "1") {
                single_thread = true;
            }
        }
    }
    (nocapture, has_test_threads, single_thread)
}

fn default_test_workers(available_cpus: usize) -> usize {
    let workers = crate::jobs::limit();
    if workers == 0 {
        available_cpus
    } else {
        workers
    }
    .clamp(1, 32)
}

/// Resolve effective parallel binary count and per-binary `RUST_TEST_THREADS`
/// from CLI args, environment variables, and `Cargo.toml` metadata.
fn resolve_test_concurrency(
    args: &[OsString],
    project: ProjectTestConfig,
    env_parallel: Option<&OsStr>,
    env_threads: Option<&OsStr>,
    env_rust_test_threads: Option<&OsStr>,
    default_workers: usize,
    available_cpus: usize,
) -> TestConcurrency {
    let (nocapture, cli_has_threads, cli_single_thread) = cli_test_flags(args);

    let parsed_env_parallel = parse_env_usize("JATO_PARALLEL_TESTS", env_parallel);
    let parallel_workers = if nocapture {
        None
    } else if let Some(n) = parsed_env_parallel {
        if n <= 1 {
            None
        } else {
            Some(n.min(MAX_EXPLICIT_PARALLEL_TESTS))
        }
    } else if cli_single_thread {
        None
    } else if let Some(cap) = project.parallel_tests {
        let w = default_workers.min(cap);
        (w > 1).then_some(w)
    } else {
        (default_workers > 1).then_some(default_workers)
    };

    let configured = parse_env_usize("JATO_TEST_THREADS", env_threads);
    let inherited = env_rust_test_threads.is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let rust_test_threads = match configured.or(project.test_threads) {
        _ if cli_has_threads || (configured.is_none() && inherited) => TestThreads::Inherit,
        Some(0) => TestThreads::Inherit,
        Some(n) => TestThreads::Set(n),
        None => parallel_workers.map_or(TestThreads::Inherit, |workers| {
            TestThreads::ParallelDefault((available_cpus / workers).max(1))
        }),
    };

    TestConcurrency {
        parallel_workers,
        rust_test_threads,
    }
}

// ---- test request, recipe, lookup, execution, recording -------------------

struct TestRequest {
    cwd: PathBuf,
    binary: PathBuf,
    args: Vec<OsString>,
    env: Env,
}

// Only Jato's private dispatch fields disappear before the test starts.
// The caller's other JATO_ variables can be read without a file access.
pub(crate) fn dispatch_field(name: &[u8]) -> bool {
    matches!(
        name,
        b"JATO_TEST_SESSION" | b"JATO_TEST_PARALLEL" | b"JATO_WHY_RUN" | b"JATO_BUILD_GROUP"
    )
}

impl TestRequest {
    // Use the same sequence for hashing and exec. Even a session identifier
    // can change the outcome without an observable file access.
    fn environment<'a>(
        &'a self,
        runner_var: &'a str,
    ) -> impl Iterator<Item = (&'a OsString, &'a OsString)> {
        self.env.iter().filter(move |(name, _)| {
            !dispatch_field(name.as_bytes()) && name.as_os_str() != runner_var
        })
    }
}

// own_environment removes the loader entries used to watch a build and
// normalizes their separators. The test runner and the direct launcher
// run outside that observer. Keep even an empty caller value distinct
// from an absent variable, as Cargo does when launching a test.
fn keep_test_preload(vars: &mut Env) {
    if let Some(value) = env::var_os("LD_PRELOAD") {
        vars.insert("LD_PRELOAD".into(), value);
    }
}

fn test_roots(req: &TestRequest) -> Roots {
    let named = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
        .iter()
        .find_map(|name| req.env.get(OsStr::new(name)))
        .map(|path| req.cwd.join(path));
    let manifest_dir = req
        .env
        .get(OsStr::new("CARGO_MANIFEST_DIR"))
        .map(PathBuf::from);
    Roots::of_script(
        &req.cwd,
        manifest_dir.as_deref(),
        Some(&req.binary),
        named.as_deref(),
    )
}

fn test_recipe(
    req: &TestRequest,
    roots: &Roots,
    binary_digest: &Digest,
    runner_var: &str,
) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key(TEST_EPOCH);
    if let Some(identity) = roots.link_identity() {
        field(&mut hash, &identity);
    }
    hash.update(binary_digest);
    // A test can branch on its location or an environment string without
    // making a file access. Share portable executables, but key their
    // outcomes on the literal paths supplied to the process. Even when
    // the loader can find the same libraries, a test can examine the
    // literal search path, shell context or jobserver flags.
    field(&mut hash, req.cwd.as_os_str().as_bytes());
    field(&mut hash, req.binary.as_os_str().as_bytes());
    field(&mut hash, &(req.args.len() as u64).to_le_bytes());
    for arg in &req.args {
        field(&mut hash, arg.as_bytes());
    }
    field(&mut hash, b"environment");
    for (name, value) in req.environment(runner_var) {
        field(&mut hash, name.as_bytes());
        field(&mut hash, value.as_bytes());
    }
    field(&mut hash, &umask().to_le_bytes());
    *hash.finalize().as_bytes()
}

fn test_label(binary: &Path) -> String {
    let name = binary.file_name().and_then(OsStr::to_str).unwrap_or("test");
    format!("test:{name}")
}

/// Strip Cargo's `-<16-hex>` hash suffix from a test binary's filename so
/// structurally uncacheable binaries (such as Postgres-backed BDD suites) stay
/// backed off across edits and sibling worktrees.
fn test_binary_stem(binary: &Path) -> String {
    let name = binary.file_name().and_then(OsStr::to_str).unwrap_or("test");
    if let Some((prefix, hash)) = name.rsplit_once('-')
        && hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && !prefix.is_empty()
    {
        return prefix.to_owned();
    }
    name.to_owned()
}

/// A nonempty leading libtest filter scopes the observation backoff.
/// Empty filters match everything. Flag-led calls like `--nocapture`
/// and `--tags @visibility` keep the whole binary's backoff.
fn test_positional_filter(args: &[OsString]) -> Option<&OsStr> {
    let first = args.first()?;
    if first.is_empty() || first.as_bytes().starts_with(b"-") {
        None
    } else {
        Some(first.as_os_str())
    }
}

fn test_backoff_scope(req: &TestRequest, roots: &Roots) -> PathBuf {
    let base = roots.path(roots::WORK).unwrap_or(req.cwd.as_path());
    #[cfg(target_os = "linux")]
    if let Some(git_dir) = crate::ra::git_common_dir(base) {
        return git_dir;
    }
    fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf())
}

fn stem_backoff_key(scope: &Path, stem: &str, filter: Option<&OsStr>, limit: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("jato uncacheable test binary v1");
    field(&mut h, scope.as_os_str().as_bytes());
    field(&mut h, stem.as_bytes());
    match filter {
        Some(f) => {
            h.update(&[1]);
            field(&mut h, f.as_bytes());
        }
        None => {
            h.update(&[0]);
        }
    }
    h.update(&limit.to_le_bytes());
    *h.finalize().as_bytes()
}

fn test_stem_backoff_secs() -> u64 {
    env::var("JATO_TEST_BACKOFF")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(TEST_STEM_BACKOFF_DEFAULT_SECS)
}

/// A test can depend on time, randomness or other unobserved state. Only
/// the caller can opt in to replay. Cargo's [env] still reaches the test.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum TestPolicy {
    Live = 0,
    Cache = 1,
    Forced = 2,
}

impl TestPolicy {
    fn caller() -> Self {
        match env::var_os("JATO_CACHE_TESTS")
            .as_deref()
            .map(OsStr::as_bytes)
        {
            Some(b"1") => Self::Cache,
            Some(b"0") => Self::Forced,
            _ => Self::Live,
        }
    }
}

/// Keep the literal names of abstract sockets with the verified output.
/// They live in the network namespace, outside the filesystem. A passing
/// run can still depend on each name being free. No table read is needed
/// for a test that did not bind an abstract socket.
fn test_detail(report: &Report, stdout: &[u8], stderr: &[u8]) -> Vec<u8> {
    let mut detail = encode_detail(0, stdout, stderr);
    let start = detail.len();
    for path in &report.bound_sockets {
        let name = path.as_os_str().as_bytes();
        if name.first() == Some(&0) {
            // sockaddr_un.sun_path has at most 108 bytes on Linux.
            detail.push(name.len() as u8);
            detail.extend_from_slice(name);
        }
    }
    detail.extend_from_slice(&((detail.len() - start) as u32).to_le_bytes());
    detail
}

fn passing_output(detail: &[u8]) -> Option<(&[u8], &[u8])> {
    let (data, size) = detail.split_last_chunk::<4>()?;
    let (result, mut sockets) =
        data.split_at_checked(data.len().checked_sub(u32::from_le_bytes(*size) as usize)?)?;
    let (code, stdout, stderr) = decode_detail(result)?;
    if code != 0 {
        return None;
    }
    if !sockets.is_empty() {
        let table = fs::read("/proc/net/unix").ok()?;
        for _ in 0..1024 {
            let Some((&length, rest)) = sockets.split_first() else {
                break;
            };
            let (name, remaining) = rest.split_at_checked(usize::from(length))?;
            if length > 108
                || observe::abstract_socket_in_proc_table(
                    Path::new(OsStr::from_bytes(name)),
                    &table,
                )
            {
                return None;
            }
            sockets = remaining;
        }
        if !sockets.is_empty() {
            return None;
        }
    }
    Some((stdout, stderr))
}

/// Look up a cached passing test run.
fn lookup_test(
    req: &TestRequest,
    roots: &Roots,
    recipe: &Digest,
    store: &mut Store,
) -> Result<Option<Output>> {
    if !crate::manifest::executable(&req.binary) {
        return Ok(None);
    }
    let path = path_dirs(&req.cwd, &req.env);
    for attempt in 0..2 {
        let mut forget = Vec::new();
        let mut matched = None;
        let mut mismatch = None;
        store.read(|store| {
            let candidates = store.candidates(recipe)?;
            if attempt == 0 && candidates.is_empty() {
                store.miss_reason(recipe, "test run");
                if let Some(ghost) = store.recipe_ghost(recipe) {
                    crate::why::event(
                        &test_label(&req.binary),
                        &format!("no matching result ({})", ghost.says()),
                    );
                }
            }
            let mut here = Here::new(roots, &req.env, &path, None, false);
            for candidate in &candidates {
                let stored = store.record(candidate).unwrap_or_default();
                let mut manifest = match Manifest::decode_candidate(&stored, recipe, &candidate.key)
                {
                    Ok(Some(m)) => m,
                    Ok(None) => continue,
                    Err(_) => {
                        forget.push(candidate.rejected(None));
                        continue;
                    }
                };
                if let Err(why) = manifest.holds(&mut here, store) {
                    mismatch.get_or_insert(why);
                    continue;
                }
                let mut damaged = false;
                let restored = store.restore(
                    candidate,
                    &mut manifest,
                    roots,
                    crate::cas::Placing::default(),
                    &mut damaged,
                )?;
                let Some(restored) = restored else {
                    if damaged {
                        forget.push(candidate.rejected(Some(manifest.detail)));
                    }
                    continue;
                };
                let Some((stdout, stderr)) = passing_output(&restored.detail) else {
                    continue;
                };
                let (Some(stdout), Some(stderr)) = (roots.unmark(stdout), roots.unmark(stderr))
                else {
                    continue;
                };
                store.count("test_hit", 1);
                store.count("saved_ms", restored.cost_ms);
                crate::why::event(&test_label(&req.binary), "reused a passing run");
                log(&test_label(&req.binary), "hit");
                matched = Some(Output {
                    status: ExitStatus::default(),
                    stdout: stdout.into_owned(),
                    stderr: stderr.into_owned(),
                });
                break;
            }
            Ok(())
        })?;
        for key in forget {
            store.forget(key);
        }
        if matched.is_none()
            && let Some(why) = mismatch
        {
            crate::why::event(
                &test_label(&req.binary),
                &format!("cached inputs changed: {why}"),
            );
            log(
                &test_label(&req.binary),
                format_args!("cached inputs changed: {why}"),
            );
        }
        if matched.is_some() || attempt > 0 || !store.has_remote() {
            return Ok(matched);
        }
        let mut here = Here::new(roots, &req.env, &path, None, false);
        if !store.pull_remote(recipe, &mut here, roots, false, "test run") {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Build a clean child `Command` for running the test binary directly,
/// stripping Jato's test session variables so nested Cargo calls inside tests
/// do not interfere with this session.
fn test_command(req: &TestRequest, runner_var: &str) -> Command {
    let mut cmd = Command::new(&req.binary);
    cmd.args(&req.args).current_dir(&req.cwd).env_clear();
    cmd.envs(req.environment(runner_var));
    cmd
}

// A test terminated by a signal has no exit code. Keep its actual
// status until we know whether we or Cargo are reporting the failure.
struct TestRun {
    status: ExitStatus,
    stdout: Printed,
    stderr: Printed,
    millis: u64,
}

impl From<Output> for TestRun {
    fn from(output: Output) -> Self {
        Self {
            status: output.status,
            stdout: output.stdout.into(),
            stderr: output.stderr.into(),
            millis: 0,
        }
    }
}

fn fail_fast(args: &[OsString]) -> bool {
    !args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--no-fail-fast")
}

/// Cargo propagates a failing harness's real exit code only in
/// fail-fast mode. A signal or a final list of failures returns 101.
fn test_status(status: ExitStatus, fail_fast: bool) -> i32 {
    if status.success() {
        0
    } else if fail_fast {
        status.code().unwrap_or(101)
    } else {
        101
    }
}

/// Cargo quotes individual arguments in a failing process diagnostic.
/// The executable itself is printed as a path, even if it contains spaces.
fn display_arg(value: &OsStr) -> std::borrow::Cow<'_, str> {
    let s = value.to_string_lossy();
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-_=,./".contains(&b))
    {
        return s;
    }
    let mut quoted = String::from("'");
    for c in s.chars() {
        match c {
            '\'' | '!' => {
                quoted.push_str("'\\");
                quoted.push(c);
                quoted.push('\'');
            }
            '\n' => quoted.push_str("\n  "),
            _ => quoted.push(c),
        }
    }
    quoted.push('\'');
    quoted.into()
}

fn signal_description(sig: i32) -> &'static str {
    match sig {
        libc::SIGHUP => ", SIGHUP: hangup",
        libc::SIGINT => ", SIGINT: terminal interrupt signal",
        libc::SIGQUIT => ", SIGQUIT: terminal quit signal",
        libc::SIGILL => ", SIGILL: illegal instruction",
        libc::SIGTRAP => ", SIGTRAP: trace/breakpoint trap",
        libc::SIGABRT => ", SIGABRT: process abort signal",
        libc::SIGBUS => ", SIGBUS: access to undefined memory",
        libc::SIGFPE => ", SIGFPE: erroneous arithmetic operation",
        libc::SIGKILL => ", SIGKILL: kill",
        libc::SIGSEGV => ", SIGSEGV: invalid memory reference",
        libc::SIGPIPE => ", SIGPIPE: write on a pipe with no one to read",
        libc::SIGALRM => ", SIGALRM: alarm clock",
        libc::SIGTERM => ", SIGTERM: termination signal",
        libc::SIGSYS => ", SIGSYS: bad system call",
        _ => "",
    }
}

/// Cargo 1.91 switched the harness hint to --no-capture and started
/// recognizing that spelling in the arguments. Ask only on an unusual
/// numeric exit from a known test harness, never on the normal launch path.
fn capture_hint(
    cargo_args: &[OsString],
    req: &TestRequest,
    status: ExitStatus,
    show: bool,
) -> Option<&'static str> {
    if !show
        || matches!(status.code(), None | Some(0 | 101))
        || req.args.iter().any(|arg| arg == "--nocapture")
    {
        return None;
    }
    let toolchain = cargo_args
        .first()
        .filter(|arg| arg.as_bytes().starts_with(b"+"));
    let details = cargo_says(toolchain.map(OsString::as_os_str), "-vV")?;
    let minor = details
        .lines()
        .find_map(|line| line.strip_prefix("release: 1."))?
        .split('.')
        .next()?
        .parse::<u32>()
        .ok()?;
    if minor < 91 {
        Some("--nocapture")
    } else if req.args.iter().any(|arg| arg == "--no-capture") {
        None
    } else {
        Some("--no-capture")
    }
}

/// Recreate the failure for the actual program we launched. This is
/// outside the test output and must never cause a second execution.
fn report_failure(
    rerun: Option<&str>,
    binary: &Path,
    args: &[OsString],
    status: ExitStatus,
    fail_fast: bool,
    hint: Option<&str>,
) -> io::Result<()> {
    let mut err = io::stderr().lock();
    if let Some(flags) = rerun {
        writeln!(err, "error: test failed, to rerun pass `{flags}`")?;
    } else {
        writeln!(err, "error: test failed ({})", binary.display())?;
    }
    if status.code() != Some(101) {
        write!(
            err,
            "\nCaused by:\n  process didn't exit successfully: `{}",
            binary.display()
        )?;
        for a in args {
            write!(err, " {}", display_arg(a))?;
        }
        if let Some(sig) = status.signal() {
            writeln!(err, "` (signal: {sig}{})", signal_description(sig))?;
        } else {
            writeln!(err, "` ({status})")?;
        }
    }
    if let Some(option) = hint {
        writeln!(
            err,
            "note: test exited abnormally; to see the full output pass {option} to the harness."
        )?;
    }
    if !fail_fast && let Some(flags) = rerun {
        writeln!(err, "error: 1 target failed:\n    `{flags}`")?;
    }
    Ok(())
}

fn execute(
    req: &TestRequest,
    observe_with: Option<(&Store, u64)>,
    runner_var: &str,
    stream: bool,
) -> Result<(TestRun, Option<Report>)> {
    let begun = Instant::now();
    let mut cmd = test_command(req, runner_var);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (child, session) = if let Some((store, limit)) = observe_with {
        let mut ignore = vec![store.dir.clone()];
        ignore.extend(crate::roots::own_jato_paths().iter().cloned());
        let config = observe::Config {
            roots: test_roots(req),
            test_event_limit: Some(limit),
            // Observe through the kernel. The notes library would add
            // LD_PRELOAD and a per-run socket identifier after hashing.
            fast: None,
            ignore,
            ..Default::default()
        };
        let (child, session) = observe::spawn(&mut cmd, config)?;
        (child, Some(session))
    } else {
        (cmd.spawn()?, None)
    };
    drop(cmd);
    let mut report = None;
    let captured = crate::test_output::capture(
        child,
        &test_label(&req.binary),
        stream,
        command::CAPTURE_LIMIT,
        || {
            report = session.map(observe::Session::finish);
        },
    )?;
    if captured.inherited
        && let Some(report) = &mut report
    {
        report.survivors = true;
    }
    let status = captured.status;
    Ok((
        TestRun {
            status,
            stdout: captured.stdout,
            stderr: captured.stderr,
            millis: begun.elapsed().as_millis() as u64,
        },
        report,
    ))
}

/// Record a passing, hermetic, side-effect-free test execution.
fn record_test(
    req: &TestRequest,
    roots: &Roots,
    recipe: &Digest,
    ran: &TestRun,
    report: &Report,
    store: &mut Store,
) -> Result<(), (&'static str, String)> {
    if let Some(why) = &report.incomplete {
        let counter = match why.as_str() {
            observe::TEST_LIMIT_REACHED => "test_event_limit",
            observe::TEST_PROC_SCAN => "test_process_table",
            _ => "test_incomplete",
        };
        return Err((counter, why.clone()));
    }
    if report.network {
        return Err(("test_network", "it used the network".into()));
    }
    if report.survivors {
        return Err(("test_survivor", "a child process outlived the test".into()));
    }
    if let Some((socket, caller)) = report.sockets.iter().find(|(s, _)| !harmless_socket(s)) {
        return Err((
            "test_socket",
            format!("`{caller}` talked to a service at {}", socket.display()),
        ));
    }
    if let Some(socket) = report
        .bound_sockets
        .iter()
        .find(|s| s.as_os_str().as_bytes().first() == Some(&0) && observe::abstract_socket_bound(s))
    {
        let name = String::from_utf8_lossy(&socket.as_os_str().as_bytes()[1..]);
        return Err((
            "test_socket",
            format!("abstract socket @{name} remained active after the test"),
        ));
    }
    let (Some(stdout), Some(stderr)) = (&ran.stdout.bytes, &ran.stderr.bytes) else {
        return Err((
            "test_output_limit",
            "it printed more than can be kept".into(),
        ));
    };
    let mut manifest = Manifest::default();
    let homes: Vec<PathBuf> = [roots::WORK, roots::TARGET]
        .iter()
        .filter_map(|root| roots.path(*root).map(Path::to_owned))
        // realpath walks to our own executable as well. Its ancestors
        // must not turn into workspace-relative prerequisites.
        .chain(crate::roots::own_jato_paths().iter().cloned())
        .collect();
    let leads_to = |path: &Path| {
        homes
            .iter()
            .any(|place| place != path && place.starts_with(path))
    };
    let inside_created_dir = |path: &Path| {
        path.ancestors().skip(1).any(|anc| {
            report
                .paths
                .get(anc)
                .is_some_and(|a| a.created && a.kind == Kind::Absent)
        })
    };
    let mut paths: Vec<_> = report.paths.iter().collect();
    paths.sort_by_key(|(path, _)| *path);
    for (path, access) in paths {
        // The test binary itself is already keyed by its content digest in `recipe`.
        if *path == req.binary {
            continue;
        }
        let now = fs::symlink_metadata(path);
        if access.written {
            // Temporary files created and removed before exit are harmless;
            // any file still on disk is a persistent side effect.
            if now.is_ok() {
                return Err((
                    "test_side_effect",
                    format!("it left {} on disk", path.display()),
                ));
            }
            if (access.kind != Kind::Absent
                || access.link.is_some()
                || access.updated && !access.created)
                && !inside_created_dir(path)
            {
                return Err((
                    "test_side_effect",
                    format!("it modified {}", path.display()),
                ));
            }
        }
        // Removing a temporary file can hide an earlier probe, failed
        // unlink or exclusive create without leaving anything on disk.
        if access.removed && (access.kind != Kind::Absent || access.link.is_some()) {
            if !inside_created_dir(path) {
                return Err(("test_side_effect", format!("it removed {}", path.display())));
            }
            continue;
        }
        if (access.written || access.created)
            && !access.tried_removal
            && !access.exclusive_create
            && !access.probed_before_creation()
        {
            continue;
        }
        if now.is_err() && inside_created_dir(path) {
            continue;
        }
        let passed = access.kind == Kind::Dir && access.listing.is_none() && access.link.is_none();
        if passed && leads_to(path) {
            continue;
        }
        let (root, rel) = roots.split(path);
        let state = match access.kind {
            Kind::Absent | Kind::Failed(_) if access.appeared || !access.same_miss(path, &now) => {
                return Err((
                    "test_input",
                    format!("{} appeared while it ran", path.display()),
                ));
            }
            Kind::Absent => State::Absent,
            Kind::Failed(cause) => State::Failed(cause),
            Kind::Dir => {
                let listed = access
                    .listing
                    .as_ref()
                    .map(|names| observe::listing_digest(names.clone()));
                State::directory(listed, access.mode)
            }
            Kind::File => {
                if path == Path::new("/etc/ld.so.cache") {
                    continue;
                }
                let Ok(meta) = fs::metadata(path) else {
                    return Err((
                        "test_input",
                        format!("{} went away while it ran", path.display()),
                    ));
                };
                let stamp = Stamp::of(&meta);
                if !access.still_holds(path, &meta, false) {
                    return Err((
                        "test_input",
                        format!("{} changed while it ran", path.display()),
                    ));
                }
                State::observed_file(store, path, stamp, roots, root, access)
                    .map_err(|e| ("test_input", format!("{}: {e}", path.display())))?
            }
            Kind::Other if access.read => {
                return Err((
                    "test_input",
                    format!("it read {}, not a file", path.display()),
                ));
            }
            Kind::Other => continue,
        };
        manifest.inputs.push(Input {
            root,
            path: rel.to_owned(),
            link: access
                .link
                .as_ref()
                .map(|target| roots.mark_os(target.as_os_str()).into_owned()),
            state,
        });
    }
    // Track symlinks along input paths.
    let mut walked: HashSet<PathBuf> = HashSet::new();
    let mut links = Vec::new();
    for input in &manifest.inputs {
        let Some(path) = roots.join(input.root, &input.path) else {
            continue;
        };
        for dir in path.ancestors().skip(1) {
            if dir.parent().is_none() || !walked.insert(dir.to_owned()) {
                break;
            }
            if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink())
                && let Ok(target) = fs::read_link(dir)
            {
                links.push((dir.to_owned(), target));
            }
        }
    }
    for (dir, target) in links {
        let (root, rel) = roots.split(&dir);
        if manifest
            .inputs
            .iter()
            .any(|i| i.root == root && i.path == rel)
        {
            continue;
        }
        manifest.inputs.push(Input {
            root,
            path: rel.to_owned(),
            link: Some(roots.mark_os(target.as_os_str()).into_owned()),
            state: State::directory_link(&dir),
        });
    }
    // Record PATH lookups.
    let path_list = path_dirs(&req.cwd, &req.env);
    let mut names = BTreeSet::new();
    for path in report.paths.keys() {
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name())
            && path_list.iter().any(|d| d == dir)
        {
            names.insert(name.to_owned());
        }
    }
    for name in names {
        let found: Option<Place> = which(&name, &path_list).map(|p| {
            let (root, rel) = roots.split(&p);
            (root, rel.to_owned())
        });
        manifest.which.push((name.as_bytes().to_vec(), found));
    }
    // The test recipe already includes the literal search path.
    manifest.loader_only = true;
    let lib_var = crate::manifest::LIBRARY_PATH;
    let lib_val = req
        .env
        .get(OsStr::from_bytes(lib_var))
        .map(|v| roots.mark_os(v).into_owned());
    manifest.env.push((lib_var.to_vec(), lib_val));

    let detail = test_detail(report, &roots.mark(stdout), &roots.mark(stderr));
    manifest.detail = *blake3::hash(&detail).as_bytes();
    manifest.normalize();
    let mut staged = Vec::new();
    match store.commit(
        "test run",
        recipe,
        &manifest,
        &detail,
        ran.millis,
        &mut staged,
    ) {
        Ok(Some(_)) => {
            store.count("test_stored", 1);
            log(
                &test_label(&req.binary),
                format_args!(
                    "stored: ran {} ms, {} inputs",
                    ran.millis,
                    manifest.inputs.len()
                ),
            );
            Ok(())
        }
        Ok(None) => Err(("test_storage", "larger than half the cache".into())),
        Err(e) => Err(("test_storage", format!("{e:#}"))),
    }
}

fn run_one(
    req: &TestRequest,
    store: &mut Store,
    runner_var: &str,
    stream: bool,
    policy: TestPolicy,
) -> Result<TestRun> {
    if policy != TestPolicy::Cache {
        let reason = if policy == TestPolicy::Forced {
            store.count("test_forced", 1);
            "forced by JATO_CACHE_TESTS=0"
        } else {
            "test caching requires JATO_CACHE_TESTS=1"
        };
        return run_direct(req, runner_var, stream, store, reason);
    }
    let label = test_label(&req.binary);
    let limit = env::var("JATO_TEST_EVENT_LIMIT")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(32_768);
    let roots = test_roots(req);
    let meta = fs::metadata(&req.binary)
        .with_context(|| format!("examining test binary {}", req.binary.display()))?;
    let binary_digest = store.digest_known(&req.binary, Stamp::of(&meta))?;
    let recipe = test_recipe(req, &roots, &binary_digest, runner_var);
    if let Ok(Some(hit)) = lookup_test(req, &roots, &recipe, store) {
        if stream {
            let _ = io::stdout().write_all(&hit.stdout);
            let _ = io::stderr().write_all(&hit.stderr);
        }
        return Ok(hit.into());
    }
    if limit == 0 {
        return run_direct(req, runner_var, stream, store, "test observation disabled");
    }
    // Two-tier observation backoff (never serves cached output, only skips
    // seccomp/shim overhead on misses):
    // 1. Per-(repo, binary_stem[, filter]) 24h backoff for structurally
    //    uncacheable binaries (network, external Unix sockets, event limit,
    //    /proc scan, seccomp listener), surviving rebuilds and sibling lanes.
    // 2. Per-recipe 10 min backoff for transient/side-effecting misses.
    let backoff_secs = test_stem_backoff_secs();
    let structural_key = if backoff_secs > 0 {
        let stem = test_binary_stem(&req.binary);
        let scope = test_backoff_scope(req, &roots);
        // A full run may have reached a service or listed /proc in a
        // different test. Consult only the key this run would write.
        let filter = test_positional_filter(&req.args);
        let key = stem_backoff_key(&scope, &stem, filter, limit);
        if let Some((age, reason)) = store.last_reason(&key)
            && age < backoff_secs
        {
            let backoff = if filter.is_some() { "filter" } else { "whole" };
            return run_direct(
                req,
                runner_var,
                stream,
                store,
                &format!(
                    "ran unobserved ({stem}): recent uncacheable observation: {reason} backoff={backoff}"
                ),
            );
        }
        Some(key)
    } else {
        None
    };
    // Earlier exact hints included structural reasons and could therefore
    // keep observation disabled for ten minutes even with a zero backoff.
    let mut key = blake3::Hasher::new_derive_key("jato transient test observation v2");
    key.update(&recipe);
    key.update(&limit.to_le_bytes());
    let hint = key.finalize();
    if let Some((age, reason)) = store.last_reason(hint.as_bytes())
        && age < 600
    {
        return run_direct(
            req,
            runner_var,
            stream,
            store,
            &format!("ran unobserved (recent uncacheable observation: {reason}) backoff=exact"),
        );
    }
    let (mut ran, report) = execute(req, Some((&*store, limit)), runner_var, stream)?;
    let report = report.expect("observed execution returns its report");
    let rejected =
        if !ran.status.success() && report.incomplete.as_deref() == Some(observe::NEEDS_LISTENER) {
            log(
                &label,
                "re-running unobserved: test requires a seccomp listener of its own",
            );
            ran = execute(req, None, runner_var, stream)?.0;
            Some(("test_incomplete", observe::NEEDS_LISTENER.into()))
        } else if ran.status.success() {
            record_test(req, &roots, &recipe, &ran, &report, store).err()
        } else {
            None
        };
    let structural_reason: Option<String> = if report.network {
        Some("it used the network".into())
    } else if let Some((sock, caller)) = report.sockets.iter().find(|(s, _)| !harmless_socket(s)) {
        Some(format!("{caller} connected to {}", sock.display()))
    } else if matches!(
        report.incomplete.as_deref(),
        Some(observe::TEST_LIMIT_REACHED | observe::TEST_PROC_SCAN | observe::NEEDS_LISTENER)
    ) {
        report.incomplete.clone()
    } else {
        None
    };
    if let Some(ref sreason) = structural_reason {
        if let Some(key) = structural_key {
            store.remember_reason(&key, sreason);
        }
    } else if matches!(rejected, Some(("test_side_effect", _))) {
        let reason = rejected
            .as_ref()
            .map(|(_, r)| r.clone())
            .unwrap_or_else(|| format!("test exited with status {}", exit_code(ran.status)));
        store.remember_reason(hint.as_bytes(), &reason);
    }
    Ok(finish_run(store, &label, ran, rejected))
}

fn run_direct(
    req: &TestRequest,
    runner_var: &str,
    stream: bool,
    store: &mut Store,
    why: &str,
) -> Result<TestRun> {
    let label = test_label(&req.binary);
    let starting = why
        .strip_prefix("ran unobserved")
        .map(|rest| format!("running unobserved{rest}"))
        .unwrap_or_else(|| format!("running unobserved: {why}"));
    crate::why::event(&label, &starting);
    log(&label, &starting);
    let (ran, _) = execute(req, None, runner_var, stream)?;
    Ok(finish_run(
        store,
        &label,
        ran,
        Some(("test_unobserved", why.into())),
    ))
}

// Classify only for display. Keep the original observer reason for
// recording decisions, listener retries and backoff across versions.
fn test_incomplete_class(why: &str) -> &'static str {
    match why {
        observe::NEEDS_LISTENER => "listener",
        s if s.starts_with("the memory of `") => "memory",
        s if s.ends_with(", so its filesystem view could not be verified") => "filesystem_view",
        s if s.starts_with("a Unix datagram socket could address an external peer, in `") => {
            "unix_datagram"
        }
        _ => "other",
    }
}

fn finish_run(
    store: &mut Store,
    label: &str,
    ran: TestRun,
    rejected: Option<(&str, String)>,
) -> TestRun {
    store.count("test_miss", 1);
    if !ran.status.success() {
        store.count("test_failed", 1);
        crate::why::event(
            label,
            &format!(
                "not stored: test exited with status {}",
                exit_code(ran.status)
            ),
        );
        log(
            label,
            format_args!("test exited with status {}", exit_code(ran.status)),
        );
    }
    if rejected.is_some() || !ran.status.success() {
        store.count("test_uncacheable", 1);
    }
    if let Some((counter, why)) = rejected {
        store.count(counter, 1);
        let why = if counter == "test_incomplete" {
            format!("{why} class={}", test_incomplete_class(&why))
        } else {
            why
        };
        crate::why::event(label, &format!("not stored: {why}"));
        log(label, format_args!("not stored: {why}"));
    } else if ran.status.success() {
        crate::why::event(label, "stored a passing run");
    }
    log(label, format_args!("ran {} ms", ran.millis));
    ran
}

// ---- wrapper side (`jato __test <binary> [args...]`) ----------------------

/// Only Cargo can release its runner early for a lasting test artifact.
fn started_by_cargo() -> bool {
    use std::os::unix::fs::MetadataExt;
    let parent = format!("/proc/{}/exe", std::os::unix::process::parent_id());
    let Some(cargo) = env::var_os("CARGO").and_then(|path| fs::metadata(path).ok()) else {
        return false;
    };
    fs::metadata(parent).is_ok_and(|exe| (exe.dev(), exe.ino()) == (cargo.dev(), cargo.ino()))
}

pub fn runner(args: &[OsString]) -> Result<i32> {
    let configured = args
        .first()
        .and_then(|arg| arg.to_str()?.strip_prefix("--jato-test-threads="))
        .and_then(|value| value.parse::<usize>().ok());
    let args = if configured.is_some() {
        &args[1..]
    } else {
        args
    };
    let threads = configured
        .filter(|_| {
            env::var_os("RUST_TEST_THREADS").is_none() || env::var_os("JATO_TEST_THREADS").is_some()
        })
        .map(|n| n.to_string());
    let Some((binary, rest)) = args.split_first() else {
        anyhow::bail!("missing test binary");
    };
    let direct = || {
        let mut cmd = Command::new(binary);
        cmd.args(rest).env_remove("JATO_TEST_SESSION");
        if let Some(value) = &threads {
            cmd.env("RUST_TEST_THREADS", value);
        }
        command::passthrough(cmd)
    };
    let Some(session) = env::var_os("JATO_TEST_SESSION") else {
        return direct();
    };
    // rustdoc inherits Cargo's runner for doctests. It consumes the status
    // and output itself, then removes its temporary executable. Keep that
    // lifetime intact even when the ordinary test pool is full.
    if !started_by_cargo() {
        return direct();
    }
    let Ok(mut stream) = address(&session).and_then(|addr| UnixStream::connect_addr(&addr)) else {
        return direct();
    };
    if !wire::same_user(&stream) {
        return direct();
    }
    let mut w = Writer(Vec::new());
    w.bytes(env::current_dir()?.as_os_str().as_bytes());
    w.bytes(binary.as_bytes());
    w.number(rest.len() as u64);
    for arg in rest {
        w.bytes(arg.as_bytes());
    }
    let mut vars: Env = own_environment().collect();
    keep_test_preload(&mut vars);
    if let Some(value) = &threads {
        vars.insert("RUST_TEST_THREADS".into(), value.into());
    }
    // Hash and resolve subprocesses on exactly the PATH the test will use.
    if let Some(dir) = vars.remove(OsStr::new(crate::tools::DIRECTORY))
        && let Some(path) = vars.get_mut(OsStr::new("PATH"))
    {
        *path = crate::tools::without(path, &dir);
    }
    w.number(vars.len() as u64);
    for (k, v) in &vars {
        w.bytes(k.as_bytes());
        w.bytes(v.as_bytes());
    }
    if wire::send(&mut stream, &w.0).is_err() {
        return direct();
    }
    let Ok(reply) = wire::receive(&mut stream) else {
        return direct();
    };
    let mut r = Reader(&reply);
    match r.byte()? {
        QUEUED => Ok(0),
        DONE => {
            let code = r.number()? as i32;
            io::stdout().write_all(r.bytes()?)?;
            io::stderr().write_all(r.bytes()?)?;
            Ok(code)
        }
        RUN_SYNC => {
            // Cargo's [env] can set JATO_CACHE_TESTS in this process.
            // Honor the decision made by the original caller.
            let policy = match r.byte()? {
                n if n == TestPolicy::Cache as u8 => TestPolicy::Cache,
                n if n == TestPolicy::Forced as u8 => TestPolicy::Forced,
                _ => TestPolicy::Live,
            };
            let runner_var = String::from_utf8_lossy(r.bytes()?).into_owned();
            // Run with exactly the environment used for the lookup above.
            set_test_wrapper(&mut vars, r.optional()?.map(os));
            let req = TestRequest {
                cwd: env::current_dir()?,
                binary: PathBuf::from(binary),
                args: rest.to_vec(),
                env: vars,
            };
            let mut store = Store::open()?;
            let outcome = run_one(&req, &mut store, &runner_var, true, policy)?;
            store.flush();
            if outcome.status.signal().is_some() {
                let _ = writeln!(io::stderr(), "test terminated by {}", outcome.status);
            }
            // Cargo itself handles --no-fail-fast in serial mode.
            Ok(test_status(outcome.status, true))
        }
        _ => direct(),
    }
}

// ---- supervisor side (`jato test ...`) ------------------------------------

struct ParallelResult {
    binary: PathBuf,
    failure_args: Vec<OsString>,
    outcome: Option<TestRun>,
}

struct Pool {
    queue: Mutex<PoolState>,
    ready: Condvar,
    done: Condvar,
    stores: Mutex<TestStores>,
    runner_var: String,
    policy: TestPolicy,
    fail_fast: bool,
}

#[derive(Default)]
struct PoolState {
    tasks: VecDeque<(usize, TestRequest)>,
    results: HashMap<usize, ParallelResult>,
    closed: bool,
    aborted: bool,
}

impl PoolState {
    // Decide whether to run while claiming the next test. Once a
    // worker holds a request, a faster failure later in Cargo's order
    // must not cancel it before the worker starts the program.
    fn claim(&mut self) -> Option<(usize, TestRequest, bool)> {
        let (seq, request) = self.tasks.pop_front()?;
        Some((seq, request, !self.aborted))
    }
}

/// Each worker needs its own bookkeeping. Give them the same handles
/// and waiting writer queue for the lifetime of this test command.
#[derive(Default)]
struct TestStores {
    template: Option<Store>,
    idle: Vec<Store>,
}

impl TestStores {
    fn get(&mut self, open: impl FnOnce() -> Result<Store>) -> Result<Store> {
        if let Some(store) = self.idle.pop() {
            return Ok(store);
        }
        if let Some(template) = &self.template {
            return Ok(template.for_worker());
        }
        let mut store = open()?;
        store.set_shared_stamps(Arc::new(crate::cas::SharedStamps::new()));
        self.template = Some(store.for_worker());
        Ok(store)
    }
}

impl Pool {
    fn open_store(&self) -> Result<Store> {
        self.stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(Store::open)
    }

    fn return_store(&self, mut store: Store) {
        store.flush_test_updates_if_needed();
        self.stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .idle
            .push(store);
    }

    fn worker(self: Arc<Self>) {
        loop {
            let task = {
                let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(task) = state.claim() {
                        break Some(task);
                    }
                    if state.closed {
                        break None;
                    }
                    state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some((seq, req, run)) = task else {
                return;
            };
            let outcome = if !run {
                None
            } else {
                let run = match self.open_store() {
                    Ok(mut store) => {
                        let result =
                            run_one(&req, &mut store, &self.runner_var, false, self.policy);
                        self.return_store(store);
                        result
                    }
                    Err(_) => execute(&req, None, &self.runner_var, false).map(|(ran, _)| ran),
                };
                Some(run.unwrap_or_else(|e| {
                    Output {
                        status: ExitStatus::from_raw(101 << 8),
                        stdout: Vec::new(),
                        stderr: format!("jato: error running {}: {e:#}\n", req.binary.display())
                            .into_bytes(),
                    }
                    .into()
                }))
            };
            let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if self.fail_fast && outcome.as_ref().is_some_and(|out| !out.status.success()) {
                state.aborted = true;
            }
            state.results.insert(
                seq,
                ParallelResult {
                    binary: req.binary,
                    failure_args: if outcome.as_ref().is_some_and(|out| !out.status.success()) {
                        req.args
                    } else {
                        Vec::new()
                    },
                    outcome,
                },
            );
            self.done.notify_all();
        }
    }
}

fn set_test_wrapper(vars: &mut Env, wrapper: Option<OsString>) {
    if let Some(value) = wrapper {
        vars.insert(OsString::from("RUSTC_WRAPPER"), value);
    } else {
        vars.remove(OsStr::new("RUSTC_WRAPPER"));
    }
}

fn read_request(stream: &mut UnixStream) -> Result<TestRequest> {
    let msg = wire::receive(stream)?;
    let mut r = Reader(&msg);
    let cwd = PathBuf::from(os(r.bytes()?));
    let binary = PathBuf::from(os(r.bytes()?));
    let mut args = Vec::new();
    for _ in 0..r.count()? {
        args.push(os(r.bytes()?));
    }
    let mut env = Env::new();
    for _ in 0..r.count()? {
        let k = os(r.bytes()?);
        env.insert(k, os(r.bytes()?));
    }
    // cargo_command set our wrapper for the build. Restore the caller's
    // value for the test before taking a binding, looking up a pass or
    // dispatching a worker. Keep any different value set by Cargo.
    if env
        .get(OsStr::new("RUSTC_WRAPPER"))
        .is_some_and(|v| crate::install_lock::executable().is_ok_and(|own| own.as_os_str() == v))
    {
        set_test_wrapper(&mut env, env::var_os("RUSTC_WRAPPER"));
    }
    Ok(TestRequest {
        cwd,
        binary,
        args,
        env,
    })
}

/// Strip ANSI escapes just enough to classify Cargo's stderr lines.
fn plain_trimmed(line: &[u8]) -> String {
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        if line[i] == 0x1b && line.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < line.len() && !line[i].is_ascii_alphabetic() {
                i += 1;
            }
            i += 1;
        } else {
            out.push(line[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).trim_start().to_owned()
}

pub(crate) fn has_custom_runner_for_args(args: &[OsString], cwd: &Path) -> bool {
    direct_runner(args, cwd, None).is_none()
}

/// A direct execution needs the host triple only when some runner could
/// apply. Cargo itself still needs the exact runner key when we start it.
/// An empty name removes nothing when launching the test.
fn direct_runner(args: &[OsString], cwd: &Path, runtime: Option<&Env>) -> Option<String> {
    let runner = |key: &OsString| {
        let name = key.as_bytes();
        name.starts_with(b"CARGO_TARGET_") && name.ends_with(b"_RUNNER")
    };
    if !args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--config" || arg.as_bytes().starts_with(b"--config="))
        && !env::vars_os().any(|(key, _)| runner(&key))
        && !runtime.is_some_and(|env| env.keys().any(runner))
        && !crate::cargo_config_dirs(cwd).any(|dir| custom_runner_in_dir(&dir, None))
    {
        return Some(String::new());
    }
    let triple = target_triple(args)?;
    let key = runner_env_name(&triple);
    (!has_custom_runner(args, &triple, &key, cwd)).then_some(key)
}

#[derive(Default)]
pub(crate) struct LaunchOutput<'a> {
    pub diagnostics: &'a [u8],
    pub header: Option<&'a str>,
    pub test_harness: bool,
}

/// Launch a single verified test binary under the caller's test policy,
/// skipping the second Cargo invocation. Returns `Ok(None)` if direct
/// execution should defer to `tests_cache::run` (e.g. custom runner, `--list`,
/// `JATO_DISABLE=1`, or observer unavailable).
pub(crate) fn run_single_direct(
    existing: Option<&mut Store>,
    cargo_args: &[OsString],
    binary: &Path,
    cwd: &Path,
    test_args: Vec<OsString>,
    mut req_env: Env,
    output: LaunchOutput<'_>,
) -> Result<Option<i32>> {
    command::started();
    if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        || has_list_flag(cargo_args)
        || !observe::available()
    {
        return Ok(None);
    }
    let caller_cwd = env::current_dir()?;
    let Some(runner_var) = direct_runner(cargo_args, &caller_cwd, Some(&req_env)) else {
        return Ok(None);
    };
    keep_test_preload(&mut req_env);
    let project_cfg = load_project_test_config(cargo_args, &caller_cwd);
    let available_cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let concurrency = resolve_test_concurrency(
        cargo_args,
        project_cfg,
        env::var_os("JATO_PARALLEL_TESTS").as_deref(),
        env::var_os("JATO_TEST_THREADS").as_deref(),
        env::var_os("RUST_TEST_THREADS").as_deref(),
        default_test_workers(available_cpus),
        available_cpus,
    );
    match concurrency.rust_test_threads {
        TestThreads::Set(threads) => {
            req_env.insert(
                OsString::from("RUST_TEST_THREADS"),
                OsString::from(threads.to_string()),
            );
        }
        TestThreads::ParallelDefault(threads) => {
            req_env
                .entry(OsString::from("RUST_TEST_THREADS"))
                .or_insert_with(|| OsString::from(threads.to_string()));
        }
        TestThreads::Inherit => {}
    }
    // Direct compilation still owns the open index and scratch lease.
    // Only the separate ready-executable path needs another handle.
    let mut opened;
    let store = if let Some(store) = existing {
        store
    } else {
        let Ok(st) = Store::open() else {
            return Ok(None);
        };
        // A custom runner or an unavailable cache can still require Cargo
        // until this point. Only report a launch we are committed to.
        log(
            "test",
            format_args!("direct exec {} (skipped second Cargo)", binary.display()),
        );
        opened = st;
        &mut opened
    };
    io::stderr().write_all(output.diagnostics)?;
    if let Some(hdr) = output.header {
        let _ = writeln!(io::stderr(), "{hdr}");
    }
    let req = TestRequest {
        cwd: cwd.to_path_buf(),
        binary: binary.to_path_buf(),
        args: test_args,
        env: req_env,
    };
    let outcome = run_one(&req, store, &runner_var, true, TestPolicy::caller())?;
    store.count("direct_exec", 1);
    store.settle();
    if outcome.status.success() {
        return Ok(Some(0));
    }
    let fail_fast = fail_fast(cargo_args);
    report_failure(
        crate::direct_test::rerun_options(cargo_args).as_deref(),
        binary,
        &req.args,
        outcome.status,
        fail_fast,
        capture_hint(
            cargo_args,
            &req,
            outcome.status,
            output.test_harness && output.header.is_some(),
        ),
    )?;
    Ok(Some(test_status(outcome.status, fail_fast)))
}

/// A live test can hand compilation to Cargo without a build supervisor.
/// Only its immediate compilers may teach a direct test plan. A nested
/// invocation can inherit the socket name but has a different parent.
pub(crate) fn compiler_for_runner() -> bool {
    let Some(socket) = env::var_os("JATO_TEST_SESSION") else {
        return false;
    };
    // SAFETY: getppid has no preconditions and returns a local process ID.
    let cargo = unsafe { libc::getppid() };
    let Some(runner) = observe::parent(cargo as u32) else {
        return false;
    };
    socket
        .as_bytes()
        .starts_with(format!("jato-test-{runner}-").as_bytes())
        && observe::runs_this_jato(runner)
}

/// Run `cargo test` with optional test caching and (when appropriate)
/// parallel workspace test binary execution.
pub fn run(
    cmd: Command,
    args: &[OsString],
    at: usize,
    dev: bool,
    index: &mut crate::cas::CommandIndex,
) -> Result<i32> {
    command::started();
    if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1") || has_list_flag(args) {
        index.release();
        return command::passthrough(cmd);
    }
    let cwd = env::current_dir()?;
    let project_cfg = load_project_test_config(args, &cwd);
    let available_cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let concurrency = resolve_test_concurrency(
        args,
        project_cfg,
        env::var_os("JATO_PARALLEL_TESTS").as_deref(),
        env::var_os("JATO_TEST_THREADS").as_deref(),
        env::var_os("RUST_TEST_THREADS").as_deref(),
        default_test_workers(available_cpus),
        available_cpus,
    );
    let mut native = |mut cmd: Command| {
        index.release();
        if let TestThreads::Set(threads) = concurrency.rust_test_threads {
            cmd.env("RUST_TEST_THREADS", threads.to_string());
        }
        command::passthrough(cmd)
    };
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let is_doc = args[..end].iter().any(|a| a == "--doc");
    if is_doc || !observe::available() {
        return native(cmd);
    }
    let Some(triple) = target_triple(args) else {
        return native(cmd);
    };
    let runner_var = runner_env_name(&triple);
    if has_custom_runner(args, &triple, &runner_var, &cwd) {
        return native(cmd);
    }

    log(
        "test",
        format_args!(
            "concurrency: binaries={}, test_threads={}",
            concurrency.parallel_workers.unwrap_or(1),
            match concurrency.rust_test_threads {
                TestThreads::Inherit => "default".to_owned(),
                TestThreads::Set(n) => n.to_string(),
                TestThreads::ParallelDefault(n) => format!("{n} (parallel default)"),
            },
        ),
    );
    let fail_fast = fail_fast(args);
    let socket = format!(
        "jato-test-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let listener = UnixListener::bind_addr(&address(OsStr::new(&socket))?)?;
    // Supply our runner as Cargo configuration. An injected CARGO_TARGET_*_RUNNER
    // would otherwise be visible to every build script and rustc compilation.
    // This process stays alive until Cargo and every test runner finish.
    // An installation during the suite can replace the executable on disk.
    let mut runner_command = format!("/proc/{}/exe __test", std::process::id());
    if let TestThreads::Set(n) = concurrency.rust_test_threads {
        runner_command.push_str(&format!(" --jato-test-threads={n}"));
    }
    let runner = format!(
        "target.{}.runner={}",
        serde_json::to_string(&triple)?,
        serde_json::to_string(&runner_command)?
    );
    let cli_args = args.to_vec();
    let original = cmd;
    let mut cmd = Command::new(original.get_program());
    let mut original_args = original.get_args().peekable();
    if original_args
        .peek()
        .is_some_and(|arg| arg.as_bytes().starts_with(b"+"))
    {
        cmd.arg(original_args.next().unwrap());
    }
    cmd.arg("--config").arg(runner).args(original_args);
    for (k, v) in original.get_envs() {
        if let Some(v) = v {
            cmd.env(k, v);
        } else {
            cmd.env_remove(k);
        }
    }
    if let Some(dir) = original.get_current_dir() {
        cmd.current_dir(dir);
    }
    cmd.env("JATO_TEST_SESSION", &socket);

    let parent_env: Env = own_environment().collect();
    let threads_overridden = matches!(concurrency.rust_test_threads, TestThreads::Set(_));
    // A runner may create a target or change a manifest while running.
    // Capture once before dispatch. Any further runner voids the binding.
    let mut seen = false;
    let mut observe = move |req: &TestRequest| {
        if std::mem::replace(&mut seen, true) {
            return None;
        }
        crate::direct_test::prepare_binding_from_observed(
            &cli_args,
            at,
            dev,
            &req.binary,
            &req.cwd,
            &req.env,
            &parent_env,
            threads_overridden,
        )
    };
    let finish = |accept: std::thread::JoinHandle<Option<crate::cas::PlanWrite>>| {
        if let Ok(Some(plan)) = accept.join()
            && let Ok(store) = Store::open()
        {
            store.put_unit_plans(&[plan]);
        }
    };
    let policy = TestPolicy::caller();
    let Some(workers) = concurrency.parallel_workers else {
        // Synchronous mode: Cargo owns stdout/stderr directly; supervisor
        // serves instant cache hits and hands misses back for live streaming.
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let rv = runner_var.clone();
        let accept = std::thread::spawn(move || {
            let mut binding = None;
            let mut store = if policy == TestPolicy::Cache {
                Store::open().ok()
            } else {
                None
            };
            for mut stream in listener.incoming().flatten() {
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                if !wire::same_user(&stream) {
                    continue;
                }
                let Ok(req) = read_request(&mut stream) else {
                    continue;
                };
                binding = observe(&req);
                if let Some(store) = store.as_mut() {
                    let roots = test_roots(&req);
                    if let Ok(meta) = fs::metadata(&req.binary)
                        && let Ok(digest) = store.digest_known(&req.binary, Stamp::of(&meta))
                    {
                        let recipe = test_recipe(&req, &roots, &digest, &rv);
                        if let Ok(Some(hit)) = lookup_test(&req, &roots, &recipe, store) {
                            store.flush();
                            let mut w = Writer(vec![DONE]);
                            w.number(0); // Only a passing test can be replayed.
                            w.bytes(&hit.stdout);
                            w.bytes(&hit.stderr);
                            let _ = wire::send(&mut stream, &w.0);
                            continue;
                        }
                    }
                }
                let mut w = Writer(vec![RUN_SYNC, policy as u8]);
                w.bytes(rv.as_bytes());
                w.optional(
                    req.env
                        .get(OsStr::new("RUSTC_WRAPPER"))
                        .map(|v| v.as_bytes()),
                );
                let _ = wire::send(&mut stream, &w.0);
            }
            binding
        });
        let status = cmd.status().context("running cargo test")?;
        stop.store(true, Ordering::Release);
        let _ = UnixStream::connect_addr(&address(OsStr::new(&socket))?);
        finish(accept);
        return Ok(exit_code(status));
    };

    // Cargo dispatches each test binary through `__test` while workers
    // run them under the same policy as a single direct launch.

    let pool = Arc::new(Pool {
        queue: Mutex::new(PoolState::default()),
        ready: Condvar::new(),
        done: Condvar::new(),
        stores: Mutex::new(TestStores::default()),
        runner_var,
        policy,
        fail_fast,
    });
    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let p = pool.clone();
        handles.push(std::thread::spawn(move || p.worker()));
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let pool_accept = pool.clone();
    let dispatched = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let disp_accept = dispatched.clone();
    let accept = std::thread::spawn(move || {
        let mut binding = None;
        for mut stream in listener.incoming().flatten() {
            if stopping.load(Ordering::Acquire) {
                break;
            }
            if !wire::same_user(&stream) {
                continue;
            }
            let Ok(mut req) = read_request(&mut stream) else {
                let _ = wire::send(&mut stream, &[DECLINE]);
                continue;
            };
            binding = observe(&req);
            // Cargo can set [env] values when it starts its runner. Apply the
            // default here so both the test recipe and the child see that value.
            if let TestThreads::ParallelDefault(n) = concurrency.rust_test_threads {
                req.env
                    .entry("RUST_TEST_THREADS".into())
                    .or_insert_with(|| n.to_string().into());
            }
            let seq = disp_accept.fetch_add(1, Ordering::AcqRel);
            {
                let mut state = pool_accept.queue.lock().unwrap_or_else(|e| e.into_inner());
                state.tasks.push_back((seq, req));
            }
            pool_accept.ready.notify_one();
            let _ = wire::send(&mut stream, &[QUEUED]);
        }
        binding
    });

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn().context("running cargo test")?;
    let captured = crate::test_output::capture(child, "cargo test", false, usize::MAX, || {})?;
    let status = captured.status;
    let cargo_out = captured.stdout.bytes.unwrap_or_default();
    let cargo_err = captured.stderr.bytes.unwrap_or_default();

    stop.store(true, Ordering::Release);
    let _ = UnixStream::connect_addr(&address(OsStr::new(&socket))?);
    finish(accept);
    {
        let mut state = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
    }
    pool.ready.notify_all();

    let total = dispatched.load(Ordering::Acquire);
    if total == 0 {
        for h in handles {
            let _ = h.join();
        }
        io::stderr().write_all(&cargo_err)?;
        io::stdout().write_all(&cargo_out)?;
        return Ok(exit_code(status));
    }

    // Partition Cargo's stderr into preamble, per-binary `Running ...` headers,
    // and post-test lines (such as `Doc-tests ...`).
    let mut before = Vec::new();
    let mut headers = Vec::new();
    let mut after = Vec::new();
    let mut seen_running = false;
    let mut in_after = false;
    for line in cargo_err.split_inclusive(|b| *b == b'\n') {
        let trimmed = plain_trimmed(line);
        if trimmed.starts_with("Running ") && !in_after {
            seen_running = true;
            headers.push(line.to_vec());
        } else if !seen_running {
            before.extend_from_slice(line);
        } else {
            in_after = true;
            after.extend_from_slice(line);
        }
    }
    io::stderr().write_all(&before)?;
    io::stderr().flush()?;

    // Stream each test binary's output in exact deterministic order as soon
    // as its parallel worker completes.
    let mut failure_code: Option<i32> = None;
    for seq in 0..total {
        let result = {
            let mut state = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(res) = state.results.remove(&seq) {
                    break res;
                }
                state = pool.done.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(outcome) = result.outcome else {
            // Skipped due to fail-fast after an earlier test failed.
            continue;
        };
        if let Some(header) = headers.get(seq) {
            io::stderr().write_all(header)?;
            io::stderr().flush()?;
        }
        outcome.stdout.write_to(io::stdout().lock())?;
        outcome.stderr.write_to(io::stderr().lock())?;
        if !outcome.status.success() && (failure_code.is_none() || !fail_fast) {
            failure_code.get_or_insert_with(|| test_status(outcome.status, fail_fast));
            let rerun = if total == 1 {
                crate::direct_test::rerun_options(args)
            } else {
                None
            };
            report_failure(
                rerun.as_deref(),
                &result.binary,
                &result.failure_args,
                outcome.status,
                fail_fast,
                None,
            )?;
        }
    }
    for h in handles {
        let _ = h.join();
    }
    let mut stores = std::mem::take(&mut *pool.stores.lock().unwrap_or_else(|e| e.into_inner()));
    Store::flush_pool(&mut stores.idle);
    drop(stores);

    if failure_code.is_none() || !fail_fast {
        io::stderr().write_all(&after)?;
        io::stdout().write_all(&cargo_out)?;
    }
    if let Some(code) = failure_code {
        return Ok(code);
    }
    Ok(exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn a_later_failure_cannot_cancel_a_claimed_test() {
        let mut queue = PoolState::default();
        for seq in 0..3 {
            queue.tasks.push_back((
                seq,
                TestRequest {
                    cwd: PathBuf::new(),
                    binary: PathBuf::new(),
                    args: vec![],
                    env: Env::default(),
                },
            ));
        }
        // Preempt the first worker immediately after it releases the queue.
        let first = queue.claim().unwrap();
        let second = queue.claim().unwrap();
        assert_eq!((second.0, second.2), (1, true));
        queue.aborted = true;
        let third = queue.claim().unwrap();
        assert_eq!((first.0, first.2), (0, true));
        assert_eq!((third.0, third.2), (2, false));
    }

    #[test]
    fn parallel_test_workers_share_one_store_and_retry_a_failed_open() {
        let root = tempfile::tempdir().unwrap();
        let mut stores = TestStores::default();
        assert!(stores.get(|| anyhow::bail!("first open failed")).is_err());
        let first = stores.get(|| Store::at(root.path().join("cache"))).unwrap();
        let disabled = || -> Result<Store> { panic!("reopened cache for a worker") };
        let second = stores.get(disabled).unwrap();
        assert!(Arc::ptr_eq(
            first.shared_stamps().unwrap(),
            second.shared_stamps().unwrap()
        ));
        stores.idle.push(first);
        let third = stores.get(disabled).unwrap();
        assert!(stores.idle.is_empty());
        assert!(Arc::ptr_eq(
            second.shared_stamps().unwrap(),
            third.shared_stamps().unwrap()
        ));
    }

    #[test]
    fn test_detail_rejects_broken_socket_names_and_failures() {
        let clean = test_detail(&Report::default(), b"pass", b"err\0");
        assert_eq!(passing_output(&clean), Some((&b"pass"[..], &b"err\0"[..])));
        let mut failed = clean.clone();
        failed[0] = 1;
        assert!(passing_output(&failed).is_none());
        for invalid in [b"\0".as_slice(), b"\x03\0x", b"\x01x", b"\x02\0@"] {
            let mut detail = clean[..clean.len() - 4].to_owned();
            detail.extend_from_slice(invalid);
            detail.extend_from_slice(&(invalid.len() as u32).to_le_bytes());
            assert!(passing_output(&detail).is_none());
        }
        let mut too_long = clean;
        let end = too_long.len();
        too_long[end - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(passing_output(&too_long).is_none());
    }

    #[test]
    fn test_pass_keys_distinguish_literal_process_paths() {
        let recipe = |cwd: &str, exe: &str, arg: &str, setting: &str| {
            let req = TestRequest {
                cwd: cwd.into(),
                binary: exe.into(),
                args: vec![arg.into()],
                env: [(OsString::from("DATA"), OsString::from(setting))].into(),
            };
            test_recipe(&req, &test_roots(&req), &[1; 32], "")
        };
        let key = recipe("/w", "/w/test", "arg", "/w");
        assert_ne!(key, recipe("/v", "/w/test", "arg", "/w"));
        assert_ne!(key, recipe("/w", "/w/other", "arg", "/w"));
        assert_ne!(key, recipe("/w", "/w/test", "/w", "/w"));
        assert_ne!(key, recipe("/w", "/w/test", "arg", "/v"));
    }

    #[test]
    fn cargo_owns_configured_runners_except_recognized_cache_launchers() {
        let needs_cargo = |text| config_needs_cargo_runner(text, Some("host"));
        for setting in [
            r#"target."host".runner = "custom --check""#,
            r#"target."cfg(target_os = 'linux')".runner = ["custom", "run"]"#,
            r#"target.host = { runner = ["a path with spaces/kache helper"] }"#,
            r#"target.host."r\u0075nner" = "custom""#,
            "include = ['more.toml']",
            "build.target = 'other'",
            "target.host.runner = [",
        ] {
            assert!(needs_cargo(setting), "{setting}");
            assert!(config_needs_cargo_runner(setting, None), "{setting}");
        }
        for setting in [
            "target.other.runner = 'custom'",
            "target.host.runner = 'kache test-runner'",
            "target.host.runner = ['/opt/cache tools/kache', 'test-runner']",
            "target.host.linker = 'custom'",
            "# target.host.runner = 'ignored'",
        ] {
            assert!(!needs_cargo(setting), "{setting}");
            assert_eq!(
                config_needs_cargo_runner(setting, None),
                setting.starts_with("target.other."),
                "{setting}"
            );
        }
    }

    #[test]
    fn quoted_dots_do_not_set_project_concurrency() {
        let (ws, pkg) = parse_manifest_test_config(
            r#"
            ["workspace.metadata.jato"]
            parallel-tests = 99
            [package.metadata]
            "jato.test-threads" = 99
            "#,
        );
        assert_eq!(ws, ProjectTestConfig::default());
        assert_eq!(pkg, ProjectTestConfig::default());
    }

    #[test]
    fn parses_jato_test_metadata_in_all_toml_forms() {
        let standard = r#"
[workspace]
members = ["a", "b"]

[workspace.metadata.jato]
parallel-tests = 4 # keep Postgres connections bounded
test-threads = 2
"#;
        let (ws, pkg) = parse_manifest_test_config(standard);
        assert_eq!(
            ws,
            ProjectTestConfig {
                parallel_tests: Some(4),
                test_threads: Some(2),
            }
        );
        assert_eq!(pkg, ProjectTestConfig::default());

        // Snake-case aliases, inline tables, dotted keys, and false (= 0 / serial).
        let inline = r#"
[package]
name = "demo"
description = """
[workspace.metadata.jato]
parallel-tests = 99
"""

[package.metadata]
jato = { parallel_tests = false, test_threads = 3 }

[[bin]]
name = "ignored"
parallel-tests = 99
"#;
        let (ws, pkg) = parse_manifest_test_config(inline);
        assert_eq!(ws, ProjectTestConfig::default());
        assert_eq!(
            pkg,
            ProjectTestConfig {
                parallel_tests: Some(0),
                test_threads: Some(3),
            }
        );

        let dotted = r#"
[workspace.metadata]
jato.parallel-tests = 1_6
jato.test-threads = 4
"#;
        let (ws, _) = parse_manifest_test_config(dotted);
        assert_eq!(
            ws,
            ProjectTestConfig {
                parallel_tests: Some(16),
                test_threads: Some(4),
            }
        );
    }

    #[test]
    fn loads_workspace_and_member_metadata_with_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("crates/a")).unwrap();
        fs::create_dir_all(root.join("crates/b")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            r#"
[workspace]
members = ["crates/a", "crates/b"]

[workspace.metadata.jato]
parallel-tests = 4
test-threads = 3
"#,
        )
        .unwrap();
        fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/b/Cargo.toml"),
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\n\n[package.metadata.jato]\ntest-threads = 1\n",
        )
        .unwrap();

        // Workspace root uses [workspace.metadata.jato].
        assert_eq!(
            load_project_test_config(&words("test --workspace"), root),
            ProjectTestConfig {
                parallel_tests: Some(4),
                test_threads: Some(3),
            }
        );
        // Member without override inherits workspace settings.
        assert_eq!(
            load_project_test_config(&words("test"), &root.join("crates/a")),
            ProjectTestConfig {
                parallel_tests: Some(4),
                test_threads: Some(3),
            }
        );
        // Member with [package.metadata.jato] overrides only its specified key.
        assert_eq!(
            load_project_test_config(&words("test"), &root.join("crates/b")),
            ProjectTestConfig {
                parallel_tests: Some(4),
                test_threads: Some(1),
            }
        );
        // Explicit --manifest-path resolves to that member + its enclosing workspace.
        let mf = root.join("crates/b/Cargo.toml");
        let args = vec![
            OsString::from("test"),
            OsString::from("--manifest-path"),
            mf.into_os_string(),
        ];
        assert_eq!(
            load_project_test_config(&args, dir.path()),
            ProjectTestConfig {
                parallel_tests: Some(4),
                test_threads: Some(1),
            }
        );
    }

    #[test]
    fn resolves_test_concurrency_precedence_and_caps() {
        let project = ProjectTestConfig {
            parallel_tests: Some(4),
            test_threads: Some(3),
        };
        let os = OsStr::new;

        // A 64-CPU host shares its CPUs across the default 32 binary slots.
        assert_eq!(
            resolve_test_concurrency(
                &words("test --workspace"),
                ProjectTestConfig::default(),
                None,
                None,
                None,
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: Some(32),
                rust_test_threads: TestThreads::ParallelDefault(2),
            }
        );

        for (cpus, workers, expected) in [(10, "3", 3), (4, "8", 1)] {
            let result = resolve_test_concurrency(
                &words("test"),
                ProjectTestConfig::default(),
                Some(os(workers)),
                None,
                None,
                32,
                cpus,
            );
            assert_eq!(
                result.rust_test_threads,
                TestThreads::ParallelDefault(expected)
            );
        }

        // Project cap bounds workers on larger machines and respects smaller machines.
        assert_eq!(
            resolve_test_concurrency(&words("test"), project, None, None, None, 32, 64),
            TestConcurrency {
                parallel_workers: Some(4),
                rust_test_threads: TestThreads::Set(3),
            }
        );
        assert_eq!(
            resolve_test_concurrency(&words("test"), project, None, None, None, 2, 64),
            TestConcurrency {
                parallel_workers: Some(2),
                rust_test_threads: TestThreads::Set(3),
            }
        );

        // Env vars override Cargo.toml in both directions (including 0/1 -> serial and 0 -> unset threads).
        assert_eq!(
            resolve_test_concurrency(
                &words("test"),
                project,
                Some(os("1")),
                Some(os("0")),
                None,
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: None,
                rust_test_threads: TestThreads::Inherit,
            }
        );
        assert_eq!(
            resolve_test_concurrency(
                &words("test"),
                project,
                Some(os("0")),
                Some(os("2")),
                None,
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: None,
                rust_test_threads: TestThreads::Set(2),
            }
        );
        assert_eq!(
            resolve_test_concurrency(
                &words("test"),
                project,
                Some(os("8")),
                Some(os("2")),
                Some(os("6")),
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: Some(8),
                rust_test_threads: TestThreads::Set(2),
            }
        );

        // RUST_TEST_THREADS overrides Cargo.toml when JATO_TEST_THREADS is unset.
        assert_eq!(
            resolve_test_concurrency(&words("test"), project, None, None, Some(os("6")), 32, 64),
            TestConcurrency {
                parallel_workers: Some(4),
                rust_test_threads: TestThreads::Inherit,
            }
        );

        // --nocapture always runs synchronously; --test-threads on CLI skips injecting RUST_TEST_THREADS.
        assert_eq!(
            resolve_test_concurrency(
                &words("test -- --nocapture"),
                project,
                Some(os("8")),
                None,
                None,
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: None,
                rust_test_threads: TestThreads::Set(3),
            }
        );
        assert_eq!(
            resolve_test_concurrency(
                &words("test -- --test-threads=1"),
                project,
                None,
                None,
                None,
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: None,
                rust_test_threads: TestThreads::Inherit,
            }
        );
        assert_eq!(
            resolve_test_concurrency(
                &words("test -- --test-threads=1"),
                project,
                Some(os("4")),
                None,
                None,
                32,
                64,
            ),
            TestConcurrency {
                parallel_workers: Some(4),
                rust_test_threads: TestThreads::Inherit,
            }
        );
    }

    #[test]
    fn test_keys_include_every_variable_the_binary_receives() {
        let runner = "CARGO_TARGET_HOST_RUNNER";
        let recipe = |name: &[u8], value: &[u8], visible: bool| {
            let req = TestRequest {
                cwd: "/w".into(),
                binary: "/w/test".into(),
                args: vec![],
                env: [(os(name), os(value))].into(),
            };
            let cmd = test_command(&req, runner);
            let expected =
                visible.then_some((OsStr::from_bytes(name), Some(OsStr::from_bytes(value))));
            assert_eq!(cmd.get_envs().next(), expected);
            test_recipe(&req, &test_roots(&req), &[1; 32], runner)
        };
        for private in [
            runner.as_bytes(),
            b"JATO_TEST_SESSION",
            b"JATO_TEST_PARALLEL",
            b"JATO_WHY_RUN",
            b"JATO_BUILD_GROUP",
        ] {
            assert_eq!(recipe(private, b"a", false), recipe(private, b"b", false));
        }
        for name in [
            &b"REX_BLOCK"[..],
            b"REX_SESSION",
            b"CLAUDE_CODE_TMPDIR",
            b"CLAUDE_CODE_MESSAGING_ID",
            b"CODEX_THREAD_ID",
            b"ANTIGRAVITY_SESSION",
            b"GPG_TTY",
            b"TERM_SESSION_ID",
            b"TMUX_PANE",
            b"DATABASE_URL",
            b"RUST_LOG",
            b"APP_ENV",
            b"JATO_CACHE_TESTS",
            b"JATO_CASE",
            b"PWD",
            b"OLDPWD",
            b"SHLVL",
            b"_",
            b"CARGO_MAKEFLAGS",
            b"MAKEFLAGS",
            b"MFLAGS",
            b"RUSTC_WRAPPER",
            b"LD_PRELOAD",
            b"LD_LIBRARY_PATH",
        ] {
            assert_ne!(
                recipe(name, b"\xfe", true),
                recipe(name, b"\xff", true),
                "{} must stay in test recipes",
                String::from_utf8_lossy(name)
            );
        }
    }

    #[test]
    fn backoff_uses_the_test_binary_stem() {
        assert_eq!(
            test_binary_stem(Path::new("/t/debug/deps/shiftup_bdd-0123456789abcdef")),
            "shiftup_bdd"
        );
        assert_eq!(test_binary_stem(Path::new("/t/debug/deps/plain")), "plain");
    }

    #[test]
    fn positional_filters_use_one_independent_backoff_key() {
        assert_eq!(test_positional_filter(&[]), None);
        assert_eq!(test_positional_filter(&[os(b"")]), None);
        assert_eq!(
            test_positional_filter(&[os(b"--tags"), os(b"@visibility")]),
            None
        );
        for args in [words("heavy"), words("heavy --exact")] {
            assert_eq!(test_positional_filter(&args), Some(OsStr::new("heavy")));
        }
        let key = |args: &[OsString]| {
            stem_backoff_key(
                Path::new("/repo"),
                "mixed",
                test_positional_filter(args),
                42,
            )
        };
        assert_eq!(key(&[]), key(&[os(b"")]));
        assert_eq!(key(&[]), key(&words("--nocapture")));
        assert_ne!(key(&[]), key(&words("heavy")));
        assert_ne!(key(&words("light")), key(&words("heavy")));
        assert_eq!(key(&words("heavy")), key(&words("heavy --exact")));
    }

    #[test]
    fn incomplete_test_classes_use_fixed_labels() {
        for (why, class) in [
            (observe::NEEDS_LISTENER, "listener"),
            (
                "the memory of `test private` could not be read: denied",
                "memory",
            ),
            (
                "/bin/tool called unshare, so its filesystem view could not be verified",
                "filesystem_view",
            ),
            (
                "a Unix datagram socket could address an external peer, in `test private`",
                "unix_datagram",
            ),
            ("unknown observation failure in `test private`", "other"),
        ] {
            assert_eq!(test_incomplete_class(why), class);
        }
    }
}
