//! Direct Cargo-free single-target `jato test` (`BuildPlan`).
//!
//! Eliminates Cargo startup, `.package-cache`/`.cargo-lock` contention,
//! workspace scanning, and whole-build staging on `.rs`-only edit loops for
//! single-target test invocations (`jato test -p <pkg> --test <name>`, `--lib`,
//! `--bin <name>`, `--example <name>`):
//! - Every successful linked (`--emit=...link...`) workspace `rustc`
//!   compilation automatically records a compact `BuildPlan` into
//!   `index-v3.mdbx` (`check_plans`, disjoint scope tags `7..=10`), keyed by
//!   both the workspace root and (when in git) the repository's git common
//!   directory + `Cargo.lock` hash so sibling worktrees inherit warm plans.
//! - Every successful single-target `jato test` via Cargo also records a
//!   `DirectTestBinding` mapping the exact CLI flavor (`-p`, selector, profile,
//!   features, `RUSTFLAGS`, `CARGO_PROFILE_*`) to the target's `produced_stem`
//!   and verified `ExecTarget` runtime environment.
//! - On a subsequent single-target `jato test`:
//!   1. Structural guards (`Cargo.toml`, `Cargo.lock`, `.cargo/config*`,
//!      `rust-toolchain*`, `build.rs`, `rerun-if-changed`, `--dynamic-linker`,
//!      `env!()` vars, compiler stamp) are verified in <1 ms via
//!      `stamps-v3.cache`.
//!   2. When 0 crates in the target's transitive workspace closure are dirty and
//!      the live test binary matches its recorded digest (e.g. repeat runs or
//!      the "restore fix" green half of red-green TDD), the test binary executes
//!      immediately via `tests_cache::run_single_direct` in <5 ms with zero
//!      Cargo, zero `rustc`, and zero file copies.
//!   3. When 1+ crates are dirty, only the dirty transitive subgraph compiles
//!      directly in topological waves inside an isolated per-worktree overlay
//!      (`<cache>/direct-test/<hash>/`), leaving `target/` completely untouched.
//!      Each wave first checks a content-addressed unit cache
//!      (`<cache>/direct-test/shared/`) verified against `.d` depfile inputs so
//!      reverting or switching between edits hits in milliseconds; genuine
//!      misses seed `overlay/inc/` via copy-on-write reflinks from
//!      `target/<profile>/incremental/` (or CAS saved state for libraries) and
//!      run under Jato's load-aware compiler & `mold` scheduler.
//! - On any structural change, proc-macro edit, unmapped binary dependency,
//!   untracked build script, missing plan/CAS object, or linker/extern
//!   mismatch, `try_run_direct_test` returns `Ok(None)` and falls back 100%
//!   transparently to Cargo (which refreshes `BuildPlan` and
//!   `DirectTestBinding`).

use crate::cas::Store;
use crate::command::{Job, Scope, log};
use crate::diag::{
    GuardCheck, GuardFile, artifact_crate_name, capture_unit_inc_mark, digest_file_fast,
    discover_local_repo_crates, extract_target_rel_from_search_arg, finalize_staged_inc_session,
    is_clippy_program, newest_completed_session, now_secs, observed_plan_guards,
    parse_build_script_output, parse_depfile_sources, profile_dir_of, program_stamp,
    resolve_program_path, resolve_target_dir, write_atomic_bytes,
};
use crate::direct_exec::{ExecTarget, ReadyExec, TestSelector};
use crate::facts::{Facts, ParallelLinker};
use crate::manifest::{Manifest, State};
use crate::observe::{Report, Stamp};
use crate::ofd_lock::{OfdLock, key_offset};
use crate::roots::{self, Root, Roots};
use crate::scan::{self, Digest};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

const BUILD_PLAN_VERSION: u32 = 3;
const BINDING_VERSION: u32 = 1;
const UNIT_CACHE_VERSION: u32 = 3;
const BUILD_PLAN_MAGIC: &[u8; 4] = b"JBP1";
const BINDING_MAGIC: &[u8; 4] = b"JTB1";

/// Disjoint key prefixes inside `index-v3.mdbx`'s `check_plans` sub-DB
/// (`diag.rs` uses `0, 1, 3, 4, 5, 6`; `direct_exec.rs` uses `2`).
const SCOPE_BUILD_WS: u8 = 7;
const SCOPE_BUILD_REPO: u8 = 8;
const SCOPE_TEST_BIND_WS: u8 = 9;
const SCOPE_TEST_BIND_REPO: u8 = 10;

const REPO_BUILD_VARIANTS: usize = 24;
const PLAN_MAX_AGE_SECS: u64 = 14 * 86_400;
const OVERLAY_DEFAULT_MAX_AGE_SECS: u64 = 24 * 3600;
const OVERLAY_MAX_DIRS: usize = 32;
const SHARED_MAX_ENTRIES: usize = 256;
const SHARED_MAX_BYTES: u64 = 8 << 30;
const INC_COPY_CAP_BYTES: u64 = 64 << 20;

