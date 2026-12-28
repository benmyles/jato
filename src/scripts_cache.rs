//! Observed Cargo build-script execution caching.
//!
//! The ordinary Cargo path uses `libjato_script.so`. Managed dev links a
//! constructor only into build scripts so live programs keep their own
//! loader environment. Both paths hand the script to
//! `jato __script <exe> [args...]`. That process asks the active build
//! supervisor (`JATO_SESSION`) to look up or record the build script keyed on
//! the build-script binary's content digest, arguments, working directory, and
//! input environment, verified against every file, directory, symlink,
//! subprocess, and nested C/Rust tool compilation observed while the script
//! ran. Passing, hermetic scripts whose surviving writes stay inside `OUT_DIR`
//! are cached and replayed (restoring `OUT_DIR` outputs, Cargo stdout
//! directives, and stderr) across clean builds, checkouts, and config changes,
//! while attributing all inputs and outputs to the enclosing whole build.
use crate::cas::{CommitOutcome, Placing, RecordIndex, Staged, Store, UpdateScope};
use crate::command::{
    self, Outcome, Ran, decode_detail, encode_detail, exit_code, field, harmless_socket, log,
    own_environment, umask,
};
use crate::managed::environment::{Policy, inherited_budget};
use crate::manifest::{
    Encoding, Env, Here, Input, Manifest, Output, Place, State, path_dirs, which,
};
use crate::observe::{self, Kind, Report, Stamp};
use crate::roots::{self, Roots, Surroundings};
use crate::scan::Digest;
use crate::wire::{self, Reader, Writer};
use anyhow::Result;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Instant;

pub(crate) mod nested;

pub const REQ_SCRIPT: u8 = 1;
pub const HIT: u8 = 0;
pub const RUN: u8 = 1;
pub const DECLINE: u8 = 2;
pub const RUN_OWN: u8 = 5;
pub const RUN_MANAGED: u8 = 6;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
const SCRIPT_SHIM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libjato_script.so"));
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
const SCRIPT_SHIM: &[u8] = &[];

/// Link the handoff into build scripts in dev. Giving LD_PRELOAD to
/// Cargo would also change every live program, runner and test it starts.
pub(crate) fn managed_link(job: &mut command::Job, cache: &Path) {
    #[cfg(all(
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    const OBJECT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/managed-script.o"));
    #[cfg(not(all(
        target_env = "gnu",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    const OBJECT: &[u8] = &[];
    if OBJECT.is_empty()
        || !job.selected_by_caller
        || !job.facts.links
        || !job.facts.emits_link
        || job.facts.test_harness
        || job.facts.machine.is_some()
        || job.request.env.contains_key(OsStr::new("CARGO_BIN_NAME"))
        || !job.name().starts_with("build_script_")
        || job
            .request
            .env
            .get(OsStr::new("JATO_CACHE_SCRIPTS"))
            .is_some_and(|v| v == "0")
    {
        return;
    }
    let Some(target) = job.roots.path(roots::TARGET) else {
        return;
    };
    let Some(out) = job
        .facts
        .hint
        .as_ref()
        .and_then(|out| out.strip_prefix(target).ok())
    else {
        return;
    };
    if !out.components().any(|c| c.as_os_str() == "build") {
        return;
    }
    let name = format!("jato-script-{}.o", blake3::hash(OBJECT).to_hex());
    if let Some(file) = observe::cached_library(cache, &name, OBJECT) {
        let mut arg = OsString::from("-Clink-arg=");
        arg.push(file);
        job.request.args.push(arg);
    }
}

fn os(bytes: &[u8]) -> OsString {
    OsString::from_vec(bytes.to_vec())
}

fn address(name: &OsStr) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name.as_bytes())
}

/// Extract `libjato_script.so` into the cache directory atomically, or `None`
/// if build-script caching is disabled or unsupported.
pub fn library(cache: &Path) -> Option<PathBuf> {
    if SCRIPT_SHIM.is_empty()
        || env::var_os("JATO_CACHE_SCRIPTS").is_some_and(|v| v == "0")
        || env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
    {
        return None;
    }
    static NAME: OnceLock<String> = OnceLock::new();
    let name = NAME.get_or_init(|| {
        format!(
            "jato-script-{}.so",
            &blake3::hash(SCRIPT_SHIM).to_hex().as_str()[..16]
        )
    });
    observe::cached_library(cache, name, SCRIPT_SHIM)
}

/// Attach `libjato_script.so` and its environment markers to a supervised
/// Cargo command so build scripts hand off to `jato __script`.
pub fn offer(cmd: &mut Command, cache: &Path, target: &Path) {
    // The shim matches the resolved executable under /proc/self/exe.
    // Cargo may only create the final directory after we set up the shim.
    let canonical = crate::roots::canonical_target(target);
    cmd.env("JATO_SCRIPT_TARGET", canonical);
    let Some(lib) = library(cache) else {
        return;
    };
    let Ok(bin) = crate::install_lock::executable() else {
        return;
    };
    cmd.env("JATO_SCRIPT_BIN", bin);
    let given = cmd
        .get_envs()
        .find(|(name, _)| *name == "LD_PRELOAD")
        .map(|(_, value)| value.map(OsStr::to_owned))
        .unwrap_or_else(|| env::var_os("LD_PRELOAD"));
    let mut load = lib.as_os_str().to_owned();
    if let Some(others) = given {
        for other in others
            .as_bytes()
            .split(|b| *b == b':' || *b == b' ')
            .filter(|other| !other.is_empty())
            .filter(|other| !observe::is_script_library(Path::new(OsStr::from_bytes(other))))
        {
            load.push(":");
            load.push(OsStr::from_bytes(other));
        }
    }
    cmd.env("LD_PRELOAD", load);
}

/// Remove build-script preload variables from a fallback command.
pub fn withdraw(cmd: &mut Command) {
    cmd.env_remove("JATO_SCRIPT_BIN")
        .env_remove("JATO_SCRIPT_TARGET")
        .env_remove("JATO_SCRIPT_DIRECT");
    let given = cmd
        .get_envs()
        .find(|(name, _)| *name == "LD_PRELOAD")
        .map(|(_, value)| value.map(OsStr::to_owned))
        .unwrap_or_else(|| env::var_os("LD_PRELOAD"));
    if let Some(others) = given {
        let kept: Vec<&[u8]> = others
            .as_bytes()
            .split(|b| *b == b':' || *b == b' ')
            .filter(|entry| !entry.is_empty())
            .filter(|entry| !observe::is_script_library(Path::new(OsStr::from_bytes(entry))))
            .collect();
        if kept.is_empty() {
            cmd.env_remove("LD_PRELOAD");
        } else {
            cmd.env("LD_PRELOAD", OsString::from_vec(kept.join(&b':')));
        }
    }
}

#[derive(Clone)]
pub struct ScriptRequest {
    pub cwd: PathBuf,
    pub binary: PathBuf,
    pub args: Vec<OsString>,
    pub env: Env,
}

#[derive(Default)]
pub struct ScriptChildren {
    native_env: Option<(OsString, OsString)>,
    stand_ins: Option<OsString>,
    pub reused: usize,
    out: Option<PathBuf>,
    pub nested: usize,
    nested_done: usize,
    pub nested_hits: usize,
    scratch: Option<PathBuf>,
    nested_env: BTreeSet<Vec<u8>>,
    nested_inputs: usize,
    /// The first source compiled separately for the script's own Cargo.
    /// Only the whole build can account for what that compiler examined.
    pub separate_compilation: Option<PathBuf>,
    pub parts: Vec<(
        Manifest,
        Roots,
        observe::ToolWindow,
        crate::command::ChildReads,
    )>,
}

impl ScriptChildren {
    pub(super) fn of(req: &ScriptRequest) -> Self {
        let native_env = req
            .env
            .get(OsStr::new("OUT_DIR"))
            .zip(req.env.get(OsStr::new("CARGO_ENCODED_RUSTFLAGS")))
            .map(|(out, flags)| (out.clone(), flags.clone()));
        Self {
            native_env,
            stand_ins: req.env.get(OsStr::new(crate::tools::DIRECTORY)).cloned(),
            out: out_dir_of(req),
            ..Default::default()
        }
    }

    pub(crate) fn inherited_tools(&self, env: &Env) -> bool {
        self.stand_ins.as_ref() == env.get(OsStr::new(crate::tools::DIRECTORY))
    }

