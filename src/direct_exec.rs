//! Single-Cargo direct execution for `jato run` and single-target `jato test`.
//!
//! When `session::ready()` restores a whole-build cache hit or finishes the
//! watched pre-build (`cargo build` / `cargo test --no-run`), Jato already knows
//! every primary executable artifact and the exact Cargo runtime environment
//! (`CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, `CARGO_BIN_EXE_*`, `cargo:rustc-env=`,
//! `[env]`, and `LD_LIBRARY_PATH`). Executing an unambiguous target directly
//! eliminates the second Cargo invocation (and runs `jato test` directly
//! through `tests_cache`), saving 150–400 ms per invocation on large workspaces.
use crate::cas::{PlanWrite, Store};
use crate::command::{Job, log, own_environment};
use crate::manifest::{Env, Manifest};
use crate::observe::Report;
use crate::roots::{self, Roots};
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

/// Key prefix inside `index-v3.mdbx`'s `check_plans` sub-DB, disjoint from
/// `diag.rs`'s `SCOPE_WORKSPACE = 0` and `SCOPE_REPO = 1`.
const SCOPE_EXEC: u8 = 2;

const EXEC_MAGIC: &[u8; 4] = b"JEX2";

/// Serializable metadata for one primary executable target produced by a build.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecTarget {
    /// `"bin"`, `"example"`, or `"test"`.
    pub kind: String,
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
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredExec {
    targets: Vec<ExecTarget>,
    stderr_executables: Vec<(String, PathBuf)>,
}

/// Hydrated execution metadata returned from `session::ready()` for the
/// current workspace and target directory.
#[derive(Clone, Debug)]
pub struct ReadyExec {
    pub roots: Roots,
    pub targets: Vec<ExecTarget>,
    /// `(label, target_or_work_relative_path)` parsed from Cargo's `stderr`
    /// (`Executable <label> (<path>)`).
    pub stderr_executables: Vec<(String, PathBuf)>,
}

fn exec_key(manifest: &Manifest) -> [u8; 33] {
    let mut h = blake3::Hasher::new_derive_key(crate::command::EXEC_ENV_EPOCH);
    h.update(&manifest.detail);
    for out in &manifest.outputs {
        if out.root == roots::TARGET && (out.mode & 0o111) != 0 {
            h.update(out.path.as_os_str().as_bytes());
            h.update(&out.digest);
        }
    }
    let mut key = [0u8; 33];
    key[0] = SCOPE_EXEC;
    key[1..].copy_from_slice(h.finalize().as_bytes());
    key
}

impl StoredExec {
    fn magic(&self) -> &'static [u8; 4] {
        if self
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
        .or_else(|| bytes.strip_prefix(crate::command::EXEC_OVERRIDE_EPOCH))?;
    let raw = crate::wire::decompress_record(rest, 16 << 20).ok()?;
    let stored: StoredExec = serde_json::from_slice(&raw).ok()?;
    bytes.starts_with(stored.magic()).then_some(stored)
}

/// Prepare the execution metadata before taking the build's index writer.
pub fn prepare(manifest: &Manifest, ready: &ReadyExec) -> Option<PlanWrite> {
    if ready.targets.is_empty() && ready.stderr_executables.is_empty() {
        return None;
    }
    let stored = StoredExec {
        targets: ready.targets.clone(),
        stderr_executables: ready.stderr_executables.clone(),
    };
    Some(PlanWrite {
        keys: vec![exec_key(manifest).to_vec()],
        encoded: encode_stored(&stored)?,
        deletes: Vec::new(),
    })
}