// ---- persisted schemas -----------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PlanExtern {
    name: String,
    target_rel: PathBuf,
    stem: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TargetDep {
    rel_path: PathBuf,
    digest: Digest,
    #[serde(default)]
    rlib_digest: Option<Digest>,
    size: u64,
    mode: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SourceEntry {
    rel_path: PathBuf,
    digest: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BuildPlan {
    version: u32,
    recorded_at_secs: u64,
    package_name: String,
    package_manifest: PathBuf,
    crate_name: String,
    target_kind: String,
    test_harness: bool,
    crate_root: PathBuf,
    extra_filename: String,
    produced_stem: String,
    profile_deps_rel: PathBuf,
    emit_arg: String,
    primary_artifact_rel: PathBuf,
    primary_artifact_digest: Option<Digest>,
    #[serde(default)]
    primary_rlib_digest: Option<Digest>,
    primary_artifact_size: u64,
    primary_artifact_mode: u32,
    produced_rmeta_rel: Option<PathBuf>,
    produced_rmeta_digest: Option<Digest>,
    #[serde(default)]
    produced_rmeta_size: u64,
    #[serde(default)]
    produced_rmeta_mode: u32,
    #[serde(default)]
    pinned: bool,
    program: PathBuf,
    rustc_stamp: [u64; 4],
    args: Vec<Vec<u8>>,
    cwd: PathBuf,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    out_dir_rel: Option<PathBuf>,
    sources: Vec<SourceEntry>,
    externs: Vec<PlanExtern>,
    target_deps: Vec<TargetDep>,
    guard_files: Vec<GuardFile>,
    #[serde(default)]
    external_guards: Vec<GuardFile>,
    #[serde(default)]
    watched_env: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    captured_target_dir: PathBuf,
    #[serde(default)]
    state_recipe: Option<Digest>,
    #[serde(default)]
    captured_inc_mark: Option<[u8; 8]>,
    #[serde(default)]
    exec_target: Option<ExecTarget>,
}

impl BuildPlan {
    fn target_id_hash(&self) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key("jato build_plan target v1");
        h.update(&[u8::from(self.test_harness)]);
        h.update(self.package_name.as_bytes());
        h.update(&[0]);
        h.update(self.crate_name.as_bytes());
        h.update(&[0]);
        h.update(self.target_kind.as_bytes());
        h.update(&[0]);
        h.update(self.crate_root.as_os_str().as_bytes());
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    fn plan_key_hash(&self) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key("jato build_plan key v1");
        h.update(&self.target_id_hash());
        h.update(&[0]);
        h.update(self.produced_stem.as_bytes());
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    fn lock_hash(&self) -> [u8; 8] {
        self.guard_files
            .iter()
            .find(|g| g.rel_path == Path::new("Cargo.lock"))
            .and_then(|g| g.digest)
            .map_or([0u8; 8], |d| d[..8].try_into().unwrap())
    }

    fn repo_variant_hash(&self) -> [u8; 4] {
        let mut h = blake3::Hasher::new_derive_key("jato build_plan variant v1");
        for g in &self.guard_files {
            h.update(&[g.check as u8]);
            h.update(g.rel_path.as_os_str().as_bytes());
            if let Some(d) = g.digest {
                h.update(&[1]);
                h.update(&d);
            } else {
                h.update(&[0]);
            }
        }
        if let Some(d) = self.primary_rlib_digest.or(self.primary_artifact_digest) {
            h.update(&[1]);
            h.update(&d);
        } else {
            h.update(&[0]);
        }
        if let Some(d) = self.produced_rmeta_digest {
            h.update(&[1]);
            h.update(&d);
        } else {
            h.update(&[0]);
        }
        h.update(&[u8::from(self.pinned)]);
        h.finalize().as_bytes()[..4].try_into().unwrap()
    }

    fn package_dir(&self) -> &Path {
        self.package_manifest.parent().unwrap_or(Path::new(""))
    }

    fn encode(&self) -> Option<Vec<u8>> {
        let json = serde_json::to_vec(self).ok()?;
        let mut comp = zstd::bulk::Compressor::new(1).ok()?;
        comp.include_checksum(true).ok()?;
        let compressed = comp.compress(&json).ok()?;
        let mut out = Vec::with_capacity(4 + compressed.len());
        out.extend_from_slice(BUILD_PLAN_MAGIC);
        out.extend_from_slice(&compressed);
        Some(out)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(BUILD_PLAN_MAGIC)?;
        let raw = zstd::bulk::decompress(rest, 16 << 20).ok()?;
        let plan: Self = serde_json::from_slice(&raw).ok()?;
        (plan.version == BUILD_PLAN_VERSION).then_some(plan)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DirectTestBinding {
    version: u32,
    recorded_at_secs: u64,
    target_stem: String,
    exec_target: ExecTarget,
}

impl DirectTestBinding {
    fn encode(&self) -> Option<Vec<u8>> {
        let json = serde_json::to_vec(self).ok()?;
        let compressed = zstd::bulk::compress(&json, 1).ok()?;
        let mut out = Vec::with_capacity(4 + compressed.len());
        out.extend_from_slice(BINDING_MAGIC);
        out.extend_from_slice(&compressed);
        Some(out)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(BINDING_MAGIC)?;
        let raw = zstd::bulk::decompress(rest, 4 << 20).ok()?;
        let binding: Self = serde_json::from_slice(&raw).ok()?;
        (binding.version == BINDING_VERSION).then_some(binding)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedBuildUnitMeta {
    version: u32,
    fingerprint: Digest,
    primary_filename: String,
    primary_digest: Digest,
    #[serde(default)]
    primary_rlib_digest: Option<Digest>,
    primary_mode: u32,
    rmeta_filename: Option<String>,
    rmeta_digest: Option<Digest>,
    /// Workspace-relative extra input files learned from `rustc`'s `.d` depfile
    /// (catches newly added `mod foo;` files not in the original `BuildPlan`).
    dep_inputs: Vec<(PathBuf, Digest)>,
    /// Rendered compiler warnings captured on stderr.
    stderr: Vec<u8>,
}

// ---- MDBX key layout -------------------------------------------------------

fn root_hash(ctx: &str, root: &Path) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key(ctx);
    h.update(root.as_os_str().as_bytes());
    *h.finalize().as_bytes()
}

fn build_ws_prefix(work: &Path) -> [u8; 33] {
    let mut out = [0u8; 33];
    out[0] = SCOPE_BUILD_WS;
    out[1..33].copy_from_slice(&root_hash("jato build_plan ws v1", work));
    out
}

fn build_ws_key(work: &Path, pkey: &[u8; 16]) -> [u8; 49] {
    let mut out = [0u8; 49];
    out[0..33].copy_from_slice(&build_ws_prefix(work));
    out[33..49].copy_from_slice(pkey);
    out
}

fn build_repo_mode_prefix(git_dir: &Path) -> [u8; 33] {
    let mut out = [0u8; 33];
    out[0] = SCOPE_BUILD_REPO;
    out[1..33].copy_from_slice(&root_hash("jato build_plan repo v1", git_dir));
    out
}

fn build_repo_epoch_prefix(git_dir: &Path, lock_hash: &[u8; 8]) -> [u8; 41] {
    let mut out = [0u8; 41];
    out[0..33].copy_from_slice(&build_repo_mode_prefix(git_dir));
    out[33..41].copy_from_slice(lock_hash);
    out
}

fn build_repo_plan_prefix(git_dir: &Path, lock_hash: &[u8; 8], pkey: &[u8; 16]) -> [u8; 57] {
    let mut out = [0u8; 57];
    out[0..41].copy_from_slice(&build_repo_epoch_prefix(git_dir, lock_hash));
    out[41..57].copy_from_slice(pkey);
    out
}

fn build_repo_key(
    git_dir: &Path,
    lock_hash: &[u8; 8],
    pkey: &[u8; 16],
    variant: &[u8; 4],
) -> [u8; 61] {
    let mut out = [0u8; 61];
    out[0..57].copy_from_slice(&build_repo_plan_prefix(git_dir, lock_hash, pkey));
    out[57..61].copy_from_slice(variant);
    out
}

fn bind_ws_key(work: &Path, sig: &[u8; 16]) -> [u8; 49] {
    let mut out = [0u8; 49];
    out[0] = SCOPE_TEST_BIND_WS;
    out[1..33].copy_from_slice(&root_hash("jato test_bind ws v1", work));
    out[33..49].copy_from_slice(sig);
    out
}

fn bind_repo_key(git_dir: &Path, lock_hash: &[u8; 8], sig: &[u8; 16]) -> [u8; 57] {
    let mut out = [0u8; 57];
    out[0] = SCOPE_TEST_BIND_REPO;
    out[1..33].copy_from_slice(&root_hash("jato test_bind repo v1", git_dir));
    out[33..41].copy_from_slice(lock_hash);
    out[41..57].copy_from_slice(sig);
    out
}

fn workspace_lock_hash(work: &Path, stamps: &crate::stamps::StampCache) -> Option<[u8; 8]> {
    digest_file_fast(&work.join("Cargo.lock"), stamps).map(|d| d[..8].try_into().unwrap())
}

// ---- fast session-independent .rlib digest helper --------------------------

fn rlib_digest_fast(path: &Path, stamps: &crate::stamps::StampCache) -> Option<Digest> {
    if path.extension() != Some(OsStr::new("rlib")) {
        return None;
    }
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let stamp = Stamp::of(&meta);
    let tagged = Stamp {
        dev: stamp.dev | crate::cas::RLIB_STAMP_BIT,
        ..stamp
    };
    if let Some(d) = stamps.get(&tagged) {
        return Some(d);
    }
    if let Some(raw) = stamps.get(&stamp)
        && let Some(d) = stamps.get(&crate::stamps::rlib_by_raw_key(&raw))
    {
        stamps.put(&tagged, d);
        return Some(d);
    }
    if let Ok(Some((d, read))) = scan::digest_rlib(path) {
        let read_tagged = Stamp {
            dev: read.dev | crate::cas::RLIB_STAMP_BIT,
            ..read
        };
        stamps.put(&read_tagged, d);
        if let Some(raw) = stamps.get(&read) {
            stamps.put(&crate::stamps::rlib_by_raw_key(&raw), d);
        }
        return Some(d);
    }
    None
}

fn is_non_exec_artifact(path: &Path) -> bool {
    matches!(
        path.extension().and_then(OsStr::to_str),
        Some("d" | "rlib" | "rmeta" | "so" | "dylib" | "a" | "o" | "dwo" | "pdb" | "lib" | "dll")
    )
}

fn extract_dynamic_linker_paths(args: &[OsString], cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut scan_val = |val: &str| {
        for tok in val.split([',', ' ', '\t']) {
            if let Some(p) = tok.strip_prefix("--dynamic-linker=")
                && !p.is_empty()
            {
                let path = cwd.join(p);
                out.push(fs::canonicalize(&path).unwrap_or(path));
            }
        }
        let parts: Vec<&str> = val.split(',').collect();
        for w in parts.windows(2) {
            if w[0].ends_with("--dynamic-linker") && !w[1].is_empty() {
                let path = cwd.join(w[1]);
                out.push(fs::canonicalize(&path).unwrap_or(path));
            }
        }
    };
    let mut i = 0;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if matches!(s, "-C" | "--codegen")
            && let Some(v) = args.get(i + 1).and_then(|a| a.to_str())
        {
            if let Some(la) = v
                .strip_prefix("link-arg=")
                .or_else(|| v.strip_prefix("link-args="))
            {
                scan_val(la);
            }
            i += 2;
            continue;
        }
        if let Some(rest) = s
            .strip_prefix("-C")
            .or_else(|| s.strip_prefix("--codegen="))
            && let Some(la) = rest
                .strip_prefix("link-arg=")
                .or_else(|| rest.strip_prefix("link-args="))
        {
            scan_val(la);
        }
        i += 1;
    }
    out.sort();
    out.dedup();
    out
}

// ---- recording BuildPlan from observed linked unit compilation -------------

/// Record a linked `BuildPlan` into `index-v3.mdbx` when a workspace `rustc`
/// compilation with `--emit=...link...` succeeds.
pub fn record_from_unit(
    job: &Job,
    store: &Store,
    manifest: &Manifest,
    report: Option<&Report>,
    recipe: &Digest,
) {
    record_from_unit_inner(job, store, manifest, report, recipe, false);
}

/// On a `Scope::Unit` cache hit for a linked workspace crate, refresh its
/// workspace `BuildPlan` only if missing or stale.
pub fn refresh_from_hit(job: &Job, store: &Store, manifest: &Manifest, recipe: &Digest) {
    record_from_unit_inner(job, store, manifest, None, recipe, true);
}

fn enrich_plan_from_existing(plan: &mut BuildPlan, existing: &BuildPlan) {
    if existing.produced_stem != plan.produced_stem
        || existing.primary_artifact_digest != plan.primary_artifact_digest
    {
        return;
    }
    if existing.target_deps.len() > plan.target_deps.len() {
        let mut merged: BTreeMap<PathBuf, TargetDep> = plan
            .target_deps
            .iter()
            .map(|d| (d.rel_path.clone(), d.clone()))
            .collect();
        for dep in &existing.target_deps {
            merged
                .entry(dep.rel_path.clone())
                .or_insert_with(|| dep.clone());
        }
        plan.target_deps = merged.into_values().collect();
    }
    if plan.captured_inc_mark.is_none() && existing.captured_inc_mark.is_some() {
        plan.captured_inc_mark = existing.captured_inc_mark;
        plan.captured_target_dir = existing.captured_target_dir.clone();
    }
}

fn store_build_plan(store: &Store, canon_work: &Path, plan: &BuildPlan) {
    let mut plan = plan.clone();
    let pkey = plan.plan_key_hash();
    let ws_key = build_ws_key(canon_work, &pkey);
    if let Some(git_dir) = crate::ra::git_common_dir(canon_work) {
        let lock_hash = plan.lock_hash();
        let repo_prefix = build_repo_plan_prefix(&git_dir, &lock_hash, &pkey);
        let repo_key = build_repo_key(&git_dir, &lock_hash, &pkey, &plan.repo_variant_hash());
        let existing = store.list_check_plan_entries(&repo_prefix);
        let mut keep_others: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut deletes: Vec<Vec<u8>> = Vec::new();
        for (k, v) in existing {
            if k.as_slice() == repo_key.as_slice() {
                if let Some(prev) = BuildPlan::decode(&v) {
                    enrich_plan_from_existing(&mut plan, &prev);
                }
                continue;
            }
            let ts = BuildPlan::decode(&v).map_or(0, |p| p.recorded_at_secs);
            keep_others.push((ts, k));
        }
        let Some(encoded) = plan.encode() else {
            return;
        };
        if keep_others.len() >= REPO_BUILD_VARIANTS {
            keep_others.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, old_k) in keep_others.into_iter().skip(REPO_BUILD_VARIANTS - 1) {
                deletes.push(old_k);
            }
        }
        let del_refs: Vec<&[u8]> = deletes.iter().map(Vec::as_slice).collect();
        let puts: Vec<(&[u8], &[u8])> = vec![(&ws_key, &encoded), (&repo_key, &encoded)];
        store.put_check_plans_with_deletes(&puts, &del_refs);
    } else if let Some(encoded) = plan.encode() {
        store.put_check_plans(&[(&ws_key, &encoded)]);
    }
}

fn record_from_unit_inner(
    job: &Job,
    store: &Store,
    manifest: &Manifest,
    report: Option<&Report>,
    recipe: &Digest,
    only_if_missing_or_stale: bool,
) {
    if job.scope != Scope::Unit
        || job.tool
        || !job.facts.compiles()
        || !job.facts.emits_link
        || job.facts.reads_stdin
        || job.facts.keeps_real_paths
    {
        return;
    }
    let (Some(work), Some(target), Some(source)) = (
        job.roots.path(roots::WORK),
        job.roots.path(roots::TARGET),
        job.facts.source.as_deref(),
    ) else {
        return;
    };
    let canon_work = fs::canonicalize(work).unwrap_or_else(|_| work.to_path_buf());
    let canon_source = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let Ok(crate_root_rel) = canon_source
        .strip_prefix(&canon_work)
        .or_else(|_| source.strip_prefix(work))
    else {
        return;
    };
    let crate_root_rel = crate_root_rel.to_path_buf();

    let crate_name = job.facts.name.clone();
    if crate_name == "build_script_build"
        || crate_name.starts_with("build_script_")
        || crate_root_rel.file_name() == Some(OsStr::new("build.rs"))
    {
        return;
    }

    let program = resolve_program_path(&job.request.program, &job.request.cwd, &job.request.env);
    if is_clippy_program(&program) {
        return;
    }
    let Some(rustc_stamp) = program_stamp(&program) else {
        return;
    };

    let package_name = job
        .request
        .env
        .get(OsStr::new("CARGO_PKG_NAME"))
        .and_then(|v| v.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| crate_name.clone());

    let package_manifest = job
        .request
        .env
        .get(OsStr::new("CARGO_MANIFEST_PATH"))
        .map(PathBuf::from)
        .or_else(|| {
            job.request
                .env
                .get(OsStr::new("CARGO_MANIFEST_DIR"))
                .map(|d| PathBuf::from(d).join("Cargo.toml"))
        })
        .and_then(|p| {
            let c = fs::canonicalize(&p).unwrap_or(p);
            c.strip_prefix(&canon_work).ok().map(Path::to_path_buf)
        })
        .unwrap_or_else(|| {
            for anc in canon_source.ancestors().skip(1) {
                let cand = anc.join("Cargo.toml");
                if cand.is_file()
                    && let Ok(rel) = cand.strip_prefix(&canon_work)
                {
                    return rel.to_path_buf();
                }
            }
            PathBuf::from("Cargo.toml")
        });

    let mut cleaned_args: Vec<Vec<u8>> = Vec::with_capacity(job.request.args.len());
    let mut externs: Vec<PlanExtern> = Vec::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut extra_filename = String::new();
    let mut emit_arg: Option<String> = None;
    let raw_args = &job.request.args;
    let mut i = 0;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        let s = arg.to_str();
        if s == Some("--emit") {
            if let Some(val) = raw_args.get(i + 1).and_then(|v| v.to_str()) {
                emit_arg = Some(val.to_owned());
            }
            i += 2;
            continue;
        }
        if let Some(val) = s.and_then(|a| a.strip_prefix("--emit=")) {
            emit_arg = Some(val.to_owned());
            i += 1;
            continue;
        }
        if matches!(
            s,
            Some(
                "--out-dir" | "-o" | "--error-format" | "--json" | "--diagnostic-width" | "--color"
            )
        ) {
            i += 2;
            continue;
        }
        if s.is_some_and(|a| {
            a.starts_with("--out-dir=")
                || a.starts_with("--error-format=")
                || a.starts_with("--json=")
                || a.starts_with("--diagnostic-width=")
                || a.starts_with("--color=")
                || a.starts_with("-Cincremental=")
                || a.starts_with("--codegen=incremental=")
        }) {
            i += 1;
            continue;
        }
        if matches!(s, Some("-C" | "--codegen"))
            && let Some(val) = raw_args.get(i + 1).and_then(|v| v.to_str())
        {
            if val.starts_with("incremental=") {
                i += 2;
                continue;
            }
            if let Some(ef) = val.strip_prefix("extra-filename=") {
                extra_filename = ef.to_owned();
            }
            cleaned_args.push(job.roots.mark(arg.as_bytes()).into_owned());
            cleaned_args.push(job.roots.mark(val.as_bytes()).into_owned());
            i += 2;
            continue;
        }
        if let Some(val) = s
            .and_then(|a| {
                a.strip_prefix("-C")
                    .or_else(|| a.strip_prefix("--codegen="))
            })
            .and_then(|v| v.strip_prefix("extra-filename="))
        {
            extra_filename = val.to_owned();
        }
        if s == Some("--crate-type")
            && let Some(val) = raw_args.get(i + 1).and_then(|v| v.to_str())
        {
            crate_types.push(val.to_owned());
            cleaned_args.push(job.roots.mark(arg.as_bytes()).into_owned());
            cleaned_args.push(job.roots.mark(val.as_bytes()).into_owned());
            i += 2;
            continue;
        }
        if let Some(val) = s.and_then(|a| a.strip_prefix("--crate-type=")) {
            crate_types.push(val.to_owned());
        }
        if s == Some("--extern")
            && let Some(val) = raw_args.get(i + 1).and_then(|v| v.to_str())
        {
            if let Some((ename, epath)) = val.split_once('=') {
                let full = job.request.cwd.join(epath);
                let (r, rel) = job.roots.split(&full);
                if r == roots::TARGET {
                    let stem = rel
                        .file_stem()
                        .and_then(OsStr::to_str)
                        .unwrap_or_default()
                        .to_owned();
                    externs.push(PlanExtern {
                        name: ename.to_owned(),
                        target_rel: rel.to_path_buf(),
                        stem,
                    });
                }
            }
            cleaned_args.push(job.roots.mark(arg.as_bytes()).into_owned());
            cleaned_args.push(job.roots.mark(val.as_bytes()).into_owned());
            i += 2;
            continue;
        }
        if let Some(val) = s.and_then(|a| a.strip_prefix("--extern="))
            && let Some((ename, epath)) = val.split_once('=')
        {
            let full = job.request.cwd.join(epath);
            let (r, rel) = job.roots.split(&full);
            if r == roots::TARGET {
                let stem = rel
                    .file_stem()
                    .and_then(OsStr::to_str)
                    .unwrap_or_default()
                    .to_owned();
                externs.push(PlanExtern {
                    name: ename.to_owned(),
                    target_rel: rel.to_path_buf(),
                    stem,
                });
            }
        }
        cleaned_args.push(job.roots.mark(arg.as_bytes()).into_owned());
        i += 1;
    }

    let emit_arg = emit_arg.unwrap_or_else(|| "dep-info,link".to_owned());
    let target_kind = if crate_types.iter().any(|t| t == "proc-macro") {
        "proc-macro"
    } else if job.facts.test_harness {
        "test"
    } else if crate_types.iter().any(|t| t == "bin") || crate_types.is_empty() {
        "bin"
    } else if crate_types.iter().any(|t| {
        matches!(
            t.as_str(),
            "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"
        )
    }) {
        "lib"
    } else {
        "other"
    }
    .to_owned();

    // Locate primary linked output in TARGET (`.rlib`, proc-macro `.so`, or single executable).
    let primary_out = match target_kind.as_str() {
        "lib" => manifest.outputs.iter().find(|o| {
            o.root == roots::TARGET
                && o.path.extension() == Some(OsStr::new("rlib"))
                && o.encoding == crate::manifest::Encoding::Raw
        }),
        "proc-macro" => manifest.outputs.iter().find(|o| {
            o.root == roots::TARGET
                && o.path.extension() == Some(OsStr::new("so"))
                && o.encoding == crate::manifest::Encoding::Raw
        }),
        "test" | "bin" => {
            let exes: Vec<_> = manifest
                .outputs
                .iter()
                .filter(|o| {
                    o.root == roots::TARGET
                        && (o.mode & 0o111) != 0
                        && !is_non_exec_artifact(&o.path)
                        && o.encoding == crate::manifest::Encoding::Raw
                })
                .collect();
            if exes.len() == 1 { Some(exes[0]) } else { None }
        }
        _ => None,
    };
    let Some(primary_out) = primary_out else {
        return;
    };

    let produced_stem = primary_out
        .path
        .file_stem()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_owned();
    if produced_stem.is_empty() {
        return;
    }
    let profile_deps_rel = primary_out
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("debug/deps"));

    let stamps = store.stamps();
    let canon_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let primary_full = canon_target.join(&primary_out.path);
    let primary_rlib_digest = rlib_digest_fast(&primary_full, stamps);

    let rmeta_out = manifest.outputs.iter().find(|o| {
        o.root == roots::TARGET
            && o.path.extension() == Some(OsStr::new("rmeta"))
            && o.encoding == crate::manifest::Encoding::Raw
    });
    let produced_rmeta_rel = rmeta_out.map(|o| o.path.clone());
    let produced_rmeta_digest = rmeta_out.map(|o| o.digest);
    let produced_rmeta_size = rmeta_out.map_or(0, |o| o.size);
    let produced_rmeta_mode = rmeta_out.map_or(0, |o| o.mode);
    let pinned = !manifest.pins.is_empty();

    let cwd_rel = fs::canonicalize(&job.request.cwd)
        .unwrap_or_else(|_| job.request.cwd.clone())
        .strip_prefix(&canon_work)
        .unwrap_or(Path::new(""))
        .to_path_buf();

    let watched_env_keys: HashSet<&[u8]> = manifest.env.iter().map(|(k, _)| k.as_slice()).collect();
    let mut env_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut out_dir_rel: Option<PathBuf> = None;
    for (k, v) in &job.request.env {
        let kb = k.as_bytes();
        if kb == b"OUT_DIR" {
            let p = Path::new(v);
            let (r, rel) = job.roots.split(p);
            if r == roots::TARGET {
                out_dir_rel = Some(rel.to_path_buf());
            } else if watched_env_keys.contains(kb)
                || package_manifest
                    .parent()
                    .is_some_and(|dir| canon_work.join(dir).join("build.rs").is_file())
            {
                // A shell may itself be running under Cargo and pass along an
                // unrelated OUT_DIR. Only Cargo's own script output belongs
                // to this plan; leave actual external outputs to Cargo.
                return;
            }
        }
        let keep = kb == b"PATH"
            || kb == b"LD_LIBRARY_PATH"
            || kb == b"HOME"
            || kb.starts_with(b"CARGO_BIN_EXE_")
            || crate::facts::keyed(kb)
            || watched_env_keys.contains(kb);
        if !keep
            || kb.starts_with(b"JATO_")
            || kb == b"RUSTC_WRAPPER"
            || kb == b"RUSTC_WORKSPACE_WRAPPER"
            || kb == b"LD_PRELOAD"
            || kb == b"CARGO_MAKEFLAGS"
        {
            continue;
        }
        env_pairs.push((kb.to_vec(), job.roots.mark(v.as_bytes()).into_owned()));
    }

    let mut sources_map: BTreeMap<PathBuf, Digest> = BTreeMap::new();
    for inp in &manifest.inputs {
        if inp.root == roots::WORK
            && !inp
                .path
                .components()
                .any(|c| c.as_os_str() == OsStr::new(".git"))
            && let State::File(digest) = inp.state
        {
            sources_map.insert(inp.path.clone(), digest);
        }
    }
    if !sources_map.contains_key(&crate_root_rel)
        && let Ok((digest, _, _)) = scan::digest_file(&canon_source, &[])
    {
        sources_map.insert(crate_root_rel.clone(), digest);
    }
    let sources: Vec<SourceEntry> = sources_map
        .into_iter()
        .map(|(rel_path, digest)| SourceEntry { rel_path, digest })
        .collect();

    // Record every file inside TARGET read by rustc OR its linker (`.rlib`,
    // `.rmeta`, `.so`, `.a`, `.o`, `OUT_DIR` files). Recorded even when not in
    // CAS so live-disk verification works for uncached build-script outputs.
    let mut target_deps_map: BTreeMap<PathBuf, TargetDep> = BTreeMap::new();
    if let Some(report) = report {
        for (path, access) in &report.paths {
            if !access.read {
                continue;
            }
            let (r, rel) = job.roots.split(path);
            if r != roots::TARGET {
                continue;
            }
            if rel
                .components()
                .any(|c| c.as_os_str() == OsStr::new("incremental"))
                || rel.extension() == Some(OsStr::new("d"))
            {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let raw_digest = access
                .stamp
                .and_then(|stamp| {
                    stamps.get(&stamp).or_else(|| {
                        stamps
                            .get_matching(stamp.dev, stamp.ino, |k| {
                                k.same_contents(&stamp) && stamp.ctime >= k.ctime
                            })
                            .map(|(_, d)| d)
                    })
                })
                .or_else(|| digest_file_fast(path, stamps));
            let Some(digest) = raw_digest else {
                continue;
            };
            let rlib_digest = rlib_digest_fast(path, stamps);
            target_deps_map.insert(
                rel.to_path_buf(),
                TargetDep {
                    rel_path: rel.to_path_buf(),
                    digest,
                    rlib_digest,
                    size: meta.len(),
                    mode: meta.mode() & 0o777,
                },
            );
        }
    } else {
        for inp in &manifest.inputs {
            if inp.root != roots::TARGET
                || inp
                    .path
                    .components()
                    .any(|c| c.as_os_str() == OsStr::new("incremental"))
                || inp.path.extension() == Some(OsStr::new("d"))
            {
                continue;
            }
            let State::File(inp_digest) = inp.state else {
                continue;
            };
            let full = canon_target.join(&inp.path);
            let Ok(meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let raw_digest = if full.extension() == Some(OsStr::new("rlib")) {
                digest_file_fast(&full, stamps)
            } else {
                Some(inp_digest)
            };
            let Some(digest) = raw_digest else {
                continue;
            };
            let rlib_digest = rlib_digest_fast(&full, stamps);
            target_deps_map.insert(
                inp.path.clone(),
                TargetDep {
                    rel_path: inp.path.clone(),
                    digest,
                    rlib_digest,
                    size: meta.len(),
                    mode: meta.mode() & 0o777,
                },
            );
        }
    }

    let bs_meta = out_dir_rel
        .as_deref()
        .map(|out_rel| parse_build_script_output(&canon_target, out_rel))
        .unwrap_or_default();
    let mut guard_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        ".cargo/config",
        "rust-toolchain.toml",
        "rust-toolchain",
    ] {
        guard_paths.insert(PathBuf::from(rel));
    }
    guard_paths.insert(package_manifest.clone());

    if let Some(pkg_dir) = package_manifest.parent() {
        let build_rs = if pkg_dir.as_os_str().is_empty() {
            PathBuf::from("build.rs")
        } else {
            pkg_dir.join("build.rs")
        };
        guard_paths.insert(build_rs);
    }
    let mut guard_files = Vec::with_capacity(guard_paths.len());
    for rel in guard_paths {
        let digest = digest_file_fast(&canon_work.join(&rel), stamps);
        guard_files.push(GuardFile {
            check: GuardCheck::Contents,
            rel_path: rel,
            digest,
        });
    }

    let out = out_dir_rel.as_ref().map(|rel| canon_target.join(rel));
    let Some(script_env) = observed_plan_guards(
        &mut guard_files,
        &canon_work,
        out.as_deref(),
        &bs_meta,
        manifest,
        store,
    ) else {
        return;
    };

    let external_guards: Vec<GuardFile> =
        extract_dynamic_linker_paths(&job.request.args, &job.request.cwd)
            .into_iter()
            .map(|abs| GuardFile {
                check: GuardCheck::Contents,
                digest: digest_file_fast(&abs, stamps),
                rel_path: abs,
            })
            .collect();

    let is_cargo_managed_env = |k: &[u8]| -> bool {
        k.starts_with(b"CARGO_")
            || k.starts_with(b"RUSTC")
            || k.starts_with(b"DEP_")
            || bs_meta.rustc_env_keys.contains(k)
            || matches!(
                k,
                b"CARGO"
                    | b"OUT_DIR"
                    | b"TARGET"
                    | b"HOST"
                    | b"PROFILE"
                    | b"OPT_LEVEL"
                    | b"DEBUG"
                    | b"NUM_JOBS"
                    | b"LD_LIBRARY_PATH"
                    | b"PATH"
            )
    };
    let watched_env: Vec<(Vec<u8>, Option<Vec<u8>>)> = manifest
        .env
        .iter()
        .filter(|(k, _)| !is_cargo_managed_env(k))
        .cloned()
        .chain(script_env)
        .collect();

    let captured_inc_mark = capture_unit_inc_mark(job, report, &crate_name);
    let exec_target = if matches!(target_kind.as_str(), "test" | "bin") {
        crate::direct_exec::extract_target_with_rustc_env(
            job,
            manifest,
            &job.roots,
            &bs_meta.rustc_env_keys,
        )
    } else {
        None
    };

    let mut plan = BuildPlan {
        version: BUILD_PLAN_VERSION,
        recorded_at_secs: now_secs(),
        package_name,
        package_manifest,
        crate_name,
        target_kind,
        test_harness: job.facts.test_harness,
        crate_root: crate_root_rel,
        extra_filename,
        produced_stem,
        profile_deps_rel,
        emit_arg,
        primary_artifact_rel: primary_out.path.clone(),
        primary_artifact_digest: Some(primary_out.digest),
        primary_rlib_digest,
        primary_artifact_size: primary_out.size,
        primary_artifact_mode: primary_out.mode,
        produced_rmeta_rel,
        produced_rmeta_digest,
        produced_rmeta_size,
        produced_rmeta_mode,
        pinned,
        program,
        rustc_stamp,
        args: cleaned_args,
        cwd: cwd_rel,
        env: env_pairs,
        out_dir_rel,
        sources,
        externs,
        target_deps: target_deps_map.into_values().collect(),
        guard_files,
        external_guards,
        watched_env,
        captured_target_dir: canon_target.clone(),
        state_recipe: job
            .state_travels()
            .then(|| crate::command::state_recipe(job, recipe)),
        captured_inc_mark,
        exec_target,
    };

    let pkey = plan.plan_key_hash();
    let ws_key = build_ws_key(&canon_work, &pkey);
    let existing_ws = store
        .get_check_plan(&ws_key)
        .and_then(|b| BuildPlan::decode(&b));
    if only_if_missing_or_stale
        && let Some(ref existing) = existing_ws
        && plan
            .recorded_at_secs
            .saturating_sub(existing.recorded_at_secs)
            < 3600
        && existing.primary_artifact_digest == plan.primary_artifact_digest
        && existing.target_deps.len() >= plan.target_deps.len()
        && plan_guards_valid(existing, &canon_work, &canon_target, stamps, false)
    {
        return;
    }
    if report.is_none() {
        if let Some(ref existing) = existing_ws {
            enrich_plan_from_existing(&mut plan, existing);
        }
        if let Some(git_dir) = crate::ra::git_common_dir(&canon_work) {
            let repo_prefix = build_repo_plan_prefix(&git_dir, &plan.lock_hash(), &pkey);
            for blob in store.list_check_plans(&repo_prefix) {
                if let Some(cand) = BuildPlan::decode(&blob) {
                    enrich_plan_from_existing(&mut plan, &cand);
                }
            }
        }
    }
    store_build_plan(store, &canon_work, &plan);
}

// ---- CLI parsing & DirectTestBinding ---------------------------------------

struct DirectTestArgs {
    dev: bool,
    toolchain: Option<String>,
    want_pkg: Option<String>,
    selector: TestSelector,
    profile_dir: String,
    features: Vec<String>,
    all_features: bool,
    no_default_features: bool,
    target_triple: Option<String>,
    target_dir_override: Option<PathBuf>,
    quiet: bool,
    test_filter: Option<OsString>,
    test_extra_args: Vec<OsString>,
}

impl DirectTestArgs {
    fn is_plain_default(&self) -> bool {
        !self.dev
            && self.toolchain.is_none()
            && self.profile_dir == "debug"
            && self.features.is_empty()
            && !self.all_features
            && !self.no_default_features
            && self.target_triple.is_none()
            && !has_build_env_overrides()
    }

    fn binding_sig(&self, resolved_pkg: &str) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key("jato direct_test binding v1");
        let feed = |h: &mut blake3::Hasher, b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        h.update(&[
            u8::from(self.dev),
            u8::from(self.all_features),
            u8::from(self.no_default_features),
        ]);
        feed(&mut h, self.toolchain.as_deref().unwrap_or("").as_bytes());
        feed(&mut h, resolved_pkg.as_bytes());
        match &self.selector {
            TestSelector::Integration(n) => {
                h.update(&[1]);
                feed(&mut h, n.as_bytes());
            }
            TestSelector::Lib => {
                h.update(&[2]);
            }
            TestSelector::Bin(n) => {
                h.update(&[3]);
                feed(&mut h, n.as_bytes());
            }
            TestSelector::Example(n) => {
                h.update(&[4]);
                feed(&mut h, n.as_bytes());
            }
        }
        feed(&mut h, self.profile_dir.as_bytes());
        let mut feats = self.features.clone();
        feats.sort();
        h.update(&(feats.len() as u64).to_le_bytes());
        for f in &feats {
            feed(&mut h, f.as_bytes());
        }
        feed(
            &mut h,
            self.target_triple.as_deref().unwrap_or("").as_bytes(),
        );
        // Hash build-affecting environment overrides so RUSTFLAGS /
        // CARGO_PROFILE_* / CARGO_BUILD_TARGET changes never reuse a binding.
        let mut env_affecting: Vec<(Vec<u8>, Vec<u8>)> = env::vars_os()
            .filter_map(|(k, v)| {
                let kb = k.as_bytes();
                let relevant = matches!(
                    kb,
                    b"RUSTFLAGS"
                        | b"CARGO_ENCODED_RUSTFLAGS"
                        | b"CARGO_BUILD_RUSTFLAGS"
                        | b"CARGO_BUILD_TARGET"
                        | b"RUSTUP_TOOLCHAIN"
                        | b"RUSTC"
                ) || kb.starts_with(b"CARGO_PROFILE_")
                    || (kb.starts_with(b"CARGO_TARGET_") && kb.ends_with(b"_RUSTFLAGS"));
                relevant.then(|| (kb.to_vec(), v.as_bytes().to_vec()))
            })
            .collect();
        env_affecting.sort();
        h.update(&(env_affecting.len() as u64).to_le_bytes());
        for (k, v) in env_affecting {
            feed(&mut h, &k);
            feed(&mut h, &v);
        }
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }
}

fn has_build_env_overrides() -> bool {
    env::vars_os().any(|(k, v)| {
        if v.is_empty() {
            return false;
        }
        let kb = k.as_bytes();
        matches!(
            kb,
            b"RUSTFLAGS"
                | b"CARGO_ENCODED_RUSTFLAGS"
                | b"CARGO_BUILD_RUSTFLAGS"
                | b"CARGO_BUILD_TARGET"
        ) || kb.starts_with(b"CARGO_PROFILE_")
            || (kb.starts_with(b"CARGO_TARGET_") && kb.ends_with(b"_RUSTFLAGS"))
    })
}

fn direct_test_enabled() -> bool {
    !env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        && !env::var_os("JATO_DIRECT_TEST").is_some_and(|v| v == "0")
        && !env::var_os("JATO_DIRECT_EXEC").is_some_and(|v| v == "0")
        && env::var_os("JATO_SESSION").is_none()
}

fn take_opt(args: &[OsString], i: &mut usize, end: usize, flag: &str) -> Option<String> {
    let s = args[*i].to_str()?;
    if s == flag {
        if *i + 1 >= end {
            return None;
        }
        let val = args.get(*i + 1)?.to_str()?.to_owned();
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

fn parse_direct_test_args(args: &[OsString], at: usize, dev: bool) -> Option<DirectTestArgs> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    // Never intercept `--list` enumeration.
    if end < args.len() && args[end + 1..].iter().any(|a| a == "--list") {
        return None;
    }
    let mut toolchain = None;
    let mut quiet = false;
    for arg in &args[..at] {
        let s = arg.to_str()?;
        if s.starts_with('+') {
            if toolchain.replace(s.to_owned()).is_some() {
                return None;
            }
        } else if matches!(s, "-q" | "--quiet") {
            quiet = true;
        } else {
            return None;
        }
    }

    let mut selector: Option<TestSelector> = None;
    let mut want_pkg: Option<String> = None;
    let mut profile_dir = if dev { "dev-fast" } else { "debug" }.to_owned();
    let mut features: Vec<String> = Vec::new();
    let mut all_features = false;
    let mut no_default_features = false;
    let mut target_triple: Option<String> = None;
    let mut target_dir_override: Option<PathBuf> = None;
    let mut test_filter: Option<OsString> = None;

    let mut i = at + 1;
    while i < end {
        let s = args[i].to_str()?;
        if matches!(s, "-q" | "--quiet") {
            quiet = true;
            i += 1;
            continue;
        }
        if matches!(s, "-r" | "--release") {
            profile_dir = "release".to_owned();
            i += 1;
            continue;
        }
        if s == "--lib" {
            if selector.replace(TestSelector::Lib).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--test") {
            if selector.replace(TestSelector::Integration(v)).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--bin") {
            if selector.replace(TestSelector::Bin(v)).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--example") {
            if selector.replace(TestSelector::Example(v)).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) =
            take_opt(args, &mut i, end, "-p").or_else(|| take_opt(args, &mut i, end, "--package"))
        {
            if want_pkg.replace(v).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--profile") {
            profile_dir = match v.as_str() {
                "dev" | "test" => "debug".to_owned(),
                "release" | "bench" => "release".to_owned(),
                other => other.to_owned(),
            };
            continue;
        }
        if let Some(v) =
            take_opt(args, &mut i, end, "-F").or_else(|| take_opt(args, &mut i, end, "--features"))
        {
            for feat in v.split([',', ' ']).filter(|f| !f.is_empty()) {
                features.push(feat.to_owned());
            }
            continue;
        }
        if s == "--all-features" {
            all_features = true;
            i += 1;
            continue;
        }
        if s == "--no-default-features" {
            no_default_features = true;
            i += 1;
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--target") {
            if target_triple.replace(v).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--target-dir") {
            target_dir_override = Some(PathBuf::from(v));
            continue;
        }
        if take_opt(args, &mut i, end, "-j").is_some()
            || take_opt(args, &mut i, end, "--jobs").is_some()
            || take_opt(args, &mut i, end, "--color").is_some()
        {
            continue;
        }
        if matches!(
            s,
            "--no-fail-fast"
                | "--keep-going"
                | "--ignore-rust-version"
                | "--locked"
                | "--offline"
                | "--frozen"
                | "--future-incompat-report"
        ) {
            i += 1;
            continue;
        }
        if !s.starts_with('-') {
            if test_filter.replace(args[i].clone()).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        // Any other flag (`--no-run`, `--doc`, `--workspace`, `--all-targets`,
        // `--config`, `--manifest-path`, `--message-format`, `-Z`, `-C`, ...)
        // defers cleanly to Cargo.
        return None;
    }

    let selector = selector?;
    let test_extra_args = if end < args.len() {
        args[end + 1..].to_vec()
    } else {
        Vec::new()
    };
    Some(DirectTestArgs {
        dev,
        toolchain,
        want_pkg,
        selector,
        profile_dir,
        features,
        all_features,
        no_default_features,
        target_triple,
        target_dir_override,
        quiet,
        test_filter,
        test_extra_args,
    })
}

fn nearest_package_name(cwd: &Path) -> Option<String> {
    let dir = cwd.ancestors().find(|d| d.join("Cargo.toml").is_file())?;
    let text = fs::read_to_string(dir.join("Cargo.toml")).ok()?;
    let mut in_pkg = false;
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if let Some(rest) = line.strip_prefix('[') {
            in_pkg = rest.split(']').next().unwrap_or("").trim() == "package";
            continue;
        }
        if in_pkg
            && let Some((k, v)) = line.split_once('=')
            && k.trim() == "name"
        {
            let v = v.trim();
            if let Some(val) = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn cargo_config_flags(cwd: &Path) -> (bool, bool) {
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")));
    let dirs = cwd.ancestors().map(|d| d.join(".cargo")).chain(home);
    let mut configures_target = false;
    let mut has_env_table = false;
    for dir in dirs {
        for name in ["config.toml", "config"] {
            let Ok(text) = fs::read_to_string(dir.join(name)) else {
                continue;
            };
            if text.contains("target-dir") || text.contains("include") {
                configures_target = true;
            }
            if text.lines().any(|l| l.trim() == "[env]") {
                has_env_table = true;
            }
        }
    }
    (configures_target, has_env_table)
}

fn target_matches_selector(t: &ExecTarget, want_pkg: Option<&str>, sel: &TestSelector) -> bool {
    if t.kind != "test" {
        return false;
    }
    if let Some(pkg) = want_pkg
        && t.pkg_name != pkg
    {
        return false;
    }
    match sel {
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
}

/// Persist a `DirectTestBinding` after `session::ready()` produces a verified
/// single-target `ReadyExec` so future edits with the exact same CLI flags /
/// features / `RUSTFLAGS` take the direct Cargo-free path immediately.
pub fn record_binding_from_ready(args: &[OsString], at: usize, dev: bool, ready: &ReadyExec) {
    if !direct_test_enabled() {
        return;
    }
    let Some(parsed) = parse_direct_test_args(args, at, dev) else {
        return;
    };
    let Some(work) = ready.roots.path(roots::WORK) else {
        return;
    };
    let canon_work = fs::canonicalize(work).unwrap_or_else(|_| work.to_path_buf());
    let cwd = env::current_dir().unwrap_or_else(|_| canon_work.clone());
    let resolved_pkg = parsed
        .want_pkg
        .clone()
        .or_else(|| nearest_package_name(&cwd));
    let matches: Vec<&ExecTarget> = ready
        .targets
        .iter()
        .filter(|t| target_matches_selector(t, resolved_pkg.as_deref(), &parsed.selector))
        .collect();
    if matches.len() != 1 {
        return;
    }
    let target = matches[0];
    let Some(stem) = target
        .exe_rel
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let Ok(store) = Store::open() else {
        return;
    };
    let sig = parsed.binding_sig(&target.pkg_name);
    let binding = DirectTestBinding {
        version: BINDING_VERSION,
        recorded_at_secs: now_secs(),
        target_stem: stem.to_owned(),
        exec_target: target.clone(),
    };
    let Some(encoded) = binding.encode() else {
        return;
    };
    let ws_key = bind_ws_key(&canon_work, &sig);
    if let Some(git_dir) = crate::ra::git_common_dir(&canon_work) {
        let lock_hash = workspace_lock_hash(&canon_work, store.stamps()).unwrap_or([0u8; 8]);
        let repo_key = bind_repo_key(&git_dir, &lock_hash, &sig);
        store.put_check_plans(&[(&ws_key, &encoded), (&repo_key, &encoded)]);
    } else {
        store.put_check_plans(&[(&ws_key, &encoded)]);
    }
}

/// Persist a `DirectTestBinding` directly from Cargo's live runtime invocation
/// inside `tests_cache::run` whenever a single-target `jato test` fallback
/// executes one test binary. This closes `dt_fb_no_binding` even when
/// `session::ready()` returned `Ready(None)` (populated target or after a
/// `Cargo.lock` change) and propagates the repo-wide binding to sibling
/// worktrees immediately.
#[allow(clippy::too_many_arguments)]
pub fn record_binding_from_observed(
    args: &[OsString],
    at: usize,
    dev: bool,
    binary: &Path,
    run_cwd: &Path,
    run_env: &crate::manifest::Env,
    parent_env: &crate::manifest::Env,
    threads_overridden: bool,
) {
    if !direct_test_enabled() {
        return;
    }
    let Some(parsed) = parse_direct_test_args(args, at, dev) else {
        return;
    };
    let cwd = env::current_dir().unwrap_or_else(|_| run_cwd.to_path_buf());
    let Some(workspace_raw) = roots::workspace_above(&cwd) else {
        return;
    };
    let canon_work = fs::canonicalize(&workspace_raw).unwrap_or(workspace_raw);
    let effective_target = if let Some(ref td) = parsed.target_dir_override {
        let abs = if td.is_absolute() {
            td.clone()
        } else {
            cwd.join(td)
        };
        fs::canonicalize(&abs).unwrap_or(abs)
    } else {
        resolve_target_dir(&canon_work)
    };
    let canon_bin = fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    let Ok(exe_rel) = canon_bin
        .strip_prefix(&effective_target)
        .or_else(|_| binary.strip_prefix(&effective_target))
    else {
        return;
    };
    let exe_rel = exe_rel.to_path_buf();
    let Some(stem) = exe_rel
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let manifest_dir = run_env
        .get(OsStr::new("CARGO_MANIFEST_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| run_cwd.to_path_buf());
    let canon_manifest = fs::canonicalize(&manifest_dir).unwrap_or_else(|_| manifest_dir.clone());
    let Ok(manifest_dir_rel) = canon_manifest
        .strip_prefix(&canon_work)
        .or_else(|_| manifest_dir.strip_prefix(&canon_work))
    else {
        return;
    };
    let manifest_dir_rel = manifest_dir_rel.to_path_buf();
    let Some(pkg_name) = run_env
        .get(OsStr::new("CARGO_PKG_NAME"))
        .and_then(|v| v.to_str())
        .map(str::to_owned)
        .or_else(|| parsed.want_pkg.clone())
        .or_else(|| nearest_package_name(&cwd))
    else {
        return;
    };

    let reloc_roots = Roots {
        work: Root::new(&canon_work),
        target: Root::target(&effective_target),
    };
    let mut extra_env = Vec::new();
    for (k, v) in run_env {
        let kb = k.as_bytes();
        if kb == b"LD_LIBRARY_PATH"
            || kb == b"CARGO"
            || kb.starts_with(b"JATO_")
            || (threads_overridden && kb == b"RUST_TEST_THREADS")
        {
            continue;
        }
        if crate::direct_exec::rustc_only_env(kb) && kb != b"CARGO_TARGET_TMPDIR" {
            continue;
        }
        let is_cargo_meta =
            crate::direct_exec::cargo_runtime_env(kb) || kb == b"CARGO_TARGET_TMPDIR";
        let differs_from_parent = parent_env.get(k) != Some(v);
        if is_cargo_meta || differs_from_parent {
            let marked = reloc_roots.mark(v.as_bytes()).into_owned();
            extra_env.push((kb.to_vec(), marked));
        }
    }
    extra_env.sort_by(|a, b| a.0.cmp(&b.0));

    let parent_ld: Vec<PathBuf> = parent_env
        .get(OsStr::new("LD_LIBRARY_PATH"))
        .map(|ld| {
            env::split_paths(ld)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let mut seen_dirs = HashSet::new();
    let mut lib_dirs = Vec::new();
    if let Some(ld) = run_env.get(OsStr::new("LD_LIBRARY_PATH")) {
        let run_ld: Vec<PathBuf> = env::split_paths(ld)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        // Strip only the exact inherited suffix Cargo appended so any
        // `<sysroot>/lib/rustlib/<host>/lib` directory Cargo prepended stays
        // ahead of inherited `LD_LIBRARY_PATH` entries.
        let prefix = run_ld.strip_suffix(parent_ld.as_slice()).unwrap_or(&run_ld);
        for dir in prefix {
            let marked = reloc_roots.mark(dir.as_os_str().as_bytes()).into_owned();
            if seen_dirs.insert(marked.clone()) {
                lib_dirs.push(marked);
            }
        }
    }

    let target_name = match &parsed.selector {
        TestSelector::Integration(n) | TestSelector::Bin(n) | TestSelector::Example(n) => n.clone(),
        TestSelector::Lib => pkg_name.clone(),
    };
    let crate_name = stem
        .rsplit_once('-')
        .map(|(prefix, _)| prefix.to_owned())
        .unwrap_or_else(|| target_name.replace('-', "_"));
    let cargo_exe = run_env
        .get(OsStr::new("CARGO"))
        .map(|v| v.as_bytes().to_vec());

    let Ok(store) = Store::open() else {
        return;
    };
    let sig = parsed.binding_sig(&pkg_name);
    let binding = DirectTestBinding {
        version: BINDING_VERSION,
        recorded_at_secs: now_secs(),
        target_stem: stem.to_owned(),
        exec_target: ExecTarget {
            kind: "test".to_owned(),
            target_name,
            crate_name,
            pkg_name,
            exe_rel,
            source_rel: None,
            manifest_dir_rel,
            test_label: None,
            cargo_exe,
            extra_env,
            lib_dirs,
        },
    };
    let Some(encoded) = binding.encode() else {
        return;
    };
    let ws_key = bind_ws_key(&canon_work, &sig);
    if let Some(git_dir) = crate::ra::git_common_dir(&canon_work) {
        let lock_hash = workspace_lock_hash(&canon_work, store.stamps()).unwrap_or([0u8; 8]);
        let repo_key = bind_repo_key(&git_dir, &lock_hash, &sig);
        store.put_check_plans(&[(&ws_key, &encoded), (&repo_key, &encoded)]);
    } else {
        store.put_check_plans(&[(&ws_key, &encoded)]);
    }
}

// ---- guard validation & loading --------------------------------------------

fn plan_guards_valid(
    plan: &BuildPlan,
    workspace_root: &Path,
    _effective_target: &Path,
    stamps: &crate::stamps::StampCache,
    relocated: bool,
) -> bool {
    if program_stamp(&plan.program) != Some(plan.rustc_stamp) {
        return false;
    }
    for guard in &plan.guard_files {
        let Ok(cur) = guard.current(&workspace_root.join(&guard.rel_path), stamps) else {
            return false;
        };
        if cur != guard.digest {
            if relocated
                && guard.check == GuardCheck::Contents
                && guard.rel_path == Path::new("Cargo.lock")
                && guard.digest.is_some()
                && cur.is_none()
            {
                continue;
            }
            return false;
        }
    }
    for guard in &plan.external_guards {
        if digest_file_fast(&guard.rel_path, stamps) != guard.digest {
            return false;
        }
    }
    crate::diag::watched_env_valid(&plan.watched_env)
}

fn plan_sources_changed_cached(
    plan: &BuildPlan,
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
    cache: &mut HashMap<PathBuf, Option<Digest>>,
) -> bool {
    for src in &plan.sources {
        let cur = *cache
            .entry(src.rel_path.clone())
            .or_insert_with(|| digest_file_fast(&workspace_root.join(&src.rel_path), stamps));
        if cur != Some(src.digest) {
            return true;
        }
    }
    false
}

struct LoadedBuildPlan {
    plan: BuildPlan,
    relocated: bool,
    guards_valid: bool,
    live_artifact_matches: bool,
    sources_match: bool,
}

fn load_workspace_build_plans(
    store: &Store,
    workspace_root: &Path,
    effective_target: &Path,
) -> Vec<LoadedBuildPlan> {
    let now = now_secs();
    let stamps = store.stamps();
    let mut candidates: Vec<(bool, BuildPlan)> = Vec::new();
    for blob in store.list_check_plans(&build_ws_prefix(workspace_root)) {
        if let Some(plan) = BuildPlan::decode(&blob)
            && now.saturating_sub(plan.recorded_at_secs) <= PLAN_MAX_AGE_SECS
            && workspace_root.join(&plan.crate_root).is_file()
            && workspace_root.join(&plan.package_manifest).is_file()
        {
            candidates.push((false, plan));
        }
    }
    if let Some(git_dir) = crate::ra::git_common_dir(workspace_root) {
        let blobs = if let Some(lock_hash) = workspace_lock_hash(workspace_root, stamps) {
            store.list_check_plans(&build_repo_epoch_prefix(&git_dir, &lock_hash))
        } else {
            store.list_check_plans(&build_repo_mode_prefix(&git_dir))
        };
        for blob in blobs {
            if let Some(plan) = BuildPlan::decode(&blob)
                && now.saturating_sub(plan.recorded_at_secs) <= PLAN_MAX_AGE_SECS
                && workspace_root.join(&plan.crate_root).is_file()
                && workspace_root.join(&plan.package_manifest).is_file()
            {
                candidates.push((true, plan));
            }
        }
    }
    let mut live_src_cache: HashMap<PathBuf, Option<Digest>> = HashMap::new();
    let mut best: HashMap<([u8; 16], String), LoadedBuildPlan> = HashMap::new();
    for (relocated, plan) in candidates {
        let guards_valid =
            plan_guards_valid(&plan, workspace_root, effective_target, stamps, relocated);
        let live_path = effective_target.join(&plan.primary_artifact_rel);
        let usable_here =
            !plan.pinned || (!relocated && effective_target == plan.captured_target_dir);
        let primary_matches = usable_here
            && (plan
                .primary_artifact_digest
                .is_some_and(|exp| digest_file_fast(&live_path, stamps) == Some(exp))
                || plan
                    .primary_rlib_digest
                    .is_some_and(|exp| rlib_digest_fast(&live_path, stamps) == Some(exp)));
        let rmeta_matches = match (&plan.produced_rmeta_rel, plan.produced_rmeta_digest) {
            (Some(rr), Some(rd)) => {
                digest_file_fast(&effective_target.join(rr), stamps) == Some(rd)
            }
            _ => true,
        };
        let live_artifact_matches = guards_valid && primary_matches && rmeta_matches;
        let sources_match = guards_valid
            && !plan_sources_changed_cached(&plan, workspace_root, stamps, &mut live_src_cache);
        let key = (plan.target_id_hash(), plan.produced_stem.clone());
        let rank = (
            guards_valid,
            live_artifact_matches,
            sources_match,
            !relocated,
            plan.target_deps.len(),
            plan.recorded_at_secs,
        );
        match best.get(&key) {
            Some(prev)
                if (
                    prev.guards_valid,
                    prev.live_artifact_matches,
                    prev.sources_match,
                    !prev.relocated,
                    prev.plan.target_deps.len(),
                    prev.plan.recorded_at_secs,
                ) >= rank => {}
            _ => {
                best.insert(
                    key,
                    LoadedBuildPlan {
                        plan,
                        relocated,
                        guards_valid,
                        live_artifact_matches,
                        sources_match,
                    },
                );
            }
        }
    }
    best.into_values().collect()
}

// ---- isolated per-worktree overlay & shared unit cache ---------------------

struct DirectTestOverlay {
    dir: PathBuf,
    _lock: Option<OfdLock>,
    ephemeral: bool,
}

fn overlay_dir_name(workspace: &Path) -> String {
    let mut h = blake3::Hasher::new_derive_key("jato direct_test overlay v1");
    h.update(workspace.as_os_str().as_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

fn overlay_max_age_secs() -> u64 {
    env::var("JATO_DIRECT_TEST_MAX_AGE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(OVERLAY_DEFAULT_MAX_AGE_SECS)
}

const DIRECT_TEST_OVERLAY_INC_MAX_BYTES: u64 = 4 << 30;
const DIRECT_TEST_OVERLAY_CACHE_MAX_BYTES: u64 = 512 << 20;

impl DirectTestOverlay {
    fn acquire(cache_dir: &Path, workspace: &Path) -> Result<Self> {
        let root = cache_dir.join("direct-test");
        fs::create_dir_all(&root)?;
        let name = overlay_dir_name(workspace);
        let offset = key_offset("jato direct_test overlay lock v1", name.as_bytes());
        if let Ok(Some(lock)) = OfdLock::try_lock(cache_dir, "direct-test-overlay", offset) {
            let dir = root.join(&name);
            fs::create_dir_all(dir.join("deps"))?;
            fs::create_dir_all(dir.join("inc"))?;
            fs::create_dir_all(dir.join("cache"))?;
            let _ = fs::write(dir.join(".last-used"), b"");
            sweep_direct_test_overlay(&dir, SystemTime::now());
            prune_direct_test_overlays(cache_dir, &root, Some(&name));
            return Ok(Self {
                dir,
                _lock: Some(lock),
                ephemeral: false,
            });
        }
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let id = SERIAL.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!("tmp-{}-{id}", std::process::id()));
        fs::create_dir_all(dir.join("deps"))?;
        fs::create_dir_all(dir.join("inc"))?;
        fs::create_dir_all(dir.join("cache"))?;
        Ok(Self {
            dir,
            _lock: None,
            ephemeral: true,
        })
    }
}

impl Drop for DirectTestOverlay {
    fn drop(&mut self) {
        if self.ephemeral {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// Auto-prune `<cache>/direct-test/*` overlays and `<cache>/direct-test/shared/`
/// LRU unit artifacts, never touching locked overlays.
pub fn prune_direct_test_overlays(cache_dir: &Path, root: &Path, skip_name: Option<&str>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    let max_age = Duration::from_secs(overlay_max_age_secs());
    let mut persistent: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if skip_name == Some(name_str) || name_str == "shared" {
            continue;
        }
        if let Some(rest) = name_str.strip_prefix("tmp-") {
            let dead = rest
                .split('-')
                .next()
                .and_then(|p| p.parse::<u32>().ok())
                .is_some_and(|pid| !crate::sweep::pid_alive(pid));
            if dead {
                let _ = fs::remove_dir_all(&path);
            }
            continue;
        }
        let mtime = fs::metadata(path.join(".last-used"))
            .or_else(|_| fs::metadata(&path))
            .and_then(|m| m.modified())
            .unwrap_or(now);
        persistent.push((mtime, name_str.to_owned(), path));
    }
    persistent.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (idx, (mtime, name, path)) in persistent.into_iter().enumerate() {
        let over_cap = idx >= OVERLAY_MAX_DIRS;
        let aged_out = now.duration_since(mtime).unwrap_or_default() >= max_age;
        if !over_cap && !aged_out {
            if crate::sweep::overlay_sweep_due(&path, crate::sweep::sweep_interval(), now) {
                let offset = key_offset("jato direct_test overlay lock v1", name.as_bytes());
                if let Ok(Some(_lock)) = OfdLock::try_lock(cache_dir, "direct-test-overlay", offset)
                {
                    sweep_direct_test_overlay(&path, now);
                }
            }
            continue;
        }
        let offset = key_offset("jato direct_test overlay lock v1", name.as_bytes());
        if let Ok(Some(_lock)) = OfdLock::try_lock(cache_dir, "direct-test-overlay", offset) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    prune_shared_units(&root.join("shared"), now, max_age);
}

fn sweep_direct_test_overlay(dir: &Path, now: SystemTime) {
    let interval = crate::sweep::sweep_interval();
    if !crate::sweep::overlay_sweep_due(dir, interval, now) {
        return;
    }
    let grace = crate::sweep::incremental_grace();
    let max_age = crate::sweep::incremental_max_age();
    let keep = usize::from(crate::sweep::keep_incremental() > 0);
    if keep > 0 || max_age.is_some() {
        let _ = crate::sweep::sweep_incremental_dir_at(
            &dir.join("inc"),
            keep,
            grace,
            max_age,
            Some(DIRECT_TEST_OVERLAY_INC_MAX_BYTES),
            now,
        );
        let _ = crate::sweep::sweep_overlay_cache_at(
            &dir.join("cache"),
            keep.max(1),
            grace,
            max_age,
            DIRECT_TEST_OVERLAY_CACHE_MAX_BYTES,
            now,
        );
    }
    crate::sweep::mark_overlay_swept(dir);
}

fn prune_shared_units(shared_root: &Path, now: SystemTime, max_age: Duration) {
    let Ok(shards) = fs::read_dir(shared_root) else {
        return;
    };
    let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for shard in shards.flatten() {
        let sp = shard.path();
        if !sp.is_dir() {
            continue;
        }
        let Ok(dirs) = fs::read_dir(&sp) else {
            continue;
        };
        for d in dirs.flatten() {
            let dp = d.path();
            if !dp.is_dir() {
                continue;
            }
            let meta_path = dp.join("unit.meta");
            let mtime = fs::metadata(&meta_path)
                .or_else(|_| fs::metadata(&dp))
                .and_then(|m| m.modified())
                .unwrap_or(now);
            let mut bytes = 0u64;
            if let Ok(files) = fs::read_dir(&dp) {
                for f in files.flatten() {
                    if let Ok(m) = fs::symlink_metadata(f.path())
                        && m.is_file()
                    {
                        bytes = bytes.saturating_add(m.len());
                    }
                }
            }
            entries.push((mtime, bytes, dp));
        }
    }
    entries.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut total_bytes = 0u64;
    for (idx, (mtime, bytes, dp)) in entries.into_iter().enumerate() {
        total_bytes = total_bytes.saturating_add(bytes);
        if idx >= SHARED_MAX_ENTRIES
            || total_bytes > SHARED_MAX_BYTES
            || now.duration_since(mtime).unwrap_or_default() >= max_age
        {
            let _ = fs::remove_dir_all(&dp);
        }
    }
}

// ---- linked incremental state seeding --------------------------------------

struct BuildIncIdentity {
    dir_name: String,
    header: Vec<u8>,
    mark: [u8; 8],
}

fn decode_inc_identity(bytes: &[u8]) -> Option<BuildIncIdentity> {
    if bytes.len() < 4 {
        return None;
    }
    let dlen = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let rest = bytes.get(2..)?;
    let dir_name = std::str::from_utf8(rest.get(..dlen)?).ok()?.to_owned();
    let rest = rest.get(dlen..)?;
    if rest.len() < 2 {
        return None;
    }
    let hlen = u16::from_le_bytes([rest[0], rest[1]]) as usize;
    let rest = rest.get(2..)?;
    if rest.len() != hlen + 8 || hlen < 7 || rest.get(..4) != Some(b"RSIC") {
        return None;
    }
    Some(BuildIncIdentity {
        dir_name,
        header: rest[..hlen].to_vec(),
        mark: rest[hlen..].try_into().ok()?,
    })
}

fn encode_inc_identity(id: &BuildIncIdentity) -> Option<Vec<u8>> {
    let dbytes = id.dir_name.as_bytes();
    if dbytes.len() > u16::MAX as usize || id.header.len() > u16::MAX as usize {
        return None;
    }
    let mut buf = Vec::with_capacity(4 + dbytes.len() + id.header.len() + 8);
    buf.extend_from_slice(&(dbytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(dbytes);
    buf.extend_from_slice(&(id.header.len() as u16).to_le_bytes());
    buf.extend_from_slice(&id.header);
    buf.extend_from_slice(&id.mark);
    Some(buf)
}

fn probe_source(plan: &BuildPlan) -> &'static str {
    if !plan.test_harness && plan.target_kind == "bin" {
        "fn main() {}\n"
    } else {
        ""
    }
}

#[allow(clippy::too_many_arguments)]
fn build_probe_args(
    plan: &BuildPlan,
    reloc_roots: &Roots,
    workspace_root: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    has_out_dir_materialized: bool,
    probe_src: &Path,
    extra_link_args: Option<&[OsString; 2]>,
) -> Option<Vec<OsString>> {
    let mut argv: Vec<OsString> = Vec::with_capacity(plan.args.len() + 12);
    for (path, alias) in [
        (workspace_root, "/proc/self/cwd"),
        (effective_target, "/proc/self/cwd/target"),
    ] {
        let mut map = OsString::from("--remap-path-prefix=");
        map.push(path);
        map.push("=");
        map.push(alias);
        argv.push(map);
    }
    if has_out_dir_materialized {
        let mut map = OsString::from("--remap-path-prefix=");
        map.push(overlay_target);
        map.push("=/proc/self/cwd/target");
        argv.push(map);
    }
    let abs_crate_root = workspace_root.join(&plan.crate_root);
    let mut replaced_src = false;
    let mut i = 0;
    while i < plan.args.len() {
        let raw_arg = &plan.args[i];
        let s = std::str::from_utf8(raw_arg).ok();
        if matches!(s, Some("--extern" | "-L" | "-l")) {
            i += 2;
            continue;
        }
        if raw_arg.starts_with(b"--extern=")
            || raw_arg.starts_with(b"-L")
            || raw_arg.starts_with(b"-l")
        {
            i += 1;
            continue;
        }
        let takes_val = matches!(
            s,
            Some(
                "--crate-name"
                    | "--crate-type"
                    | "--edition"
                    | "--cfg"
                    | "--check-cfg"
                    | "--cap-lints"
                    | "-C"
                    | "--codegen"
                    | "-W"
                    | "-A"
                    | "-D"
                    | "-F"
                    | "--allow"
                    | "--warn"
                    | "--deny"
                    | "--forbid"
                    | "--remap-path-prefix"
                    | "--target"
                    | "--sysroot"
                    | "--crate-attr"
                    | "-Z"
            )
        );
        if takes_val {
            let unm = reloc_roots
                .unmark(raw_arg)
                .map(|c| c.into_owned())
                .unwrap_or_else(|| raw_arg.clone());
            argv.push(OsString::from_vec(unm));
            if let Some(val) = plan.args.get(i + 1) {
                let unm_v = reloc_roots
                    .unmark(val)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|| val.clone());
                argv.push(OsString::from_vec(unm_v));
            }
            i += 2;
            continue;
        }
        let unm = reloc_roots
            .unmark(raw_arg)
            .map(|c| c.into_owned())
            .unwrap_or_else(|| raw_arg.clone());
        if !replaced_src && !unm.starts_with(b"-") {
            let p = Path::new(OsStr::from_bytes(&unm));
            if p == plan.crate_root || p == abs_crate_root || p.ends_with(&plan.crate_root) {
                argv.push(probe_src.as_os_str().to_owned());
                replaced_src = true;
                i += 1;
                continue;
            }
        }
        argv.push(OsString::from_vec(unm));
        i += 1;
    }
    if !replaced_src {
        return None;
    }
    if let Some(extra) = extra_link_args {
        argv.push(extra[0].clone());
        argv.push(extra[1].clone());
    }
    argv.push(OsString::from(format!("--emit={}", plan.emit_arg)));
    Some(argv)
}

#[allow(clippy::too_many_arguments)]
fn direct_inc_identity(
    store: &Store,
    plan: &BuildPlan,
    reloc_roots: &Roots,
    overlay_roots: &Roots,
    workspace_root: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    has_out_dir_materialized: bool,
    extra_link_args: Option<&[OsString; 2]>,
) -> Option<BuildIncIdentity> {
    let dummy_src = Path::new("/jato/direct-test-probe.rs");
    let key_argv = build_probe_args(
        plan,
        reloc_roots,
        workspace_root,
        effective_target,
        overlay_target,
        has_out_dir_materialized,
        dummy_src,
        extra_link_args,
    )?;
    let mut h = blake3::Hasher::new_derive_key("jato direct_test inc mark v1");
    let feed = |h: &mut blake3::Hasher, b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    feed(&mut h, plan.program.as_os_str().as_bytes());
    for word in plan.rustc_stamp {
        h.update(&word.to_le_bytes());
    }
    feed(&mut h, workspace_root.as_os_str().as_bytes());
    feed(&mut h, plan.cwd.as_os_str().as_bytes());
    for arg in &key_argv {
        feed(&mut h, arg.as_os_str().as_bytes());
    }
    let cache_key = format!("dtest-{}", &h.finalize().to_hex().as_str()[..24]);
    if let Some((_, bytes)) = store.get_aux(crate::index::AUX_KIND_MARK, cache_key.as_bytes())
        && let Some(id) = decode_inc_identity(&bytes)
    {
        return Some(id);
    }

    let scratch_dir = tempfile::Builder::new()
        .prefix("jato-dtest-mark-")
        .tempdir_in(&store.dir)
        .ok()?;
    let scratch = scratch_dir.path();
    let probe_src = scratch.join("probe.rs");
    fs::write(&probe_src, probe_source(plan)).ok()?;
    let base_argv = build_probe_args(
        plan,
        reloc_roots,
        workspace_root,
        effective_target,
        overlay_target,
        has_out_dir_materialized,
        &probe_src,
        extra_link_args,
    )?;
    let run_cwd = if plan.cwd.as_os_str().is_empty() {
        workspace_root.to_path_buf()
    } else {
        workspace_root.join(&plan.cwd)
    };

    let mut running = Vec::with_capacity(2);
    for other in [false, true] {
        let dir = scratch.join(if other { "other" } else { "same" });
        let out = dir.join("out");
        let state = dir.join("state");
        fs::create_dir_all(&out).ok()?;
        fs::create_dir_all(&state).ok()?;
        let mut cmd = Command::new(&plan.program);
        cmd.env_clear();
        for (k, v) in &plan.env {
            let roots_for_val = if k == b"OUT_DIR" && has_out_dir_materialized {
                overlay_roots
            } else {
                reloc_roots
            };
            let unm = roots_for_val
                .unmark(v)
                .map(|c| c.into_owned())
                .unwrap_or_else(|| v.clone());
            cmd.env(OsStr::from_bytes(k), OsStr::from_bytes(&unm));
        }
        cmd.args(&base_argv);
        if other {
            cmd.arg("--remap-path-prefix=/nonexistent/jato/probe=/nowhere");
        }
        cmd.arg("--out-dir")
            .arg(&out)
            .arg("-C")
            .arg(format!("incremental={}", state.display()))
            .current_dir(&run_cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd.spawn().ok()?;
        running.push((child, state));
    }

    let mut parsed = Vec::with_capacity(2);
    for (mut child, state) in running {
        if !child.wait().is_ok_and(|st| st.success()) {
            return None;
        }
        let mut dirs = fs::read_dir(&state)
            .ok()?
            .flatten()
            .filter(|e| e.path().is_dir());
        let entry = dirs.next()?;
        if dirs.next().is_some() {
            return None;
        }
        let dir_name = entry.file_name().to_str()?.to_owned();
        let (_, _, sess) = newest_completed_session(&entry.path())?;
        let mut start = vec![0u8; 7 + 255 + 8];
        let n = File::open(sess.join("dep-graph.bin"))
            .ok()?
            .read(&mut start)
            .ok()?;
        start.truncate(n);
        parsed.push((dir_name, start));
    }
    if parsed.len() != 2 || parsed[0].0 != parsed[1].0 {
        return None;
    }
    let (header, mark) = crate::command::state_header(&parsed[0].1)?;
    let (other_header, other_mark) = crate::command::state_header(&parsed[1].1)?;
    if header != other_header || mark == other_mark {
        return None;
    }
    let id = BuildIncIdentity {
        dir_name: parsed[0].0.clone(),
        header: header.to_vec(),
        mark: mark.try_into().ok()?,
    };
    if let Some(encoded) = encode_inc_identity(&id) {
        store.put_aux(crate::index::AUX_KIND_MARK, cache_key.as_bytes(), &encoded);
    }
    Some(id)
}

fn adopt_dep_graph_mark(
    dg_path: &Path,
    id: &BuildIncIdentity,
    captured_mark: Option<[u8; 8]>,
    allow_any_same_header: bool,
) -> bool {
    use std::os::unix::fs::FileExt;
    let Ok(meta) = fs::symlink_metadata(dg_path) else {
        return false;
    };
    if !meta.is_file() || meta.nlink() != 1 {
        return false;
    }
    let hlen = id.header.len();
    let mut start = vec![0u8; hlen + 8];
    let Ok(f) = File::open(dg_path) else {
        return false;
    };
    if f.read_exact_at(&mut start, 0).is_err() || start[..hlen] != id.header[..] {
        return false;
    }
    let cur_mark = &start[hlen..hlen + 8];
    if cur_mark == id.mark {
        return true;
    }
    if !allow_any_same_header && captured_mark.is_none_or(|exp| cur_mark != exp) {
        return false;
    }
    drop(f);
    let _ = fs::set_permissions(dg_path, fs::Permissions::from_mode(0o600));
    let Ok(wf) = fs::OpenOptions::new().read(true).write(true).open(dg_path) else {
        return false;
    };
    wf.write_all_at(&id.mark, hlen as u64).is_ok()
}

fn dir_files_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| fs::symlink_metadata(e.path()).ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn stage_full_inc_session_from_dir(
    src_sess: &Path,
    sname: &OsStr,
    dst_crate_dir: &Path,
    id: &BuildIncIdentity,
    captured_mark: Option<[u8; 8]>,
    clones: bool,
) -> bool {
    if !clones && dir_files_bytes(src_sess) > INC_COPY_CAP_BYTES {
        return false;
    }
    if fs::create_dir_all(dst_crate_dir).is_err() {
        return false;
    }
    let Ok(tmp) = tempfile::Builder::new()
        .prefix(".jato-dinc-")
        .tempdir_in(dst_crate_dir)
    else {
        return false;
    };
    let tmp_path = tmp.keep();
    let Ok(files) = fs::read_dir(src_sess) else {
        let _ = fs::remove_dir_all(&tmp_path);
        return false;
    };
    let mut copied_dg = false;
    for f in files.flatten() {
        let fname = f.file_name();
        let src_file = f.path();
        if !fs::symlink_metadata(&src_file).is_ok_and(|m| m.is_file()) {
            continue;
        }
        if crate::cas::clone_or_copy_file(&src_file, &tmp_path.join(&fname)).is_err() {
            let _ = fs::remove_dir_all(&tmp_path);
            return false;
        }
        if fname == OsStr::new("dep-graph.bin") {
            copied_dg = true;
        }
    }
    if !copied_dg
        || !adopt_dep_graph_mark(&tmp_path.join("dep-graph.bin"), id, captured_mark, false)
    {
        let _ = fs::remove_dir_all(&tmp_path);
        return false;
    }
    finalize_staged_inc_session(dst_crate_dir, &tmp_path, sname)
}

fn stage_full_inc_session_from_cas(
    store: &Store,
    state_recipe: &Digest,
    roots: &Roots,
    dst_crate_dir: &Path,
    id: &BuildIncIdentity,
    clones: bool,
) -> bool {
    for (_, manifest) in crate::incremental::candidates(store, state_recipe, roots, None).records {
        let mut sname: Option<OsString> = None;
        let mut files: Vec<(&crate::manifest::Output, OsString)> = Vec::new();
        let mut total_bytes = 0u64;
        let mut matches_dir = true;
        for file in &manifest.saved {
            let (Some(fname), Some(sess_dir)) = (file.path.file_name(), file.path.parent()) else {
                matches_dir = false;
                break;
            };
            let (Some(crate_dir), Some(sn)) = (sess_dir.parent(), sess_dir.file_name()) else {
                matches_dir = false;
                break;
            };
            if crate_dir.file_name() != Some(OsStr::new(&id.dir_name))
                || !sn
                    .to_str()
                    .is_some_and(|s| s.starts_with("s-") && !s.ends_with("-working"))
            {
                matches_dir = false;
                break;
            }
            if let Some(ref prev) = sname {
                if prev != sn {
                    matches_dir = false;
                    break;
                }
            } else {
                sname = Some(sn.to_os_string());
            }
            total_bytes = total_bytes.saturating_add(file.size);
            files.push((file, fname.to_os_string()));
        }
        let Some(sname) = sname else {
            continue;
        };
        if !matches_dir || files.is_empty() || (!clones && total_bytes > INC_COPY_CAP_BYTES) {
            continue;
        }
        if fs::create_dir_all(dst_crate_dir).is_err() {
            return false;
        }
        let Ok(tmp) = tempfile::Builder::new()
            .prefix(".jato-dcas-")
            .tempdir_in(dst_crate_dir)
        else {
            return false;
        };
        let tmp_path = tmp.keep();
        let mut ok = true;
        let mut has_dg = false;
        for (file, fname) in &files {
            if fname == OsStr::new("dep-graph.bin") {
                has_dg = true;
            }
            if !store
                .materialize_raw_object(&file.digest, file.size, 0o600, &tmp_path.join(fname))
                .unwrap_or(false)
            {
                ok = false;
                break;
            }
        }
        if !ok || !has_dg || !adopt_dep_graph_mark(&tmp_path.join("dep-graph.bin"), id, None, true)
        {
            let _ = fs::remove_dir_all(&tmp_path);
            continue;
        }
        if finalize_staged_inc_session(dst_crate_dir, &tmp_path, &sname) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn seed_inc_for_crate(
    store: &Store,
    overlay_inc: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    workspace_root: &Path,
    reloc_roots: &Roots,
    overlay_roots: &Roots,
    plan: &BuildPlan,
    has_out_dir_materialized: bool,
    clones: bool,
    extra_link_args: Option<&[OsString; 2]>,
) -> Option<String> {
    let id = direct_inc_identity(
        store,
        plan,
        reloc_roots,
        overlay_roots,
        workspace_root,
        effective_target,
        overlay_target,
        has_out_dir_materialized,
        extra_link_args,
    )?;
    let dst_crate_dir = overlay_inc.join(&id.dir_name);
    let existing = newest_completed_session(&dst_crate_dir);

    // 1. Prefer the local worktree's Cargo incremental session whenever newer
    //    than `overlay/inc/`, authenticating its RSIC header + option mark.
    let profile_dir = profile_dir_of(&plan.profile_deps_rel);
    let local_src = effective_target
        .join(&profile_dir)
        .join("incremental")
        .join(&id.dir_name);
    if let Some((src_mtime, sname, src_sess)) = newest_completed_session(&local_src) {
        let newer = existing
            .as_ref()
            .is_none_or(|(ex_mtime, _, _)| src_mtime > *ex_mtime);
        if newer
            && stage_full_inc_session_from_dir(
                &src_sess,
                &sname,
                &dst_crate_dir,
                &id,
                plan.captured_inc_mark,
                clones,
            )
        {
            return Some(id.dir_name);
        }
    }

    // 2. If `overlay/inc/` already has a completed session, keep it warm.
    if existing.is_some() {
        return Some(id.dir_name);
    }

    // 3. For libraries (never linked executables), seed from CAS saved state
    //    so a fresh sibling worktree starts incremental immediately!
    if plan.target_kind == "lib"
        && !plan.test_harness
        && let Some(ref state_recipe) = plan.state_recipe
    {
        let _ = stage_full_inc_session_from_cas(
            store,
            state_recipe,
            reloc_roots,
            &dst_crate_dir,
            &id,
            clones,
        );
    }
    Some(id.dir_name)
}

// ---- content-addressed unit fingerprint & shared cache ---------------------

#[allow(clippy::too_many_arguments)]
fn build_unit_fingerprint(
    plan: &BuildPlan,
    workspace_root: &Path,
    effective_target: &Path,
    stamps: &crate::stamps::StampCache,
    produced_digests: &HashMap<String, Digest>,
    verified_live_ws_deps: &HashMap<PathBuf, Digest>,
    materialized_digests: &HashMap<PathBuf, Digest>,
    rebuilt_stems: &HashSet<&str>,
    has_out_dir_materialized: bool,
    bin_env_overrides: &[(Vec<u8>, PathBuf, Digest)],
) -> Option<Digest> {
    let mut h = blake3::Hasher::new_derive_key("jato direct_test unit fp v1");
    let feed = |h: &mut blake3::Hasher, b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    h.update(&UNIT_CACHE_VERSION.to_le_bytes());
    feed(&mut h, plan.program.as_os_str().as_bytes());
    for word in plan.rustc_stamp {
        h.update(&word.to_le_bytes());
    }
    h.update(&[
        u8::from(plan.test_harness),
        u8::from(has_out_dir_materialized),
        u8::from(plan.pinned),
    ]);
    if plan.pinned {
        feed(&mut h, workspace_root.as_os_str().as_bytes());
        feed(&mut h, effective_target.as_os_str().as_bytes());
    }
    feed(&mut h, plan.package_name.as_bytes());
    feed(&mut h, plan.crate_name.as_bytes());
    feed(&mut h, plan.target_kind.as_bytes());
    feed(&mut h, plan.produced_stem.as_bytes());
    feed(&mut h, plan.emit_arg.as_bytes());
    feed(&mut h, plan.cwd.as_os_str().as_bytes());

    // Hash normalized compiler args (ignoring --extern paths which are hashed by content below).
    let mut a = 0;
    while a < plan.args.len() {
        let arg = plan.args[a].as_slice();
        if arg == b"--extern" {
            if let Some(val) = plan.args.get(a + 1) {
                let name = val.split(|&b| b == b'=').next().unwrap_or(val);
                feed(&mut h, b"--extern");
                feed(&mut h, name);
            }
            a += 2;
            continue;
        }
        if let Some(rest) = arg.strip_prefix(b"--extern=") {
            let name = rest.split(|&b| b == b'=').next().unwrap_or(rest);
            feed(&mut h, b"--extern=");
            feed(&mut h, name);
            a += 1;
            continue;
        }
        feed(&mut h, arg);
        a += 1;
    }

    let mut env_sorted: Vec<(&[u8], &[u8])> = plan
        .env
        .iter()
        .filter(|(k, _)| {
            !matches!(k.as_slice(), b"PATH" | b"HOME" | b"LD_LIBRARY_PATH")
                && !bin_env_overrides.iter().any(|(ok, _, _)| ok == k)
        })
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    env_sorted.sort_unstable();
    h.update(&(env_sorted.len() as u64).to_le_bytes());
    for (k, v) in env_sorted {
        feed(&mut h, k);
        feed(&mut h, v);
    }
    h.update(&(bin_env_overrides.len() as u64).to_le_bytes());
    for (k, p, d) in bin_env_overrides {
        feed(&mut h, k);
        feed(&mut h, p.as_os_str().as_bytes());
        h.update(d);
    }

    // Hash all current workspace source files known to `plan`.
    h.update(&(plan.sources.len() as u64).to_le_bytes());
    for src in &plan.sources {
        let d = digest_file_fast(&workspace_root.join(&src.rel_path), stamps)?;
        feed(&mut h, src.rel_path.as_os_str().as_bytes());
        h.update(&d);
    }

    // Hash every extern by its live/rebuilt content digest.
    h.update(&(plan.externs.len() as u64).to_le_bytes());
    for ext in &plan.externs {
        feed(&mut h, ext.name.as_bytes());
        feed(&mut h, ext.stem.as_bytes());
        let d = if rebuilt_stems.contains(ext.stem.as_str()) {
            *produced_digests.get(&ext.stem)?
        } else if let Some(&d) = verified_live_ws_deps.get(&ext.target_rel) {
            d
        } else if let Some(&d) = materialized_digests.get(&ext.target_rel) {
            d
        } else {
            let live = effective_target.join(&ext.target_rel);
            rlib_digest_fast(&live, stamps).or_else(|| digest_file_fast(&live, stamps))?
        };
        h.update(&d);
    }

    // Hash every target_dep by its current content digest.
    h.update(&(plan.target_deps.len() as u64).to_le_bytes());
    for dep in &plan.target_deps {
        feed(&mut h, dep.rel_path.as_os_str().as_bytes());
        let stem = dep.rel_path.file_stem().and_then(OsStr::to_str);
        let d = if let Some(st) = stem
            && rebuilt_stems.contains(st)
        {
            *produced_digests.get(st)?
        } else if let Some(&d) = verified_live_ws_deps.get(&dep.rel_path) {
            d
        } else if let Some(&d) = materialized_digests.get(&dep.rel_path) {
            d
        } else {
            dep.rlib_digest.unwrap_or(dep.digest)
        };
        h.update(&d);
    }

    for g in &plan.guard_files {
        h.update(&[g.check as u8]);
        feed(&mut h, g.rel_path.as_os_str().as_bytes());
        match g.digest {
            Some(d) => {
                h.update(&[1]);
                h.update(&d);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    for g in &plan.external_guards {
        feed(&mut h, g.rel_path.as_os_str().as_bytes());
        match g.digest {
            Some(d) => {
                h.update(&[1]);
                h.update(&d);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    for (k, v) in &plan.watched_env {
        feed(&mut h, k);
        match v {
            Some(val) => {
                h.update(&[1]);
                feed(&mut h, val);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    Some(*h.finalize().as_bytes())
}

fn fp_hex(fp: &Digest) -> String {
    let mut s = String::with_capacity(64);
    for b in fp {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

struct ReusedUnit {
    primary_path: PathBuf,
    rmeta_path: Option<PathBuf>,
    content_digest: Digest,
    stderr: Vec<u8>,
}

fn try_reuse_cached_unit(
    unit_dir: &Path,
    expected_fp: Digest,
    dest_dir: &Path,
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
) -> Option<ReusedUnit> {
    let meta_bytes = fs::read(unit_dir.join("unit.meta")).ok()?;
    let meta: CachedBuildUnitMeta = serde_json::from_slice(&meta_bytes).ok()?;
    if meta.version != UNIT_CACHE_VERSION || meta.fingerprint != expected_fp {
        return None;
    }
    // Verify every `.d` depfile workspace input (including newly added modules!).
    for (rel, exp_d) in &meta.dep_inputs {
        if digest_file_fast(&workspace_root.join(rel), stamps) != Some(*exp_d) {
            return None;
        }
    }
    let src_primary = unit_dir.join(&meta.primary_filename);
    if digest_file_fast(&src_primary, stamps) != Some(meta.primary_digest) {
        return None;
    }
    let src_rmeta = if let (Some(rname), Some(rd)) = (&meta.rmeta_filename, meta.rmeta_digest) {
        let p = unit_dir.join(rname);
        if digest_file_fast(&p, stamps) != Some(rd) {
            return None;
        }
        Some((rname.as_str(), p))
    } else {
        None
    };

    fs::create_dir_all(dest_dir).ok()?;
    let dst_primary = dest_dir.join(&meta.primary_filename);
    if dst_primary.exists() {
        let _ = fs::remove_file(&dst_primary);
    }
    crate::cas::clone_or_copy_file(&src_primary, &dst_primary).ok()?;
    let _ = fs::set_permissions(&dst_primary, fs::Permissions::from_mode(meta.primary_mode));

    let dst_rmeta = if let Some((rname, src_r)) = src_rmeta {
        let dst_r = dest_dir.join(rname);
        if dst_r.exists() {
            let _ = fs::remove_file(&dst_r);
        }
        crate::cas::clone_or_copy_file(&src_r, &dst_r).ok()?;
        Some(dst_r)
    } else {
        None
    };

    // Touch unit.meta mtime for LRU pruning.
    let _ = fs::File::options()
        .write(true)
        .open(unit_dir.join("unit.meta"))
        .and_then(|f| f.set_modified(SystemTime::now()));

    Some(ReusedUnit {
        primary_path: dst_primary,
        rmeta_path: dst_rmeta,
        content_digest: meta.primary_rlib_digest.unwrap_or(meta.primary_digest),
        stderr: meta.stderr,
    })
}

#[allow(clippy::too_many_arguments)]
fn save_cached_unit(
    unit_dir: &Path,
    fp: Digest,
    primary_path: &Path,
    rmeta_path: Option<&Path>,
    depfile: &Path,
    stderr: &[u8],
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
) -> Option<Digest> {
    let primary_name = primary_path.file_name()?.to_str()?.to_owned();
    let primary_meta = fs::symlink_metadata(primary_path).ok()?;
    let primary_mode = primary_meta.mode() & 0o777;
    let primary_digest = digest_file_fast(primary_path, stamps)?;
    let primary_rlib_digest = rlib_digest_fast(primary_path, stamps);

    let (rmeta_filename, rmeta_digest) = if let Some(rp) = rmeta_path
        && rp.is_file()
        && let Some(rname) = rp.file_name().and_then(OsStr::to_str)
        && let Some(rd) = digest_file_fast(rp, stamps)
    {
        (Some(rname.to_owned()), Some(rd))
    } else {
        (None, None)
    };

    let mut covered = HashSet::new();
    parse_depfile_sources(depfile, workspace_root, &mut covered);
    let mut dep_inputs: Vec<(PathBuf, Digest)> = Vec::new();
    for abs in covered {
        if let Ok(rel) = abs.strip_prefix(workspace_root)
            && let Some(d) = digest_file_fast(&abs, stamps)
        {
            dep_inputs.push((rel.to_path_buf(), d));
        }
    }
    dep_inputs.sort();
    dep_inputs.dedup();

    let parent = unit_dir.parent()?;
    fs::create_dir_all(parent).ok()?;
    let tmp = tempfile::Builder::new()
        .prefix(".jato-unit-")
        .tempdir_in(parent)
        .ok()?;
    let tmp_path = tmp.path();
    crate::cas::clone_or_copy_file(primary_path, &tmp_path.join(&primary_name)).ok()?;
    let _ = fs::set_permissions(
        tmp_path.join(&primary_name),
        fs::Permissions::from_mode(primary_mode),
    );
    if let (Some(rname), Some(rp)) = (&rmeta_filename, rmeta_path) {
        crate::cas::clone_or_copy_file(rp, &tmp_path.join(rname)).ok()?;
    }
    let meta = CachedBuildUnitMeta {
        version: UNIT_CACHE_VERSION,
        fingerprint: fp,
        primary_filename: primary_name,
        primary_digest,
        primary_rlib_digest,
        primary_mode,
        rmeta_filename,
        rmeta_digest,
        dep_inputs,
        stderr: stderr.to_vec(),
    };
    let meta_json = serde_json::to_vec(&meta).ok()?;
    write_atomic_bytes(&tmp_path.join("unit.meta"), &meta_json).ok()?;

    let tmp_kept = tmp.keep();
    if unit_dir.exists() {
        let _ = fs::remove_dir_all(unit_dir);
    }
    if fs::rename(&tmp_kept, unit_dir).is_err() {
        let _ = fs::remove_dir_all(&tmp_kept);
    }
    Some(primary_rlib_digest.unwrap_or(primary_digest))
}

// ---- rustc invocation helpers ----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildRustcFallback {
    None,
    Incremental,
    ExternOrLinker,
}

fn is_unverified_workspace_dep(
    rel_path: &Path,
    by_stem: &HashMap<String, usize>,
    is_workspace_crate: &mut impl FnMut(&str) -> bool,
) -> bool {
    artifact_crate_name(rel_path)
        .is_some_and(|(stem, cname)| by_stem.contains_key(stem) || is_workspace_crate(cname))
}

fn classify_rustc_failure(stderr: &[u8]) -> BuildRustcFallback {
    let text = String::from_utf8_lossy(stderr);
    if text.contains("missing optimized MIR")
        || text.contains("incremental compilation error")
        || text.contains("could not find file for work product")
    {
        BuildRustcFallback::Incremental
    } else if text.contains("error[E0463]")
        || text.contains("error[E0514]")
        || text.contains("error[E0460]")
        || text.contains("error[E0462]")
        || text.contains("error[E0464]")
        || text.contains("error[E0523]")
        || text.contains("can't find crate")
        || text.contains("required to be available in rlib format")
        || text.contains("found possibly newer version")
        || text.contains("cannot find -l")
        || (text.contains("couldn't read") && text.contains("/out/"))
    {
        BuildRustcFallback::ExternOrLinker
    } else {
        BuildRustcFallback::None
    }
}

fn is_pure_library(plan: &BuildPlan) -> bool {
    if plan.test_harness || plan.target_kind != "lib" {
        return false;
    }
    let mut saw_crate_type = false;
    let mut i = 0;
    while i < plan.args.len() {
        let arg = plan.args[i].as_slice();
        let val = if arg == b"--crate-type" {
            i += 1;
            plan.args.get(i).map(Vec::as_slice)
        } else {
            arg.strip_prefix(b"--crate-type=")
        };
        if let Some(v) = val {
            let Ok(s) = std::str::from_utf8(v) else {
                return false;
            };
            for part in s.split(',') {
                saw_crate_type = true;
                if part != "lib" && part != "rlib" {
                    return false;
                }
            }
        }
        i += 1;
    }
    saw_crate_type
}

fn can_emit_pipelined_rmeta(plan: &BuildPlan) -> bool {
    if !is_pure_library(plan) || plan.produced_rmeta_rel.is_none() {
        return false;
    }
    let has_meta = plan.emit_arg.split(',').any(|e| e == "metadata");
    let has_link = plan.emit_arg.split(',').any(|e| e == "link");
    if !has_meta || !has_link {
        return false;
    }
    !plan.args.iter().any(|a| {
        a == b"--error-format"
            || a.starts_with(b"--error-format=")
            || a == b"--json"
            || a.starts_with(b"--json=")
            || a == b"--color"
            || a.starts_with(b"--color=")
    })
}

#[derive(Debug, PartialEq, Eq)]
enum RustcJsonLine {
    MetadataArtifact(PathBuf),
    RenderedDiagnostic(String),
    Ignore,
    Raw(String),
}

fn parse_rustc_json_line(line: &str) -> RustcJsonLine {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if !trimmed.starts_with('{') {
        return RustcJsonLine::Raw(trimmed.to_owned());
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return RustcJsonLine::Raw(trimmed.to_owned());
    };
    match val.get("$message_type").and_then(|v| v.as_str()) {
        Some("artifact") => {
            if val.get("emit").and_then(|v| v.as_str()) == Some("metadata")
                && let Some(path) = val
                    .get("artifact")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            {
                RustcJsonLine::MetadataArtifact(PathBuf::from(path))
            } else {
                RustcJsonLine::Ignore
            }
        }
        Some("diagnostic") => match val.get("rendered").and_then(|v| v.as_str()) {
            Some(rendered) => RustcJsonLine::RenderedDiagnostic(rendered.to_owned()),
            None => RustcJsonLine::Ignore,
        },
        Some("future_incompat") => RustcJsonLine::Ignore,
        _ => RustcJsonLine::Raw(trimmed.to_owned()),
    }
}

fn publish_pipelined_rmeta(rmeta_src: &Path, meta_dir: &Path) -> Option<PathBuf> {
    if rmeta_src.extension() != Some(OsStr::new("rmeta")) || !rmeta_src.is_file() {
        return None;
    }
    let name = rmeta_src.file_name()?;
    fs::create_dir_all(meta_dir).ok()?;
    let dst = meta_dir.join(name);
    if dst.is_file() {
        // Already published immutably for this run; never unlink while a
        // pipelined downstream `rustc` may be opening it.
        return Some(dst);
    }
    if fs::hard_link(rmeta_src, &dst).is_ok() {
        return Some(dst);
    }
    let tmp = meta_dir.join(format!(".tmp-{}.rmeta", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::copy(rmeta_src, &tmp).ok()?;
    if fs::rename(&tmp, &dst).is_err() {
        let _ = fs::remove_file(&tmp);
        return dst.is_file().then_some(dst);
    }
    Some(dst)
}

fn rewrite_build_extern_arg(
    val_bytes: &[u8],
    reloc_roots: &Roots,
    produced_artifacts: &HashMap<String, (PathBuf, Option<PathBuf>)>,
    pipelined_rmeta: Option<&HashMap<String, PathBuf>>,
    materialized_rel: &HashSet<PathBuf>,
    overlay_target: &Path,
    effective_target: &Path,
) -> Vec<u8> {
    let unm = reloc_roots
        .unmark(val_bytes)
        .map(|c| c.into_owned())
        .unwrap_or_else(|| val_bytes.to_vec());
    let Ok(s) = std::str::from_utf8(&unm) else {
        return unm;
    };
    let Some((name, path_str)) = s.split_once('=') else {
        return unm;
    };
    let p = Path::new(path_str);
    if let Some(stem) = p.file_stem().and_then(OsStr::to_str) {
        if let Some((primary, rmeta)) = produced_artifacts.get(stem) {
            let chosen = if p.extension() == Some(OsStr::new("rmeta")) {
                rmeta.as_ref().unwrap_or(primary)
            } else {
                primary
            };
            return format!("{name}={}", chosen.display()).into_bytes();
        }
        if let Some(meta_path) = pipelined_rmeta.and_then(|m| m.get(stem)) {
            return format!("{name}={}", meta_path.display()).into_bytes();
        }
    }
    if let Ok(rel) = p.strip_prefix(effective_target)
        && materialized_rel.contains(rel)
    {
        return format!("{name}={}", overlay_target.join(rel).display()).into_bytes();
    }
    unm
}

fn capture_rustc(mut cmd: Command, cwd: &Path) -> Result<(i32, bool, Vec<u8>)> {
    let mut stderr = tempfile::tempfile()?;
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?);
    let status = cmd.status().context("starting direct rustc")?;
    stderr.rewind()?;
    let mut err_bytes = Vec::new();
    stderr.read_to_end(&mut err_bytes)?;
    Ok((
        crate::command::exit_code(status),
        status.success(),
        err_bytes,
    ))
}

fn capture_rustc_pipelined(
    mut cmd: Command,
    cwd: &Path,
    mut on_metadata: impl FnMut(&Path),
) -> Result<(i32, bool, Vec<u8>)> {
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("starting pipelined direct rustc")?;
    let mut err_bytes = Vec::new();
    let mut notified = false;
    if let Some(stderr) = child.stderr.take() {
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = reader.read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&buf);
            match parse_rustc_json_line(&line) {
                RustcJsonLine::MetadataArtifact(art) => {
                    if !notified {
                        let resolved = if art.is_absolute() {
                            art
                        } else {
                            cwd.join(art)
                        };
                        if resolved.is_file() {
                            notified = true;
                            on_metadata(&resolved);
                        }
                    }
                }
                RustcJsonLine::RenderedDiagnostic(rendered) => {
                    err_bytes.extend_from_slice(rendered.as_bytes());
                    if !rendered.is_empty() && !rendered.ends_with('\n') {
                        err_bytes.push(b'\n');
                    }
                }
                RustcJsonLine::Ignore => {}
                RustcJsonLine::Raw(raw) => {
                    err_bytes.extend_from_slice(raw.as_bytes());
                    err_bytes.push(b'\n');
                }
            }
        }
    }
    let status = child.wait().context("waiting for pipelined direct rustc")?;
    Ok((
        crate::command::exit_code(status),
        status.success(),
        err_bytes,
    ))
}

fn plan_matches_selector(plan: &BuildPlan, want_pkg: Option<&str>, sel: &TestSelector) -> bool {
    if !plan.test_harness && plan.target_kind != "test" {
        return false;
    }
    if let Some(pkg) = want_pkg
        && plan.package_name != pkg
    {
        return false;
    }
    let rel_in_pkg = plan
        .crate_root
        .strip_prefix(plan.package_dir())
        .unwrap_or(&plan.crate_root);
    match sel {
        TestSelector::Integration(name) => {
            let norm = name.replace('-', "_");
            let under_tests = rel_in_pkg.starts_with("tests");
            under_tests
                && (plan.crate_name == norm
                    || plan
                        .exec_target
                        .as_ref()
                        .is_some_and(|e| e.target_name == *name))
        }
        TestSelector::Lib => rel_in_pkg == Path::new("src/lib.rs"),
        TestSelector::Bin(name) => {
            let norm = name.replace('-', "_");
            rel_in_pkg.starts_with("src")
                && rel_in_pkg != Path::new("src/lib.rs")
                && (plan.crate_name == norm
                    || plan
                        .exec_target
                        .as_ref()
                        .is_some_and(|e| e.target_name == *name))
        }
        TestSelector::Example(name) => {
            let norm = name.replace('-', "_");
            rel_in_pkg.starts_with("examples")
                && (plan.crate_name == norm
                    || plan
                        .exec_target
                        .as_ref()
                        .is_some_and(|e| e.target_name == *name))
        }
    }
}

fn is_target_bin_exe_val(v: &[u8], reloc_roots: &Roots, effective_target: &Path) -> bool {
    reloc_roots
        .unmark(v)
        .is_some_and(|u| Path::new(OsStr::from_bytes(&u)).starts_with(effective_target))
}

fn plan_feature_cfgs(plan: &BuildPlan) -> BTreeSet<Vec<u8>> {
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < plan.args.len() {
        let a = plan.args[i].as_slice();
        if a == b"--cfg" {
            if let Some(v) = plan.args.get(i + 1)
                && v.starts_with(b"feature=")
            {
                out.insert(v.clone());
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix(b"--cfg=")
            && v.starts_with(b"feature=")
        {
            out.insert(v.to_vec());
        }
        i += 1;
    }
    out
}

fn fallback_log(store: &mut Store, counter: &str, reason: &str) {
    store.count("direct_test_cargo", 1);
    store.count(counter, 1);
    store.settle();
    log(
        "direct-test",
        format_args!("fallback to Cargo ({counter}): {reason}"),
    );
}

// ---- main entry point ------------------------------------------------------

/// Attempt direct Cargo-free single-target `jato test` using recorded
/// `BuildPlan`s and `DirectTestBinding`s.
///
/// Returns `Ok(Some(exit_code))` when handled completely (either a clean
/// instant run, an incremental direct build + run, or a direct compiler error).
/// Returns `Ok(None)` on any structural change, ambiguity, missing plan/CAS
/// object, or unsupported flag so the caller falls back transparently to Cargo.
pub fn try_run_direct_test(args: &[OsString], at: usize, dev: bool) -> Result<Option<i32>> {
    if !direct_test_enabled() || !crate::observe::available() {
        return Ok(None);
    }
    let Some(parsed) = parse_direct_test_args(args, at, dev) else {
        return Ok(None);
    };
    let cwd = env::current_dir()?;
    if crate::tests_cache::has_custom_runner_for_args(args, &cwd) {
        return Ok(None);
    }
    let (configures_target, config_has_env) = cargo_config_flags(&cwd);
    if configures_target
        && parsed.target_dir_override.is_none()
        && env::var_os("CARGO_TARGET_DIR").is_none()
    {
        return Ok(None);
    }
    let Some(workspace_raw) = roots::workspace_above(&cwd) else {
        return Ok(None);
    };
    let workspace_root = fs::canonicalize(&workspace_raw).unwrap_or(workspace_raw);
    let effective_target = if let Some(ref td) = parsed.target_dir_override {
        let abs = if td.is_absolute() {
            td.clone()
        } else {
            cwd.join(td)
        };
        fs::canonicalize(&abs).unwrap_or(abs)
    } else {
        resolve_target_dir(&workspace_root)
    };
    let Ok(mut store) = Store::open() else {
        return Ok(None);
    };
    let loaded = load_workspace_build_plans(&store, &workspace_root, &effective_target);
    if loaded.is_empty() {
        return Ok(None);
    }

    let resolved_pkg = parsed
        .want_pkg
        .clone()
        .or_else(|| nearest_package_name(&cwd));
    let stamps = store.stamps().clone();
    let git_dir = crate::ra::git_common_dir(&workspace_root);
    let lock_hash = workspace_lock_hash(&workspace_root, &stamps).unwrap_or([0u8; 8]);

    // 1. Resolve target BuildPlan + ExecTarget (via DirectTestBinding first,
    //    or unambiguous default-flavor BuildPlan match when plain defaults).
    let binding = resolved_pkg.as_deref().and_then(|pkg| {
        let sig = parsed.binding_sig(pkg);
        let now = now_secs();
        store
            .get_check_plan(&bind_ws_key(&workspace_root, &sig))
            .and_then(|b| DirectTestBinding::decode(&b))
            .filter(|b| now.saturating_sub(b.recorded_at_secs) <= PLAN_MAX_AGE_SECS)
            .or_else(|| {
                git_dir.as_deref().and_then(|gd| {
                    store
                        .get_check_plan(&bind_repo_key(gd, &lock_hash, &sig))
                        .and_then(|b| DirectTestBinding::decode(&b))
                        .filter(|b| now.saturating_sub(b.recorded_at_secs) <= PLAN_MAX_AGE_SECS)
                })
            })
    });

    let (target_idx, exec_target) = if let Some(ref bind) = binding {
        let stem_matches: Vec<(usize, bool)> = loaded
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.plan.produced_stem == bind.target_stem
                    && profile_dir_of(&l.plan.profile_deps_rel) == Path::new(&parsed.profile_dir)
            })
            .map(|(i, l)| (i, l.guards_valid))
            .collect();
        let matched: Vec<usize> = stem_matches
            .iter()
            .filter(|(_, valid)| *valid)
            .map(|(i, _)| *i)
            .collect();
        if matched.len() != 1 {
            if matched.is_empty() && !stem_matches.is_empty() {
                fallback_log(
                    &mut store,
                    "dt_fb_guard",
                    "binding BuildPlan guard file changed",
                );
            } else {
                fallback_log(
                    &mut store,
                    "dt_fb_no_plan",
                    "binding stem missing or ambiguous BuildPlan",
                );
            }
            return Ok(None);
        }
        (matched[0], bind.exec_target.clone())
    } else {
        if !parsed.is_plain_default() || config_has_env {
            fallback_log(
                &mut store,
                "dt_fb_no_binding",
                "non-default test flavor requires Cargo binding first",
            );
            return Ok(None);
        }
        let sel_matches: Vec<(usize, bool)> = loaded
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                profile_dir_of(&l.plan.profile_deps_rel) == Path::new(&parsed.profile_dir)
                    && plan_matches_selector(&l.plan, resolved_pkg.as_deref(), &parsed.selector)
            })
            .map(|(i, l)| (i, l.guards_valid))
            .collect();
        let matched: Vec<usize> = sel_matches
            .iter()
            .filter(|(_, valid)| *valid)
            .map(|(i, _)| *i)
            .collect();
        if matched.len() != 1 {
            if matched.is_empty() && !sel_matches.is_empty() {
                fallback_log(
                    &mut store,
                    "dt_fb_guard",
                    "test BuildPlan guard file changed",
                );
            } else {
                fallback_log(&mut store, "dt_fb_no_plan", "no unambiguous test BuildPlan");
            }
            return Ok(None);
        }
        let idx = matched[0];
        let Some(et) = loaded[idx].plan.exec_target.clone() else {
            fallback_log(
                &mut store,
                "dt_fb_no_plan",
                "test BuildPlan lacks runtime ExecTarget",
            );
            return Ok(None);
        };
        (idx, et)
    };

    let plans: Vec<BuildPlan> = loaded.iter().map(|l| l.plan.clone()).collect();
    let guards_ok: Vec<bool> = loaded.iter().map(|l| l.guards_valid).collect();
    let reloc_roots = Roots {
        work: Root::new(&workspace_root),
        target: Root::target(&effective_target),
    };

    // 2. Index library & proc-macro BuildPlans by `produced_stem`, and resolve
    //    any `CARGO_BIN_EXE_*` binary targets referenced by this test target!
    let mut by_stem: HashMap<String, usize> = HashMap::new();
    let mut bin_plans_by_pkg_name: HashMap<(String, String), Vec<usize>> = HashMap::new();
    let mut workspace_crates: HashSet<String> = HashSet::new();
    for (idx, item) in loaded.iter().enumerate() {
        let p = &item.plan;
        workspace_crates.insert(p.crate_name.clone());
        workspace_crates.insert(p.package_name.replace('-', "_"));
        if !p.test_harness && matches!(p.target_kind.as_str(), "lib" | "proc-macro") {
            let rank = (
                item.guards_valid,
                item.live_artifact_matches,
                item.sources_match,
                !item.relocated,
                p.target_deps.len(),
                p.recorded_at_secs,
            );
            match by_stem.get(&p.produced_stem).copied() {
                Some(prev)
                    if (
                        loaded[prev].guards_valid,
                        loaded[prev].live_artifact_matches,
                        loaded[prev].sources_match,
                        !loaded[prev].relocated,
                        loaded[prev].plan.target_deps.len(),
                        loaded[prev].plan.recorded_at_secs,
                    ) >= rank => {}
                _ => {
                    by_stem.insert(p.produced_stem.clone(), idx);
                }
            }
        }
        if !p.test_harness
            && p.target_kind == "bin"
            && item.guards_valid
            && profile_dir_of(&p.profile_deps_rel) == Path::new(&parsed.profile_dir)
        {
            let bname = p
                .exec_target
                .as_ref()
                .map(|e| e.target_name.clone())
                .unwrap_or_else(|| p.crate_name.clone());
            bin_plans_by_pkg_name
                .entry((p.package_name.clone(), bname))
                .or_default()
                .push(idx);
        }
    }

    let mut selected: BTreeSet<usize> = BTreeSet::new();
    selected.insert(target_idx);
    // Map `CARGO_BIN_EXE_<name>` env keys pointing inside `effective_target`
    // to their binary BuildPlan index (ignore unrelated outer inherited vars
    // such as `CARGO_BIN_EXE_jato` from an enclosing `cargo test` runner).
    let mut bin_exe_deps: Vec<(Vec<u8>, Vec<u8>, usize)> = Vec::new();
    let mut seen_bin_env: HashSet<Vec<u8>> = HashSet::new();
    for (k, v) in exec_target
        .extra_env
        .iter()
        .chain(plans[target_idx].env.iter())
    {
        if let Some(bin_raw) = k.strip_prefix(b"CARGO_BIN_EXE_")
            && is_target_bin_exe_val(v, &reloc_roots, &effective_target)
            && seen_bin_env.insert(k.clone())
        {
            let Ok(bin_name) = std::str::from_utf8(bin_raw) else {
                fallback_log(&mut store, "dt_fb_other", "non-UTF8 CARGO_BIN_EXE var");
                return Ok(None);
            };
            let cands = bin_plans_by_pkg_name
                .get(&(plans[target_idx].package_name.clone(), bin_name.to_owned()))
                .or_else(|| {
                    bin_plans_by_pkg_name.get(&(
                        plans[target_idx].package_name.clone(),
                        bin_name.replace('-', "_"),
                    ))
                });
            let target_feats = plan_feature_cfgs(&plans[target_idx]);
            let chosen = cands.and_then(|c| {
                if c.len() == 1 {
                    return Some(c[0]);
                }
                let by_feat: Vec<usize> = c
                    .iter()
                    .copied()
                    .filter(|&i| plan_feature_cfgs(&plans[i]) == target_feats)
                    .collect();
                if by_feat.len() == 1 {
                    return Some(by_feat[0]);
                }
                let live_d = reloc_roots
                    .unmark(v)
                    .and_then(|u| digest_file_fast(Path::new(OsStr::from_bytes(&u)), &stamps));
                if let Some(ld) = live_d {
                    let by_live: Vec<usize> = c
                        .iter()
                        .copied()
                        .filter(|&i| plans[i].primary_artifact_digest == Some(ld))
                        .collect();
                    if by_live.len() == 1 {
                        return Some(by_live[0]);
                    }
                }
                None
            });
            let Some(bidx) = chosen else {
                fallback_log(
                    &mut store,
                    "dt_fb_upstream_plan",
                    "missing BuildPlan for CARGO_BIN_EXE dependency",
                );
                return Ok(None);
            };
            selected.insert(bidx);
            bin_exe_deps.push((k.clone(), v.clone(), bidx));
        }
    }

    // 3. Walk transitive workspace DAG closure across `--extern`, `target_deps`,
    //    and `CARGO_BIN_EXE_*` binary dependencies (compile-time `env!()`).
    let mut member_crates: Option<HashSet<String>> = None;
    let mut is_workspace_crate = |name: &str| -> bool {
        if workspace_crates.contains(name) {
            return true;
        }
        member_crates
            .get_or_insert_with(|| discover_local_repo_crates(&workspace_root))
            .contains(name)
    };
    let mut closure: BTreeSet<usize> = selected.clone();
    let mut rev_deps: HashMap<usize, Vec<usize>> = HashMap::new();
    for &(_, _, bidx) in &bin_exe_deps {
        if bidx != target_idx {
            rev_deps.entry(bidx).or_default().push(target_idx);
        }
    }
    let mut walk: Vec<usize> = selected.iter().copied().collect();
    while let Some(idx) = walk.pop() {
        let mut seen_up: HashSet<usize> = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(&ext.stem) {
                if up_idx == idx || !seen_up.insert(up_idx) {
                    continue;
                }
                rev_deps.entry(up_idx).or_default().push(idx);
                if closure.insert(up_idx) {
                    walk.push(up_idx);
                }
            } else if is_workspace_crate(&ext.name) {
                fallback_log(
                    &mut store,
                    "dt_fb_upstream_plan",
                    "missing upstream workspace BuildPlan",
                );
                return Ok(None);
            }
        }
        for dep in &plans[idx].target_deps {
            if let Some((stem, cname)) = artifact_crate_name(&dep.rel_path) {
                if let Some(&up_idx) = by_stem.get(stem) {
                    if up_idx == idx || !seen_up.insert(up_idx) {
                        continue;
                    }
                    rev_deps.entry(up_idx).or_default().push(idx);
                    if closure.insert(up_idx) {
                        walk.push(up_idx);
                    }
                } else if is_workspace_crate(cname) {
                    store.count("unverified_ws_dep_fallback", 1);
                    fallback_log(
                        &mut store,
                        "dt_fb_upstream_plan",
                        "missing transitive workspace BuildPlan",
                    );
                    return Ok(None);
                }
            }
        }
    }

    // Validate structural guards across the entire closure.
    for &idx in &closure {
        if !guards_ok[idx] {
            fallback_log(&mut store, "dt_fb_guard", "structural guard file changed");
            return Ok(None);
        }
    }

    // 4. Determine dirty crates using BLAKE3 digests (zero mtime reliance!).
    let mut dirty: BTreeSet<usize> = BTreeSet::new();
    let mut verified_live_ws_deps: HashMap<PathBuf, Digest> = HashMap::new();
    let mut expected_cas_ws_deps: HashMap<PathBuf, (Digest, u64, u32, Option<Digest>)> =
        HashMap::new();
    let mut clean_resolved_digests: HashMap<PathBuf, Digest> = HashMap::new();
    let mut live_src_cache: HashMap<PathBuf, Option<Digest>> = HashMap::new();

    for &idx in &closure {
        let p = &plans[idx];
        let sources_dirty =
            plan_sources_changed_cached(p, &workspace_root, &stamps, &mut live_src_cache);
        if sources_dirty {
            dirty.insert(idx);
            continue;
        }
        // A relocated plan whose outputs embed `WORK`/`TARGET` (e.g.
        // `env!("CARGO_MANIFEST_DIR")`) can never satisfy this checkout from
        // CAS or foreign artifacts — always recompile it locally.
        let usable_here =
            !p.pinned || (!loaded[idx].relocated && p.captured_target_dir == effective_target);
        if !usable_here {
            dirty.insert(idx);
            continue;
        }

        let live_path = effective_target.join(&p.primary_artifact_rel);
        if p.target_kind == "lib" {
            let live_raw = digest_file_fast(&live_path, &stamps);
            let live_rlib = rlib_digest_fast(&live_path, &stamps);
            let rlib_live = if (p.primary_artifact_digest.is_some()
                && live_raw == p.primary_artifact_digest)
                || (p.primary_rlib_digest.is_some() && live_rlib == p.primary_rlib_digest)
            {
                live_rlib.or(live_raw)
            } else {
                None
            };
            let rlib_cas = if rlib_live.is_none()
                && let Some(exp) = p.primary_artifact_digest
                && store.has_object(&exp)
            {
                Some((
                    exp,
                    p.primary_artifact_size,
                    p.primary_artifact_mode,
                    p.primary_rlib_digest,
                ))
            } else {
                None
            };
            if rlib_live.is_none() && rlib_cas.is_none() {
                dirty.insert(idx);
                continue;
            }

            let mut rmeta_live: Option<(PathBuf, Digest)> = None;
            let mut rmeta_cas: Option<(PathBuf, Digest, u64, u32)> = None;
            if let Some(ref rmeta_rel) = p.produced_rmeta_rel {
                let Some(rmeta_exp) = p.produced_rmeta_digest else {
                    dirty.insert(idx);
                    continue;
                };
                if digest_file_fast(&effective_target.join(rmeta_rel), &stamps) == Some(rmeta_exp) {
                    rmeta_live = Some((rmeta_rel.clone(), rmeta_exp));
                } else if p.produced_rmeta_size > 0 && store.has_object(&rmeta_exp) {
                    rmeta_cas = Some((
                        rmeta_rel.clone(),
                        rmeta_exp,
                        p.produced_rmeta_size,
                        p.produced_rmeta_mode,
                    ));
                } else {
                    dirty.insert(idx);
                    continue;
                }
            }

            // Ensure every rel_path any downstream plan expects for this stem
            // (`.rlib` or `.rmeta`) is explicitly backed above; never let an
            // uncovered `.rmeta` fall through to a downstream plan's `dep.digest`.
            let mut missing_expected_rel = false;
            if let Some(deps) = rev_deps.get(&idx) {
                for &dep_idx in deps {
                    for ext in &plans[dep_idx].externs {
                        if ext.stem == p.produced_stem
                            && ext.target_rel != p.primary_artifact_rel
                            && p.produced_rmeta_rel.as_ref() != Some(&ext.target_rel)
                        {
                            missing_expected_rel = true;
                            break;
                        }
                    }
                    if missing_expected_rel {
                        break;
                    }
                    for td in &plans[dep_idx].target_deps {
                        if td.rel_path.file_stem().and_then(OsStr::to_str)
                            == Some(p.produced_stem.as_str())
                            && td.rel_path != p.primary_artifact_rel
                            && p.produced_rmeta_rel.as_ref() != Some(&td.rel_path)
                        {
                            missing_expected_rel = true;
                            break;
                        }
                    }
                    if missing_expected_rel {
                        break;
                    }
                }
            }
            if missing_expected_rel {
                dirty.insert(idx);
                continue;
            }

            if let Some(ld) = rlib_live {
                verified_live_ws_deps.insert(p.primary_artifact_rel.clone(), ld);
                clean_resolved_digests.insert(p.primary_artifact_rel.clone(), ld);
            } else if let Some((exp, sz, md, rd)) = rlib_cas {
                expected_cas_ws_deps.insert(p.primary_artifact_rel.clone(), (exp, sz, md, rd));
                clean_resolved_digests.insert(p.primary_artifact_rel.clone(), rd.unwrap_or(exp));
            }
            if let Some((rr, rd)) = rmeta_live {
                verified_live_ws_deps.insert(rr.clone(), rd);
                clean_resolved_digests.insert(rr, rd);
            } else if let Some((rr, rd, sz, md)) = rmeta_cas {
                expected_cas_ws_deps.insert(rr.clone(), (rd, sz, md, None));
                clean_resolved_digests.insert(rr, rd);
            }
        } else {
            let live_ok = p.primary_artifact_digest.is_some_and(|exp| {
                let ok = digest_file_fast(&live_path, &stamps) == Some(exp);
                if ok {
                    verified_live_ws_deps.insert(p.primary_artifact_rel.clone(), exp);
                    clean_resolved_digests.insert(p.primary_artifact_rel.clone(), exp);
                }
                ok
            });
            if !live_ok {
                if let Some(exp) = p.primary_artifact_digest
                    && store.has_object(&exp)
                {
                    expected_cas_ws_deps.insert(
                        p.primary_artifact_rel.clone(),
                        (exp, p.primary_artifact_size, p.primary_artifact_mode, None),
                    );
                    clean_resolved_digests.insert(p.primary_artifact_rel.clone(), exp);
                } else {
                    dirty.insert(idx);
                }
            }
        }
    }

    // Check cross-crate digest consistency for BOTH `.rlib` AND `.rmeta`: if a
    // clean downstream's recorded `target_dep` for an upstream workspace crate
    // disagrees with the verified live/CAS upstream artifact (or a relocated
    // downstream lacks a recorded digest for an upstream `--extern`), mark the
    // downstream dirty so foreign inline MIR/consts and SVH mismatches cannot
    // survive.
    let mut stale_down = Vec::new();
    for &idx in &closure {
        if dirty.contains(&idx) {
            continue;
        }
        let up = &plans[idx];
        if let Some(deps) = rev_deps.get(&idx) {
            for &dep_idx in deps {
                if dirty.contains(&dep_idx) {
                    continue;
                }
                let dep_mismatch = plans[dep_idx].target_deps.iter().any(|td| {
                    if td.rel_path.file_stem().and_then(OsStr::to_str)
                        != Some(up.produced_stem.as_str())
                    {
                        return false;
                    }
                    let Some(&want) = clean_resolved_digests.get(&td.rel_path) else {
                        return true;
                    };
                    let recorded = if td.rel_path.extension() == Some(OsStr::new("rlib")) {
                        td.rlib_digest.unwrap_or(td.digest)
                    } else {
                        td.digest
                    };
                    recorded != want
                });
                let missing_relocated_extern = loaded[dep_idx].relocated
                    && plans[dep_idx].externs.iter().any(|ext| {
                        ext.stem == up.produced_stem
                            && !plans[dep_idx]
                                .target_deps
                                .iter()
                                .any(|td| td.rel_path == ext.target_rel)
                    });
                if dep_mismatch || missing_relocated_extern {
                    stale_down.push(dep_idx);
                }
            }
        }
    }
    for d in stale_down {
        dirty.insert(d);
    }

    // Propagate dirtiness downstream to dependents first so `target_live_ok`
    // and `bins_live_ok` reflect transitive upstream invalidations.
    let mut prop: Vec<usize> = dirty.iter().copied().collect();
    while let Some(u) = prop.pop() {
        if let Some(deps) = rev_deps.get(&u) {
            for &d in deps {
                if dirty.insert(d) {
                    prop.push(d);
                }
            }
        }
    }

    // Check whether all `CARGO_BIN_EXE_*` binaries and the test binary itself
    // are verified live at their recorded `effective_target` paths.
    let target_live_ok = !dirty.contains(&target_idx)
        && verified_live_ws_deps.contains_key(&plans[target_idx].primary_artifact_rel);
    let bins_live_ok = bin_exe_deps.iter().all(|(_, raw_val, bidx)| {
        !dirty.contains(bidx)
            && verified_live_ws_deps.contains_key(&plans[*bidx].primary_artifact_rel)
            && reloc_roots.unmark(raw_val).is_some_and(|u| {
                let p = Path::new(OsStr::from_bytes(&u));
                plans[*bidx]
                    .primary_artifact_digest
                    .is_some_and(|exp| digest_file_fast(p, &stamps) == Some(exp))
            })
    });

    // When 0 crates are dirty and the live target/binary artifacts are missing
    // on disk (e.g. fresh unedited checkout or `rm -rf target`), defer cleanly
    // to Cargo / `session::ready()` so a whole-build `build_hit` restores
    // `target/` in place and keeps `tests_cache` roots aligned on `target/`.
    if dirty.is_empty() && (!target_live_ok || !bins_live_ok) {
        log(
            "direct-test",
            "clean target missing on disk: deferring to whole-build restore",
        );
        return Ok(None);
    }

    // When crates are dirty and any `CARGO_BIN_EXE_*` binary is not verified
    // live at its recorded `effective_target` path (e.g. edited cold worktree
    // where it will be rebuilt/materialized in the overlay), mark `target_idx`
    // dirty so compile-time `env!("CARGO_BIN_EXE_*")` is rewritten to the
    // overlay path.
    if !bins_live_ok {
        dirty.insert(target_idx);
    }

    let test_cwd = crate::direct_exec::join_rel(&workspace_root, &exec_target.manifest_dir_rel);
    if !test_cwd.is_dir() {
        fallback_log(&mut store, "dt_fb_other", "test manifest directory missing");
        return Ok(None);
    }
    let mut test_args = Vec::new();
    if let Some(filter) = parsed.test_filter {
        test_args.push(filter);
    }
    test_args.extend(parsed.test_extra_args);

    let format_header = |exe_path: &Path| -> Option<String> {
        if parsed.quiet {
            return None;
        }
        let label = exec_target
            .test_label
            .clone()
            .unwrap_or_else(|| match &parsed.selector {
                TestSelector::Integration(name) => format!("tests/{name}.rs"),
                TestSelector::Lib => "unittests src/lib.rs".into(),
                TestSelector::Bin(name) => format!("unittests {name}"),
                TestSelector::Example(name) => format!("examples/{name}.rs"),
            });
        let shown = crate::direct_exec::display_rel(exe_path, &cwd, &workspace_root);
        Some(format!("     Running {label} ({shown})"))
    };

    // ---- FAST PATH: 0 dirty crates & live binary verified on disk! ---------
    if dirty.is_empty() && target_live_ok && bins_live_ok {
        let exe_path = effective_target.join(&plans[target_idx].primary_artifact_rel);
        let Some(runtime_env) = crate::direct_exec::build_runtime_env(&exec_target, &reloc_roots)
        else {
            fallback_log(&mut store, "dt_fb_other", "runtime env unmark failed");
            return Ok(None);
        };
        store.count("direct_test_direct", 1);
        store.count("direct_test_clean", 1);
        store.settle();
        log(
            "direct-test",
            format_args!(
                "clean instant run {} (0 crates compiled)",
                exe_path.display()
            ),
        );
        let header = format_header(&exe_path);
        return crate::tests_cache::run_single_direct(
            args,
            &exe_path,
            &test_cwd,
            test_args,
            runtime_env,
            header.as_deref(),
        );
    }

    // Reject dirty proc-macros (Cargo must build & load them cleanly).
    for &idx in &dirty {
        if plans[idx].target_kind == "proc-macro" {
            fallback_log(
                &mut store,
                "dt_fb_proc_macro",
                "dirty proc-macro crate requires Cargo",
            );
            return Ok(None);
        }
    }

    // 5. Prepare isolated overlay & materialize any missing clean target_deps
    //    (plus clean CAS-backed target binary if needed in a cold worktree).
    let overlay = DirectTestOverlay::acquire(&store.dir, &workspace_root)?;
    let overlay_deps = overlay.dir.join("deps");
    let overlay_meta = overlay.dir.join("meta");
    let overlay_inc = overlay.dir.join("inc");
    let overlay_target = overlay.dir.join("target");
    let overlay_cache = overlay.dir.join("cache");
    let shared_root = store.dir.join("direct-test/shared");

    if overlay_deps.exists() {
        let _ = fs::remove_dir_all(&overlay_deps);
    }
    fs::create_dir_all(&overlay_deps)?;
    if overlay_meta.exists() {
        let _ = fs::remove_dir_all(&overlay_meta);
    }
    fs::create_dir_all(&overlay_meta)?;
    if overlay_target.exists() {
        let _ = fs::remove_dir_all(&overlay_target);
    }

    let rebuilt_stems: HashSet<&str> = dirty
        .iter()
        .map(|&idx| plans[idx].produced_stem.as_str())
        .collect();
    // Purge any crate promoted into `dirty` by `stale_down` / propagation so
    // `verified_live_ws_deps` and `expected_cas_ws_deps` only ever hold clean
    // crates.
    verified_live_ws_deps.retain(|rel, _| {
        rel.file_stem()
            .and_then(OsStr::to_str)
            .is_none_or(|st| !rebuilt_stems.contains(st))
    });
    expected_cas_ws_deps.retain(|rel, _| {
        rel.file_stem()
            .and_then(OsStr::to_str)
            .is_none_or(|st| !rebuilt_stems.contains(st))
    });

    let mut materialized_rel: HashSet<PathBuf> = HashSet::new();
    let mut materialized_digests: HashMap<PathBuf, Digest> = HashMap::new();
    let mut materialized_dirs: BTreeSet<PathBuf> = BTreeSet::new();

    // Materialize clean selected binaries missing from disk (cold worktree).
    for &sel_idx in &selected {
        if dirty.contains(&sel_idx) {
            continue;
        }
        let rel = &plans[sel_idx].primary_artifact_rel;
        if verified_live_ws_deps.contains_key(rel) {
            continue;
        }
        let Some(&(d, sz, md, _)) = expected_cas_ws_deps.get(rel) else {
            fallback_log(
                &mut store,
                "dt_fb_missing_cas",
                "missing clean target binary in CAS",
            );
            return Ok(None);
        };
        let dest = overlay_target.join(rel);
        if !store.materialize_raw_object(&d, sz, md, &dest)? {
            fallback_log(
                &mut store,
                "dt_fb_missing_cas",
                "failed to materialize clean target binary",
            );
            return Ok(None);
        }
        materialized_rel.insert(rel.clone());
        materialized_digests.insert(rel.clone(), d);
    }

    for &idx in &dirty {
        for dep in &plans[idx].target_deps {
            if let Some(stem) = dep.rel_path.file_stem().and_then(OsStr::to_str)
                && rebuilt_stems.contains(stem)
            {
                continue;
            }
            if verified_live_ws_deps.contains_key(&dep.rel_path) {
                continue;
            }
            let (want_digest, want_size, want_mode, want_content_digest, force_mat) = if let Some(
                &(d, sz, md, rd),
            ) =
                expected_cas_ws_deps.get(&dep.rel_path)
            {
                (d, sz, md, rd.unwrap_or(d), true)
            } else {
                // Ironclad soundness invariant: NEVER materialize any
                // workspace or vendored local crate artifact from a
                // downstream plan's `dep.digest` (which may have been
                // recorded in a foreign worktree!). Every local crate must
                // be rebuilt, live-verified, or backed by its own clean
                // non-pinned plan in `expected_cas_ws_deps`.
                if is_unverified_workspace_dep(&dep.rel_path, &by_stem, &mut is_workspace_crate) {
                    store.count("unverified_ws_dep_fallback", 1);
                    fallback_log(
                        &mut store,
                        "dt_fb_upstream_plan",
                        "refused to materialize unverified workspace crate from downstream plan",
                    );
                    return Ok(None);
                }
                (
                    dep.digest,
                    dep.size,
                    dep.mode,
                    dep.rlib_digest.unwrap_or(dep.digest),
                    false,
                )
            };
            if materialized_rel.contains(&dep.rel_path) {
                if materialized_digests
                    .get(&dep.rel_path)
                    .is_some_and(|&prev| prev != want_content_digest)
                {
                    store.count("unverified_ws_dep_fallback", 1);
                    fallback_log(
                        &mut store,
                        "dt_fb_upstream_plan",
                        "conflicting dependency digests across dirty plans",
                    );
                    return Ok(None);
                }
                continue;
            }
            let live_path = effective_target.join(&dep.rel_path);
            let live_meta = if force_mat {
                None
            } else {
                fs::symlink_metadata(&live_path)
                    .ok()
                    .filter(|m| m.is_file())
            };
            let live_matches = if let Some(ref meta) = live_meta {
                let s = Stamp::of(meta);
                (meta.len() == want_size && stamps.get(&s) == Some(want_digest))
                    || dep
                        .rlib_digest
                        .is_some_and(|rd| rlib_digest_fast(&live_path, &stamps) == Some(rd))
                    || digest_file_fast(&live_path, &stamps) == Some(want_digest)
            } else {
                false
            };
            if live_matches {
                continue;
            }
            // If `effective_target` already holds a compiled crate artifact
            // (`.rlib`/`.rmeta`/`.so`) at this Cargo-hashed path whose content
            // disagrees with a downstream plan's `dep.digest` (e.g. a pinned
            // vendored/excluded or non-deterministic dep whose own `BuildPlan`
            // is absent), NEVER shadow the checkout's live artifact with a
            // foreign CAS copy (which could link foreign code or split
            // `.rlib`/`.rmeta` SVHs into `required to be available in rlib format`).
            if !force_mat
                && live_meta.is_some()
                && matches!(
                    dep.rel_path.extension().and_then(OsStr::to_str),
                    Some("rlib" | "rmeta" | "so")
                )
            {
                store.count("unverified_ws_dep_fallback", 1);
                fallback_log(
                    &mut store,
                    "dt_fb_upstream_plan",
                    "refused to shadow live crate artifact with differing downstream dep",
                );
                return Ok(None);
            }
            let dest = overlay_target.join(&dep.rel_path);
            if !store.materialize_raw_object(&want_digest, want_size, want_mode, &dest)? {
                fallback_log(
                    &mut store,
                    "dt_fb_missing_cas",
                    "missing dependency object in CAS",
                );
                return Ok(None);
            }
            if let Some(parent) = dep.rel_path.parent() {
                materialized_dirs.insert(parent.to_path_buf());
            }
            materialized_digests.insert(dep.rel_path.clone(), want_content_digest);
            materialized_rel.insert(dep.rel_path.clone());
        }
    }

    // 6. Partition `dirty` into topological waves.
    let mut in_degree: HashMap<usize, usize> = HashMap::new();
    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut direct_up: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in &dirty {
        let mut deg = 0usize;
        let mut seen_up = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(&ext.stem)
                && up_idx != idx
                && dirty.contains(&up_idx)
                && seen_up.insert(up_idx)
            {
                deg += 1;
                dependents.entry(up_idx).or_default().push(idx);
                direct_up.entry(idx).or_default().push(up_idx);
            }
        }
        for dep in &plans[idx].target_deps {
            if let Some((stem, _)) = artifact_crate_name(&dep.rel_path)
                && let Some(&up_idx) = by_stem.get(stem)
                && up_idx != idx
                && dirty.contains(&up_idx)
                && seen_up.insert(up_idx)
            {
                deg += 1;
                dependents.entry(up_idx).or_default().push(idx);
                direct_up.entry(idx).or_default().push(up_idx);
            }
        }
        if idx == target_idx {
            for &(_, _, bidx) in &bin_exe_deps {
                if bidx != idx && dirty.contains(&bidx) && seen_up.insert(bidx) {
                    deg += 1;
                    dependents.entry(bidx).or_default().push(idx);
                    direct_up.entry(idx).or_default().push(bidx);
                }
            }
        }
        in_degree.insert(idx, deg);
    }

    let overlay_roots = Roots {
        work: Root::new(&workspace_root),
        target: Root::target(&overlay_target),
    };
    let mut plan_up_stems: HashMap<usize, BTreeSet<String>> = HashMap::new();
    let mut plan_up_indices: HashMap<usize, BTreeSet<usize>> = HashMap::new();
    let mut plan_mat_dirs: HashMap<usize, BTreeSet<PathBuf>> = HashMap::new();
    for &idx in &dirty {
        let mut visited = HashSet::new();
        let mut stack = vec![idx];
        let mut stems = BTreeSet::new();
        let mut up_indices = BTreeSet::new();
        let mut mdirs = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if cur != idx {
                stems.insert(plans[cur].produced_stem.clone());
                up_indices.insert(cur);
            }
            for dep in &plans[cur].target_deps {
                if materialized_rel.contains(&dep.rel_path)
                    && let Some(parent) = dep.rel_path.parent()
                {
                    mdirs.insert(parent.to_path_buf());
                }
            }
            let mut a = 0;
            while a < plans[cur].args.len() {
                let raw = plans[cur].args[a].as_slice();
                let val = if raw == b"-L" {
                    a += 1;
                    plans[cur].args.get(a).map(Vec::as_slice)
                } else if let Some(rest) = raw.strip_prefix(b"-L") {
                    (!rest.is_empty()).then_some(rest)
                } else {
                    None
                };
                if let Some(v) = val
                    && let Some(rel) =
                        extract_target_rel_from_search_arg(v, &reloc_roots, &effective_target)
                    && materialized_dirs.contains(&rel)
                {
                    mdirs.insert(rel);
                }
                a += 1;
            }
            if let Some(ups) = direct_up.get(&cur) {
                stack.extend(ups.iter().copied());
            }
        }
        plan_up_stems.insert(idx, stems);
        plan_up_indices.insert(idx, up_indices);
        plan_mat_dirs.insert(idx, mdirs);
    }

    let mut topo_order: Vec<usize> = Vec::with_capacity(in_degree.len());
    let mut remaining = in_degree.len();
    while remaining > 0 {
        let mut wave: Vec<usize> = in_degree
            .iter()
            .filter_map(|(&idx, &deg)| (deg == 0).then_some(idx))
            .collect();
        if wave.is_empty() {
            fallback_log(
                &mut store,
                "dt_fb_other",
                "cycle in BuildPlan dependency graph",
            );
            return Ok(None);
        }
        wave.sort_unstable();
        for &idx in &wave {
            in_degree.remove(&idx);
            remaining -= 1;
            topo_order.push(idx);
            if let Some(deps) = dependents.get(&idx) {
                for &dep_idx in deps {
                    if let Some(d) = in_degree.get_mut(&dep_idx) {
                        *d = d.saturating_sub(1);
                    }
                }
            }
        }
    }

    // 7. Execute dirty DAG with Cargo-style metadata pipelining, shared
    //    content-addressed unit cache, and incremental state seeding.
    //    Pure-library edges unblock as soon as the upstream library flushes
    //    its `.rmeta` artifact JSON notification (published into immutable
    //    `overlay_meta/<stem>/` so downstream `rustc` never reads a half-written
    //    `.rlib`); linking targets (binaries, tests, proc-macros, dylibs) wait
    //    for full upstream completion.
    let pure_libs: HashSet<usize> = topo_order
        .iter()
        .copied()
        .filter(|&idx| idx != target_idx && is_pure_library(&plans[idx]))
        .collect();
    let emits_meta: HashSet<usize> = topo_order
        .iter()
        .copied()
        .filter(|&idx| can_emit_pipelined_rmeta(&plans[idx]))
        .collect();
    let mut pipelined_dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut full_dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut sched_unmet_deps: HashMap<usize, usize> = HashMap::with_capacity(topo_order.len());
    for &down_idx in &topo_order {
        if pure_libs.contains(&down_idx) {
            let ups = direct_up.get(&down_idx).map(Vec::as_slice).unwrap_or(&[]);
            sched_unmet_deps.insert(down_idx, ups.len());
            for &up_idx in ups {
                if emits_meta.contains(&up_idx) {
                    pipelined_dependents
                        .entry(up_idx)
                        .or_default()
                        .push(down_idx);
                } else {
                    full_dependents.entry(up_idx).or_default().push(down_idx);
                }
            }
        } else {
            // Non-pure-library targets (tests, bins, proc-macros, dylibs) link
            // against every transitive dirty upstream crate's full `.rlib`, so
            // they must wait for all transitive dirty upstreams to finish
            // codegen even if an intermediate pure library finished early via
            // pipelining.
            let empty = BTreeSet::new();
            let ups = plan_up_indices.get(&down_idx).unwrap_or(&empty);
            sched_unmet_deps.insert(down_idx, ups.len());
            for &up_idx in ups {
                full_dependents.entry(up_idx).or_default().push(down_idx);
            }
        }
    }

    struct CompileResult {
        idx: usize,
        code: i32,
        success: bool,
        stderr: Vec<u8>,
        fallback: BuildRustcFallback,
        primary_path: PathBuf,
        rmeta_path: Option<PathBuf>,
        depfile: PathBuf,
        content_digest: Option<Digest>,
        pre_fp: Option<Digest>,
        rmeta_signaled: bool,
    }

    struct SchedState {
        unmet_deps: HashMap<usize, usize>,
        ready_queue: VecDeque<usize>,
        in_flight: usize,
        completed_idx: HashSet<usize>,
        rmeta_signaled: HashSet<usize>,
        produced_artifacts: HashMap<String, (PathBuf, Option<PathBuf>)>,
        produced_rmeta: HashMap<String, PathBuf>,
        produced_digests: HashMap<String, Digest>,
        compile_results: HashMap<usize, CompileResult>,
        unit_hits: u64,
        pipelined_starts: u64,
        stop_launching: bool,
        fatal_error: Option<String>,
    }

    let mut initial_ready: Vec<usize> = sched_unmet_deps
        .iter()
        .filter_map(|(&idx, &deg)| (deg == 0).then_some(idx))
        .collect();
    initial_ready.sort_unstable();

    let sched = Mutex::new(SchedState {
        unmet_deps: sched_unmet_deps,
        ready_queue: VecDeque::from(initial_ready),
        in_flight: 0,
        completed_idx: HashSet::new(),
        rmeta_signaled: HashSet::new(),
        produced_artifacts: HashMap::new(),
        produced_rmeta: HashMap::new(),
        produced_digests: HashMap::new(),
        compile_results: HashMap::new(),
        unit_hits: 0,
        pipelined_starts: 0,
        stop_launching: false,
        fatal_error: None,
    });
    let sched_cv = Condvar::new();

    let color_tty = io::stderr().is_terminal();
    let cache_dir_ref = store.dir.clone();
    let store_clones = store.supports_clones();
    let max_threads = thread::available_parallelism().map_or(8, |n| n.get());
    let total_dirty = topo_order.len();
    let workers = total_dirty.min(max_threads).max(1);

    let bin_overrides_for = |idx: usize,
                             produced_artifacts: &HashMap<String, (PathBuf, Option<PathBuf>)>,
                             produced_digests: &HashMap<String, Digest>|
     -> Vec<(Vec<u8>, PathBuf, Digest)> {
        let mut bin_ov = Vec::new();
        if idx == target_idx {
            for (env_key, _, bidx) in &bin_exe_deps {
                let bplan = &plans[*bidx];
                if let Some((p, _)) = produced_artifacts.get(&bplan.produced_stem)
                    && let Some(&d) = produced_digests.get(&bplan.produced_stem)
                {
                    bin_ov.push((env_key.clone(), p.clone(), d));
                } else if materialized_rel.contains(&bplan.primary_artifact_rel)
                    && let Some(&d) = materialized_digests.get(&bplan.primary_artifact_rel)
                {
                    bin_ov.push((
                        env_key.clone(),
                        overlay_target.join(&bplan.primary_artifact_rel),
                        d,
                    ));
                }
            }
            bin_ov.sort_by(|a, b| a.0.cmp(&b.0));
        }
        bin_ov
    };

    let worker_loop = || {
        loop {
            let (idx, all_up_done, snap_artifacts, snap_rmeta, snap_digests) = {
                let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if st.stop_launching {
                        return;
                    }
                    if let Some(next) = st.ready_queue.pop_front() {
                        let up_done = plan_up_indices
                            .get(&next)
                            .is_none_or(|ups| ups.iter().all(|u| st.completed_idx.contains(u)));
                        if !up_done {
                            st.pipelined_starts += 1;
                        }
                        st.in_flight += 1;
                        break (
                            next,
                            up_done,
                            st.produced_artifacts.clone(),
                            st.produced_rmeta.clone(),
                            st.produced_digests.clone(),
                        );
                    }
                    if st.completed_idx.len() == total_dirty || st.in_flight == 0 {
                        return;
                    }
                    st = sched_cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            };

            let plan = &plans[idx];
            let has_out_dir_mat = plan
                .out_dir_rel
                .as_deref()
                .is_some_and(|out_rel| materialized_rel.iter().any(|p| p.starts_with(out_rel)));
            let bin_ov = bin_overrides_for(idx, &snap_artifacts, &snap_digests);

            // Synchronous unit-cache lookup whenever all direct upstreams have finished.
            let pre_fp = if all_up_done {
                build_unit_fingerprint(
                    plan,
                    &workspace_root,
                    &effective_target,
                    &stamps,
                    &snap_digests,
                    &verified_live_ws_deps,
                    &materialized_digests,
                    &rebuilt_stems,
                    has_out_dir_mat,
                    &bin_ov,
                )
            } else {
                None
            };

            if let Some(fp) = pre_fp {
                let stem_out = overlay_deps.join(&plan.produced_stem);
                let local_unit = overlay_cache.join(&plan.produced_stem);
                let hex = fp_hex(&fp);
                let shared_unit = shared_root.join(&hex[..2]).join(&hex);
                let reused =
                    try_reuse_cached_unit(&local_unit, fp, &stem_out, &workspace_root, &stamps)
                        .or_else(|| {
                            (!plan.pinned).then(|| {
                                try_reuse_cached_unit(
                                    &shared_unit,
                                    fp,
                                    &stem_out,
                                    &workspace_root,
                                    &stamps,
                                )
                            })?
                        });
                if let Some(hit) = reused {
                    if !parsed.quiet && !hit.stderr.is_empty() {
                        let _ = io::stderr().write_all(&hit.stderr);
                    }
                    let published_meta = hit.rmeta_path.as_deref().and_then(|rp| {
                        publish_pipelined_rmeta(rp, &overlay_meta.join(&plan.produced_stem))
                    });
                    let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight -= 1;
                    st.produced_artifacts.insert(
                        plan.produced_stem.clone(),
                        (hit.primary_path, hit.rmeta_path),
                    );
                    if let Some(mp) = published_meta {
                        st.produced_rmeta.insert(plan.produced_stem.clone(), mp);
                    }
                    st.produced_digests
                        .insert(plan.produced_stem.clone(), hit.content_digest);
                    st.completed_idx.insert(idx);
                    st.rmeta_signaled.insert(idx);
                    st.unit_hits += 1;
                    for dep_list in [pipelined_dependents.get(&idx), full_dependents.get(&idx)]
                        .into_iter()
                        .flatten()
                    {
                        for &dep_idx in dep_list {
                            if let Some(d) = st.unmet_deps.get_mut(&dep_idx) {
                                *d = d.saturating_sub(1);
                                if *d == 0 {
                                    st.ready_queue.push_back(dep_idx);
                                }
                            }
                        }
                    }
                    sched_cv.notify_all();
                    continue;
                }
            }

            let is_pure_lib = pure_libs.contains(&idx);
            let want_pipe_json = pipelined_dependents
                .get(&idx)
                .is_some_and(|v| !v.is_empty());

            let run_one = || -> Result<CompileResult> {
                let stem_out = overlay_deps.join(&plan.produced_stem);
                fs::create_dir_all(&stem_out)?;
                let run_cwd = if plan.cwd.as_os_str().is_empty() {
                    workspace_root.clone()
                } else {
                    workspace_root.join(&plan.cwd)
                };

                let raw_os_args: Vec<OsString> = plan
                    .args
                    .iter()
                    .map(|a| {
                        let unm = reloc_roots
                            .unmark(a)
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|| a.clone());
                        OsString::from_vec(unm)
                    })
                    .collect();
                let mut probe_args_for_facts = raw_os_args.clone();
                probe_args_for_facts.push(OsString::from(format!("--emit={}", plan.emit_arg)));
                let facts = Facts::parse(&probe_args_for_facts, &run_cwd);
                let priority = if facts.heavy_link() {
                    crate::jobs::Priority::HeavyLink
                } else {
                    crate::jobs::Priority::Normal
                };
                let permit = crate::jobs::take_with_priority(&cache_dir_ref, priority).ok();
                let mold_threads_args = if facts.parallel_linker != ParallelLinker::None {
                    crate::jobs::recommended_mold_threads(permit.as_ref())
                        .and_then(|t| facts.mold_thread_args(t))
                } else {
                    None
                };

                let inc_dir_name = Store::open().ok().and_then(|st| {
                    seed_inc_for_crate(
                        &st,
                        &overlay_inc,
                        &effective_target,
                        &overlay_target,
                        &workspace_root,
                        &reloc_roots,
                        &overlay_roots,
                        plan,
                        has_out_dir_mat,
                        store_clones,
                        mold_threads_args.as_ref(),
                    )
                });

                if !parsed.quiet {
                    if color_tty {
                        let _ = writeln!(
                            io::stderr(),
                            "\x1b[1m\x1b[92m   Compiling\x1b[0m {} ({})",
                            plan.package_name,
                            plan.crate_name
                        );
                    } else {
                        let _ = writeln!(
                            io::stderr(),
                            "   Compiling {} ({})",
                            plan.package_name,
                            plan.crate_name
                        );
                    }
                }

                let build_cmd = |use_inc: bool, use_json_artifacts: bool| -> Command {
                    let mut cmd = Command::new(&plan.program);
                    cmd.env_clear();
                    for (k, v) in &plan.env {
                        let roots_for_val = if k == b"OUT_DIR" && has_out_dir_mat {
                            &overlay_roots
                        } else {
                            &reloc_roots
                        };
                        let unm = roots_for_val
                            .unmark(v)
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|| v.clone());
                        cmd.env(OsStr::from_bytes(k), OsStr::from_bytes(&unm));
                    }
                    for (k, p, _) in &bin_ov {
                        cmd.env(OsStr::from_bytes(k), p);
                    }
                    if let Some(up_stems) = plan_up_stems.get(&idx) {
                        for stem in up_stems {
                            if snap_artifacts.contains_key(stem) {
                                let d = overlay_deps.join(stem);
                                if d.is_dir() {
                                    cmd.arg("-L").arg(format!("dependency={}", d.display()));
                                }
                            } else if is_pure_lib && snap_rmeta.contains_key(stem) {
                                let d = overlay_meta.join(stem);
                                if d.is_dir() {
                                    cmd.arg("-L").arg(format!("dependency={}", d.display()));
                                }
                            }
                        }
                    }
                    let mat_dirs = plan_mat_dirs.get(&idx).unwrap_or(&materialized_dirs);
                    for dir_rel in mat_dirs {
                        let d = overlay_target.join(dir_rel);
                        if d.is_dir() {
                            cmd.arg("-L").arg(format!("dependency={}", d.display()));
                            cmd.arg("-L").arg(format!("native={}", d.display()));
                        }
                    }
                    for (path, alias) in [
                        (workspace_root.as_path(), "/proc/self/cwd"),
                        (effective_target.as_path(), "/proc/self/cwd/target"),
                    ] {
                        let mut map = OsString::from("--remap-path-prefix=");
                        map.push(path);
                        map.push("=");
                        map.push(alias);
                        cmd.arg(map);
                    }
                    if has_out_dir_mat {
                        let mut map = OsString::from("--remap-path-prefix=");
                        map.push(&overlay_target);
                        map.push("=/proc/self/cwd/target");
                        cmd.arg(map);
                    }
                    let pipe_rmeta_map = is_pure_lib.then_some(&snap_rmeta);
                    let mut a = 0;
                    while a < plan.args.len() {
                        let raw = &plan.args[a];
                        if raw == b"--extern"
                            && let Some(val) = plan.args.get(a + 1)
                        {
                            let rw = rewrite_build_extern_arg(
                                val,
                                &reloc_roots,
                                &snap_artifacts,
                                pipe_rmeta_map,
                                &materialized_rel,
                                &overlay_target,
                                &effective_target,
                            );
                            cmd.arg("--extern").arg(OsString::from_vec(rw));
                            a += 2;
                            continue;
                        }
                        if let Some(rest) = raw.strip_prefix(b"--extern=") {
                            let rw = rewrite_build_extern_arg(
                                rest,
                                &reloc_roots,
                                &snap_artifacts,
                                pipe_rmeta_map,
                                &materialized_rel,
                                &overlay_target,
                                &effective_target,
                            );
                            let mut full = b"--extern=".to_vec();
                            full.extend_from_slice(&rw);
                            cmd.arg(OsString::from_vec(full));
                            a += 1;
                            continue;
                        }
                        let unm = reloc_roots
                            .unmark(raw)
                            .map(|c| c.into_owned())
                            .unwrap_or_else(|| raw.clone());
                        cmd.arg(OsString::from_vec(unm));
                        a += 1;
                    }
                    cmd.arg(format!("--emit={}", plan.emit_arg))
                        .arg("--out-dir")
                        .arg(&stem_out);
                    if use_json_artifacts {
                        cmd.arg("--error-format=json").arg(if color_tty {
                            "--json=diagnostic-rendered-ansi,artifacts"
                        } else {
                            "--json=artifacts"
                        });
                    } else {
                        cmd.arg(if color_tty {
                            "--color=always"
                        } else {
                            "--color=never"
                        });
                    }
                    if let Some(ref margs) = mold_threads_args {
                        cmd.args(margs);
                    }
                    if use_inc {
                        cmd.arg("-C")
                            .arg(format!("incremental={}", overlay_inc.display()));
                    }
                    crate::jobs::Place::attach(permit.as_ref(), &mut cmd);
                    cmd
                };

                let signaled_rmeta = AtomicBool::new(false);
                let notify_metadata = |rmeta_src: &Path| {
                    let Some(pub_meta) =
                        publish_pipelined_rmeta(rmeta_src, &overlay_meta.join(&plan.produced_stem))
                    else {
                        return;
                    };
                    signaled_rmeta.store(true, Ordering::Relaxed);
                    let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                    if st.stop_launching || !st.rmeta_signaled.insert(idx) {
                        return;
                    }
                    st.produced_rmeta
                        .insert(plan.produced_stem.clone(), pub_meta);
                    if let Some(pdeps) = pipelined_dependents.get(&idx) {
                        for &dep_idx in pdeps {
                            if let Some(d) = st.unmet_deps.get_mut(&dep_idx) {
                                *d = d.saturating_sub(1);
                                if *d == 0 {
                                    st.ready_queue.push_back(dep_idx);
                                }
                            }
                        }
                    }
                    sched_cv.notify_all();
                };

                let (mut code, mut success, mut stderr) = if want_pipe_json {
                    capture_rustc_pipelined(build_cmd(true, true), &run_cwd, notify_metadata)?
                } else {
                    capture_rustc(build_cmd(true, false), &run_cwd)?
                };
                let mut fb = if success {
                    BuildRustcFallback::None
                } else {
                    classify_rustc_failure(&stderr)
                };
                if fb == BuildRustcFallback::Incremental && !signaled_rmeta.load(Ordering::Relaxed)
                {
                    if let Some(ref dname) = inc_dir_name {
                        let _ = fs::remove_dir_all(overlay_inc.join(dname));
                    }
                    let retry = if want_pipe_json {
                        capture_rustc_pipelined(build_cmd(false, true), &run_cwd, notify_metadata)?
                    } else {
                        capture_rustc(build_cmd(false, false), &run_cwd)?
                    };
                    code = retry.0;
                    success = retry.1;
                    stderr = retry.2;
                    fb = if success {
                        BuildRustcFallback::None
                    } else {
                        classify_rustc_failure(&stderr)
                    };
                }
                drop(permit);

                let primary_name = plan
                    .primary_artifact_rel
                    .file_name()
                    .unwrap_or(OsStr::new(&plan.produced_stem));
                let primary_path = stem_out.join(primary_name);
                let rmeta_path = plan
                    .produced_rmeta_rel
                    .as_ref()
                    .and_then(|r| r.file_name())
                    .map(|n| stem_out.join(n))
                    .filter(|p| p.is_file());
                let content_digest =
                    if success && fb == BuildRustcFallback::None && primary_path.is_file() {
                        rlib_digest_fast(&primary_path, &stamps)
                            .or_else(|| digest_file_fast(&primary_path, &stamps))
                    } else {
                        None
                    };
                let depfile =
                    stem_out.join(format!("{}{}.d", plan.crate_name, plan.extra_filename));
                Ok(CompileResult {
                    idx,
                    code,
                    success,
                    stderr,
                    fallback: fb,
                    primary_path,
                    rmeta_path,
                    depfile,
                    content_digest,
                    pre_fp,
                    rmeta_signaled: signaled_rmeta.load(Ordering::Relaxed),
                })
            };

            match run_one() {
                Ok(item) => {
                    let ok_with_digest = item.success
                        && item.fallback == BuildRustcFallback::None
                        && item.primary_path.is_file()
                        && item.content_digest.is_some();
                    let fallback_meta = if ok_with_digest && !item.rmeta_signaled {
                        item.rmeta_path.as_deref().and_then(|rp| {
                            publish_pipelined_rmeta(rp, &overlay_meta.join(&plan.produced_stem))
                        })
                    } else {
                        None
                    };
                    let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight -= 1;
                    if ok_with_digest {
                        let cd = item.content_digest.unwrap();
                        st.produced_artifacts.insert(
                            plan.produced_stem.clone(),
                            (item.primary_path.clone(), item.rmeta_path.clone()),
                        );
                        if let Some(mp) = fallback_meta {
                            st.produced_rmeta
                                .entry(plan.produced_stem.clone())
                                .or_insert(mp);
                        }
                        st.produced_digests.insert(plan.produced_stem.clone(), cd);
                        st.completed_idx.insert(idx);
                        // Release full-completion dependents, plus any pipelined
                        // dependents whose metadata notification never fired.
                        if st.rmeta_signaled.insert(idx)
                            && let Some(pdeps) = pipelined_dependents.get(&idx)
                        {
                            for &dep_idx in pdeps {
                                if let Some(d) = st.unmet_deps.get_mut(&dep_idx) {
                                    *d = d.saturating_sub(1);
                                    if *d == 0 {
                                        st.ready_queue.push_back(dep_idx);
                                    }
                                }
                            }
                        }
                        if let Some(fdeps) = full_dependents.get(&idx) {
                            for &dep_idx in fdeps {
                                if let Some(d) = st.unmet_deps.get_mut(&dep_idx) {
                                    *d = d.saturating_sub(1);
                                    if *d == 0 {
                                        st.ready_queue.push_back(dep_idx);
                                    }
                                }
                            }
                        }
                    } else {
                        st.stop_launching = true;
                    }
                    st.compile_results.insert(idx, item);
                    sched_cv.notify_all();
                }
                Err(e) => {
                    let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight -= 1;
                    st.stop_launching = true;
                    if st.fatal_error.is_none() {
                        st.fatal_error = Some(e.to_string());
                    }
                    sched_cv.notify_all();
                }
            }
        }
    };

    if workers <= 1 {
        worker_loop();
    } else {
        thread::scope(|scope| {
            let handles: Vec<_> = (0..workers).map(|_| scope.spawn(worker_loop)).collect();
            for h in handles {
                let _ = h.join();
            }
        });
    }

    let mut st = sched.into_inner().unwrap_or_else(|e| e.into_inner());
    if let Some(err) = st.fatal_error {
        anyhow::bail!("{err}");
    }
    let produced_artifacts = st.produced_artifacts;
    let produced_digests = st.produced_digests;
    let unit_hits = st.unit_hits;
    let pipelined_starts = st.pipelined_starts;
    if pipelined_starts > 0 {
        log(
            "direct-test",
            format_args!("pipelined {pipelined_starts} library compilation(s) on upstream .rmeta"),
        );
    }

    // Check fallbacks and compile errors deterministically in topological order.
    for &idx in &topo_order {
        let Some(item) = st.compile_results.get(&idx) else {
            continue;
        };
        if item.fallback != BuildRustcFallback::None {
            let fb_counter = match item.fallback {
                BuildRustcFallback::Incremental => "dt_fb_rustc_inc",
                BuildRustcFallback::ExternOrLinker => "dt_fb_rustc_extern",
                BuildRustcFallback::None => unreachable!(),
            };
            fallback_log(
                &mut store,
                fb_counter,
                "direct rustc hit extern/linker/incremental mismatch",
            );
            return Ok(None);
        }
    }
    for &idx in &topo_order {
        let Some(item) = st.compile_results.get(&idx) else {
            continue;
        };
        if !item.success {
            log(
                "direct-test",
                format_args!(
                    "direct rustc failed for {} (code={}, stderr={}B)",
                    plans[item.idx].crate_name,
                    item.code,
                    item.stderr.len()
                ),
            );
            let _ = io::stderr().write_all(&item.stderr);
            store.count("direct_test_direct", 1);
            if unit_hits > 0 {
                store.count("direct_test_unit_hit", unit_hits);
            }
            if pipelined_starts > 0 {
                store.count("direct_test_pipelined", pipelined_starts);
            }
            store.settle();
            return Ok(Some(if item.code == 0 { 101 } else { item.code }));
        }
        if !item.primary_path.is_file() {
            fallback_log(
                &mut store,
                "dt_fb_rustc_failed",
                "direct rustc did not emit expected primary artifact",
            );
            return Ok(None);
        }
        if item.content_digest.is_none() {
            fallback_log(
                &mut store,
                "dt_fb_rustc_failed",
                "failed to digest direct rustc output",
            );
            return Ok(None);
        }
    }

    // Emit warnings and publish freshly compiled units (including pipelined
    // libraries now that every upstream digest is finalized) into the local and
    // cross-worktree shared unit caches.
    for &idx in &topo_order {
        let Some(item) = st.compile_results.remove(&idx) else {
            continue;
        };
        if !parsed.quiet && !item.stderr.is_empty() {
            let _ = io::stderr().write_all(&item.stderr);
        }
        let plan = &plans[idx];
        let has_out_dir_mat = plan
            .out_dir_rel
            .as_deref()
            .is_some_and(|out_rel| materialized_rel.iter().any(|p| p.starts_with(out_rel)));
        let fp = item.pre_fp.or_else(|| {
            let bin_ov = bin_overrides_for(idx, &produced_artifacts, &produced_digests);
            build_unit_fingerprint(
                plan,
                &workspace_root,
                &effective_target,
                &stamps,
                &produced_digests,
                &verified_live_ws_deps,
                &materialized_digests,
                &rebuilt_stems,
                has_out_dir_mat,
                &bin_ov,
            )
        });
        if let Some(fp) = fp {
            let local_unit = overlay_cache.join(&plan.produced_stem);
            let hex = fp_hex(&fp);
            let shared_unit = shared_root.join(&hex[..2]).join(&hex);
            let _ = save_cached_unit(
                &local_unit,
                fp,
                &item.primary_path,
                item.rmeta_path.as_deref(),
                &item.depfile,
                &item.stderr,
                &workspace_root,
                &stamps,
            );
            // Only publish portable (non-pinned) units to the cross-worktree
            // shared cache: scan emitted artifacts for workspace/target/
            // overlay paths so checkout-specific binaries/rlibs (e.g.
            // `env!("CARGO_MANIFEST_DIR")`) are never shared across trees.
            let portable_shared = !plan.pinned && {
                let needles: [&[u8]; 5] = [
                    workspace_root.as_os_str().as_bytes(),
                    effective_target.as_os_str().as_bytes(),
                    overlay_deps.as_os_str().as_bytes(),
                    overlay_target.as_os_str().as_bytes(),
                    overlay_meta.as_os_str().as_bytes(),
                ];
                let primary_ok = scan::digest_file(&item.primary_path, &needles)
                    .is_ok_and(|(_, _, hits)| hits.is_empty());
                let rmeta_ok = item.rmeta_path.as_deref().is_none_or(|rp| {
                    scan::digest_file(rp, &needles).is_ok_and(|(_, _, hits)| hits.is_empty())
                });
                primary_ok && rmeta_ok
            };
            if portable_shared {
                let _ = save_cached_unit(
                    &shared_unit,
                    fp,
                    &item.primary_path,
                    item.rmeta_path.as_deref(),
                    &item.depfile,
                    &item.stderr,
                    &workspace_root,
                    &stamps,
                );
            }
        }
    }

    // 8. Locate final test binary (rebuilt in overlay, materialized, or live)
    //    and assemble runtime env (updating rebuilt CARGO_BIN_EXE_* and LD_LIBRARY_PATH).
    let target_stem = &plans[target_idx].produced_stem;
    let exe_path = if let Some((p, _)) = produced_artifacts.get(target_stem) {
        p.clone()
    } else if materialized_rel.contains(&plans[target_idx].primary_artifact_rel) {
        overlay_target.join(&plans[target_idx].primary_artifact_rel)
    } else {
        effective_target.join(&plans[target_idx].primary_artifact_rel)
    };
    if !exe_path.is_file() {
        fallback_log(
            &mut store,
            "dt_fb_rustc_failed",
            "final test executable missing",
        );
        return Ok(None);
    }

    let Some(mut runtime_env) = crate::direct_exec::build_runtime_env(&exec_target, &reloc_roots)
    else {
        fallback_log(&mut store, "dt_fb_other", "runtime env unmark failed");
        return Ok(None);
    };
    for (env_key, _, bidx) in &bin_exe_deps {
        let key_os = OsStr::from_bytes(env_key);
        if !runtime_env.contains_key(key_os) {
            continue;
        }
        let bplan = &plans[*bidx];
        let bpath = if let Some((p, _)) = produced_artifacts.get(&bplan.produced_stem) {
            Some(p.clone())
        } else if materialized_rel.contains(&bplan.primary_artifact_rel) {
            Some(overlay_target.join(&bplan.primary_artifact_rel))
        } else {
            None
        };
        if let Some(p) = bpath {
            runtime_env.insert(key_os.to_os_string(), p.into_os_string());
        }
    }
    if !materialized_dirs.is_empty() {
        let mut dirs: Vec<PathBuf> = materialized_dirs
            .iter()
            .map(|rel| overlay_target.join(rel))
            .filter(|p| p.is_dir())
            .collect();
        if let Some(existing) = runtime_env.get(OsStr::new("LD_LIBRARY_PATH")) {
            dirs.extend(env::split_paths(existing));
        }
        if let Ok(joined) = env::join_paths(dirs) {
            runtime_env.insert(OsString::from("LD_LIBRARY_PATH"), joined);
        }
    }

    store.count("direct_test_direct", 1);
    if unit_hits > 0 {
        store.count("direct_test_unit_hit", unit_hits);
    }
    if pipelined_starts > 0 {
        store.count("direct_test_pipelined", pipelined_starts);
    }
    store.settle();
    log(
        "direct-test",
        format_args!(
            "running {} ({} dirty crates, {} unit cache hits)",
            exe_path.display(),
            dirty.len(),
            unit_hits
        ),
    );
    let header = format_header(&exe_path);
    let result = crate::tests_cache::run_single_direct(
        args,
        &exe_path,
        &test_cwd,
        test_args,
        runtime_env,
        header.as_deref(),
    );
    // Keep `overlay` alive until `run_single_direct` completes!
    drop(overlay);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(OsString::from).collect()
    }

    #[test]
    fn parses_single_target_direct_test_args_and_rejects_unsupported_flags() {
        let a = words("test -p shiftup-bdd --test bdd -- --tags @visibility");
        let p = parse_direct_test_args(&a, 0, false).expect("single target");
        assert_eq!(p.want_pkg.as_deref(), Some("shiftup-bdd"));
        assert_eq!(p.selector, TestSelector::Integration("bdd".into()));
        assert_eq!(p.profile_dir, "debug");
        assert_eq!(p.test_extra_args, words("--tags @visibility"));
        assert!(p.is_plain_default() || has_build_env_overrides());

        let b = words("test -p leaf --lib works --release -F extra -- --nocapture");
        let pb = parse_direct_test_args(&b, 0, false).expect("lib test");
        assert_eq!(pb.want_pkg.as_deref(), Some("leaf"));
        assert_eq!(pb.selector, TestSelector::Lib);
        assert_eq!(pb.profile_dir, "release");
        assert_eq!(pb.features, vec!["extra"]);
        assert_eq!(pb.test_filter, Some(OsString::from("works")));
        assert_eq!(pb.test_extra_args, words("--nocapture"));
        assert!(!pb.is_plain_default());

        // Unsupported / multi-target / non-executing invocations defer to Cargo.
        for rejected in [
            "test",
            "test --workspace",
            "test -p leaf --test a --test b",
            "test -p leaf --test a --no-run",
            "test -p leaf --doc",
            "test -p leaf --test a -- --list",
            "test -p leaf --test a --message-format=json",
            "test -p leaf --test a --config build.jobs=2",
        ] {
            let w = words(rejected);
            assert!(
                parse_direct_test_args(&w, 0, false).is_none(),
                "should defer to Cargo: {rejected}"
            );
        }
    }

    #[test]
    fn extracts_dynamic_linker_paths_from_rustc_args() {
        let a = words(
            "--crate-name probe -C link-arg=-Wl,--dynamic-linker,/tmp/my-ld.so --codegen=link-arg=-Wl,--dynamic-linker=/tmp/other-ld.so src/lib.rs",
        );
        let found = extract_dynamic_linker_paths(&a, Path::new("/w"));
        assert_eq!(
            found,
            vec![
                PathBuf::from("/tmp/my-ld.so"),
                PathBuf::from("/tmp/other-ld.so")
            ]
        );
    }

    #[test]
    fn classifies_incremental_and_extern_rustc_failures() {
        assert_eq!(
            classify_rustc_failure(b"error: internal compiler error: missing optimized MIR"),
            BuildRustcFallback::Incremental
        );
        assert_eq!(
            classify_rustc_failure(b"error[E0463]: can't find crate for `foo`"),
            BuildRustcFallback::ExternOrLinker
        );
        assert_eq!(
            classify_rustc_failure(
                b"error: crate `shiftup_pdf` required to be available in rlib format, but was not found in this form"
            ),
            BuildRustcFallback::ExternOrLinker
        );
        assert_eq!(
            classify_rustc_failure(
                b"error[E0460]: found possibly newer version of crate `pdf_inspector` which `shiftup_pdf` depends on"
            ),
            BuildRustcFallback::ExternOrLinker
        );
        assert_eq!(
            classify_rustc_failure(b"error: current compile error\n --> tests/verdict.rs:1:1"),
            BuildRustcFallback::None
        );
    }

    #[test]
    fn build_plan_v2_preserves_pinned_and_rmeta_and_refuses_unverified_ws_deps() {
        let mut plan = BuildPlan {
            version: BUILD_PLAN_VERSION,
            recorded_at_secs: 1_700_000_000,
            package_name: "up".into(),
            package_manifest: PathBuf::from("up/Cargo.toml"),
            crate_name: "up".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("up/src/lib.rs"),
            extra_filename: "-0123456789abcdef".into(),
            produced_stem: "libup-0123456789abcdef".into(),
            profile_deps_rel: PathBuf::from("debug/deps"),
            emit_arg: "dep-info,metadata,link".into(),
            primary_artifact_rel: PathBuf::from("debug/deps/libup-0123456789abcdef.rlib"),
            primary_artifact_digest: Some([0x11; 32]),
            primary_rlib_digest: Some([0x22; 32]),
            primary_artifact_size: 4096,
            primary_artifact_mode: 0o644,
            produced_rmeta_rel: Some(PathBuf::from("debug/deps/libup-0123456789abcdef.rmeta")),
            produced_rmeta_digest: Some([0x33; 32]),
            produced_rmeta_size: 1024,
            produced_rmeta_mode: 0o644,
            pinned: true,
            program: PathBuf::from("/usr/bin/rustc"),
            rustc_stamp: [1, 2, 3, 4],
            args: Vec::new(),
            cwd: PathBuf::new(),
            env: Vec::new(),
            out_dir_rel: None,
            sources: Vec::new(),
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            external_guards: Vec::new(),
            watched_env: Vec::new(),
            captured_target_dir: PathBuf::from("/tmp/target"),
            state_recipe: None,
            captured_inc_mark: None,
            exec_target: None,
        };
        let enc = plan.encode().expect("encode v2 BuildPlan");
        let dec = BuildPlan::decode(&enc).expect("decode v2 BuildPlan");
        assert!(dec.pinned);
        assert_eq!(dec.produced_rmeta_size, 1024);
        assert_eq!(dec.produced_rmeta_mode, 0o644);
        assert_eq!(dec.produced_rmeta_digest, Some([0x33; 32]));

        // Legacy v1 `BuildPlan`s lacking `pinned` / `produced_rmeta_size` are rejected.
        plan.version = 1;
        let legacy_enc = plan.encode().expect("encode v1 BuildPlan");
        assert!(BuildPlan::decode(&legacy_enc).is_none());

        // Existing v1 `DirectTestBinding`s remain valid across the 0.22.22 upgrade.
        let binding = DirectTestBinding {
            version: BINDING_VERSION,
            recorded_at_secs: 1_700_000_000,
            target_stem: "suite-0123456789abcdef".into(),
            exec_target: ExecTarget {
                kind: "test".into(),
                target_name: "suite".into(),
                crate_name: "suite".into(),
                pkg_name: "app".into(),
                exe_rel: PathBuf::from("debug/deps/suite-0123456789abcdef"),
                source_rel: None,
                manifest_dir_rel: PathBuf::from("app"),
                test_label: None,
                cargo_exe: None,
                extra_env: Vec::new(),
                lib_dirs: Vec::new(),
            },
        };
        let b_enc = binding.encode().expect("encode v1 DirectTestBinding");
        assert!(DirectTestBinding::decode(&b_enc).is_some());

        // Step 5 guard refuses any workspace crate (by stem OR by workspace crate name)
        // while allowing third-party crates.io dependencies.
        let mut by_stem = HashMap::new();
        by_stem.insert("libup-0123456789abcdef".to_owned(), 0usize);
        let mut is_ws = |name: &str| name == "up" || name == "shiftup_db";
        assert!(is_unverified_workspace_dep(
            Path::new("debug/deps/libup-0123456789abcdef.rmeta"),
            &by_stem,
            &mut is_ws
        ));
        assert!(is_unverified_workspace_dep(
            Path::new(
                "debug/build/shiftup-db/1b7d03342e29df3a/out/libshiftup_db-1b7d03342e29df3a.rmeta"
            ),
            &by_stem,
            &mut is_ws
        ));
        assert!(!is_unverified_workspace_dep(
            Path::new("debug/deps/libserde-aaaaaaaaaaaaaaaa.rmeta"),
            &by_stem,
            &mut is_ws
        ));
    }

    #[test]
    fn pipelined_library_eligibility_and_json_line_parsing() {
        let mut plan = BuildPlan {
            version: BUILD_PLAN_VERSION,
            recorded_at_secs: 1_700_000_000,
            package_name: "up".into(),
            package_manifest: PathBuf::from("up/Cargo.toml"),
            crate_name: "up".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("up/src/lib.rs"),
            extra_filename: "-0123456789abcdef".into(),
            produced_stem: "libup-0123456789abcdef".into(),
            profile_deps_rel: PathBuf::from("debug/deps"),
            emit_arg: "dep-info,metadata,link".into(),
            primary_artifact_rel: PathBuf::from("debug/deps/libup-0123456789abcdef.rlib"),
            primary_artifact_digest: Some([0x11; 32]),
            primary_rlib_digest: Some([0x22; 32]),
            primary_artifact_size: 4096,
            primary_artifact_mode: 0o644,
            produced_rmeta_rel: Some(PathBuf::from("debug/deps/libup-0123456789abcdef.rmeta")),
            produced_rmeta_digest: Some([0x33; 32]),
            produced_rmeta_size: 1024,
            produced_rmeta_mode: 0o644,
            pinned: false,
            program: PathBuf::from("/usr/bin/rustc"),
            rustc_stamp: [1, 2, 3, 4],
            args: vec![b"--crate-type".to_vec(), b"lib".to_vec()],
            cwd: PathBuf::new(),
            env: Vec::new(),
            out_dir_rel: None,
            sources: Vec::new(),
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            external_guards: Vec::new(),
            watched_env: Vec::new(),
            captured_target_dir: PathBuf::from("/tmp/target"),
            state_recipe: None,
            captured_inc_mark: None,
            exec_target: None,
        };
        assert!(is_pure_library(&plan));
        assert!(can_emit_pipelined_rmeta(&plan));

        // Mixed cdylib+lib or test harness or proc-macro must NOT be pipelined.
        let mut cdylib = plan.clone();
        cdylib.args = vec![b"--crate-type=lib,cdylib".to_vec()];
        assert!(!is_pure_library(&cdylib));
        assert!(!can_emit_pipelined_rmeta(&cdylib));

        let mut harness = plan.clone();
        harness.test_harness = true;
        assert!(!is_pure_library(&harness));

        plan.emit_arg = "dep-info,link".into();
        assert!(!can_emit_pipelined_rmeta(&plan));

        // JSON line parser: metadata artifact, non-metadata artifact, diagnostic, raw.
        assert_eq!(
            parse_rustc_json_line(
                r#"{"$message_type":"artifact","artifact":"/tmp/libup.rmeta","emit":"metadata"}"#
            ),
            RustcJsonLine::MetadataArtifact(PathBuf::from("/tmp/libup.rmeta"))
        );
        assert_eq!(
            parse_rustc_json_line(
                r#"{"$message_type":"artifact","artifact":"/tmp/libup.rlib","emit":"link"}"#
            ),
            RustcJsonLine::Ignore
        );
        assert_eq!(
            parse_rustc_json_line(
                r#"{"$message_type":"diagnostic","rendered":"warning: unused\n"}"#
            ),
            RustcJsonLine::RenderedDiagnostic("warning: unused\n".into())
        );
        assert_eq!(
            parse_rustc_json_line("ld: error: undefined symbol"),
            RustcJsonLine::Raw("ld: error: undefined symbol".into())
        );

        // `rewrite_build_extern_arg` uses pipelined `.rmeta` while upstream `.rlib` is in flight.
        let roots = Roots {
            work: Root::new(Path::new("/w")),
            target: Root::target(Path::new("/t")),
        };
        let produced = HashMap::new();
        let mut pipe_rmeta = HashMap::new();
        pipe_rmeta.insert(
            "libup-0123456789abcdef".into(),
            PathBuf::from("/ov/meta/libup-0123456789abcdef/libup-0123456789abcdef.rmeta"),
        );
        let rewritten = rewrite_build_extern_arg(
            b"up=/t/debug/deps/libup-0123456789abcdef.rlib",
            &roots,
            &produced,
            Some(&pipe_rmeta),
            &HashSet::new(),
            Path::new("/ov/target"),
            Path::new("/t"),
        );
        assert_eq!(
            rewritten,
            b"up=/ov/meta/libup-0123456789abcdef/libup-0123456789abcdef.rmeta"
        );
    }

    #[test]
    fn capture_rustc_pipelined_fires_callback_before_child_exits() {
        let dir = tempfile::tempdir().unwrap();
        let rmeta = dir.path().join("libup-0123456789abcdef.rmeta");
        let gate = dir.path().join("gate");
        fs::write(&rmeta, b"fake rmeta bytes").unwrap();

        // Child emits the metadata artifact JSON line and a diagnostic, then
        // blocks until `on_metadata` creates `gate` (proving the callback fires
        // concurrently while the child is still alive, with zero timing flake).
        let script = dir.path().join("fake-rustc.sh");
        fs::write(
            &script,
            concat!(
                "#!/bin/sh\n",
                "printf '{\"$message_type\":\"artifact\",\"artifact\":\"%s\",\"emit\":\"metadata\"}\\n' \"$1\" >&2\n",
                "printf '{\"$message_type\":\"diagnostic\",\"rendered\":\"warning: demo\\\\n\"}\\n' >&2\n",
                "i=0\n",
                "while [ ! -f \"$2\" ] && [ \"$i\" -lt 200 ]; do\n",
                "  sleep 0.01\n",
                "  i=$((i + 1))\n",
                "done\n",
                "test -f \"$2\"\n",
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut cmd = Command::new(&script);
        cmd.arg(&rmeta).arg(&gate);
        let mut callback_seen = None;
        let (code, ok, stderr) = capture_rustc_pipelined(cmd, dir.path(), |p| {
            callback_seen = Some(p.to_path_buf());
            let _ = fs::write(&gate, b"go");
        })
        .unwrap();

        assert_eq!(code, 0);
        assert!(ok, "child should see gate file created during callback");
        assert_eq!(callback_seen.as_deref(), Some(rmeta.as_path()));
        assert_eq!(String::from_utf8_lossy(&stderr), "warning: demo\n");
    }
}
