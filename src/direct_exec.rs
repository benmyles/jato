//! Single-Cargo direct execution for `jato run` and single-target `jato test`.
//!
//! When `session::ready()` restores a whole-build cache hit or finishes the
//! watched pre-build (`cargo build` / `cargo test --no-run`), Jato already knows
//! every primary executable artifact and the exact Cargo runtime environment
//! (`CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, `CARGO_BIN_EXE_*`, `cargo:rustc-env=`,
//! `[env]`, and `LD_LIBRARY_PATH`). Executing an unambiguous target directly
//! eliminates the second Cargo invocation (and runs `jato test` directly
//! through `tests_cache`), saving 150–400 ms per invocation on large workspaces.
use crate::cas::Store;
use crate::command::{Job, log, own_environment};
use crate::manifest::{Env, Manifest};
use crate::observe::Report;
use crate::roots::{self, Roots};
use crate::scan::Digest;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

pub(crate) mod run_output;

/// Key prefix inside `index-v3.mdbx`'s `check_plans` sub-DB, disjoint from
/// `diag.rs`'s `SCOPE_WORKSPACE = 0` and `SCOPE_REPO = 1`.
pub(crate) const SCOPE_EXEC: u8 = 2;

const EXEC_MAGIC: &[u8; 4] = b"JEX2";

/// Serializable metadata for one primary executable target produced by a build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecTarget {
    /// `"bin"`, `"example"`, or `"test"`.
    pub kind: String,
    /// Optional local compiler identity, before Cargo uplifts the executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) run_unit: Option<crate::direct_test::run::Binding>,
    /// Target name (`CARGO_BIN_NAME`, integration test stem, or crate name).
    pub target_name: String,
    /// Rust `--crate-name`.
    pub crate_name: String,
    /// `CARGO_PKG_NAME`.
    pub pkg_name: String,
    /// Executable path relative to `TARGET`.
    pub exe_rel: PathBuf,
    /// Source file path relative to `manifest_dir` (for distinguishing
    /// `examples/`, `src/lib.rs`, `tests/`, etc.).
    pub source_rel: Option<PathBuf>,
    /// Package manifest directory relative to `WORK`.
    pub manifest_dir_rel: PathBuf,
    /// Exact Cargo `Executable <label> (...)` display label, if captured.
    pub test_label: Option<String>,
    /// Cargo binary path seen during the build (used for `CARGO` env var).
    pub cargo_exe: Option<Vec<u8>>,
    /// Runtime environment variables injected by Cargo (marked with build `Roots`).
    pub extra_env: Vec<(Vec<u8>, Vec<u8>)>,
    /// Cargo configuration values that yield to the current caller.
    #[serde(default)]
    pub env_defaults: Vec<Vec<u8>>,
    /// Unforced settings that Cargo received from the caller. Do not
    /// reuse the masked value if a future invocation needs the default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_overrides: Vec<Vec<u8>>,
    /// Dynamic library search directories (marked with build `Roots`).
    pub lib_dirs: Vec<Vec<u8>>,
    /// The rustup proxy adds this only if it is missing from the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_lib: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredExec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_paths: Option<Digest>,
    /// What the build's scripts left of files they had looked at and
    /// replaced, by the positions among the inputs of its record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    left: Vec<crate::command::LeftFile>,
    settings: Option<Digest>,
    targets: Vec<ExecTarget>,
    stderr_executables: Vec<(String, PathBuf)>,
}

/// Hydrated execution metadata returned from `session::ready()` for the
/// current workspace and target directory.
#[derive(Clone, Debug)]
pub struct ReadyExec {
    settings: Option<Digest>,
    pub roots: Roots,
    pub targets: Vec<ExecTarget>,
    /// `(label, target_or_work_relative_path)` parsed from Cargo's `stderr`
    /// (`Executable <label> (<path>)`).
    pub stderr_executables: Vec<(String, PathBuf)>,
    // Derived from the verified build's output in this checkout.
    // Never serialize a second copy or carry it into another build.
    pub diagnostics: std::sync::Arc<[u8]>,
    // For this observed run only, diagnostics include the deferred
    // Finished status. Progress was shown already.
    pub(crate) run_tail: bool,
}

fn cargo_settings() -> Option<Digest> {
    Some(crate::overlay::launch_config(&env::current_dir().ok()?)?.digest)
}

impl ReadyExec {
    /// A fresh Cargo launch repeats warnings, including those from a build
    /// script. Compiler tracing such as incremental statistics is transient.
    pub(crate) fn has_warnings(&self) -> bool {
        !self.diagnostics.is_empty()
            && strip_ansi(&self.diagnostics).lines().any(|line| {
                let line = line.trim_start();
                line.starts_with("warning:") || line.starts_with("warning[")
            })
    }

    pub(crate) fn same_settings(&self) -> bool {
        self.settings.is_some() && self.settings == cargo_settings()
    }
}

/// Cargo can change a runtime-only setting without changing a byte
/// of the binary or the build diagnostics. Each *verified build* needs
/// its own launch record.
pub(crate) fn exec_key(build: &Digest) -> [u8; 33] {
    // The build key already includes the observation generation. Keep
    // the index derivation stable so evicting an earlier build still
    // removes its launch. These rows have no expiry of their own.
    let mut key = [0u8; 33];
    key[0] = SCOPE_EXEC;
    key[1..].copy_from_slice(&blake3::derive_key("jato ready exec v10", build));
    key
}

/// The build key covers its recipe and inputs. Bind the launch to the
/// outputs too, so replacement under the same key cannot mix generations.
fn exec_stamp(build: &Digest, manifest: &Manifest, encoded: &[u8]) -> Digest {
    let mut h = blake3::Hasher::new_keyed(build);
    h.update(crate::command::EXEC_ENV_EPOCH.as_bytes());
    h.update(&manifest.detail);
    h.update(&(encoded.len() as u64).to_le_bytes());
    h.update(encoded);
    let applied = says_what_is_there(encoded);
    if applied {
        h.update(&(manifest.removed.len() as u64).to_le_bytes());
        for (root, rel) in &manifest.removed {
            let bytes = rel.as_os_str().as_bytes();
            h.update(&[*root]);
            h.update(&(bytes.len() as u64).to_le_bytes());
            h.update(bytes);
        }
    }
    for out in &manifest.outputs {
        if applied || (out.root == roots::TARGET && (out.mode & 0o111) != 0) {
            if applied {
                h.update(&[out.root, out.encoding as u8]);
                h.update(&out.size.to_le_bytes());
            }
            let path = out.path.as_os_str().as_bytes();
            h.update(&(path.len() as u64).to_le_bytes());
            h.update(path);
            h.update(&out.digest);
            h.update(&out.mode.to_le_bytes());
        }
    }
    *h.finalize().as_bytes()
}

pub(crate) fn seal(build: &Digest, manifest: &Manifest, encoded: &[u8]) -> Vec<u8> {
    let stamp = exec_stamp(build, manifest, encoded);
    [encoded, stamp.as_slice()].concat()
}

/// Whether the record speaks of files in the target directory, and so is
/// good for exactly the outputs and removals of its build.
fn says_what_is_there(encoded: &[u8]) -> bool {
    encoded.starts_with(crate::command::EXEC_APPLIED_EPOCH)
        || encoded.starts_with(crate::command::EXEC_LEFT_EPOCH)
}

fn open(manifest: &Manifest, data: &[u8]) -> Option<StoredExec> {
    let (encoded, stamp) = data.split_at(data.len().checked_sub(32)?);
    if exec_stamp(&manifest.verified_key?, manifest, encoded) != stamp {
        return None;
    }
    decode_stored(encoded)
}

impl StoredExec {
    fn magic(&self) -> &'static [u8; 4] {
        if !self.left.is_empty() {
            crate::command::EXEC_LEFT_EPOCH
        } else if self.applied_paths.is_some() {
            crate::command::EXEC_APPLIED_EPOCH
        } else if self
            .targets
            .iter()
            .any(|t| !t.required_overrides.is_empty())
        {
            crate::command::EXEC_OVERRIDE_EPOCH
        } else {
            EXEC_MAGIC
        }
    }
}