pub fn load(store: &Store, manifest: &Manifest, roots: &Roots, stderr: &[u8]) -> Option<ReadyExec> {
    let key = exec_key(manifest);
    let raw = store.get_check_plan(&key)?;
    let mut stored = decode_stored(&raw)?;
    if stored.stderr_executables.is_empty() && !stderr.is_empty() {
        stored.stderr_executables = parse_stderr_executables(stderr);
    }
    Some(ReadyExec {
        roots: roots.clone(),
        targets: stored.targets,
        stderr_executables: stored.stderr_executables,
    })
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

    // Build dynamic library search dirs matching Cargo's LD_LIBRARY_PATH order:
    // <profile>/deps, <profile>, -L native/all dirs, <sysroot>/lib/rustlib/<host>/lib,
    // and rustc's LD_LIBRARY_PATH entries.
    let mut raw_lib_dirs: Vec<PathBuf> = Vec::new();
    let prof = profile_prefix(&exe_rel);
    if !prof.as_os_str().is_empty() {
        raw_lib_dirs.push(target_dir.join(&prof).join("deps"));
        raw_lib_dirs.push(target_dir.join(&prof));
    }
    // Extract `-L native=...`, `-L all=...`, `-L framework=...`, or bare `-L ...`
    let mut i = 0;
    while i < job.request.args.len() {
        let Some(arg) = job.request.args[i].to_str() else {
            i += 1;
            continue;
        };
        let val = if arg == "-L" {
            let next = job.request.args.get(i + 1).and_then(|v| v.to_str());
            i += 2;
            next
        } else if let Some(rest) = arg.strip_prefix("-L") {
            i += 1;
            (!rest.is_empty()).then_some(rest)
        } else {
            i += 1;
            None
        };
        if let Some(val) = val {
            let dir = match val.split_once('=') {
                Some(("dependency" | "crate", _)) => None,
                Some((_, d)) => Some(d),
                None => Some(val),
            };
            if let Some(d) = dir {
                raw_lib_dirs.push(job.request.cwd.join(d));
            }
        }
    }
    // Cargo places `<sysroot>/lib/rustlib/<host>/lib` right after target/native
    // search dirs and BEFORE any inherited `LD_LIBRARY_PATH` entries. Never bake
    // inherited `LD_LIBRARY_PATH` dirs ahead of `rustlib`, or nested Cargo runs
    // (and `tests_cache` loader-equivalence checks) will see reversed ordering.
    let mut sysroot_libs: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "linux")]
    {
        let resolved = crate::diag::resolve_program_path(
            &job.request.program,
            &job.request.cwd,
            &job.request.env,
        );
        if let Some(toolchain_lib) = resolved
            .parent()
            .and_then(Path::parent)
            .map(|p| p.join("lib"))
        {
            sysroot_libs.push(toolchain_lib);
        }
    }
    if let (Some(rh), Some(rt)) = (
        job.request.env.get(OsStr::new("RUSTUP_HOME")),
        job.request.env.get(OsStr::new("RUSTUP_TOOLCHAIN")),
    ) {
        sysroot_libs.push(Path::new(rh).join("toolchains").join(rt).join("lib"));
    }
    if let Some(ld) = job.request.env.get(OsStr::new("LD_LIBRARY_PATH")) {
        for dir in env::split_paths(ld) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            if dir.components().any(|c| c.as_os_str() == "rustlib") && dir.is_dir() {
                raw_lib_dirs.push(dir);
            } else {
                sysroot_libs.push(dir);
            }
        }
    }
    for lib_root in sysroot_libs {
        if let Ok(entries) = fs::read_dir(lib_root.join("rustlib")) {
            for entry in entries.flatten() {
                let lib = entry.path().join("lib");
                if lib.is_dir() {
                    raw_lib_dirs.push(lib);
                }
            }
        }
    }
    let mut seen_dirs = HashSet::new();
    let mut lib_dirs = Vec::new();
    for dir in raw_lib_dirs {
        let marked = build_roots.mark(dir.as_os_str().as_bytes()).into_owned();
        if seen_dirs.insert(marked.clone()) {
            lib_dirs.push(marked);
        }
    }

    let cargo_exe = job
        .request
        .env
        .get(OsStr::new("CARGO"))
        .map(|v| v.as_bytes().to_vec());

    Some(ExecTarget {
        kind: kind.to_owned(),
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
    })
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
            if target_dir.join(&t.exe_rel).is_file() {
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
        roots: build_roots.clone(),
        targets: merged,
        stderr_executables,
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
    crate::overlay::direct_config(&env::current_dir().ok()?)?;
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
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for marked_dir in &target.lib_dirs {
        if let Some(unmarked) = roots.unmark(marked_dir) {
            let p = PathBuf::from(OsString::from_vec(unmarked.into_owned()));
            if p.is_dir() && seen.insert(p.clone()) {
                dirs.push(p);
            }
        }
    }
    // Cargo appends the caller's search path verbatim. Even an empty
    // component or a second copy of an earlier directory is observable.
    if !dirs.is_empty() {
        let mut joined = env::join_paths(&dirs).ok()?;
        if let Some(existing) = env_map.get(OsStr::new("LD_LIBRARY_PATH")) {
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
    pub quiet: bool,
    pub program_args: Vec<OsString>,
    pub cwd: PathBuf,
    pub work_dir: PathBuf,
    pub runtime_env: Env,
}

pub(crate) fn resolve_binary(
    args: &[OsString],
    at: usize,
    ready: &ReadyExec,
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
    if matches.len() != 1 {
        return Ok(None);
    }
    let target = matches[0];
    let exe_path = target_dir.join(&target.exe_rel);
    if !exe_path.is_file() {
        return Ok(None);
    }
    let Some(runtime_env) = build_runtime_env(target, &ready.roots) else {
        return Ok(None);
    };
    Ok(Some(ResolvedBinary {
        target: target.clone(),
        exe_path,
        quiet: parsed.quiet,
        program_args: parsed.program_args.to_vec(),
        cwd,
        work_dir: work_dir.to_path_buf(),
        runtime_env,
    }))
}

pub(crate) fn exec_resolved_binary(
    resolved: &ResolvedBinary,
    allow_transient_fallback: bool,
) -> Result<Option<i32>> {
    use anyhow::Context;
    use std::os::unix::process::CommandExt;

    if !resolved.quiet {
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
    let Some(resolved) = resolve_binary(args, at, ready)? else {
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

    let mut test_args = Vec::new();
    if let Some(filter) = test_filter {
        test_args.push(filter);
    }
    if end < args.len() {
        test_args.extend(args[end + 1..].iter().cloned());
    }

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

    log(
        "test",
        format_args!("direct exec {} (skipped second Cargo)", exe_path.display()),
    );
    crate::tests_cache::run_single_direct(
        args,
        &exe_path,
        &test_cwd,
        test_args,
        runtime_env,
        header.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