    pub(crate) fn starting(&mut self, job: &command::Job) {
        self.nested += 1;
        if !job.facts.compiles() {
            return;
        }
        let root = self.out.as_ref().and_then(|out| {
            let relative = job.facts.hint.as_ref()?.strip_prefix(out).ok()?;
            let first = relative.components().next()?;
            Some(out.join(first))
        });
        if let Some(root) = root
            && self.scratch.get_or_insert_with(|| root.clone()) == &root
        {
            return;
        }
        self.separate_compilation.get_or_insert_with(|| {
            job.facts
                .source
                .clone()
                .unwrap_or_else(|| PathBuf::from(&job.request.program))
        });
    }

    // In a live script there is no outer whole-build record. Retain the
    // observations only for as long as a script hit is still possible.
    pub(crate) fn answered(&mut self, manifest: &Manifest, hit: bool) -> bool {
        self.nested_hits += usize::from(hit);
        self.nested_inputs = self.nested_inputs.saturating_add(manifest.inputs.len());
        if self.separate_compilation.is_some()
            || self.nested_inputs > 512_000
            || !manifest.removed.is_empty()
            || !manifest.saved.is_empty()
        {
            return false;
        }
        self.nested_done += 1;
        self.nested_env.extend(
            manifest
                .env
                .iter()
                .filter(|(key, _)| !key.contains(&0) && !key.contains(&b'='))
                .map(|(name, _)| name.clone()),
        );
        true
    }

    fn temporary(&self, report: &Report) -> Result<Option<&Path>, String> {
        if self.nested == 0 {
            return Ok(None);
        }
        if self.nested != self.nested_done {
            return Err("could not verify all nested compiler observations".into());
        }
        let Some(dir) = self.scratch.as_deref() else {
            return Ok(None);
        };
        let access = report
            .paths
            .get(dir)
            .ok_or("nested target creation was not observed")?;
        if access.kind != Kind::Absent
            || !access.written
            || !access.removed
            || access.link.is_some()
            || !matches!(dir.symlink_metadata(), Err(e) if e.kind()==io::ErrorKind::NotFound)
        {
            return Err(
                "the nested Cargo target was not created and removed within this script".into(),
            );
        }
        Ok(Some(dir))
    }

    pub(super) fn inherited(&self, env: &Env) -> bool {
        self.native_env.as_ref().is_some_and(|(out, flags)| {
            env.get(OsStr::new("OUT_DIR")) == Some(out)
                && env.get(OsStr::new("CARGO_ENCODED_RUSTFLAGS")) == Some(flags)
        })
    }
}

/// Environment variables included in a build script's recipe key.
///
/// Mirrors Cargo + Jato whole-build semantics: key on toolchain, Cargo,
/// compiler, linker, and native-sys build variables (plus `JATO_KEY_ENV`),
/// while leaving unrelated shell/agent/session/runtime variables out of the
/// recipe and recording every `cargo:rerun-if-env-changed=` variable the script
/// emits in `manifest.env`. `PATH` is omitted because `manifest.which` records
/// and verifies every `PATH` lookup; `LD_LIBRARY_PATH` is verified via
/// loader-equivalence in `manifest.env`.
pub(crate) fn script_keyed_env(name: &[u8]) -> bool {
    if (name.starts_with(b"JATO_") && !matches!(name, b"JATO_REMAP" | b"JATO_RELOCATE"))
        || name == b"LD_PRELOAD"
        || name == crate::manifest::LIBRARY_PATH
        || matches!(
            name,
            b"PWD"
                | b"OLDPWD"
                | b"SHLVL"
                | b"_"
                | b"PATH"
                | b"NUM_JOBS"
                | b"CARGO_MAKEFLAGS"
                | b"MAKEFLAGS"
                | b"MFLAGS"
                | b"RUSTC_WRAPPER"
                | b"RUSTC_WORKSPACE_WRAPPER"
                | b"CARGO_TARGET_DIR"
                | b"CARGO_BUILD_TARGET_DIR"
                | b"CARGO_BUILD_BUILD_DIR"
                | b"CARGO_BUILD_JOBS"
                | b"CARGO_INCREMENTAL"
                | b"CARGO_PRIMARY_PACKAGE"
                | b"CARGO_LOG"
                | b"RUSTC_LOG"
                | b"RUST_LOG"
                | b"RUST_BACKTRACE"
                | b"RUST_LIB_BACKTRACE"
                | b"RUST_TEST_THREADS"
        )
        || (name.starts_with(b"CARGO_TARGET_") && name.ends_with(b"_RUNNER"))
        || name.starts_with(b"CARGO_TERM_")
        || name.starts_with(b"CARGO_PROFILE_")
        || name.starts_with(b"CARGO_ALIAS_")
    {
        return false;
    }
    if crate::facts::keyed(name) {
        return true;
    }
    const EXTRA_EXACT: &[&[u8]] = &[
        b"CI",
        b"NO_COLOR",
        b"CLICOLOR",
        b"CLICOLOR_FORCE",
        b"TMPDIR",
        b"TMP",
        b"TEMP",
        b"TEMPDIR",
        b"AS",
        b"ASFLAGS",
        b"RANLIB",
        b"NM",
        b"STRIP",
        b"OBJCOPY",
        b"DLLTOOL",
        b"SSL_CERT_FILE",
        b"SSL_CERT_DIR",
        b"TZ",
    ];
    const EXTRA_PREFIXES: &[&[u8]] = &[
        b"HOST_",
        b"TARGET_",
        b"CXXFLAGS",
        b"CMAKE_",
        b"NINJA",
        b"NASM",
        b"YASM",
        b"CLANG_",
        b"LIBCLANG_",
        b"LLVM_",
        b"BINDGEN_",
        b"PROTOC",
        b"OPENSSL_",
        b"BORING_",
        b"AWS_LC_",
        b"RING_",
        b"ZSTD_",
        b"ZLIB_",
        b"LIBZ_",
        b"SQLITE",
        b"PQ_",
        b"LIBPQ_",
        b"SQLX_",
        b"PYO3_",
        b"PYTHON",
        b"CROSS_",
        b"VCPKG_",
        b"CONDA_",
        b"NIX_",
        b"SYSROOT",
        b"MACOSX_",
    ];
    EXTRA_EXACT.contains(&name) || EXTRA_PREFIXES.iter().any(|p| name.starts_with(p))
}

pub fn script_roots(req: &ScriptRequest, target: Option<&Path>) -> Roots {
    let named = target.map(Path::to_owned).or_else(|| {
        ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
            .iter()
            .find_map(|name| req.env.get(OsStr::new(name)))
            .map(|path| req.cwd.join(path))
    });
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

fn managed_recipe(
    req: &ScriptRequest,
    roots: &Roots,
    binary_digest: &Digest,
    policy: Policy,
) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key(command::SCRIPT_EPOCH);
    field(
        &mut hash,
        if policy == Policy::Literal {
            b"managed script v1"
        } else {
            command::DEV_EPOCH
        },
    );
    hash.update(binary_digest);
    field(&mut hash, req.cwd.as_os_str().as_bytes());
    field(&mut hash, req.binary.as_os_str().as_bytes());
    for root in [roots::WORK, roots::TARGET] {
        field(
            &mut hash,
            roots.path(root).map_or(&[], |p| p.as_os_str().as_bytes()),
        );
    }
    field(&mut hash, &(req.args.len() as u64).to_le_bytes());
    for arg in &req.args {
        field(&mut hash, arg.as_bytes());
    }
    for (name, value) in policy.inputs(&req.env) {
        field(&mut hash, name.as_bytes());
        field(&mut hash, value.as_bytes());
    }
    field(&mut hash, &umask().to_le_bytes());
    *hash.finalize().as_bytes()
}

pub fn script_recipe(req: &ScriptRequest, roots: &Roots, binary_digest: &Digest) -> Digest {
    if crate::managed::active() {
        return managed_recipe(req, roots, binary_digest, Policy::Project);
    }
    let mut hash = blake3::Hasher::new_derive_key(command::SCRIPT_EPOCH);
    if let Some(identity) = roots.link_identity() {
        field(&mut hash, &identity);
    }
    hash.update(binary_digest);
    // These are literal locations available to the running script.
    field(&mut hash, req.cwd.as_os_str().as_bytes());
    field(&mut hash, req.binary.as_os_str().as_bytes());
    for key in ["OUT_DIR", "CARGO_MANIFEST_DIR", "CARGO_MANIFEST_PATH"] {
        if let Some(dir) = req.env.get(OsStr::new(key)) {
            field(&mut hash, key.as_bytes());
            field(&mut hash, dir.as_bytes());
        }
    }
    field(&mut hash, &(req.args.len() as u64).to_le_bytes());
    for arg in &req.args {
        field(&mut hash, &roots.mark_os(arg));
    }
    field(&mut hash, b"environment");
    for (name, value) in &req.env {
        if !script_keyed_env(name.as_bytes()) {
            continue;
        }
        field(&mut hash, name.as_bytes());
        field(&mut hash, &roots.mark_os(value));
    }
    if let Some(key) = command::declared_env_key(&req.env) {
        field(&mut hash, &key);
    }
    field(&mut hash, &umask().to_le_bytes());
    *hash.finalize().as_bytes()
}