fn encode_stored(stored: &StoredExec) -> Option<Vec<u8>> {
    let json = serde_json::to_vec(stored).ok()?;
    let compressed = zstd::bulk::compress(&json, 1).ok()?;
    let mut out = Vec::with_capacity(4 + compressed.len());
    out.extend_from_slice(stored.magic());
    out.extend_from_slice(&compressed);
    Some(out)
}

fn decode_stored(bytes: &[u8]) -> Option<StoredExec> {
    let rest = bytes
        .strip_prefix(EXEC_MAGIC)
        .or_else(|| bytes.strip_prefix(crate::command::EXEC_OVERRIDE_EPOCH))
        .or_else(|| bytes.strip_prefix(crate::command::EXEC_APPLIED_EPOCH))
        .or_else(|| bytes.strip_prefix(crate::command::EXEC_LEFT_EPOCH))?;
    let raw = crate::wire::decompress_record(rest, 16 << 20).ok()?;
    let stored: StoredExec = serde_json::from_slice(&raw).ok()?;
    bytes.starts_with(stored.magic()).then_some(stored)
}

/// Cargo can accept previously generated files even for a check with
/// nothing to launch. Publish that evidence under the same transaction
/// and output stamp as the optional launch.
pub fn prepare(
    ready: Option<&ReadyExec>,
    applied_paths: Option<Digest>,
    left: Vec<crate::command::LeftFile>,
) -> Option<Vec<u8>> {
    let mut stored = StoredExec {
        applied_paths,
        left,
        ..Default::default()
    };
    if let Some(ready) = ready
        && (!ready.targets.is_empty() || !ready.stderr_executables.is_empty())
    {
        stored.settings = ready.settings;
        stored.targets.clone_from(&ready.targets);
        stored
            .stderr_executables
            .clone_from(&ready.stderr_executables);
    } else if applied_paths.is_none() && stored.left.is_empty() {
        return None;
    }
    encode_stored(&stored)
}

/// An applied run covers every output, removal and byte of diagnostics.
pub(crate) fn applied_paths(store: &Store, manifest: &Manifest) -> Option<Digest> {
    let raw = store.get_check_plan(&exec_key(&manifest.verified_key?))?;
    if !says_what_is_there(&raw) {
        return None;
    }
    open(manifest, &raw)?.applied_paths
}

/// What the scripts of this build left where it was made: see
/// `command::left_by_scripts`.
pub(crate) fn left(store: &Store, manifest: &Manifest) -> Vec<crate::command::LeftFile> {
    (manifest.verified_key)
        .and_then(|key| store.get_check_plan(&exec_key(&key)))
        .filter(|raw| raw.starts_with(crate::command::EXEC_LEFT_EPOCH))
        .and_then(|raw| open(manifest, &raw))
        .map(|stored| stored.left)
        .unwrap_or_default()
}

pub fn load(store: &Store, manifest: &Manifest, roots: &Roots, stderr: &[u8]) -> Option<ReadyExec> {
    Some(load_with_paths(store, manifest, roots, stderr)?.0)
}

/// Keep the script conditions and the launch in one verified read.
pub(crate) fn load_with_paths(
    store: &Store,
    manifest: &Manifest,
    roots: &Roots,
    stderr: &[u8],
) -> Option<(ReadyExec, Option<Digest>)> {
    let key = exec_key(&manifest.verified_key?);
    let raw = store.get_check_plan(&key)?;
    let mut stored = open(manifest, &raw)?;
    if stored.targets.is_empty() && stored.stderr_executables.is_empty() {
        return None;
    }
    if stored.stderr_executables.is_empty() && !stderr.is_empty() {
        stored.stderr_executables = parse_stderr_executables(stderr);
    }
    Some((
        ReadyExec {
            settings: stored.settings,
            roots: roots.clone(),
            targets: stored.targets,
            stderr_executables: stored.stderr_executables,
            diagnostics: crate::session::launch_diagnostics(stderr).into(),
            run_tail: false,
        },
        stored.applied_paths,
    ))
}

/// Whether `args` passed `--crate-type bin` (or `--crate-type=bin`).
fn has_crate_type_bin(args: &[OsString]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let Some(arg) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if arg == "--crate-type" {
            if args.get(i + 1).and_then(|v| v.to_str()) == Some("bin") {
                return true;
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--crate-type=")
            && val.split(',').any(|t| t == "bin")
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Return true for env vars that Cargo passes to `rustc` during compilation
/// but does NOT forward to `cargo run` / `cargo test` at runtime.
pub(crate) fn rustc_only_env(name: &[u8]) -> bool {
    name.starts_with(b"JATO_")
        || name.starts_with(b"RUSTC")
        || name.starts_with(b"CARGO_CFG_")
        || name.starts_with(b"DEP_")
        || name.starts_with(b"DYLD_")
        || matches!(
            name,
            b"CARGO"
                | b"CARGO_CRATE_NAME"
                | b"CARGO_BIN_NAME"
                | b"CARGO_PRIMARY_PACKAGE"
                | b"CARGO_TARGET_TMPDIR"
                | b"CARGO_MAKEFLAGS"
                | b"MAKEFLAGS"
                | b"MFLAGS"
                | b"OUT_DIR"
                | b"LD_PRELOAD"
                | b"LD_LIBRARY_PATH"
                | b"PATH"
                | b"PWD"
                | b"OLDPWD"
                | b"SHLVL"
                | b"_"
                | b"HOST"
                | b"TARGET"
                | b"PROFILE"
                | b"OPT_LEVEL"
                | b"DEBUG"
                | b"NUM_JOBS"
        )
}

/// Return true for Cargo runtime metadata env vars always passed to binaries/tests.
pub(crate) fn cargo_runtime_env(name: &[u8]) -> bool {
    // Other names with a CARGO_PKG_ prefix can be supplied by the caller.
    matches!(
        name,
        b"CARGO_MANIFEST_DIR"
            | b"CARGO_MANIFEST_PATH"
            | b"CARGO_PKG_NAME"
            | b"CARGO_PKG_VERSION"
            | b"CARGO_PKG_VERSION_MAJOR"
            | b"CARGO_PKG_VERSION_MINOR"
            | b"CARGO_PKG_VERSION_PATCH"
            | b"CARGO_PKG_VERSION_PRE"
            | b"CARGO_PKG_AUTHORS"
            | b"CARGO_PKG_DESCRIPTION"
            | b"CARGO_PKG_HOMEPAGE"
            | b"CARGO_PKG_REPOSITORY"
            | b"CARGO_PKG_LICENSE"
            | b"CARGO_PKG_LICENSE_FILE"
            | b"CARGO_PKG_RUST_VERSION"
            | b"CARGO_PKG_README"
    ) || name.starts_with(b"CARGO_BIN_EXE_")
}

/// Env vars that Cargo / rustup inject into both `rustc` and test binaries
/// when absent from the caller's environment (so `extract_target_with_rustc_env`
/// reproduces `cargo test`'s exact runtime environment and matches `tests_cache`
/// recipes without clobbering explicit caller overrides across worktrees).
fn cargo_default_if_absent_env(name: &[u8]) -> bool {
    matches!(
        name,
        b"CARGO_HOME"
            | b"RUSTUP_HOME"
            | b"RUST_RECURSION_COUNT"
            | b"SSL_CERT_FILE"
            | b"SSL_CERT_DIR"
    )
}

fn cargo_toolchain_env(name: &[u8]) -> bool {
    matches!(name, b"RUSTUP_TOOLCHAIN" | b"RUSTUP_TOOLCHAIN_SOURCE")
}

fn is_non_exec_artifact(path: &Path) -> bool {
    matches!(
        path.extension().and_then(OsStr::to_str),
        Some("d" | "rlib" | "rmeta" | "so" | "dylib" | "a" | "o" | "dwo" | "pdb" | "lib" | "dll")
    )
}

fn profile_prefix(exe_rel: &Path) -> PathBuf {
    let mut prefix = PathBuf::new();
    for comp in exe_rel.components() {
        if let Component::Normal(name) = comp
            && matches!(name.to_str(), Some("build" | "deps" | "examples"))
        {
            return prefix;
        }
        prefix.push(comp);
    }
    exe_rel.parent().unwrap_or(Path::new("")).to_path_buf()
}

/// Extract an `ExecTarget` from a completed unit compilation using only Cargo's
/// runtime metadata env vars (`CARGO_MANIFEST_DIR`, `CARGO_PKG_*`,
/// `CARGO_BIN_EXE_*`), workspace settings and `cargo:rustc-env=` build-script keys
/// (used by `direct_test` when no supervisor `parent_env` is available).
pub(crate) fn extract_target_with_rustc_env(
    job: &Job,
    manifest: &Manifest,
    build_roots: &Roots,
    rustc_env_keys: &HashSet<Vec<u8>>,
) -> Option<ExecTarget> {
    capture_target(job, manifest, build_roots, TargetEnv::Plan(rustc_env_keys))
}

/// Extract an `ExecTarget` from a completed primary `rustc` compilation inside
/// a supervised whole build. Returns `None` for libraries, build scripts,
/// proc-macros, non-primary dependencies, or compilations without a single
/// unambiguous executable output.
pub fn extract_target(
    job: &Job,
    manifest: &Manifest,
    build_roots: &Roots,
    parent_env: &Env,
) -> Option<ExecTarget> {
    capture_target(job, manifest, build_roots, TargetEnv::Build(parent_env))
}

enum TargetEnv<'a> {
    Build(&'a Env),
    Plan(&'a HashSet<Vec<u8>>),
}

fn capture_target(
    job: &Job,
    manifest: &Manifest,
    build_roots: &Roots,
    source_env: TargetEnv<'_>,
) -> Option<ExecTarget> {
    if job.tool || !job.facts.compiles() || !job.facts.emits_link {
        return None;
    }
    // Only workspace targets Cargo itself marked as primary.
    if job
        .request
        .env
        .get(OsStr::new("CARGO_PRIMARY_PACKAGE"))
        .and_then(|v| v.to_str())
        != Some("1")
    {
        return None;
    }
    let crate_name = &job.facts.name;
    let source = job.facts.source.as_deref()?;
    if crate_name == "build_script_build"
        || crate_name.starts_with("build_script_")
        || source.file_name() == Some(OsStr::new("build.rs"))
    {
        return None;
    }
    let kind = if job.facts.test_harness {
        "test"
    } else if has_crate_type_bin(&job.request.args) {
        "bin"
    } else {
        return None;
    };

    // Locate the single executable file produced inside TARGET.
    let mut exe_rels: Vec<PathBuf> = manifest
        .outputs
        .iter()
        .filter(|out| {
            out.root == roots::TARGET && (out.mode & 0o111) != 0 && !is_non_exec_artifact(&out.path)
        })
        .map(|out| out.path.clone())
        .collect();
    if exe_rels.len() != 1 {
        return None;
    }
    let exe_rel = exe_rels.pop()?;

    let work = build_roots.path(roots::WORK)?;
    let target_dir = build_roots.path(roots::TARGET)?;
    let manifest_dir = PathBuf::from(job.request.env.get(OsStr::new("CARGO_MANIFEST_DIR"))?);
    let canon_manifest = fs::canonicalize(&manifest_dir).unwrap_or_else(|_| manifest_dir.clone());
    let manifest_dir_rel = canon_manifest
        .strip_prefix(work)
        .or_else(|_| manifest_dir.strip_prefix(work))
        .ok()?
        .to_path_buf();
    let pkg_name = job
        .request
        .env
        .get(OsStr::new("CARGO_PKG_NAME"))
        .and_then(|v| v.to_str())
        .unwrap_or(crate_name)
        .to_owned();
    let canon_source = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let source_rel = canon_source
        .strip_prefix(&canon_manifest)
        .or_else(|_| source.strip_prefix(&manifest_dir))
        .ok()
        .map(Path::to_path_buf);

    let bin_name = job
        .request
        .env
        .get(OsStr::new("CARGO_BIN_NAME"))
        .and_then(|v| v.to_str())
        .map(str::to_owned);
    let target_name = if let Some(b) = bin_name {
        b
    } else if kind == "test" {
        if let Some(rel) = source_rel.as_deref() {
            let comps: Vec<_> = rel.components().collect();
            if comps.first().and_then(|c| c.as_os_str().to_str()) == Some("tests") {
                if comps.len() == 2 {
                    rel.file_stem()
                        .and_then(OsStr::to_str)
                        .unwrap_or(crate_name)
                        .to_owned()
                } else if comps.len() >= 3 {
                    comps[1]
                        .as_os_str()
                        .to_str()
                        .unwrap_or(crate_name)
                        .to_owned()
                } else {
                    crate_name.clone()
                }
            } else {
                crate_name.clone()
            }
        } else {
            crate_name.clone()
        }
    } else {
        crate_name.clone()
    };

    // Observe Cargo's runtime values even when a caller happened to
    // supply the same value. A later caller can remove or replace it.
    let script_meta;
    let script_keys = if let TargetEnv::Plan(keys) = source_env {
        keys
    } else {
        script_meta = job
            .request
            .env
            .get(OsStr::new("OUT_DIR"))
            .and_then(|out| Path::new(out).strip_prefix(target_dir).ok())
            .map(|rel| crate::diag::parse_build_script_output(target_dir, rel))
            .unwrap_or_default();
        &script_meta.rustc_env_keys
    };
    let mut required_overrides = Vec::new();
    let settings =
        crate::overlay::workspace_env(work, job, script_keys, None, &mut required_overrides)?;
    let mut extra_env = Vec::new();
    for (k, v) in &job.request.env {
        let kb = k.as_bytes();
        let supplied = script_keys.contains(kb) || settings.iter().any(|s| s.key == kb);
        if (rustc_only_env(kb) && !(supplied && crate::overlay::ordinary(kb)))
            || required_overrides.iter().any(|k| k == kb)
        {
            continue;
        }
        let keep = if kb.starts_with(b"CARGO_BIN_EXE_") {
            Path::new(v).starts_with(target_dir)
        } else {
            cargo_runtime_env(kb)
                || supplied
                || match source_env {
                    TargetEnv::Build(parent) => parent.get(k) != Some(v),
                    TargetEnv::Plan(_) => {
                        cargo_default_if_absent_env(kb) || cargo_toolchain_env(kb)
                    }
                }
        };
        if keep {
            let marked = build_roots.mark(v.as_bytes()).into_owned();
            extra_env.push((kb.to_vec(), marked));
        }
    }
    let env_defaults = settings
        .into_iter()
        .filter(|s| !s.forced)
        .map(|s| s.key)
        .collect();
    extra_env.sort_by(|a, b| a.0.cmp(&b.0));

    let profile = target_dir.join(profile_prefix(&exe_rel));
    let rustlib = observed_rustlib(job, manifest)?;
    let proxy_lib = proxy_library(
        &job.request.env,
        match source_env {
            TargetEnv::Build(parent) => Some(parent),
            TargetEnv::Plan(_) => None,
        },
        build_roots,
    )?;
    let lib_dirs = launch_dirs(job, &profile, &exe_rel, &rustlib, build_roots)?;
    let cargo_exe = job
        .request
        .env
        .get(OsStr::new("CARGO"))
        .map(|v| v.as_bytes().to_vec());

    let mut target = ExecTarget {
        kind: kind.to_owned(),
        run_unit: None,
        target_name,
        crate_name: crate_name.clone(),
        pkg_name,
        exe_rel,
        source_rel,
        manifest_dir_rel,
        test_label: None,
        cargo_exe,
        extra_env,
        env_defaults,
        required_overrides,
        lib_dirs,
        proxy_lib,
    };
    target.run_unit = crate::direct_test::run::Binding::capture(&target, job);
    Some(target)
}

/// Use the standard library the compiler actually opened. Enumerating
/// rustlib under PATH or the caller's library directories can add other
/// architectures and even libraries from an unrelated toolchain.
fn observed_rustlib(job: &Job, manifest: &Manifest) -> Option<PathBuf> {
    let mut found = None;
    for input in &manifest.inputs {
        let Some(name) = input.path.file_name() else {
            continue;
        };
        if !name.as_bytes().starts_with(b"libcore-")
            || !matches!(
                input.path.extension().map(OsStrExt::as_bytes),
                Some(b"rlib" | b"rmeta")
            )
            || !input.state.is_file()
        {
            continue;
        }
        let path = job.roots.join(input.root, &input.path)?;
        let dir = path.parent()?;
        if !dir.ends_with("lib") || !dir.parent()?.parent()?.ends_with("rustlib") {
            continue;
        }
        if found.as_deref().is_some_and(|prior| prior != dir) {
            return None;
        }
        found.get_or_insert_with(|| dir.to_owned());
    }
    found
}

/// Rustup modifies the inherited search path before Cargo starts. A
/// direct invocation of the same Cargo binary does not.
pub(crate) fn proxy_library(
    child: &Env,
    parent: Option<&Env>,
    roots: &Roots,
) -> Option<Option<Vec<u8>>> {
    let count = OsStr::new("RUST_RECURSION_COUNT");
    let inherited;
    let outer = if let Some(parent) = parent {
        parent.get(count)
    } else {
        inherited = env::var_os(count);
        inherited.as_ref()
    };
    if child.get(count) == outer || !child.contains_key(OsStr::new("RUSTUP_TOOLCHAIN")) {
        return Some(None);
    }
    let cargo = Path::new(child.get(OsStr::new("CARGO"))?);
    let lib = cargo.parent()?.parent()?.join("lib");
    let ld = child.get(OsStr::new("LD_LIBRARY_PATH"))?;
    if !lib.is_absolute() || !env::split_paths(ld).any(|p| p == lib) {
        return None;
    }
    Some(Some(roots.mark(lib.as_os_str().as_bytes()).into_owned()))
}

/// Cargo exports link searches requested by a build script. User flags
/// and compiler dependency directories are build-only, even when they
/// happen to name a directory in this same profile.
fn script_searches(out: &Path) -> Option<HashSet<Vec<u8>>> {
    let buf = crate::diag::build_script_stdout(out)?;
    let mut searches = HashSet::new();
    for line in buf.split(|&c| c == b'\n') {
        let line = line.trim_ascii();
        let Some(message) = line
            .strip_prefix(b"cargo::")
            .or_else(|| line.strip_prefix(b"cargo:"))
        else {
            continue;
        };
        if let Some(value) = message.strip_prefix(b"rustc-link-search=") {
            searches.insert(value.to_vec());
        } else if let Some(flags) = message.strip_prefix(b"rustc-flags=") {
            let mut words = flags
                .split(|c| c.is_ascii_whitespace())
                .filter(|s| !s.is_empty());
            while let Some(word) = words.next() {
                if word == b"-L" {
                    searches.insert(words.next()?.to_vec());
                }
            }
        }
    }
    Some(searches)
}

fn script_out<'a>(path: &'a Path, profile: &Path) -> Option<&'a Path> {
    let dir = profile.join("build");
    let mut rest = path.strip_prefix(&dir).ok()?.components();
    rest.next()?;
    if rest.next()?.as_os_str() != "out" && rest.next()?.as_os_str() != "out" {
        return None;
    }
    path.ancestors().find(|p| {
        p.ends_with("out")
            && p.strip_prefix(&dir)
                .is_ok_and(|rel| rel.components().count() <= 3)
    })
}

fn launch_dirs(
    job: &Job,
    profile: &Path,
    exe_rel: &Path,
    rustlib: &Path,
    roots: &Roots,
) -> Option<Vec<Vec<u8>>> {
    let deps = profile.join("deps");
    let legacy = exe_rel.parent()?.ends_with("deps") || exe_rel.parent()?.ends_with("examples");
    let mut paths = std::collections::BTreeSet::new();
    let mut scripts = HashMap::new();
    let mut args = job.request.args.iter();
    while let Some(arg) = args.next() {
        if arg != "-L" {
            continue;
        }
        let value = args.next()?.as_bytes();
        let (kind, path) = match value.iter().position(|&b| b == b'=') {
            Some(i)
                if matches!(
                    &value[..i],
                    b"dependency" | b"native" | b"all" | b"crate" | b"framework"
                ) =>
            {
                (&value[..i], &value[i + 1..])
            }
            _ => (&b""[..], value),
        };
        let path = Path::new(OsStr::from_bytes(path));
        if !path.starts_with(profile) {
            continue;
        }
        if kind == b"dependency" && path == deps && legacy {
            continue;
        }
        let out = script_out(path, profile)?;
        let searches = scripts.entry(out).or_insert_with(|| script_searches(out));
        if searches
            .as_ref()
            .is_some_and(|values| values.contains(value))
        {
            // Cargo sorts and deduplicates full directives, including
            // their kind. Different kinds can contribute the same path.
            paths.insert((value, path));
        } else if kind != b"dependency" || path != out || searches.is_some() {
            // The script may have emitted a path outside its own output
            // directory, or the flag may have come from Cargo config.
            return None;
        }
    }
    let mark = |p: &Path| roots.mark(p.as_os_str().as_bytes()).into_owned();
    let mut dirs: Vec<_> = paths.into_iter().map(|(_, p)| mark(p)).collect();
    if legacy {
        dirs.push(mark(&deps));
    }
    dirs.push(mark(profile));
    dirs.push(mark(rustlib));
    Some(dirs)
}

/// An inherited empty value and no value differ for standalone Cargo.
/// Rustup treats both as an empty list, and supplies its own directory
/// only if the caller did not already name it.
fn proxy_adds(lib: &Path, caller: Option<&OsString>) -> bool {
    !caller.is_some_and(|ld| env::split_paths(ld).any(|p| p == lib))
}

pub(crate) fn observed_launch_dirs(
    run: &Env,
    parent: &Env,
    roots: &Roots,
    proxy: Option<&[u8]>,
) -> Option<Vec<Vec<u8>>> {
    let ld = OsStr::new("LD_LIBRARY_PATH");
    let mut entries: Vec<_> = env::split_paths(run.get(ld)?).collect();
    let inherited = parent.get(ld);
    if let Some(value) = inherited.filter(|v| proxy.is_none() || !v.is_empty()) {
        let suffix: Vec<_> = env::split_paths(value).collect();
        let len = entries.strip_suffix(suffix.as_slice())?.len();
        entries.truncate(len);
    }
    if let Some(marked) = proxy {
        let lib = PathBuf::from(OsString::from_vec(roots.unmark(marked)?.into_owned()));
        if proxy_adds(&lib, inherited) && entries.pop()? != lib {
            return None;
        }
    }
    Some(
        entries
            .into_iter()
            .map(|p| roots.mark(p.as_os_str().as_bytes()).into_owned())
            .collect(),
    )
}

/// Merge newly compiled targets with any surviving targets from an earlier
/// cached build (same recipe), resolve Cargo binary/example uplifts, and attach
/// parsed `Executable <label> (<path>)` lines from Cargo's stderr.
pub fn finalize(
    build_roots: &Roots,
    prior: Option<ReadyExec>,
    observed: Vec<ExecTarget>,
    report: &Report,
    stderr: &[u8],
) -> Option<ReadyExec> {
    let target_dir = build_roots.path(roots::TARGET)?;
    let work_dir = build_roots.path(roots::WORK)?;
    let stderr_executables = parse_stderr_executables(stderr);

    // Start from prior targets whose executable file still exists in TARGET,
    // then overlay newly observed targets for matching (kind, pkg, target_name).
    let mut merged: Vec<ExecTarget> = Vec::new();
    if let Some(prev) = prior {
        for t in prev.targets {
            let path = target_dir.join(&t.exe_rel);
            if !report
                .paths
                .get(&path)
                .is_some_and(|a| a.written || a.created || a.removed)
                && path.is_file()
            {
                merged.push(t);
            }
        }
    }
    for mut t in observed {
        resolve_uplift(&mut t, target_dir, report);
        if let Some(slot) = merged.iter_mut().find(|existing| {
            existing.kind == t.kind
                && existing.pkg_name == t.pkg_name
                && existing.target_name == t.target_name
                && existing.crate_name == t.crate_name
        }) {
            *slot = t;
        } else {
            merged.push(t);
        }
    }

    // Attach exact Cargo labels from `Executable <label> (<path>)` stderr lines.
    for (label, raw_path) in &stderr_executables {
        let abs = if raw_path.is_absolute() {
            raw_path.clone()
        } else {
            work_dir.join(raw_path)
        };
        let canon = fs::canonicalize(&abs).unwrap_or(abs);
        for t in &mut merged {
            if t.kind != "test" {
                continue;
            }
            let cand = target_dir.join(&t.exe_rel);
            let cand_canon = fs::canonicalize(&cand).unwrap_or(cand);
            if cand_canon == canon
                || crate::session::path_ends_with_components(raw_path, &t.exe_rel)
            {
                t.test_label = Some(label.clone());
            }
        }
    }

    if merged.is_empty() && stderr_executables.is_empty() {
        return None;
    }
    Some(ReadyExec {
        settings: cargo_settings(),
        roots: build_roots.clone(),
        targets: merged,
        stderr_executables,
        diagnostics: crate::session::launch_diagnostics(stderr).into(),
        run_tail: false,
    })
}

/// Resolve Cargo's final uplifted path for `bin` (`<profile>/<name>`) and
/// `example` (`<profile>/examples/<name>`) executables.
fn resolve_uplift(target: &mut ExecTarget, target_dir: &Path, report: &Report) {
    if target.kind != "bin" {
        return;
    }
    let prof = profile_prefix(&target.exe_rel);
    if prof.as_os_str().is_empty() {
        return;
    }
    let raw_full = target_dir.join(&target.exe_rel);
    let raw_meta = fs::metadata(&raw_full).ok();
    let bin_cand = prof.join(&target.target_name);
    let ex_cand = prof.join("examples").join(&target.target_name);

    let matches_cand = |rel: &Path| -> (bool, bool) {
        let full = target_dir.join(rel);
        let Ok(meta) = fs::metadata(&full) else {
            return (false, false);
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
            return (false, false);
        }
        let touched = report
            .paths
            .get(&full)
            .is_some_and(|a| a.written || a.created);
        let same_inode = raw_meta
            .as_ref()
            .is_some_and(|r| (r.dev(), r.ino()) == (meta.dev(), meta.ino()));
        let same_size = raw_meta.as_ref().is_some_and(|r| r.len() == meta.len());
        (same_inode || touched || same_size, touched || same_inode)
    };

    let looks_like_example = target.source_rel.as_deref().is_some_and(|rel| {
        rel.components().next().and_then(|c| c.as_os_str().to_str()) == Some("examples")
    }) || target
        .exe_rel
        .components()
        .any(|c| c.as_os_str() == "examples");

    let (bin_ok, bin_strong) = matches_cand(&bin_cand);
    let (ex_ok, ex_strong) = matches_cand(&ex_cand);

    if looks_like_example {
        if ex_ok {
            target.kind = "example".into();
            target.exe_rel = ex_cand;
        } else if bin_ok {
            target.exe_rel = bin_cand;
        }
    } else if ex_strong && !bin_strong {
        target.kind = "example".into();
        target.exe_rel = ex_cand;
    } else if bin_ok {
        target.exe_rel = bin_cand;
    } else if ex_ok {
        target.kind = "example".into();
        target.exe_rel = ex_cand;
    }
}

fn strip_ansi(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse Cargo `test --no-run` stderr lines like:
/// `  Executable tests/it.rs (target/debug/build/probe/.../it-...)`
pub fn parse_stderr_executables(stderr: &[u8]) -> Vec<(String, PathBuf)> {
    let text = strip_ansi(stderr);
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Executable ") else {
            continue;
        };
        let Some(body) = rest.strip_suffix(')') else {
            continue;
        };
        let Some((label, path)) = body.rsplit_once(" (") else {
            continue;
        };
        if !label.is_empty() && !path.is_empty() {
            out.push((label.to_owned(), PathBuf::from(path)));
        }
    }
    out
}

fn direct_exec_enabled() -> bool {
    !env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        && !env::var_os("JATO_DIRECT_EXEC").is_some_and(|v| v == "0")
}

fn has_cross_target_env() -> bool {
    env::var("CARGO_BUILD_TARGET").is_ok_and(|v| !v.trim().is_empty())
}

fn prefix_args_ok(prefix: &[OsString], quiet: &mut bool) -> bool {
    for arg in prefix {
        let Some(s) = arg.to_str() else {
            return false;
        };
        if s.starts_with('+') {
            continue;
        }
        if matches!(s, "-q" | "--quiet") {
            *quiet = true;
            continue;
        }
        return false;
    }
    true
}

/// Known Cargo valued build options permitted before `--` (besides target
/// selectors handled specifically).
const SAFE_VALUED: &[&str] = &[
    "-j",
    "--jobs",
    "-F",
    "--features",
    "--target-dir",
    "--profile",
    "--manifest-path",
    "--lockfile-path",
    "--color",
];

const SAFE_ALONE: &[&str] = &[
    "--all-features",
    "--no-default-features",
    "--release",
    "-r",
    "--no-fail-fast",
    "--keep-going",
    "--ignore-rust-version",
    "--locked",
    "--offline",
    "--frozen",
    "--future-incompat-report",
];

fn consume_safe_flag(args: &[OsString], i: &mut usize, end: usize) -> bool {
    let Some(s) = args[*i].to_str() else {
        return false;
    };
    if SAFE_VALUED.contains(&s) {
        if *i + 1 >= end {
            return false;
        }
        *i += 2;
        return true;
    }
    if SAFE_ALONE.contains(&s) {
        *i += 1;
        return true;
    }
    if let Some((flag, _)) = s.split_once('=')
        && SAFE_VALUED.contains(&flag)
    {
        *i += 1;
        return true;
    }
    if (s.starts_with("-j") || s.starts_with("-F")) && s.len() > 2 {
        *i += 1;
        return true;
    }
    false
}

fn take_opt_val(args: &[OsString], i: &mut usize, end: usize, flag: &str) -> Option<String> {
    let s = args[*i].to_str()?;
    if s == flag {
        let val = args.get(*i + 1)?.to_str()?.to_owned();
        if *i + 1 >= end {
            return None;
        }
        *i += 2;
        Some(val)
    } else if let Some(rest) = s.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
        *i += 1;
        Some(rest.to_owned())
    } else if flag.len() == 2 && s.starts_with(flag) && s.len() > 2 {
        *i += 1;
        Some(s[2..].to_owned())
    } else {
        None
    }
}