pub fn script_label(req: &ScriptRequest) -> String {
    if let Some(pkg) = req
        .env
        .get(OsStr::new("CARGO_PKG_NAME"))
        .and_then(|v| v.to_str())
    {
        return format!("script:{pkg}");
    }
    let name = req
        .binary
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("build-script");
    format!("script:{name}")
}

fn out_dir_of(req: &ScriptRequest) -> Option<PathBuf> {
    req.env
        .get(OsStr::new("OUT_DIR"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn managed_paths(req: &ScriptRequest, target: &Path) -> bool {
    let Some(out) = out_dir_of(req) else {
        return false;
    };
    req.args.is_empty()
        && req
            .env
            .get(OsStr::new("JATO_MANAGED"))
            .is_some_and(|v| v == "1")
        && req
            .env
            .get(OsStr::new("JATO_CACHE_SCRIPTS"))
            .is_none_or(|v| v != "0")
        && req.binary.file_name().is_some_and(|name| {
            name.as_bytes().starts_with(b"build-script-")
                || name.as_bytes().starts_with(b"build_script_")
        })
        && out.ends_with("out")
        && [req.binary.as_path(), out.as_path()].iter().all(|p| {
            p.strip_prefix(target).is_ok_and(|rel| {
                rel.components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && rel.components().any(|c| c.as_os_str() == "build")
            }) && p.canonicalize().is_ok_and(|real| real == **p)
        })
}

fn managed_outputs(req: &ScriptRequest, roots: &Roots, manifest: &Manifest) -> bool {
    let Some(out) = out_dir_of(req) else {
        return false;
    };
    crate::cas::invalid_destination(manifest, true).is_none()
        && manifest.saved.is_empty()
        && manifest.removed.is_empty()
        && manifest.outputs.iter().all(|o| {
            roots
                .join(o.root, &o.path)
                .is_some_and(|path| path.starts_with(&out))
        })
}

// An install changes two private names in a managed script's environment.
// Only substitute the leased image of this installation and the directory
// of identical tool names that led to it. All project overrides, arguments,
// locations and the digest of the script itself remain part of the request.
fn previous_request(req: &ScriptRequest, image: &Path, previous: &Path) -> Option<ScriptRequest> {
    let protected = |name: &str| command::declares_env_name(&req.env, name.as_bytes());
    if req.env.get(OsStr::new("RUSTC_WRAPPER"))? != image || protected("RUSTC_WRAPPER") {
        return None;
    }
    let mut old = req.clone();
    old.env
        .insert("RUSTC_WRAPPER".into(), previous.as_os_str().to_owned());
    if let Some(dir) = req.env.get(OsStr::new(crate::tools::DIRECTORY)) {
        if protected(crate::tools::DIRECTORY) || protected("PATH") {
            return None;
        }
        let path = req.env.get(OsStr::new("PATH"))?;
        let rest = path.as_bytes().strip_prefix(dir.as_bytes())?;
        if !rest.is_empty() && !rest.starts_with(b":") {
            return None;
        }
        let before = crate::tools::earlier_directory(Path::new(dir), image, previous)?;
        let mut path = before.as_os_str().to_owned();
        path.push(OsStr::from_bytes(rest));
        old.env.insert("PATH".into(), path);
        old.env
            .insert(crate::tools::DIRECTORY.into(), before.into_os_string());
    }
    Some(old)
}

/// Look up the older encoding only on a miss. Neither a name nor an
/// index row can supply a result. Check the issuing key, current inputs,
/// environment declarations, destinations and restored bytes as usual.
/// A verified match can use the existing objects under the new key too.
pub(crate) fn upgrade(
    req: &ScriptRequest,
    roots: &Roots,
    binary: &Digest,
    recipe: &Digest,
    store: &mut Store,
    cause: &mut Option<String>,
) -> Result<Option<(Outcome, Manifest)>> {
    let Some(image) = crate::install_lock::image() else {
        return Ok(None);
    };
    static PREVIOUS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    for previous in PREVIOUS.get_or_init(crate::install_lock::previous_images) {
        let Some(mut old) = previous_request(req, image, previous) else {
            continue;
        };
        let runner = crate::test_history::runner_name();
        for (policy, with_runner) in [
            (Policy::Project, false),
            (Policy::WithControls, false),
            (Policy::WithBudgets, false),
            (Policy::Literal, false),
            (Policy::Literal, true),
        ] {
            if policy == Policy::WithBudgets && !inherited_budget(&old.env) {
                continue;
            }
            if with_runner {
                if old.env.contains_key(OsStr::new(&runner))
                    || command::declares_env_name(&old.env, runner.as_bytes())
                {
                    continue;
                }
                let mut command = previous.as_os_str().to_owned();
                command.push(" __dev_test");
                old.env.insert(runner.clone().into(), command);
            }
            let earlier = managed_recipe(&old, roots, binary, policy);
            let candidates = store.candidates(&earlier)?;
            if candidates.is_empty() {
                continue;
            }
            let Some(_lease) = crate::install_lock::hold_previous(previous) else {
                continue;
            };
            let Some((outcome, manifest)) = lookup(req, roots, &earlier, store, cause)? else {
                continue;
            };
            let key = manifest.key(&earlier);
            if let Some(candidate) = candidates.iter().find(|c| c.key == key)
                && let Some((detail, cost)) = store.detail(candidate)
                && *blake3::hash(&detail).as_bytes() == manifest.detail
            {
                let _ = store.commit("build script", recipe, &manifest, &detail, cost, &mut []);
            }
            return Ok(Some((outcome, manifest)));
        }
    }
    Ok(None)
}

/// Look up a cached passing build-script execution.
pub fn lookup(
    req: &ScriptRequest,
    roots: &Roots,
    recipe: &Digest,
    store: &mut Store,
    cause: &mut Option<String>,
) -> Result<Option<(Outcome, Manifest)>> {
    if out_dir_of(req).is_none() || !crate::manifest::executable(&req.binary) {
        return Ok(None);
    }
    let path = path_dirs(&req.cwd, &req.env);
    for attempt in 0..2 {
        let mut forget = Vec::new();
        let mut matched = None;
        store.read(|store| {
            let candidates = store.candidates(recipe)?;
            if attempt == 0
                && candidates.is_empty()
                && store.miss_reason(recipe, "build script").as_deref()
                    == Some(crate::index::CAPACITY_REASON)
            {
                *cause = Some(crate::index::CAPACITY_REASON.to_owned());
            }
            let mut here = Here::new(roots, &req.env, &path, None, false);
            // Decode candidates and prefer clean ones (zero pre-existing
            // `TARGET` `State::File` inputs inside `OUT_DIR`) ahead of dirty
            // candidates so persistent targets adopt portable script records
            // whenever their `OUT_DIR` files match the clean run's outputs.
            let mut decoded: Vec<(_, Manifest, bool)> = Vec::with_capacity(candidates.len());
            for candidate in &candidates {
                let stored = store.record(candidate).unwrap_or_default();
                let manifest = match Manifest::decode_candidate(&stored, recipe, &candidate.key) {
                    Ok(Some(m)) => m,
                    Ok(None) => continue,
                    Err(_) => {
                        forget.push(candidate.rejected(None));
                        continue;
                    }
                };
                if crate::managed::active() && !managed_outputs(req, roots, &manifest) {
                    continue;
                }
                let has_dirty_out_input = manifest.inputs.iter().any(|i| {
                    i.root == roots::TARGET
                        && i.state.is_file()
                        && Manifest::is_build_script_out_path(&i.path)
                });
                decoded.push((candidate, manifest, has_dirty_out_input));
            }
            decoded.sort_by_key(|(_, _, dirty)| *dirty);
            for (candidate, mut manifest, _) in decoded {
                if manifest.placed(roots).is_err() {
                    continue;
                }
                if let Err((reason, mismatch)) = manifest.holds_detailed(&mut here, store) {
                    if cause.is_none() && crate::misses::active() {
                        *cause = mismatch
                            .and_then(|m| m.brief(&manifest, roots))
                            .or_else(|| manifest.environment_change(&reason));
                    }
                    continue;
                }
                let mut damaged = false;
                let restored = store.restore(
                    candidate,
                    &mut manifest,
                    roots,
                    Placing::default(),
                    &mut damaged,
                )?;
                let Some(restored) = restored else {
                    if damaged {
                        forget.push(candidate.rejected(Some(manifest.detail)));
                    }
                    continue;
                };
                let Some((code, stdout, stderr)) = decode_detail(&restored.detail) else {
                    continue;
                };
                let (Some(stdout), Some(stderr)) = (roots.unmark(stdout), roots.unmark(stderr))
                else {
                    continue;
                };
                store.count("script_hit", 1);
                store.count("saved_ms", restored.cost_ms);
                log(&script_label(req), "hit");
                matched = Some((
                    Outcome {
                        code,
                        stdout: stdout.into_owned(),
                        stderr: stderr.into_owned(),
                    },
                    manifest,
                ));
                break;
            }
            Ok(())
        })?;
        for key in forget {
            store.forget(key);
        }
        if matched.is_some() || attempt > 0 || !store.has_remote() {
            return Ok(matched);
        }
        let mut here = Here::new(roots, &req.env, &path, None, false);
        if !store.pull_remote(recipe, &mut here, roots, true, "build script") {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Record a passing, hermetic build-script execution whose surviving writes
/// stay inside `OUT_DIR`.
pub fn record(
    req: &ScriptRequest,
    roots: &Roots,
    recipe: &Digest,
    ran: &Ran,
    report: &Report,
    children: &ScriptChildren,
    store: &mut Store,
) -> Result<Manifest, String> {
    if !ran.success {
        return Err(format!("exited with status {}", ran.code));
    }
    if let Some(why) = &report.incomplete {
        return Err(why.clone());
    }
    if let Some(source) = &children.separate_compilation {
        if children.nested > 0 {
            return Err(format!(
                "nested Cargo did not use a single temporary target under OUT_DIR, reused {} of {} compiler requests",
                children.nested_hits, children.nested
            ));
        }
        return Err(format!(
            "its Cargo started a compiler for {} whose inputs only the whole build knows",
            source.display()
        ));
    }
    if let Some(path) = &report.during_tool {
        return Err(format!(
            "`{}` examined {} while a nested compiler was writing it",
            req.binary.display(),
            path.display()
        ));
    }
    if report.network {
        return Err("it used the network".into());
    }
    if report.survivors {
        return Err("a child process outlived the build script".into());
    }
    if let Some((socket, caller)) = report.sockets.iter().find(|(s, _)| !harmless_socket(s)) {
        return Err(format!(
            "`{caller}` talked to a service at {}",
            socket.display()
        ));
    }
    let (Some(stdout), Some(stderr)) = (&ran.stdout, &ran.stderr) else {
        return Err("it printed more than can be kept".into());
    };
    let Some(out_dir) = out_dir_of(req) else {
        return Err("OUT_DIR is not set".into());
    };
    let temporary = children.temporary(report)?;
    let internal = |path: &Path| temporary.is_some_and(|dir| path.starts_with(dir));
    let mut nested_env = children.nested_env.clone();
    if let Some(dir) = temporary {
        let names = report
            .nested_runs
            .as_ref()
            .ok_or("no nested Cargo execution trace")?
            .verified(dir, report)?;
        nested_env.extend(names);
    }
    let canon_out = fs::canonicalize(&out_dir).ok();
    let in_out_dir = |path: &Path| -> bool {
        path.starts_with(&out_dir)
            || canon_out.as_ref().is_some_and(|c| path.starts_with(c))
            || fs::canonicalize(path)
                .ok()
                .is_some_and(|p| canon_out.as_ref().is_some_and(|c| p.starts_with(c)))
    };

    let begun = Instant::now();
    let trace = env::var_os("JATO_LOG").is_some();
    let mut timing = crate::command::RecordMetrics::new("inputs", begun, trace);
    let mut manifest = Manifest::default();
    let mut made: HashSet<Place> = HashSet::new();
    let mut outputs: Vec<(u8, PathBuf, PathBuf)> = Vec::new();
    let mut output_set: HashSet<Place> = HashSet::new();

    let mut record_made = |place: Place| {
        if place.0 == roots::TARGET {
            for dir in place.1.ancestors().skip(1) {
                if dir.as_os_str().is_empty() || !made.insert((place.0, dir.to_owned())) {
                    break;
                }
            }
        }
        made.insert(place);
    };

    // Outputs written by cached nested compilers/tools (e.g. `cc` -> `OUT_DIR/foo.o`).
    let mut child_inputs: HashMap<Place, (Option<Vec<u8>>, State)> = HashMap::new();
    let mut child_which: HashSet<Vec<u8>> = HashSet::new();
    let mut child_pins: BTreeSet<Place> = BTreeSet::new();
    let mut prior_absence = HashSet::new();
    if let Some(dir) = temporary {
        let (root, rel) = roots.split(dir);
        prior_absence.insert((root, rel.to_owned()));
    }
    let mut repopulated = HashMap::new();
    let mut scratch_outputs = HashSet::new();
    struct Writers<'a> {
        first: observe::ToolWindow,
        first_index: usize,
        last: observe::ToolWindow,
        output: &'a Output,
    }
    let mut writers: HashMap<Place, Writers<'_>> = HashMap::new();
    let mut previous = HashMap::new();
    // A failed tool's readlink on a regular file can be checked by
    // the first writer's original file input. Discharge every such
    // probe below, after mapping the compiler inputs to these roots.
    let mut link_probes = HashMap::new();
    let mut prior_files = HashSet::new();
    for (index, (child_manifest, child_roots, window, _)) in children.parts.iter().enumerate() {
        for out in &child_manifest.outputs {
            let Some(abs) = child_roots.join(out.root, &out.path) else {
                return Err("child compiler output could not be located".into());
            };
            if internal(&abs) && !crate::mount::has_parent(&abs) {
                continue;
            }
            let (r, rel) = roots.split(&abs);
            let place = (r, rel.to_owned());
            // Keep the first tool's input. A later tool can only
            // use the output of a writer we know has already returned.
            let mut supplied = false;
            if let Some(seen) = writers.get_mut(&place) {
                if !window.after_tool(seen.last) {
                    return Err(format!("overlapping compiler writes to {}", abs.display()));
                }
                previous.insert((index, out.root, out.path.as_path()), seen.output);
                // Each look after the first writer's reply saw a finished
                // file. Scopes::end_tool ruled out a look during any of
                // the writes, including one between two other looks.
                // A script can archive each object before the next compiler
                // writes the same name again.
                supplied = seen.output.root == roots::TARGET
                    && r == roots::TARGET
                    && Manifest::is_build_script_out_path(rel)
                    && in_out_dir(&abs)
                    && report.paths.get(&abs).is_some_and(|a| {
                        a.first > seen.first.after
                            && a.kind == Kind::File
                            && a.links == 1
                            && a.origin.is_none()
                            && !a.tried_removal
                            && !a.exclusive_create
                            && !a.updated
                            && a.link.is_none()
                            && !a.written
                            && !a.removed
                            && !a.executed
                            && !a.appeared
                    });
                seen.last = *window;
                seen.output = out;
            } else {
                writers.insert(
                    place.clone(),
                    Writers {
                        first: *window,
                        first_index: index,
                        last: *window,
                        output: out,
                    },
                );
            }
            if let Some(access) = report.paths.get(&abs) {
                if r == roots::TARGET
                    && in_out_dir(&abs)
                    && out.root == roots::TARGET
                    && out.encoding == Encoding::Raw
                    && abs.is_file()
                    && let Some(parent) = abs.parent().and_then(|p| report.paths.get(p))
                    && window.repopulates(access, parent)
                {
                    repopulated.insert(place.clone(), out);
                } else if r == roots::TARGET
                    && in_out_dir(&abs)
                    && out.root == roots::TARGET
                    && writers[&place].first.earlier_link_probe(access)
                {
                    link_probes.insert(place.clone(), access.mode);
                } else if !supplied && window.prior_absence(access, &abs, &req.binary)? {
                    prior_absence.insert(place.clone());
                } else if access.removed
                    && window.after != 0
                    && window.after < access.first
                    && access.kind == Kind::File
                    && access.link.is_none()
                    && in_out_dir(&abs)
                    && let Some(parent) = abs.parent().and_then(|p| report.paths.get(p))
                    && window.in_scratch_dir(parent)
                {
                    scratch_outputs.insert(place.clone());
                }
            }
            record_made(place.clone());
            if abs.is_file() {
                if !in_out_dir(&abs) {
                    return Err(format!(
                        "child compiler wrote {} outside OUT_DIR",
                        abs.display()
                    ));
                }
                if output_set.insert(place) {
                    outputs.push((r, rel.to_owned(), abs));
                }
            }
        }
    }
    for (index, (child_manifest, child_roots, window, reads)) in children.parts.iter().enumerate() {
        for (i, input) in child_manifest.inputs.iter().enumerate() {
            let Some(abs) = child_roots.join(input.root, &input.path) else {
                return Err("child compiler input could not be located".into());
            };
            if internal(&abs) {
                if input.link.is_some() || crate::mount::has_parent(&abs) {
                    return Err("ambiguous nested input".into());
                }
                continue;
            }
            let (root, rel) = if input.root == roots::ORIGINAL {
                (roots::ORIGINAL, abs.as_path())
            } else {
                roots.split(&abs)
            };
            let place = (root, rel.to_owned());
            let link = match &input.link {
                Some(link) => {
                    let raw = child_roots
                        .unmark(link)
                        .ok_or_else(|| "child link could not be unmarked".to_owned())?;
                    Some(roots.mark(&raw).into_owned())
                }
                None => None,
            };
            // Keep the script's original conditions on a generated source
            // or temporary directory. A later compiler sees their result.
            // Never drop a directory listing or a link probe.
            if place.0 == roots::TARGET
                && Manifest::is_build_script_out_path(&place.1)
                && link.is_none()
                && let Some(access) = report.paths.get(&abs)
                && access.link.is_none()
                && access.written
                && in_out_dir(&abs)
            {
                if let State::Dir(None, dir) = input.state
                    && window.after_creation(access)
                    && !access.removed
                    && (access.kind == Kind::Absent || access.kind == Kind::Dir)
                    && fs::symlink_metadata(&abs)
                        .is_ok_and(|m| m.is_dir() && observe::file_mode(&m) == dir.mode)
                {
                    continue;
                }
                if matches!(input.state, State::Dir(None, _))
                    && window.in_scratch_dir(access)
                    && fs::symlink_metadata(&abs)
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    continue;
                }
                if input.state.is_file() || input.state.absent() {
                    let read = crate::command::ChildRead::at(Some(reads), *window, i);
                    if read.before_write(
                        access,
                        input.state.absent(),
                        Some(&input.state),
                        &abs,
                        &req.binary,
                    )? {
                        prior_absence.insert(place);
                    }
                    continue;
                }
            }
            // Two compiler commands may be the only users of a path.
            // In that case the script's own report has no access for it.
            if let Some(old) = previous.get(&(index, input.root, input.path.as_path())) {
                if input.root == roots::TARGET
                    && old.root == roots::TARGET
                    && place.0 == roots::TARGET
                    && Manifest::is_build_script_out_path(&place.1)
                    && link.is_none()
                    && old.encoding == Encoding::Raw
                    && match &input.state {
                        State::File(digest, mode, 1) => {
                            old.digest == *digest && old.mode & 0o7777 == u32::from(*mode)
                        }
                        State::Probed(Some(file)) if file.links == 1 => {
                            old.size == file.size && old.mode & 0o7777 == u32::from(file.mode)
                        }
                        State::Probed(None) => true,
                        _ => false,
                    }
                {
                    continue;
                }
                return Err(format!(
                    "a nested compiler saw a different replacement at {}",
                    abs.display()
                ));
            }
            if let Some(writer) = writers.get(&place)
                && !window.after_tool(writer.first)
            {
                if input.state.absent() && link.is_none() {
                    if repopulated.contains_key(&place) {
                        if writer.first_index == index {
                            continue;
                        }
                        return Err(format!(
                            "a compiler looked for {} before its replacement",
                            abs.display()
                        ));
                    }
                    prior_absence.insert(place);
                    continue;
                }
                // An assembler can probe its own destination. Preserve
                // the first writer's exact condition. An earlier reader
                // cannot establish this ordering.
                if writer.first_index == index
                    && matches!(input.state, State::File(_, _, 1))
                    && link.is_none()
                    && input.root == roots::TARGET
                    && place.0 == roots::TARGET
                    && Manifest::is_build_script_out_path(&place.1)
                    && output_set.contains(&place)
                {
                    if let State::File(_, mode, 1) = input.state
                        && link_probes.get(&place) == Some(&mode)
                    {
                        link_probes.remove(&place);
                    }
                    prior_files.insert(place.clone());
                } else {
                    return Err(format!(
                        "a nested compiler replaced an earlier input at {}",
                        abs.display()
                    ));
                }
            }
            if let Some((prior_link, state)) = child_inputs.get_mut(&place) {
                if *prior_link != link {
                    return Err(format!(
                        "nested tools observed different inputs at {}",
                        place.1.display()
                    ));
                }
                let mut seen = input.state.clone();
                seen.take_names_of(state, place.0, &place.1, roots);
                if !state.merge(&seen) {
                    let Some(probed_size) = state.merge_probed_file(&seen) else {
                        return Err(format!(
                            "nested tools observed different inputs at {}",
                            place.1.display()
                        ));
                    };
                    if !crate::command::verify_probed_file_size(
                        store,
                        roots,
                        place.0,
                        &place.1,
                        state,
                        probed_size,
                    ) {
                        return Err(format!(
                            "nested tools observed different inputs at {}",
                            place.1.display()
                        ));
                    }
                }
            } else {
                child_inputs.insert(place, (link, input.state.clone()));
            }
        }
        for (name, _) in &child_manifest.which {
            child_which.insert(name.clone());
        }
        for (_, named) in &child_manifest.pins {
            for id in [roots::WORK, roots::TARGET] {
                if let Some(root) = roots.path(id)
                    && named.starts_with(root)
                {
                    child_pins.insert((id, root.to_owned()));
                }
            }
        }
    }

    for (place, _) in link_probes {
        if !child_inputs.contains_key(&place)
            && !prior_absence.contains(&place)
            && writers.get(&place).is_some_and(|w| {
                w.output.root == roots::TARGET && w.output.encoding == Encoding::Raw
            })
            && roots
                .join(place.0, &place.1)
                .and_then(|p| fs::symlink_metadata(p).ok())
                .is_some_and(|m| m.is_file() && std::os::unix::fs::MetadataExt::nlink(&m) == 1)
        {
            child_inputs.insert(place.clone(), (None, State::Probed(None)));
            prior_files.insert(place);
            continue;
        }
        return Err(format!(
            "a compiler replaced {} without checking the file probed earlier",
            place.1.display()
        ));
    }
    let mut listings: HashMap<Place, Vec<observe::ListedEntry>> = HashMap::new();
    let mut recreated_dirs = Vec::new();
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
    // A Cargo the script starts takes the same locks as the one
    // that started the script. Keep a file either script or tool used.
    let mut paths: Vec<_> = report
        .paths
        .iter()
        .filter(|(path, access)| {
            !internal(path) && !command::cargo_lock_or_cache(path, access, &report.paths)
        })
        .collect();
    paths.sort_by_key(|(path, _)| *path);

    // Pre-register all paths written by the script itself so `sub/../gen.h`
    // reads of generated files inside OUT_DIR are treated as internal.
    for &(path, access) in &paths {
        if access.written {
            let (root, rel) = roots.split(path);
            record_made((root, rel.to_owned()));
        }
    }

    let was_made = |place: &Place| -> bool {
        made.contains(place)
            || (place.0 == roots::TARGET
                && place
                    .1
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                && roots
                    .join(place.0, &place.1)
                    .and_then(|p| fs::canonicalize(p).ok())
                    .is_some_and(|canon| {
                        let (cr, crel) = roots.split(&canon);
                        cr == roots::TARGET && made.contains(&(cr, crel.to_owned()))
                    }))
    };

    for (path, access) in paths {
        // The build-script binary is already keyed by digest in `recipe`.
        if *path == req.binary {
            if access.written || access.removed {
                return Err("the script changed its own executable".into());
            }
            continue;
        }
        let (root, rel) = roots.split(path);
        let anchored = access.absolute_input(root, false, false);
        let archive = access.reads_archive(root, path);
        if (archive || (anchored && !access.can_check_both(root, path, roots)))
            && let Some(base) = roots.path(root)
        {
            child_pins.insert((root, base.to_owned()));
        }
        let place = (root, rel.to_owned());
        let now = fs::symlink_metadata(path);
        if crate::managed::active()
            && (access.written || access.removed)
            && (root != roots::TARGET
                || !path.starts_with(&out_dir)
                || crate::mount::has_parent(rel))
            && (access.kind != Kind::Absent
                || access.link.is_some()
                || !now
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
        {
            return Err(format!(
                "it changed a path outside OUT_DIR at {}",
                path.display()
            ));
        }
        if repopulated.contains_key(&place) {
            let state =
                State::before_replacement(store, report, root, rel, access).ok_or_else(|| {
                    format!("it removed {} before a compiler wrote it", path.display())
                })?;
            manifest.inputs.push(Input {
                root,
                path: rel.to_owned(),
                link: None,
                state,
            });
            continue;
        }
        if !access.written && prior_absence.contains(&place) {
            continue;
        }
        if access.written {
            // Only accept an unchanged file. A script scope attributes
            // its children to the script when the parent absorbs it.
            let update = if !prior_absence.contains(&place)
                && (root != roots::TARGET
                    || (access.updated
                        && !access.nested_cargo
                        && !writers.contains_key(&place)
                        && !child_inputs.contains_key(&place)
                        && Manifest::is_build_script_out_path(rel)
                        && in_out_dir(path)))
            {
                State::unchanged_update(
                    UpdateScope::Script,
                    report,
                    access,
                    root,
                    path,
                    &now,
                    store,
                )
            } else {
                Err("ownership_or_order")
            };
            let proof = match update {
                Ok(state) => {
                    manifest.inputs.push(Input {
                        root,
                        path: rel.to_owned(),
                        link: None,
                        state,
                    });
                    continue;
                }
                Err(proof) => proof,
            };
            if root == roots::TARGET
                && access.kind == Kind::Dir
                && !prior_absence.contains(&place)
                && in_out_dir(path)
                && let Ok(meta) = &now
                && let Some(state) = State::recreated_directory(rel, access, meta)
                && let Some(names) = &access.listing
            {
                recreated_dirs.push(rel.to_owned());
                listings.insert(place, names.clone());
                manifest.inputs.push(Input {
                    root,
                    path: rel.to_owned(),
                    link: None,
                    state,
                });
                continue;
            }
            if !prior_absence.contains(&place)
                && !(in_out_dir(path)
                    && writers
                        .get(&place)
                        .is_some_and(|writer| writer.first.supplied_probe(access)))
                && (access.exclusive_create
                    || access.tried_removal
                    || (access.temporary_output(&now) && in_out_dir(path))
                    || (access.probed_before_creation() && now.is_err())
                    || (access.probed
                        && access.first < access.made
                        && now.as_ref().is_ok_and(|m| m.is_file())))
            {
                let Some(state) = State::before_replacement(store, report, root, rel, access)
                else {
                    return Err(format!("it examined {} before writing it", path.display()));
                };
                manifest.inputs.push(Input {
                    root,
                    path: rel.to_owned(),
                    link: None,
                    state,
                });
            }
            if access.read {
                return Err(access.read_write_decline(
                    "it",
                    path,
                    &now,
                    report,
                    access.update_detail("script", proof),
                ));
            }
            if access.updated && !access.created && now.as_ref().is_ok_and(|m| !m.is_dir()) {
                return Err(format!("it modified {}", path.display()));
            }
            match &now {
                Ok(meta) if meta.is_file() => {
                    if !in_out_dir(path) {
                        return Err(format!("it wrote {} outside OUT_DIR", path.display()));
                    }
                    if std::os::unix::fs::MetadataExt::nlink(meta) > 1 {
                        return Err(format!("it left multiple hard links to {}", path.display()));
                    }
                    if let Some(why) = command::inherited_permissions(path, access, meta) {
                        return Err(why);
                    }
                    if output_set.insert(place) {
                        outputs.push((root, rel.to_owned(), path.clone()));
                    }
                }
                Ok(meta) if meta.is_dir() => (),
                Ok(_) => return Err(format!("it created {}, not a file", path.display())),
                Err(_) => (),
            }
            continue;
        }
        if access.removed && (access.kind != Kind::Absent || access.link.is_some()) {
            // Writing an object makes its ancestors appear in `made`,
            // even when the directory existed before the script. A hit
            // cannot reproduce a deletion from that directory.
            if scratch_outputs.contains(&place)
                && now.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            return Err(format!("it removed {}", path.display()));
        }
        // Writing a file creates an entry in its parent, but it does not
        // establish that we created the directory. A failed mkdir or an
        // explicit probe in OUT_DIR still depends on that directory.
        let existing_dir = access.kind == Kind::Dir
            && root == roots::TARGET
            && Manifest::is_build_script_out_path(rel)
            && in_out_dir(path);
        if access.created || (!existing_dir && was_made(&place)) {
            continue;
        }
        let passed = access.kind == Kind::Dir && access.listing.is_none() && access.link.is_none();
        // Cargo creates OUT_DIR and its parents before this script runs.
        // An existing subdirectory that the script examined but did not
        // make is an input, even if it never listed the directory.
        if passed
            && (leads_to(path)
                || out_dir.starts_with(path)
                || canon_out.as_ref().is_some_and(|dir| dir.starts_with(path)))
        {
            continue;
        }
        let state = match access.kind {
            Kind::Absent | Kind::Failed(_) if access.appeared || !access.same_miss(path, &now) => {
                return Err(format!("{} appeared while it ran", path.display()));
            }
            Kind::Absent => State::Absent,
            Kind::Failed(cause) => State::Failed(cause),
            Kind::Dir => {
                if let Some(names) = &access.listing {
                    listings.insert(place.clone(), names.clone());
                }
                State::observed_directory(access)
            }
            Kind::File => {
                if path == Path::new("/etc/ld.so.cache") {
                    continue;
                }
                let Ok(meta) = fs::metadata(path) else {
                    return Err(format!("{} went away while it ran", path.display()));
                };
                let stamp = Stamp::of(&meta);
                if !access.still_holds(path, &meta, false) {
                    return Err(format!("{} changed while it ran", path.display()));
                }
                State::observed_file(store, path, stamp, roots, root, access)
                    .map_err(|e| format!("{}: {e}", path.display()))?
            }
            Kind::Other if access.read => {
                return Err(format!("it read {}, not a file", path.display()));
            }
            Kind::Other => continue,
        };
        if archive || (anchored && access.can_check_both(root, path, roots)) {
            let mut original = state.clone();
            if root == roots::TARGET
                && let State::File(digest, _, _) = &mut original
            {
                *digest = store
                    .digest_seen(path, access.stamp.unwrap())
                    .map_err(|e| format!("could not verify {}: {e}", path.display()))?;
            }
            manifest.inputs.push(Input {
                root: roots::ORIGINAL,
                path: path.to_owned(),
                link: None,
                state: original,
            });
        }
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

    // Merge inputs from nested cached compilers/tools, skipping anything made
    // internally by this build script or its tools.
    manifest
        .inputs
        .extend(prior_absence.into_iter().map(|(root, path)| Input {
            root,
            path,
            link: None,
            state: State::RequiresAbsence,
        }));
    let mut have: HashSet<Place> = manifest
        .inputs
        .iter()
        .map(|i| (i.root, i.path.clone()))
        .collect();
    for input in &mut manifest.inputs {
        if let Some((link, mut state)) = child_inputs.remove(&(input.root, input.path.clone())) {
            state.take_names_of(&input.state, input.root, &input.path, roots);
            if input.link != link {
                return Err(format!(
                    "nested tool observed different input at {}",
                    input.path.display()
                ));
            }
            if !input.state.merge(&state) {
                let Some(probed_size) = input.state.merge_probed_file(&state) else {
                    return Err(format!(
                        "nested tool observed different input at {}",
                        input.path.display()
                    ));
                };
                if !crate::command::verify_probed_file_size(
                    store,
                    roots,
                    input.root,
                    &input.path,
                    &input.state,
                    probed_size,
                ) {
                    return Err(format!(
                        "nested tool observed different input at {}",
                        input.path.display()
                    ));
                }
            }
        }
    }
    for (place, (link, state)) in child_inputs {
        if (prior_files.contains(&place) || !was_made(&place)) && have.insert(place.clone()) {
            manifest.inputs.push(Input {
                root: place.0,
                path: place.1,
                link,
                state,
            });
        }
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
        let place = (root, rel.to_owned());
        if have.insert(place) {
            manifest.inputs.push(Input {
                root,
                path: rel.to_owned(),
                link: Some(roots.mark_os(target.as_os_str()).into_owned()),
                state: State::directory_link(&dir),
            });
        }
    }

    // Record PATH lookups (both direct and from nested tools).
    let path_list = path_dirs(&req.cwd, &req.env);
    let mut names = BTreeSet::new();
    for path in report.paths.keys() {
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name())
            && path_list.iter().any(|d| d == dir)
        {
            names.insert(name.to_owned());
        }
    }
    for name in child_which {
        names.insert(os(&name));
    }
    for name in names {
        let found: Option<Place> = which(&name, &path_list).map(|p| {
            let (root, rel) = roots.split(&p);
            (root, rel.to_owned())
        });
        manifest.which.push((name.as_bytes().to_vec(), found));
    }

    // Cargo exposes the search list to scripts too. A script that
    // declares it needs the string, even when the same libraries load.
    let lib_var = crate::manifest::LIBRARY_PATH;
    let mut watched = command::script_env_deps(stdout);
    if !nested_env.is_empty() {
        nested_env.extend(watched);
        watched = nested_env.into_iter().collect();
    }
    manifest.loader_only = !watched.iter().any(|n| n == lib_var);
    if manifest.loader_only {
        watched.push(lib_var.to_vec());
    }
    for name in watched {
        let value = req
            .env
            .get(OsStr::from_bytes(&name))
            .map(|v| roots.mark_os(v).into_owned());
        manifest.env.push((name, value));
    }
    manifest.pin_watched_env(roots);

    // Record twins for files beside the workspace so checkout-adjacent files
    // cannot cross-contaminate.
    if let Some(work) = roots.path(roots::WORK) {
        let around = Surroundings::of(work, &req.env);
        let twins: Vec<Input> = manifest
            .inputs
            .iter()
            .filter(|i| {
                i.root == roots::ABSOLUTE
                    && around.beside(&i.path)
                    && !i.reached_by_name(&around)
                    && !around.kept(&i.path)
            })
            .map(|i| i.workspace_twin(work, &around))
            .collect();
        for twin in twins {
            if have.insert((twin.root, twin.path.clone())) {
                manifest.inputs.push(twin);
            }
        }
    }

    // Compute directory listing digests, filtering out this script's own outputs.
    let mut dir_own: HashMap<(u8, &Path), HashSet<&OsStr>> = HashMap::new();
    for (root, rel, _) in &outputs {
        if let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) {
            dir_own.entry((*root, parent)).or_default().insert(name);
        }
    }
    manifest.check_recreated_directories(roots, report, &recreated_dirs, &repopulated, &dir_own)?;
    for input in &mut manifest.inputs {
        let place = (input.root, input.path.clone());
        if let (State::Dir(_, dir), Some(mut entries)) = (&input.state, listings.remove(&place)) {
            let own_direct = dir_own.get(&(place.0, place.1.as_path()));
            entries.retain(|entry| {
                !own_direct.is_some_and(|set| set.contains(entry.name.as_os_str()))
            });
            if !input.state.merge(&State::directory(
                Some(observe::listing_digest(entries)),
                dir.mode,
            )) {
                return Err(format!(
                    "nested tool observed different entries at {}",
                    input.path.display()
                ));
            }
        }
    }

    if let Some(target) = roots.path(roots::TARGET)
        && let Err(rel) = crate::target_cleanup::check_parents(
            Some(target),
            outputs
                .iter()
                .filter(|(root, _, _)| *root == roots::TARGET)
                .map(|(_, rel, _)| rel.as_path()),
        )
    {
        return Err(format!(
            "an output goes through a link or a parent directory below the target: {}",
            target.join(rel).display()
        ));
    }
    timing.next("stage");
    // Stage all surviving OUT_DIR outputs.
    let to_read: Vec<&Path> = outputs.iter().map(|(_, _, p)| p.as_path()).collect();
    let mut staged: Vec<Staged> = Vec::with_capacity(to_read.len());
    let spellings: Vec<u8> = roots.spellings().iter().map(|(id, _)| *id).collect();
    for pin in child_pins {
        manifest.pins.push(pin);
    }
    for ((root, rel, _), staged_res) in outputs
        .iter()
        .zip(store.stage_many_with(&to_read, roots, false))
    {
        let out = staged_res.map_err(|e| format!("{e:#}"))?;
        for (id, named) in spellings.iter().zip(&out.names) {
            let pin = (*id, roots.path(*id).unwrap().to_owned());
            if *named && !manifest.pins.contains(&pin) {
                manifest.pins.push(pin);
            }
        }
        let mut output = Output {
            root: *root,
            path: rel.clone(),
            digest: out.digest,
            size: out.size,
            mode: out.mode,
            encoding: out.encoding,
        };
        output.require_single_link();
        manifest.outputs.push(output);
        staged.push(out);
    }

    timing.next("prepare");
    let detail = encode_detail(0, &roots.mark(stdout), &roots.mark(stderr));
    manifest.detail = *blake3::hash(&detail).as_bytes();
    manifest.supplied_in_target(roots, &made);
    manifest.normalize();
    manifest.check_repopulated_files(roots, report, &repopulated)?;
    if crate::managed::active() {
        if !managed_outputs(req, roots, &manifest) {
            return Err("an output lies outside the script's managed directory".into());
        }
        // A directory with a retained output is recreated by that output.
        // An empty directory would be silently lost on replay.
        let parents: HashSet<_> = manifest
            .outputs
            .iter()
            .flat_map(|output| output.path.ancestors().skip(1))
            .collect();
        for (path, access) in &report.paths {
            if access.created
                && path.starts_with(&out_dir)
                && fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
                && !parents.contains(roots.split(path).1)
            {
                return Err(format!("it left an empty directory at {}", path.display()));
            }
        }
    }
    timing.next("publish");
    let committed = store.commit_with_missing(
        "build script",
        recipe,
        &manifest,
        &detail,
        ran.millis,
        &mut staged,
        RecordIndex::Unit,
    );
    if trace {
        log(&script_label(req), timing.finish("script", begun));
    }
    match committed {
        Ok(CommitOutcome::Stored(_)) => {
            store.count("script_stored", 1);
            log(
                &script_label(req),
                format_args!(
                    "stored: ran {} ms, {} inputs, {} outputs",
                    ran.millis,
                    manifest.inputs.len(),
                    manifest.outputs.len(),
                ),
            );
            Ok(manifest)
        }
        Ok(CommitOutcome::TooLarge) => Err("larger than half the cache".into()),
        Ok(CommitOutcome::Missing(_)) => {
            Err("an output was evicted while it was being recorded".into())
        }
        Err(e) => Err(format!("{e:#}")),
    }
}

// ---- wrapper side (`jato __script <exe> [args...]`) -----------------------

fn direct_command(binary: &OsStr, rest: &[OsString], strip_session: bool) -> Command {
    let mut cmd = Command::new(binary);
    cmd.args(rest);
    cmd.env("JATO_SCRIPT_DIRECT", "1");
    if crate::managed::active() {
        // Managed scripts were linked with the handoff. Preserve the
        // caller's LD_PRELOAD byte for byte, including an empty value.
        return cmd;
    }
    if strip_session {
        cmd.env_remove("JATO_SESSION");
        if let (Some(dir), Some(path)) = (env::var_os(crate::tools::DIRECTORY), env::var_os("PATH"))
        {
            cmd.env("PATH", crate::tools::without(&path, &dir));
        }
        cmd.env_remove(crate::tools::DIRECTORY);
    }
    if let Some(preload) = env::var_os("LD_PRELOAD") {
        let kept: Vec<&[u8]> = preload
            .as_bytes()
            .split(|b| *b == b':' || *b == b' ')
            .filter(|entry| !entry.is_empty())
            .filter(|entry| !observe::is_script_library(Path::new(OsStr::from_bytes(entry))))
            .collect();
        if kept.is_empty() {
            cmd.env_remove("LD_PRELOAD");
        } else {
            cmd.env("LD_PRELOAD", OsString::from_vec(kept.join(&b':')));
        }
    }
    cmd
}

fn run_script_piped(
    binary: &OsStr,
    rest: &[OsString],
    observed: Option<observe::Config>,
    strip_session: bool,
) -> Result<(Ran, Report)> {
    run_command_piped(direct_command(binary, rest, strip_session), observed)
}

fn run_command_piped(mut cmd: Command, observed: Option<observe::Config>) -> Result<(Ran, Report)> {
    let begun = Instant::now();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (child, session) = match observed {
        Some(config) => {
            let (child, session) = observe::spawn(&mut cmd, config)?;
            (child, Some(session))
        }
        None => (cmd.spawn()?, None),
    };
    drop(cmd);
    let ran = wait_script(child, begun)?;
    let report = session.map(observe::Session::finish).unwrap_or_default();
    Ok((ran, report))
}

pub(crate) fn wait_script(mut child: std::process::Child, begun: Instant) -> Result<Ran> {
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let command::Streams {
        stdout,
        stderr,
        streamed,
    } = command::stream_child(out, err);
    if streamed.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    Ok(Ran {
        code: exit_code(status),
        success: status.success(),
        stdout,
        stderr,
        millis: begun.elapsed().as_millis() as u64,
    })
}

pub fn runner(args: &[OsString]) -> Result<i32> {
    command::started();
    let Some((binary, rest)) = args.split_first() else {
        anyhow::bail!("missing build-script binary");
    };
    let direct = || command::passthrough(direct_command(binary, rest, false));
    let Some(session) = env::var_os("JATO_SESSION") else {
        return direct();
    };
    let Ok(mut stream) = address(&session).and_then(|addr| UnixStream::connect_addr(&addr)) else {
        return direct();
    };
    if !wire::same_user(&stream) {
        return direct();
    }
    let mut w = Writer(vec![REQ_SCRIPT]);
    w.number(std::process::id().into());
    w.bytes(env::current_dir()?.as_os_str().as_bytes());
    w.bytes(binary.as_bytes());
    w.number(rest.len() as u64);
    for arg in rest {
        w.bytes(arg.as_bytes());
    }
    let mut vars: Env = own_environment().collect();
    if crate::managed::active() {
        // Cargo's private test runner selects test invocations only. Do
        // not pass it to build scripts, their probes or nested Cargos.
        let runner = crate::test_history::runner_name();
        if let Some(value) = vars.get(OsStr::new(&runner))
            && crate::install_lock::executable()
                .is_ok_and(|path| crate::test_history::owns_runner(&path, value))
            && !command::declares_env_name(&vars, runner.as_bytes())
        {
            vars.remove(OsStr::new(&runner));
        }
        vars.insert("JATO_SCRIPT_DIRECT".into(), "1".into());
        vars.insert("JATO_OBSERVED".into(), "1".into());
        vars.remove(OsStr::new("JATO_STATE_DIR"));
        if let Ok(cache) = crate::cache_dir() {
            let mut tools = Command::new(binary);
            crate::tools::offer(&mut tools, &cache);
            for (name, value) in tools.get_envs() {
                if let Some(value) = value {
                    vars.insert(name.to_owned(), value.to_owned());
                }
            }
        }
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
        HIT => {
            let code = r.number()? as i32;
            io::stdout().write_all(r.bytes()?)?;
            io::stderr().write_all(r.bytes()?)?;
            Ok(code)
        }
        RUN => {
            let mut cmd = direct_command(binary, rest, false);
            if crate::managed::active() {
                cmd.env_clear().envs(&vars);
            }
            let (ran, _) = run_command_piped(cmd, None)?;
            let mut w = Writer(Vec::new());
            w.number(ran.code as u32 as u64);
            w.0.push(ran.success.into());
            w.optional(ran.stdout.as_deref());
            w.optional(ran.stderr.as_deref());
            w.number(ran.millis);
            if wire::send(&mut stream, &w.0).is_ok() {
                let _ = wire::receive(&mut stream);
            }
            Ok(ran.code)
        }
        RUN_MANAGED if crate::managed::active() => {
            crate::misses::forward(&stream);
            let dir = PathBuf::from(os(r.bytes()?));
            let target = PathBuf::from(os(r.bytes()?));
            let work = r.optional()?.map(|p| PathBuf::from(os(p)));
            let socket = os(r.bytes()?);
            crate::managed::launch::Changes::read(&mut r)?.apply(&mut vars);
            let recipe = r.digest()?;
            crate::managed::environment::receive(&mut r, &vars)?;
            let sessions = r.optional()?.map(|location| {
                std::sync::Arc::new(crate::managed::Sessions::nested(PathBuf::from(os(
                    location,
                ))))
            });
            vars.insert("JATO_SESSION".into(), socket);
            let req = ScriptRequest {
                cwd: env::current_dir()?,
                binary: binary.into(),
                args: rest.to_vec(),
                env: vars,
            };
            let roots = Roots {
                target: roots::Root::target(&target),
                work: work.as_deref().and_then(roots::Root::new),
            };
            let Some((code, result)) =
                crate::session::managed_script(&req, &roots, &dir, &recipe, sessions.clone())?
            else {
                return direct();
            };
            let mut w = Writer(Vec::new());
            w.0.push(result.is_ok().into());
            w.bytes(result.unwrap_or_else(|why| why).as_bytes());
            let updates = sessions
                .as_ref()
                .filter(|_| code == 0)
                .and_then(|s| s.updates());
            w.optional(updates.as_deref());
            let _ = wire::send(&mut stream, &w.0);
            Ok(code)
        }
        RUN_OWN => {
            let store_dir = PathBuf::from(os(r.bytes()?));
            let mut ignore = Vec::new();
            for _ in 0..r.count()? {
                ignore.push(PathBuf::from(os(r.bytes()?)));
            }
            let config = observe::Config {
                roots: Roots::read_target_alias(&mut r)?,
                fast: observe::fast_library(&store_dir),
                ignore,
                unlisted: Vec::new(),
                state: None,
                programs_in: None,
                vouched: Default::default(),
                mount: None,
                shown: None,
                predecessors: None,
                recheck: None,
            };
            let (mut ran, mut report) = match run_script_piped(binary, rest, Some(config), true) {
                Ok(done) => done,
                Err(_) => return direct(),
            };
            if !ran.success
                && report
                    .incomplete
                    .as_deref()
                    .is_some_and(|why| why.contains("system call listener"))
            {
                let (direct_ran, _) = run_script_piped(binary, rest, None, true)?;
                ran = direct_ran;
                report.incomplete = Some("required its own system call listener".into());
            }
            let mut w = Writer(Vec::new());
            w.number(ran.code as u32 as u64);
            w.0.push(ran.success.into());
            w.optional(ran.stdout.as_deref());
            w.optional(ran.stderr.as_deref());
            w.number(ran.millis);
            report.encode(&mut w);
            if wire::send(&mut stream, &w.0).is_ok() {
                let _ = wire::receive(&mut stream);
            }
            Ok(ran.code)
        }
        DECLINE => direct(),
        _ => direct(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_script_publication_preserves_the_exact_directives() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let target = work.join("target");
        let out = target.join("debug/build/example/out");
        fs::create_dir_all(&out).unwrap();
        let roots = Roots {
            work: Some(crate::roots::Root::at(work.clone())),
            target: Some(crate::roots::Root::at(target.clone())),
        };
        let req = ScriptRequest {
            cwd: work.clone(),
            binary: target.join("build-script-build"),
            args: vec![],
            env: [(OsString::from("OUT_DIR"), out.clone().into_os_string())]
                .into_iter()
                .collect(),
        };
        let stdout = b"cargo:rustc-env=CHOICE=first\n";
        let ran = Ran {
            code: 0,
            success: true,
            stdout: Some(stdout.to_vec()),
            stderr: Some(b"script diagnostic\n".to_vec()),
            millis: 10,
        };
        let mut store = Store::at(dir.path().join("cache")).unwrap();
        let writes = |store: &Store| {
            store
                .stamps()
                .read_counters()
                .into_iter()
                .find_map(|(name, count)| (name == "index_writes").then_some(count))
                .unwrap_or(0)
        };
        let recipe = [43; 32];
        // Keep the first writer's index maintenance out of the measurement.
        record(
            &req,
            &roots,
            &[42; 32],
            &ran,
            &Report::default(),
            &ScriptChildren::default(),
            &mut store,
        )
        .unwrap();
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &req.binary).unwrap();
        for _ in 0..2 {
            let before = writes(&store);
            let manifest = record(
                &req,
                &roots,
                &recipe,
                &ran,
                &Report::default(),
                &ScriptChildren::default(),
                &mut store,
            )
            .unwrap();
            assert_eq!(writes(&store) - before, 1);
            let (outcome, restored) = lookup(&req, &roots, &recipe, &mut store, &mut None)
                .unwrap()
                .unwrap();
            assert_eq!(restored.key(&recipe), manifest.key(&recipe));
            assert_eq!(outcome.code, 0);
            assert_eq!(outcome.stdout, stdout);
            assert_eq!(outcome.stderr, b"script diagnostic\n");
        }
        assert!(
            lookup(&req, &roots, &[44; 32], &mut store, &mut None)
                .unwrap()
                .is_none()
        );
    }
}