fn resolve_cargo_env(saved: Option<&[u8]>) -> Option<OsString> {
    if let Some(bytes) = saved {
        let p = Path::new(OsStr::from_bytes(bytes));
        if p.is_file() {
            return Some(p.as_os_str().to_os_string());
        }
    }
    let (cargo, _) = crate::cargo_program().ok()?;
    let p = Path::new(&cargo);
    if p.components().count() > 1 {
        return Some(cargo);
    }
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let cand = dir.join(p);
        if cand.is_file() {
            return Some(cand.into_os_string());
        }
    }
    Some(cargo)
}

/// Cargo 1.94.0+ forwards `CARGO_BIN_EXE_<name>` to integration test binaries
/// at runtime as well as to `rustc` at compile time; earlier Cargo versions
/// (including our 1.89.0 MSRV) pass it only at compile time.
fn cargo_sets_runtime_bin_exe(cargo_exe: Option<&OsStr>) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<OsString, bool>>> = OnceLock::new();
    let Some(exe) = cargo_exe else {
        return true;
    };
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&cached) = map.lock().unwrap_or_else(|e| e.into_inner()).get(exe) {
        return cached;
    }
    let sets = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| {
            let text = String::from_utf8(o.stdout).ok()?;
            let ver = text.split_whitespace().nth(1)?;
            let mut parts = ver.split('.');
            let major: u32 = parts.next()?.parse().ok()?;
            let minor: u32 = parts
                .next()?
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()?;
            Some(major > 1 || (major == 1 && minor >= 94))
        })
        .unwrap_or(true);
    map.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(exe.to_os_string(), sets);
    sets
}

pub(crate) fn build_runtime_env(target: &ExecTarget, roots: &Roots) -> Option<Env> {
    crate::overlay::launch_config(&env::current_dir().ok()?)?;
    let mut env_map: Env = own_environment().collect();
    if !target
        .required_overrides
        .iter()
        .all(|key| env_map.contains_key(OsStr::from_bytes(key)))
    {
        return None;
    }
    let cargo = resolve_cargo_env(target.cargo_exe.as_deref());
    // Cargo versions differ only for bin paths injected into tests.
    // A library test or a normal run usually has no such path.
    let runtime_bin_exe = target
        .extra_env
        .iter()
        .any(|(k, _)| k.starts_with(b"CARGO_BIN_EXE_"))
        && cargo_sets_runtime_bin_exe(cargo.as_deref());
    if let Some(cargo) = cargo {
        env_map.insert(OsString::from("CARGO"), cargo);
    }
    for (k, marked_v) in &target.extra_env {
        if target.required_overrides.contains(k)
            || (!runtime_bin_exe && k.starts_with(b"CARGO_BIN_EXE_"))
        {
            continue;
        }
        let unmarked = roots.unmark(marked_v)?;
        let key = OsString::from_vec(k.clone());
        if (cargo_default_if_absent_env(k) || target.env_defaults.contains(k))
            && env_map.contains_key(&key)
        {
            continue;
        }
        env_map.insert(key, OsString::from_vec(unmarked.into_owned()));
    }
    let unmark = |path: &[u8]| {
        Some(PathBuf::from(OsString::from_vec(
            roots.unmark(path)?.into_owned(),
        )))
    };
    let mut dirs: Vec<_> = target
        .lib_dirs
        .iter()
        .map(|d| unmark(d))
        .collect::<Option<_>>()?;
    let inherited = env_map.get(OsStr::new("LD_LIBRARY_PATH"));
    if let Some(proxy) = target.proxy_lib.as_deref() {
        let lib = unmark(proxy)?;
        if proxy_adds(&lib, inherited) {
            dirs.push(lib);
        }
    }
    // Cargo preserves the search path even if a directory is missing.
    if !dirs.is_empty() {
        let mut joined = env::join_paths(&dirs).ok()?;
        if let Some(existing) = inherited.filter(|v| target.proxy_lib.is_none() || !v.is_empty()) {
            joined.push(":");
            joined.push(existing);
        }
        env_map.insert(OsString::from("LD_LIBRARY_PATH"), joined);
    }
    Some(env_map)
}

pub(crate) fn join_rel(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    }
}

pub(crate) fn display_rel(path: &Path, cwd: &Path, work: &Path) -> String {
    path.strip_prefix(cwd)
        .or_else(|_| path.strip_prefix(work))
        .unwrap_or(path)
        .display()
        .to_string()
}

struct ParsedRunArgs<'a> {
    quiet: bool,
    want_bin: Option<String>,
    want_example: Option<String>,
    want_pkg: Option<String>,
    program_args: &'a [OsString],
}

fn parse_run_args<'a>(args: &'a [OsString], at: usize) -> Option<ParsedRunArgs<'a>> {
    if !direct_exec_enabled() || has_cross_target_env() {
        return None;
    }
    let mut quiet = false;
    if !prefix_args_ok(&args[..at], &mut quiet) {
        return None;
    }
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut want_bin: Option<String> = None;
    let mut want_example: Option<String> = None;
    let mut want_pkg: Option<String> = None;
    let mut i = at + 1;
    while i < end {
        let s = args[i].to_str()?;
        if matches!(s, "-q" | "--quiet") {
            quiet = true;
            i += 1;
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "--bin") {
            if want_bin.replace(v).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "--example") {
            if want_example.replace(v).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "-p")
            .or_else(|| take_opt_val(args, &mut i, end, "--package"))
        {
            if want_pkg.replace(v).is_some() {
                return None;
            }
            continue;
        }
        if consume_safe_flag(args, &mut i, end) {
            continue;
        }
        // Any unknown option or stray positional before `--` defers to Cargo.
        return None;
    }
    if want_bin.is_some() && want_example.is_some() {
        return None;
    }
    let program_args: &[OsString] = if end < args.len() {
        &args[end + 1..]
    } else {
        &[]
    };
    Some(ParsedRunArgs {
        quiet,
        want_bin,
        want_example,
        want_pkg,
        program_args,
    })
}

/// Fast check whether `jato run` CLI flags & environment qualify for direct
/// execution (used before opening the cache for the lock-free fresh path).
pub(crate) fn can_run_binary(args: &[OsString], at: usize) -> Result<bool> {
    if parse_run_args(args, at).is_none() {
        return Ok(false);
    }
    let cwd = env::current_dir()?;
    Ok(!crate::tests_cache::has_custom_runner_for_args(args, &cwd))
}

pub(crate) struct ResolvedBinary {
    pub target: ExecTarget,
    pub exe_path: PathBuf,
    pub display: crate::session::CargoDisplay,
    pub(crate) announcement: Option<Vec<u8>>,
    diagnostics: std::sync::Arc<[u8]>,
    pub program_args: Vec<OsString>,
    pub cwd: PathBuf,
    pub work_dir: PathBuf,
    pub runtime_env: Env,
}

pub(crate) fn resolve_binary(
    args: &[OsString],
    at: usize,
    ready: &ReadyExec,
    edit: Option<&Manifest>,
) -> Result<Option<ResolvedBinary>> {
    let Some(parsed) = parse_run_args(args, at) else {
        return Ok(None);
    };
    let cwd = env::current_dir()?;
    if crate::tests_cache::has_custom_runner_for_args(args, &cwd) {
        return Ok(None);
    }
    let Some(target_dir) = ready.roots.path(roots::TARGET) else {
        return Ok(None);
    };
    let Some(work_dir) = ready.roots.path(roots::WORK) else {
        return Ok(None);
    };
    // When `-p`/`--package` is not explicitly given, ensure the caller's
    // enclosing package manifest matches the target's package (unless we are
    // at a virtual workspace root that has no `[package]` of its own).
    let nearest_pkg_dir: Option<PathBuf> = if parsed.want_pkg.is_none() {
        let canon_cwd = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        canon_cwd
            .ancestors()
            .find(|dir| dir.join("Cargo.toml").is_file())
            .and_then(|dir| {
                let text = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
                text.lines()
                    .any(|l| l.trim() == "[package]")
                    .then(|| dir.to_path_buf())
            })
    } else {
        None
    };

    let matches: Vec<&ExecTarget> = ready
        .targets
        .iter()
        .filter(|t| {
            if let Some(pkg) = &parsed.want_pkg
                && &t.pkg_name != pkg
            {
                return false;
            }
            if let Some(pkg_dir) = &nearest_pkg_dir {
                let target_pkg_dir = join_rel(work_dir, &t.manifest_dir_rel);
                let canon_target = fs::canonicalize(&target_pkg_dir).unwrap_or(target_pkg_dir);
                if &canon_target != pkg_dir {
                    return false;
                }
            }
            if let Some(bin) = &parsed.want_bin {
                t.kind == "bin" && &t.target_name == bin
            } else if let Some(ex) = &parsed.want_example {
                t.kind == "example" && &t.target_name == ex
            } else {
                t.kind == "bin"
            }
        })
        .collect();
    let target = if parsed.want_bin.is_none() && parsed.want_example.is_none() {
        crate::direct_test::run::implicit_binary(work_dir, &matches, edit)
    } else if let [t] = matches.as_slice() {
        Some(*t)
    } else {
        None
    };
    let Some(target) = target else {
        return Ok(None);
    };
    let exe_path = target_dir.join(&target.exe_rel);
    if !exe_path.is_file() {
        return Ok(None);
    }
    let Some(runtime_env) = build_runtime_env(target, &ready.roots) else {
        return Ok(None);
    };
    let Some(display) = crate::session::direct_display(&cwd, args, parsed.quiet) else {
        return Ok(None);
    };
    let mut binary = ResolvedBinary {
        target: target.clone(),
        exe_path,
        display,
        announcement: None,
        diagnostics: match display.render(&ready.diagnostics) {
            std::borrow::Cow::Borrowed(_) => ready.diagnostics.clone(),
            std::borrow::Cow::Owned(plain) => plain.into(),
        },
        program_args: parsed.program_args.to_vec(),
        cwd,
        work_dir: work_dir.to_path_buf(),
        runtime_env,
    };
    if ready.run_tail {
        let Some(bytes) = run_output::observed(&binary, &ready.diagnostics) else {
            return Ok(None);
        };
        binary.announcement = Some(bytes);
    }
    Ok(Some(binary))
}

pub(crate) fn exec_resolved_binary(
    resolved: &ResolvedBinary,
    allow_transient_fallback: bool,
) -> Result<Option<i32>> {
    use anyhow::Context;
    use std::os::unix::process::CommandExt;

    if let Some(bytes) = &resolved.announcement {
        io::stderr().write_all(bytes)?;
    } else {
        io::stderr().write_all(&resolved.diagnostics)?;
    }
    if !resolved.display.quiet && resolved.announcement.is_none() {
        let mut shown = display_rel(&resolved.exe_path, &resolved.cwd, &resolved.work_dir);
        for a in &resolved.program_args {
            shown.push(' ');
            shown.push_str(&a.to_string_lossy());
        }
        let _ = writeln!(io::stderr(), "     Running `{shown}`");
    }

    let mut cmd = Command::new(&resolved.exe_path);
    cmd.args(&resolved.program_args)
        .current_dir(&resolved.cwd)
        .env_clear();
    for (k, v) in &resolved.runtime_env {
        cmd.env(k, v);
    }
    let err = cmd.exec();
    if allow_transient_fallback
        && matches!(
            err.raw_os_error(),
            Some(libc::ETXTBSY | libc::ENOENT | libc::EACCES)
        )
    {
        log(
            "run",
            format_args!(
                "live binary {} unavailable on exec ({err}); falling back to target lock",
                resolved.exe_path.display()
            ),
        );
        return Ok(None);
    }
    Err(err).context("starting the original command")
}

/// Attempt direct execution of `jato run` / `jato r` without launching Cargo
/// a second time. Returns `Ok(None)` whenever anything is ambiguous or
/// unsupported so the caller falls back cleanly to `cargo run`.
pub fn try_run_binary(
    args: &[OsString],
    at: usize,
    ready: &ReadyExec,
    index: &mut crate::cas::CommandIndex,
) -> Result<Option<i32>> {
    let Some(resolved) = resolve_binary(args, at, ready, None)? else {
        return Ok(None);
    };
    if let Ok(mut store) = Store::open() {
        store.count("direct_exec", 1);
        store.settle();
    }
    log(
        "run",
        format_args!(
            "direct exec {} (skipped second Cargo)",
            resolved.exe_path.display()
        ),
    );
    index.release();
    exec_resolved_binary(&resolved, false)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TestSelector {
    Integration(String),
    Lib,
    Bin(String),
    Example(String),
}

/// One recorded test executable does not establish how many packages
/// Cargo selected. A member with a custom harness may have no test plan,
/// and a quiet build need not print the executable list. Leave a virtual
/// workspace or an explicit default-member selection to Cargo.
pub(crate) fn implicit_test_package(cwd: &Path) -> Option<String> {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    for dir in cwd.ancestors() {
        let file = match fs::File::open(dir.join("Cargo.toml")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let mut text = String::new();
        file.take(LIMIT + 1).read_to_string(&mut text).ok()?;
        if text.len() as u64 > LIMIT {
            return None;
        }
        let manifest = text.parse::<toml::Table>().ok()?;
        if manifest
            .get("workspace")
            .is_some_and(|w| w.get("default-members").is_some())
        {
            return None;
        }
        return Some(manifest.get("package")?.get("name")?.as_str()?.to_owned());
    }
    None
}

/// Cargo adds --quiet after the filter and harness options. Leave
/// potential duplicates to Cargo and libtest for the exact diagnostic
/// and rerun hint. Custom test programs keep the caller's arguments.
pub(crate) fn harness_args(
    filter: Option<OsString>,
    extra: impl IntoIterator<Item = OsString>,
    quiet_libtest: bool,
) -> Option<Vec<OsString>> {
    let mut args: Vec<_> = filter.into_iter().chain(extra).collect();
    if quiet_libtest {
        if args.iter().any(|a| a == "--quiet" || a == "-q") {
            return None;
        }
        args.push("--quiet".into());
    }
    Some(args)
}

/// Attempt direct execution of a single-target `jato test` (`--test <name>`,
/// `--lib`, `--bin <name>`, or `--example <name>`) through `tests_cache`
/// without launching Cargo a second time. Returns `Ok(None)` on any ambiguity,
/// multi-target run, `--doc`, `--list`, or custom runner.
pub fn try_run_test(args: &[OsString], at: usize, ready: &ReadyExec) -> Result<Option<i32>> {
    if !direct_exec_enabled() || has_cross_target_env() {
        return Ok(None);
    }
    let mut quiet = false;
    if !prefix_args_ok(&args[..at], &mut quiet) {
        return Ok(None);
    }
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut selector: Option<TestSelector> = None;
    let mut want_pkg: Option<String> = None;
    let mut test_filter: Option<OsString> = None;
    let mut i = at + 1;
    while i < end {
        let Some(s) = args[i].to_str() else {
            return Ok(None);
        };
        if matches!(s, "-q" | "--quiet") {
            quiet = true;
            i += 1;
            continue;
        }
        if s == "--lib" {
            if selector.replace(TestSelector::Lib).is_some() {
                return Ok(None);
            }
            i += 1;
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "--test") {
            if selector.replace(TestSelector::Integration(v)).is_some() {
                return Ok(None);
            }
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "--bin") {
            if selector.replace(TestSelector::Bin(v)).is_some() {
                return Ok(None);
            }
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "--example") {
            if selector.replace(TestSelector::Example(v)).is_some() {
                return Ok(None);
            }
            continue;
        }
        if let Some(v) = take_opt_val(args, &mut i, end, "-p")
            .or_else(|| take_opt_val(args, &mut i, end, "--package"))
        {
            if want_pkg.replace(v).is_some() {
                return Ok(None);
            }
            continue;
        }
        if s == "--manifest-path" || s.starts_with("--manifest-path=") {
            // The package at the caller's directory may not be selected.
            return Ok(None);
        }
        if consume_safe_flag(args, &mut i, end) {
            continue;
        }
        if !s.starts_with('-') {
            if test_filter.replace(args[i].clone()).is_some() {
                return Ok(None);
            }
            i += 1;
            continue;
        }
        return Ok(None);
    }

    // Require an explicit single-target selector so we never accidentally skip
    // doctests or multi-target test suites.
    let Some(selector) = selector else {
        return Ok(None);
    };

    let caller_cwd = env::current_dir()?;
    let Some(package) = want_pkg.or_else(|| implicit_test_package(&caller_cwd)) else {
        return Ok(None);
    };
    let matches: Vec<&ExecTarget> = ready
        .targets
        .iter()
        .filter(|t| {
            if t.kind != "test" || t.pkg_name != package {
                return false;
            }
            match &selector {
                TestSelector::Integration(name) => {
                    t.target_name == *name || t.crate_name == name.replace('-', "_")
                }
                TestSelector::Lib => t.test_label.as_deref().map_or(
                    t.source_rel
                        .as_deref()
                        .is_none_or(|p| !p.starts_with("tests") && !p.starts_with("examples")),
                    |lbl| lbl.starts_with("unittests "),
                ),
                TestSelector::Bin(name) | TestSelector::Example(name) => {
                    t.target_name == *name || t.crate_name == name.replace('-', "_")
                }
            }
        })
        .collect();
    if matches.len() != 1 {
        return Ok(None);
    }
    let target = matches[0];
    let Some(target_dir) = ready.roots.path(roots::TARGET) else {
        return Ok(None);
    };
    let Some(work_dir) = ready.roots.path(roots::WORK) else {
        return Ok(None);
    };
    let exe_path = target_dir.join(&target.exe_rel);
    if !exe_path.is_file() {
        return Ok(None);
    }

    // When Cargo printed `Executable ... (...)` lines, verify there was
    // exactly one executable and it matches our resolved binary.
    if !ready.stderr_executables.is_empty() {
        if ready.stderr_executables.len() != 1 {
            return Ok(None);
        }
        let (_, raw_path) = &ready.stderr_executables[0];
        let abs = if raw_path.is_absolute() {
            raw_path.clone()
        } else {
            work_dir.join(raw_path)
        };
        let canon_err = fs::canonicalize(&abs).unwrap_or(abs);
        let canon_exe = fs::canonicalize(&exe_path).unwrap_or_else(|_| exe_path.clone());
        if canon_err != canon_exe {
            return Ok(None);
        }
    }

    let Some(runtime_env) = build_runtime_env(target, &ready.roots) else {
        return Ok(None);
    };
    let test_cwd = join_rel(work_dir, &target.manifest_dir_rel);
    if !test_cwd.is_dir() {
        return Ok(None);
    }

    let Some(display) = crate::session::direct_display(&caller_cwd, args, quiet) else {
        return Ok(None);
    };
    let quiet = display.quiet;
    let Some(test_args) = harness_args(test_filter, args.iter().skip(end + 1).cloned(), quiet)
    else {
        return Ok(None);
    };

    let header = if quiet {
        None
    } else {
        let label = target
            .test_label
            .clone()
            .or_else(|| ready.stderr_executables.first().map(|(lbl, _)| lbl.clone()))
            .unwrap_or_else(|| match &selector {
                TestSelector::Integration(name) => format!("tests/{name}.rs"),
                TestSelector::Lib => "unittests src/lib.rs".into(),
                TestSelector::Bin(name) => format!("unittests {name}"),
                TestSelector::Example(name) => format!("examples/{name}.rs"),
            });
        let shown = display_rel(&exe_path, &caller_cwd, work_dir);
        Some(format!("     Running {label} ({shown})"))
    };

    crate::tests_cache::run_single_direct(
        None,
        args,
        &exe_path,
        &test_cwd,
        test_args,
        runtime_env,
        crate::tests_cache::LaunchOutput {
            diagnostics: &display.render(&ready.diagnostics),
            header: header.as_deref(),
            test_harness: true,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_earlier_launch_stays_addressable_only_for_eviction() {
        let build = [3; 32];
        let manifest = Manifest {
            verified_key: Some(build),
            ..Default::default()
        };
        let before = "jato ready exec v10";
        assert_eq!(exec_key(&build)[1..], blake3::derive_key(before, &build));
        let mut encoded = encode_stored(&StoredExec::default()).unwrap();
        let mut hash = blake3::Hasher::new_keyed(&build);
        hash.update(before.as_bytes());
        hash.update(&manifest.detail);
        hash.update(&(encoded.len() as u64).to_le_bytes());
        hash.update(&encoded);
        encoded.extend_from_slice(hash.finalize().as_bytes());
        assert!(open(&manifest, &encoded).is_none());
    }

    #[test]
    fn a_launch_requires_the_verified_build_and_the_original_record() {
        let mut manifest = Manifest::default();
        let key = [1; 32];
        let encoded = encode_stored(&StoredExec::default()).unwrap();
        let mut sealed = seal(&key, &manifest, &encoded);
        assert!(open(&manifest, &sealed).is_none());
        manifest.verified_key = Some(key);
        assert!(open(&manifest, &sealed).is_some());
        manifest.verified_key = Some([2; 32]);
        assert!(open(&manifest, &sealed).is_none());
        manifest.verified_key = Some(key);
        manifest.detail[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        manifest.detail[0] ^= 1;
        sealed[5] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        assert!(open(&manifest, &sealed[..15]).is_none());
    }

    #[test]
    fn a_script_path_witness_requires_the_same_data_files_and_removals() {
        let key = [1; 32];
        let mut manifest = Manifest {
            verified_key: Some(key),
            outputs: vec![crate::manifest::Output {
                root: roots::TARGET,
                path: "generated/item".into(),
                digest: [3; 32],
                size: 4,
                mode: 0o644,
                encoding: crate::manifest::Encoding::Raw,
            }],
            ..Default::default()
        };
        assert!(prepare(None, None, Vec::new()).is_none());
        let paths = Some([5; 32]);
        let encoded = prepare(None, paths, Vec::new()).unwrap();
        assert!(encoded.starts_with(crate::command::EXEC_APPLIED_EPOCH));
        let sealed = seal(&key, &manifest, &encoded);
        let record = open(&manifest, &sealed).unwrap();
        assert_eq!(record.applied_paths, paths);
        assert!(record.targets.is_empty() && record.stderr_executables.is_empty());
        manifest.detail[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        manifest.detail[0] ^= 1;
        manifest.outputs[0].digest[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
        manifest.outputs[0].digest[0] ^= 1;
        manifest
            .removed
            .push((roots::TARGET, "generated/old".into()));
        assert!(open(&manifest, &sealed).is_none());
    }

    #[test]
    fn a_launch_record_says_what_scripts_left_of_files_they_had_replaced() {
        let key = [1; 32];
        let replaced = |name: &str, state| crate::manifest::Input {
            root: roots::TARGET,
            path: format!("carried/{name}").into(),
            link: None,
            state,
        };
        let mut manifest = Manifest {
            verified_key: Some(key),
            inputs: vec![
                replaced(".rustc_info.json", crate::manifest::State::Replaced),
                replaced("stamp", crate::manifest::State::Absent),
            ],
            ..Default::default()
        };
        let left = vec![crate::command::LeftFile {
            at: 0,
            digest: [6; 32],
            size: 42,
            mode: 0o644,
            nested_cargo: true,
        }];
        // It is a form of its own only where there is something to say.
        let plain = prepare(None, Some([5; 32]), Vec::new()).unwrap();
        assert!(plain.starts_with(crate::command::EXEC_APPLIED_EPOCH));
        let encoded = prepare(None, Some([5; 32]), left.clone()).unwrap();
        assert!(encoded.starts_with(crate::command::EXEC_LEFT_EPOCH));
        let sealed = seal(&key, &manifest, &encoded);
        let record = open(&manifest, &sealed).unwrap();
        assert_eq!(record.left, left);
        assert_eq!(record.applied_paths, Some([5; 32]));
        // Without another reason for a launch record it is one by itself.
        let alone = prepare(None, None, left.clone()).unwrap();
        let record = open(&manifest, &seal(&key, &manifest, &alone)).unwrap();
        assert_eq!((record.left, record.applied_paths), (left, None));
        // It belongs to this build and to no other.
        let other = Manifest {
            verified_key: Some([2; 32]),
            ..manifest.clone()
        };
        assert!(open(&other, &sealed).is_none());
        manifest.detail[0] ^= 1;
        assert!(open(&manifest, &sealed).is_none());
    }

    #[test]
    fn parses_cargo_stderr_executable_lines_with_and_without_ansi() {
        let raw = concat!(
            "\x1b[1m\x1b[32m    Finished\x1b[0m `test` profile [unoptimized + debuginfo] target(s) in 0.04s\n",
            "\x1b[1m\x1b[32m  Executable\x1b[0m unittests src/lib.rs (target/debug/deps/foo-1234)\n",
            "  Executable tests/bdd.rs (target/debug/build/pkg/abcd/out/bdd-abcd)\n",
        );
        let parsed = parse_stderr_executables(raw.as_bytes());
        assert_eq!(
            parsed,
            vec![
                (
                    "unittests src/lib.rs".to_owned(),
                    PathBuf::from("target/debug/deps/foo-1234")
                ),
                (
                    "tests/bdd.rs".to_owned(),
                    PathBuf::from("target/debug/build/pkg/abcd/out/bdd-abcd")
                ),
            ]
        );
    }
}
