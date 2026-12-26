//! Direct Cargo-free single-target `jato test` (`BuildPlan`).
//!
//! Eliminates Cargo startup, `.package-cache`/`.cargo-lock` contention,
//! workspace scanning, and whole-build staging on `.rs`-only edit loops for
//! single-target test invocations (`jato test -p <pkg> --test <name>`, `--lib`,
//! `--bin <name>`, `--example <name>`):
//! - Every successful linked (`--emit=...link...`) workspace `rustc`
//!   compilation automatically records a compact `BuildPlan` into
//!   `index-v3.mdbx` (`check_plans`, disjoint scope tags `7..=11`), keyed by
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

pub(crate) mod run;

use crate::cas::Store;
use crate::command::{Job, Scope, is_clippy_program, log};
use crate::diag::{
    CompilerInputs, FingerprintedSources, GuardCheck, GuardFile, SourceDigests, SourceEntry,
    artifact_crate_name, capture_unit_inc_mark, digest_file_fast, digest_stamped_file,
    discover_local_repo_crates, extract_target_rel_from_search_arg, finalize_staged_inc_session,
    newest_completed_session, now_secs, observed_plan_guards, parse_build_script_output,
    parse_depfile_sources, profile_dir_of, program_stamp, resolve_program_path, resolve_target_dir,
    write_atomic_bytes,
};
use crate::direct_exec::{ExecTarget, ReadyExec, TestSelector};
use crate::discovery::WorkspaceDiscovery;
use crate::facts::{Facts, ParallelLinker};
use crate::manifest::State;
use crate::observe::Stamp;
use crate::overlay::{DirectRecord, IncIdentity};
use crate::roots::{self, PlanLocation, Root, Roots};
use crate::scan::{self, Digest};
use crate::stamps::TestFallback;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

// A direct compilation uses the current caller and explicit package exports.
const BUILD_PLAN_VERSION: u32 = crate::command::TEST_PLAN_EPOCH;
const BINDING_VERSION: u32 = 4;
const UNIT_CACHE_VERSION: u32 = crate::command::DIRECT_UNIT_EPOCH;
const SUMMARY_LIMIT: usize = 64 << 10;
const LEGACY_BUILD_PLAN_MAGIC: &[u8; 4] = b"JBP1";
const BINDING_MAGIC: &[u8; 4] = b"JTB1";

/// Disjoint key prefixes inside `index-v3.mdbx`'s `check_plans` sub-DB
/// (`diag.rs` uses `0, 1, 3, 4, 5, 6`; `direct_exec.rs` uses `2`).
const SCOPE_BUILD_WS: u8 = 7;
const SCOPE_BUILD_REPO: u8 = 8;
const SCOPE_TEST_BIND_WS: u8 = 9;
const SCOPE_TEST_BIND_REPO: u8 = 10;
// A second key for the most recent discovery on this checkout. It is
// never consulted for selecting an executable, only to reuse guards.
const SCOPE_DISCOVERY: u8 = 11;
// A build script has an ordinary linked compiler plan but cannot be
// selected as a test or a library. Cargo can give it another file name.
pub(crate) const SCOPE_SCRIPT: u8 = 12;

const REPO_BUILD_VARIANTS: usize = 24;
const PLAN_MAX_AGE_SECS: u64 = crate::plans::KEPT_FOR;
const OVERLAY_DEFAULT_MAX_AGE_SECS: u64 = 24 * 3600;
const OVERLAY_MAX_DIRS: usize = 32;
const SHARED_MAX_ENTRIES: usize = 256;
const SHARED_MAX_BYTES: u64 = 8 << 30;
const INC_COPY_CAP_BYTES: u64 = 64 << 20;

// ---- persisted schemas -----------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PlanExtern {
    name: String,
    target_rel: PathBuf,
    stem: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TargetDep {
    rel_path: PathBuf,
    digest: Digest,
    #[serde(default)]
    rlib_digest: Option<Digest>,
    size: u64,
    mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BuildPlan {
    version: u32,
    /// A clean unit is skipped on a direct test. Its compiler may have
    /// printed a warning since Cargo last launched the harness.
    compiler_messages: bool,
    /// Cargo replays script warnings even when the compiler runs again.
    script_warnings: bool,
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
    #[serde(default)]
    marker: crate::overlay::PackageMarker,
    program: PathBuf,
    rustc_stamp: [u64; 4],
    args: Vec<Vec<u8>>,
    cwd: PathBuf,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    #[serde(default)]
    env_defaults: Vec<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    required_overrides: Vec<Vec<u8>>,
    out_dir_rel: Option<PathBuf>,
    sources: Vec<SourceEntry>,
    externs: Vec<PlanExtern>,
    target_deps: Vec<TargetDep>,
    guard_files: Vec<GuardFile>,
    #[serde(default)]
    external_guards: Vec<GuardFile>,
    #[serde(default)]
    watched_env: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// The link and the path it led to when Cargo ran this compiler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_alias: Option<Digest>,
    captured_target_dir: PathBuf,
    #[serde(default)]
    state_recipe: Option<Digest>,
    #[serde(default)]
    captured_inc_mark: Option<[u8; 8]>,
    #[serde(default)]
    exec_target: Option<ExecTarget>,
}

// Keep the small facts needed for selection with the compiler plan,
// under the same transaction and checksum. No side index to maintain.
// A selected plan must also reproduce this summary from its full body.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct PlanSummary {
    id: [u8; 16],
    lock: [u8; 8],
    variant: [u8; 4],
    recorded_at_secs: u64,
    package_manifest: PathBuf,
    package_digest: Option<Digest>,
    package_name: String,
    crate_root: PathBuf,
    crate_name: String,
    test_harness: bool,
    library: bool,
    produced_stem: String,
}

impl PlanSummary {
    fn indexed_at(&self, key: &[u8], root: &Path) -> bool {
        match key.first().copied() {
            Some(SCOPE_BUILD_WS) => key == build_ws_key(root, &self.id),
            Some(SCOPE_BUILD_REPO) => {
                key == build_repo_key(root, &self.lock, &self.id, &self.variant)
            }
            _ => false,
        }
    }
}

/// When a plan in the index says it was made, by the summary at its head
/// and without reading the rest. One in the form before this says nothing.
pub(crate) fn plan_made_at(stored: &[u8]) -> Option<u64> {
    let mut record = crate::wire::Reader(stored.strip_prefix(crate::command::BUILD_PLAN_EPOCH)?);
    record.digest().ok()?;
    let summary = record.bytes().ok()?;
    if summary.len() > SUMMARY_LIMIT {
        return None;
    }
    let summary: PlanSummary = serde_json::from_slice(summary).ok()?;
    Some(summary.recorded_at_secs)
}

fn checked_parts(bytes: &[u8]) -> Option<(Digest, &[u8], &[u8])> {
    let mut record = crate::wire::Reader(bytes.strip_prefix(crate::command::BUILD_PLAN_EPOCH)?);
    let expected = record.digest().ok()?;
    if *blake3::hash(record.0).as_bytes() != expected {
        return None;
    }
    let summary = record.bytes().ok()?;
    if summary.len() > SUMMARY_LIMIT || record.0.is_empty() {
        return None;
    }
    Some((expected, summary, record.0))
}

// Only the compact selection evidence outlives the index read. Keep
// legacy records whole until they can be decoded outside the snapshot.
struct PlanHeader {
    key: Vec<u8>,
    checksum: Digest,
    data: Vec<u8>,
    legacy: bool,
}

impl PlanHeader {
    fn copy(key: &[u8], bytes: &[u8]) -> Option<Self> {
        let legacy = bytes.starts_with(LEGACY_BUILD_PLAN_MAGIC);
        let (checksum, data) = if legacy {
            (*blake3::hash(bytes).as_bytes(), bytes)
        } else {
            let (checksum, summary, _) = checked_parts(bytes)?;
            (checksum, summary)
        };
        Some(Self {
            key: key.to_vec(),
            checksum,
            data: data.to_vec(),
            legacy,
        })
    }

    fn list(store: &Store, prefix: &[u8]) -> Option<Vec<Self>> {
        let records = store.copy_plan_records(prefix, Self::copy).ok()?;
        Some(records.into_iter().flatten().collect())
    }

    fn indexed<'a>(&'a self, root: &Path, store: &'a Store) -> Option<PlanRecord<'a>> {
        if self.legacy {
            return PlanRecord::indexed(&self.data, &self.key, root);
        }
        let summary: PlanSummary = serde_json::from_slice(&self.data).ok()?;
        summary.indexed_at(&self.key, root).then_some(PlanRecord {
            summary,
            body: PlanBody::Deferred {
                header: self,
                store,
            },
        })
    }
}

enum PlanBody<'a> {
    Compressed(&'a [u8]),
    Deferred {
        header: &'a PlanHeader,
        store: &'a Store,
    },
    Legacy(Box<BuildPlan>),
}

struct PlanRecord<'a> {
    summary: PlanSummary,
    body: PlanBody<'a>,
}

impl<'a> PlanRecord<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        if let Some(body) = bytes.strip_prefix(LEGACY_BUILD_PLAN_MAGIC) {
            let plan = BuildPlan::decode_body(body)?;
            return Some(Self {
                summary: plan.summary(),
                body: PlanBody::Legacy(Box::new(plan)),
            });
        }
        let (_, summary, body) = checked_parts(bytes)?;
        Some(Self {
            summary: serde_json::from_slice(summary).ok()?,
            body: PlanBody::Compressed(body),
        })
    }

    fn indexed(bytes: &'a [u8], key: &[u8], root: &Path) -> Option<Self> {
        let record = Self::read(bytes)?;
        record.summary.indexed_at(key, root).then_some(record)
    }

    fn into_plan(self) -> Option<BuildPlan> {
        let owned;
        let bytes = match self.body {
            PlanBody::Deferred { header, store } => {
                // The key can be replaced between these two snapshots, even
                // by a different compiler command with an identical summary.
                owned = store.get_check_plan(&header.key)?;
                let (checksum, _, body) = checked_parts(&owned)?;
                if checksum != header.checksum {
                    return None;
                }
                body
            }
            PlanBody::Legacy(plan) => return Some(*plan),
            PlanBody::Compressed(bytes) => bytes,
        };
        let plan = BuildPlan::decode_body(bytes)?;
        (plan.summary() == self.summary).then_some(plan)
    }
}

fn plan_version(args: &[Vec<u8>], overrides: &[Vec<u8>]) -> u32 {
    if crate::overlay::tracks_unused_externs(args) {
        crate::command::TEST_EXTERN_EPOCH
    } else if overrides.is_empty() {
        BUILD_PLAN_VERSION
    } else {
        crate::command::TEST_OVERRIDE_EPOCH
    }
}

fn target_id_hash(
    test_harness: bool,
    package_name: &str,
    crate_name: &str,
    target_kind: &str,
    crate_root: &Path,
) -> [u8; 16] {
    let mut h = blake3::Hasher::new_derive_key("jato build_plan target v1");
    h.update(&[u8::from(test_harness)]);
    h.update(package_name.as_bytes());
    h.update(&[0]);
    h.update(crate_name.as_bytes());
    h.update(&[0]);
    h.update(target_kind.as_bytes());
    h.update(&[0]);
    h.update(crate_root.as_os_str().as_bytes());
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

fn plan_key_hash(id: [u8; 16], produced_stem: &str) -> [u8; 16] {
    let mut h = blake3::Hasher::new_derive_key("jato build_plan key v1");
    h.update(&id);
    h.update(&[0]);
    h.update(produced_stem.as_bytes());
    h.finalize().as_bytes()[..16].try_into().unwrap()
}

impl BuildPlan {
    fn library(&self) -> bool {
        !self.test_harness && matches!(self.target_kind.as_str(), "lib" | "proc-macro")
    }

    fn summary(&self) -> PlanSummary {
        PlanSummary {
            id: self.plan_key_hash(),
            lock: self.lock_hash(),
            variant: self.repo_variant_hash(),
            recorded_at_secs: self.recorded_at_secs,
            package_manifest: self.package_manifest.clone(),
            package_digest: package_digest(self),
            package_name: self.package_name.clone(),
            crate_root: self.crate_root.clone(),
            crate_name: self.crate_name.clone(),
            test_harness: self.test_harness,
            library: self.library(),
            produced_stem: self.produced_stem.clone(),
        }
    }

    fn decode_indexed(bytes: &[u8], key: &[u8], root: &Path) -> Option<Self> {
        PlanRecord::indexed(bytes, key, root)?.into_plan()
    }

    fn target_id_hash(&self) -> [u8; 16] {
        target_id_hash(
            self.test_harness,
            &self.package_name,
            &self.crate_name,
            &self.target_kind,
            &self.crate_root,
        )
    }

    fn plan_key_hash(&self) -> [u8; 16] {
        plan_key_hash(self.target_id_hash(), &self.produced_stem)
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
        if let Some(alias) = self.target_alias {
            h.update(&alias);
        }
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
        for key in &self.required_overrides {
            crate::command::field(&mut h, key);
        }
        h.finalize().as_bytes()[..4].try_into().unwrap()
    }

    // Rustc arguments and environment strings, observed files and compiler
    // digests dominate a linked plan. Keep these as bytes rather than
    // expanding each one to hundreds of decimal numbers in JSON.
    fn into_body(mut self) -> Option<Vec<u8>> {
        let args = std::mem::take(&mut self.args);
        let env = std::mem::take(&mut self.env);
        let guards = std::mem::take(&mut self.guard_files);
        let deps = std::mem::take(&mut self.target_deps);
        let sources = std::mem::take(&mut self.sources);
        let mut w = crate::wire::Writer(crate::command::TEST_PLAN_BODY_EPOCH.to_vec());
        w.bytes(&serde_json::to_vec(&self).ok()?);
        w.number(args.len() as u64);
        for arg in args {
            w.bytes(&arg);
        }
        w.number(env.len() as u64);
        for (name, value) in env {
            w.bytes(&name);
            w.bytes(&value);
        }
        w.number(guards.len() as u64);
        for guard in guards {
            w.0.push(guard.check as u8);
            w.bytes(guard.rel_path.to_str()?.as_bytes());
            w.optional(guard.digest.as_ref().map(Digest::as_slice));
        }
        w.number(deps.len() as u64);
        for dep in deps {
            w.bytes(dep.rel_path.to_str()?.as_bytes());
            w.0.extend_from_slice(&dep.digest);
            w.optional(dep.rlib_digest.as_ref().map(Digest::as_slice));
            w.number(dep.size);
            w.number(dep.mode.into());
        }
        w.number(sources.len() as u64);
        for source in sources {
            w.bytes(source.rel_path.to_str()?.as_bytes());
            w.0.extend_from_slice(&source.digest);
        }
        (w.0.len() <= 16 << 20).then_some(w.0)
    }

    fn from_body(raw: &[u8]) -> Option<Self> {
        let (data, compact_sources) = if let Some(data) =
            raw.strip_prefix(crate::command::TEST_PLAN_BODY_EPOCH)
        {
            (data, true)
        } else if let Some(data) = raw.strip_prefix(crate::command::LEGACY_TEST_PLAN_BODY_EPOCH) {
            (data, false)
        } else {
            return serde_json::from_slice(raw).ok();
        };
        let mut r = crate::wire::Reader(data);
        let mut plan: Self = serde_json::from_slice(r.bytes().ok()?).ok()?;
        if !plan.args.is_empty()
            || !plan.env.is_empty()
            || !plan.guard_files.is_empty()
            || !plan.target_deps.is_empty()
            || (compact_sources && !plan.sources.is_empty())
        {
            return None;
        }
        for _ in 0..r.count().ok()? {
            plan.args.push(r.bytes().ok()?.to_vec());
        }
        for _ in 0..r.count().ok()? {
            plan.env
                .push((r.bytes().ok()?.to_vec(), r.bytes().ok()?.to_vec()));
        }
        let digest = |r: &mut crate::wire::Reader<'_>| -> Option<Option<Digest>> {
            r.optional().ok()?.map(Digest::try_from).transpose().ok()
        };
        for _ in 0..r.count().ok()? {
            plan.guard_files.push(GuardFile {
                check: GuardCheck::decode(r.byte().ok()?)?,
                rel_path: std::str::from_utf8(r.bytes().ok()?).ok()?.into(),
                digest: digest(&mut r)?,
            });
        }
        for _ in 0..r.count().ok()? {
            plan.target_deps.push(TargetDep {
                rel_path: std::str::from_utf8(r.bytes().ok()?).ok()?.into(),
                digest: r.digest().ok()?,
                rlib_digest: digest(&mut r)?,
                size: r.number().ok()?,
                mode: r.number().ok()?.try_into().ok()?,
            });
        }
        if compact_sources {
            for _ in 0..r.count().ok()? {
                plan.sources.push(SourceEntry {
                    rel_path: std::str::from_utf8(r.bytes().ok()?).ok()?.into(),
                    digest: r.digest().ok()?,
                });
            }
        }
        r.0.is_empty().then_some(plan)
    }

    #[cfg(test)]
    fn encode(&self) -> Option<Vec<u8>> {
        self.clone().into_record()
    }

    fn into_record(self) -> Option<Vec<u8>> {
        let info = serde_json::to_vec(&self.summary()).ok()?;
        let body = self.into_body()?;
        let mut comp = zstd::bulk::Compressor::new(1).ok()?;
        comp.include_checksum(true).ok()?;
        let compressed = comp.compress(&body).ok()?;
        if info.len() > SUMMARY_LIMIT {
            return None;
        }
        let mut out = crate::wire::Writer(Vec::with_capacity(40 + info.len() + compressed.len()));
        out.0.extend_from_slice(crate::command::BUILD_PLAN_EPOCH);
        out.0.resize(36, 0);
        out.bytes(&info);
        out.0.extend_from_slice(&compressed);
        let hash = blake3::hash(&out.0[36..]);
        out.0[4..36].copy_from_slice(hash.as_bytes());
        Some(out.0)
    }

    #[cfg(test)]
    fn decode(bytes: &[u8]) -> Option<Self> {
        PlanRecord::read(bytes)?.into_plan()
    }

    fn decode_body(rest: &[u8]) -> Option<Self> {
        let raw = crate::wire::decompress_record(rest, 16 << 20).ok()?;
        let plan = Self::from_body(&raw)?;
        let expected = plan_version(&plan.args, &plan.required_overrides)
            | crate::diag::script_version(plan.out_dir_rel.as_deref());
        (plan.version & !crate::command::UNCHECKED_TARGET_READ == expected
            && (plan.out_dir_rel.is_none()
                || crate::diag::has_script_guard(&plan.guard_files, &plan.package_manifest)))
        .then_some(plan)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DirectTestBinding {
    version: u32,
    // A previous Cargo diagnostic can come from any unit in the
    // selection, including a build script. Require the full transcript.
    needs_diagnostics: bool,
    recorded_at_secs: u64,
    target_stem: String,
    selection: [u8; 16],
    layout: Digest,
    discovery: WorkspaceDiscovery,
    configuration: Digest,
    dependencies: BTreeMap<PathBuf, Digest>,
    // Cargo can replace target/debug/<name> with a different selection
    // while leaving this test and all its original dependencies in place.
    #[serde(default)]
    binaries: Vec<(Vec<u8>, Digest)>,
    exec_target: ExecTarget,
}

impl WorkspaceDiscovery {
    fn key(work: &Path) -> [u8; 33] {
        let mut key = [SCOPE_DISCOVERY; 33];
        key[1..].copy_from_slice(&root_hash(crate::command::DISCOVERY_EPOCH, work));
        key
    }

    fn test_identity(
        work: &Path,
        parsed: &DirectTestArgs,
        config: &crate::overlay::CargoConfig,
    ) -> Option<Digest> {
        Self::identity(
            work,
            &env::current_dir().ok()?,
            parsed.toolchain.as_deref(),
            config,
        )
    }

    fn capture(
        work: &Path,
        parsed: &DirectTestArgs,
        config: &crate::overlay::CargoConfig,
        store: &Store,
    ) -> Option<Self> {
        let identity = Self::test_identity(work, parsed, config)?;
        if let Some(bytes) = store.get_check_plan(&Self::key(work))
            && let Some(previous) = DirectTestBinding::decode(&bytes)
            && now_secs().saturating_sub(previous.recorded_at_secs) <= PLAN_MAX_AGE_SECS
            && previous.discovery.identity == identity
            && previous.discovery.holds(work, store)
        {
            log(
                "direct-test",
                format_args!("reused verified workspace discovery"),
            );
            return Some(previous.discovery);
        }
        log(
            "direct-test",
            format_args!("observing Cargo workspace discovery"),
        );
        use crate::observe;
        let (program, unset) = crate::cargo_program().ok()?;
        let mut cmd = Command::new(program);
        if unset {
            cmd.env_remove("CARGO");
        }
        if let Some(toolchain) = &parsed.toolchain {
            cmd.arg(toolchain);
        }
        cmd.args(["metadata", "--format-version=1", "--no-deps", "--offline"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let config = Self::config(work, store);
        let (mut child, observer) = observe::spawn(&mut cmd, config).ok()?;
        let status = child.wait();
        let report = observer.finish();
        if !status.ok()?.success() {
            return None;
        }
        Self::from_report(work, store, identity, report)
    }
}

const SELECTION_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    ".cargo/config.toml",
    ".cargo/config",
    "rust-toolchain.toml",
    "rust-toolchain",
];

// A later command can replace a BuildPlan under the very same stem.
// For instance, --ignore-rust-version can refresh a test after a manifest
// edit without revalidating an earlier ordinary Cargo selection. Tie the
// binding to the manifests and settings in its verified compiler plan.
fn selection_configuration(
    manifest: &Path,
    taken: &[crate::settings::Taken],
    mut read: impl FnMut(&Path) -> Option<Digest>,
) -> Option<Digest> {
    let mut h = blake3::Hasher::new();
    crate::command::field(&mut h, manifest.as_os_str().as_bytes());
    h.update(&read(manifest)?);
    for file in SELECTION_FILES {
        match read(Path::new(file)) {
            Some(digest) => {
                h.update(&[1]);
                h.update(&digest);
            }
            None if *file == "Cargo.toml" => return None,
            None => {
                h.update(&[0]);
            }
        }
    }
    // What the settings take in counts as much as they do. Which files
    // those are they say themselves.
    for file in taken {
        crate::command::field(&mut h, file.name.as_bytes());
        match read(&Path::new(".cargo").join(&file.name)) {
            Some(digest) => {
                h.update(&[1]);
                h.update(&digest);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    Some(*h.finalize().as_bytes())
}

fn capture_configuration(work: &Path, package: &Path, store: &Store) -> Option<Digest> {
    let taken = crate::settings::taken_in(&work.join(".cargo"));
    selection_configuration(&package.join("Cargo.toml"), &taken, |rel| {
        digest_file_fast(&work.join(rel), store.stamps())
    })
}

// A package can gain a target without editing any manifest or any
// previously compiled file. Observe the shape of the package when Cargo
// selects the test. This guard can only send a selection back to Cargo.
// Compiler plans still verify the contents of the files they used.
fn target_layout(package: &Path) -> Option<Digest> {
    let mut hash = blake3::Hasher::new();
    for path in ["src/main.rs", "src/lib.rs", "build.rs"] {
        hash.update(&[u8::from(package.join(path).try_exists().ok()?)]);
    }
    let mut left = 8192usize;
    for path in ["src/bin", "tests", "examples", "benches"] {
        let dir = match fs::read_dir(package.join(path)) {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                hash.update(&[0]);
                continue;
            }
            Err(_) => return None,
        };
        let mut entries = Vec::new();
        for item in dir {
            left = left.checked_sub(1)?;
            let item = item.ok()?;
            let kind = item.file_type().ok()?;
            let state = if kind.is_dir() {
                1 + u8::from(item.path().join("main.rs").try_exists().ok()?)
            } else if kind.is_file() {
                0
            } else {
                return None;
            };
            entries.push((item.file_name(), state));
        }
        entries.sort_unstable();
        hash.update(&[1]);
        hash.update(&(entries.len() as u64).to_le_bytes());
        for (name, state) in entries {
            crate::command::field(&mut hash, name.as_bytes());
            hash.update(&[state]);
        }
    }
    Some(*hash.finalize().as_bytes())
}

fn package_digest(plan: &BuildPlan) -> Option<Digest> {
    plan.guard_files
        .iter()
        .find(|g| g.check == GuardCheck::Contents && g.rel_path == plan.package_manifest)
        .and_then(|g| g.digest)
}

// A later Cargo invocation can replace an upstream plan without
// changing any filename in the test program's dependency graph. Retain
// the observed workspace manifests at selection time. Only the packages
// reached by this particular test need to match when running it.
fn dependency_manifests(
    work: &Path,
    store: &Store,
    discovery: &WorkspaceDiscovery,
    mut inspect_test: impl FnMut(PlanRecord<'_>) -> Option<()>,
) -> Option<BTreeMap<PathBuf, Digest>> {
    // A sibling worktree can reuse an upstream compilation without
    // ever seeing its compiler locally. Cargo's discovery still read
    // the manifest. Keep that digest, and fill in any other packages
    // observed during compilation (for example, excluded path crates).
    let mut manifests: BTreeMap<_, _> = discovery
        .manifests()
        .map(|(path, digest)| (path.to_owned(), digest))
        .collect();
    for header in PlanHeader::list(store, &build_ws_prefix(work))? {
        let Some(record) = header.indexed(work, store) else {
            continue;
        };
        if record.summary.test_harness {
            inspect_test(record)?;
            continue;
        }
        let plan = record.summary;
        if manifests.contains_key(&plan.package_manifest) {
            continue;
        }
        let Some(digest) = plan.package_digest else {
            continue;
        };
        if plan
            .package_manifest
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
            && digest_file_fast(&work.join(&plan.package_manifest), store.stamps()) == Some(digest)
        {
            manifests.insert(plan.package_manifest, digest);
        }
    }
    Some(manifests)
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
        let raw = crate::wire::decompress_record(rest, 4 << 20).ok()?;
        let binding: Self = serde_json::from_slice(&raw).ok()?;
        (binding.version == Self::version_for(&binding.exec_target)).then_some(binding)
    }

    fn version_for(target: &ExecTarget) -> u32 {
        if target.required_overrides.is_empty() {
            BINDING_VERSION
        } else {
            crate::command::BINDING_OVERRIDE_EPOCH
        }
    }

    fn same_content(&self, other: &Self) -> bool {
        let Self {
            version,
            needs_diagnostics,
            recorded_at_secs: _,
            target_stem,
            selection,
            layout,
            discovery,
            configuration,
            dependencies,
            binaries,
            exec_target,
        } = self;
        *version == other.version
            && *needs_diagnostics == other.needs_diagnostics
            && *target_stem == other.target_stem
            && *selection == other.selection
            && *layout == other.layout
            && *discovery == other.discovery
            && *configuration == other.configuration
            && *dependencies == other.dependencies
            && *binaries == other.binaries
            && *exec_target == other.exec_target
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedArtifact {
    name: String,
    size: u64,
    digest: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedBuildUnitMeta {
    observed: CompilerInputs,
    version: u32,
    fingerprint: Digest,
    location: Option<Digest>,
    primary: CachedArtifact,
    primary_rlib_digest: Option<Digest>,
    primary_mode: u32,
    rmeta: Option<CachedArtifact>,
    /// Workspace-relative extra input files learned from `rustc`'s `.d` depfile
    /// (catches newly added `mod foo;` files not in the original `BuildPlan`).
    dep_inputs: Vec<(PathBuf, Digest)>,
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

// An asynchronous recorder can reach a name after Cargo replaces it.
// Only the digest of the very same archive can stand in for its raw bytes.
fn recorded_rlib_digest(
    path: &Path,
    raw: &Digest,
    stamps: &crate::stamps::StampCache,
) -> Option<Digest> {
    if path.extension() != Some(OsStr::new("rlib")) {
        return None;
    }
    let key = crate::stamps::rlib_by_raw_key(raw);
    if let Some(d) = stamps.get(&key) {
        return Some(d);
    }
    let stamp = rlib_stamp(path)?;
    let d = rlib_digest_at(path, stamp, stamps)?;
    if digest_stamped_file(path, stamp, stamps)? != *raw {
        return None;
    }
    stamps.put(&key, d);
    Some(d)
}

fn rlib_stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    meta.is_file().then(|| Stamp::of(&meta))
}

fn rlib_digest_fast(path: &Path, stamps: &crate::stamps::StampCache) -> Option<Digest> {
    if path.extension() != Some(OsStr::new("rlib")) {
        return None;
    }
    rlib_digest_at(path, rlib_stamp(path)?, stamps)
}

fn rlib_digest_at(path: &Path, stamp: Stamp, stamps: &crate::stamps::StampCache) -> Option<Digest> {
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
    let (d, read) = scan::digest_rlib(path).ok()??;
    if read != stamp {
        return None;
    }
    stamps.put(&tagged, d);
    if let Some(raw) = stamps.get(&stamp) {
        stamps.put(&crate::stamps::rlib_by_raw_key(&raw), d);
    }
    Some(d)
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

fn enrich_plan_from_existing(plan: &mut BuildPlan, existing: &BuildPlan) {
    if existing.target_alias != plan.target_alias
        || existing.produced_stem != plan.produced_stem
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

impl BuildPlan {
    fn has_target_guard(&self) -> bool {
        !self.captured_target_dir.as_os_str().is_empty()
            && self
                .guard_files
                .iter()
                .chain(self.external_guards.iter())
                .any(|g| {
                    g.rel_path.is_absolute() && g.rel_path.starts_with(&self.captured_target_dir)
                })
    }

    fn eq_fields(&self, other: &Self, shared: bool) -> bool {
        let Self {
            version,
            compiler_messages,
            script_warnings,
            recorded_at_secs: _,
            package_name,
            package_manifest,
            crate_name,
            target_kind,
            test_harness,
            crate_root,
            extra_filename,
            produced_stem,
            profile_deps_rel,
            emit_arg,
            primary_artifact_rel,
            primary_artifact_digest,
            primary_rlib_digest,
            primary_artifact_size,
            primary_artifact_mode,
            produced_rmeta_rel,
            produced_rmeta_digest,
            produced_rmeta_size,
            produced_rmeta_mode,
            pinned,
            marker,
            program,
            rustc_stamp,
            args,
            cwd,
            env,
            env_defaults,
            required_overrides,
            out_dir_rel,
            sources,
            externs,
            target_deps,
            guard_files,
            external_guards,
            watched_env,
            target_alias,
            captured_target_dir,
            state_recipe,
            captured_inc_mark,
            exec_target,
        } = self;
        *version == other.version
            && *compiler_messages == other.compiler_messages
            && *script_warnings == other.script_warnings
            && *package_name == other.package_name
            && *package_manifest == other.package_manifest
            && *crate_name == other.crate_name
            && *target_kind == other.target_kind
            && *test_harness == other.test_harness
            && *crate_root == other.crate_root
            && *extra_filename == other.extra_filename
            && *produced_stem == other.produced_stem
            && *profile_deps_rel == other.profile_deps_rel
            && *emit_arg == other.emit_arg
            && *primary_artifact_rel == other.primary_artifact_rel
            && *primary_artifact_digest == other.primary_artifact_digest
            && *primary_rlib_digest == other.primary_rlib_digest
            && *primary_artifact_size == other.primary_artifact_size
            && *primary_artifact_mode == other.primary_artifact_mode
            && *produced_rmeta_rel == other.produced_rmeta_rel
            && *produced_rmeta_digest == other.produced_rmeta_digest
            && *produced_rmeta_size == other.produced_rmeta_size
            && *produced_rmeta_mode == other.produced_rmeta_mode
            && *pinned == other.pinned
            && *marker == other.marker
            && *program == other.program
            && *rustc_stamp == other.rustc_stamp
            && *args == other.args
            && *cwd == other.cwd
            && *env == other.env
            && *env_defaults == other.env_defaults
            && *required_overrides == other.required_overrides
            && *out_dir_rel == other.out_dir_rel
            && *sources == other.sources
            && *externs == other.externs
            && *target_deps == other.target_deps
            && *guard_files == other.guard_files
            && *external_guards == other.external_guards
            && *watched_env == other.watched_env
            && *target_alias == other.target_alias
            && *state_recipe == other.state_recipe
            && *exec_target == other.exec_target
            && (shared
                || (*captured_target_dir == other.captured_target_dir
                    && *captured_inc_mark == other.captured_inc_mark))
    }

    fn same_content(&self, other: &Self) -> bool {
        self.eq_fields(other, false)
    }

    fn covers_shared(&self, other: &Self) -> bool {
        if !crate::plans::fresh_enough(self.recorded_at_secs, other.recorded_at_secs) {
            return false;
        }
        if self.same_content(other) {
            return true;
        }
        if self.captured_target_dir == other.captured_target_dir {
            return false;
        }
        if self.pinned || other.pinned || self.has_target_guard() || other.has_target_guard() {
            return false;
        }
        if !self.eq_fields(other, true) {
            return false;
        }
        if other.captured_inc_mark.is_some()
            && (self.captured_inc_mark.is_none()
                || (self.state_recipe.is_none() && !self.captured_target_dir.is_dir()))
        {
            return false;
        }
        true
    }
}

fn prepare_build_plan(
    store: &Store,
    canon_work: &Path,
    mut plan: BuildPlan,
    write: &mut crate::cas::PlanWrite,
) {
    let pkey = plan.plan_key_hash();
    let ws_key = build_ws_key(canon_work, &pkey);
    if let Some(git_dir) = crate::ra::git_common_dir(canon_work) {
        let lock_hash = plan.lock_hash();
        let repo_prefix = build_repo_plan_prefix(&git_dir, &lock_hash, &pkey);
        let repo_key = build_repo_key(&git_dir, &lock_hash, &pkey, &plan.repo_variant_hash());
        let existing = store.plan_variants_for_write(&repo_prefix, &repo_key, REPO_BUILD_VARIANTS);
        let mut keep_others: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut deletes: Vec<Vec<u8>> = Vec::new();
        let mut existing_repo = None;
        for (k, v) in existing {
            if k.as_slice() == repo_key.as_slice() {
                if let Some(prev) = BuildPlan::decode_indexed(&v, &k, &git_dir) {
                    enrich_plan_from_existing(&mut plan, &prev);
                    existing_repo = Some(prev);
                }
                continue;
            }
            let ts =
                PlanRecord::indexed(&v, &k, &git_dir).map_or(0, |p| p.summary.recorded_at_secs);
            keep_others.push((ts, k));
        }
        let write_repo = !existing_repo
            .as_ref()
            .is_some_and(|prev| prev.covers_shared(&plan));
        let write_ws = !store
            .get_check_plan(&ws_key)
            .and_then(|v| BuildPlan::decode_indexed(&v, &ws_key, canon_work))
            .is_some_and(|prev| {
                crate::plans::fresh_enough(prev.recorded_at_secs, plan.recorded_at_secs)
                    && prev.same_content(&plan)
            });
        if keep_others.len() >= REPO_BUILD_VARIANTS {
            keep_others.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, old_k) in keep_others.into_iter().skip(REPO_BUILD_VARIANTS - 1) {
                deletes.push(old_k);
            }
        }
        let mut keys = Vec::with_capacity(2);
        if write_ws {
            keys.push(ws_key.to_vec());
        }
        if write_repo {
            keys.push(repo_key.to_vec());
        }
        if keys.is_empty() && deletes.is_empty() {
            return;
        }
        let encoded = if keys.is_empty() {
            Vec::new()
        } else {
            let Some(encoded) = plan.into_record() else {
                return;
            };
            encoded
        };
        write.keys = keys;
        write.deletes = deletes;
        write.encoded = encoded;
    } else {
        if store
            .get_check_plan(&ws_key)
            .and_then(|v| BuildPlan::decode_indexed(&v, &ws_key, canon_work))
            .is_some_and(|prev| {
                crate::plans::fresh_enough(prev.recorded_at_secs, plan.recorded_at_secs)
                    && prev.same_content(&plan)
            })
        {
            return;
        }
        if let Some(encoded) = plan.into_record() {
            write.keys.push(ws_key.to_vec());
            write.encoded = encoded;
        }
    }
}

/// Prepare this unit's plan without taking the writer. A hit has no
/// observation report and refreshes only missing or stale plans.
pub fn prepare_unit_plan(
    job: &Job,
    store: &Store,
    unit: &crate::diag::UnitInputs<'_>,
    recipe: &Digest,
    write: &mut crate::cas::PlanWrite,
    guards: Option<&mut crate::diag::UnitGuards<'_>>,
) {
    let (manifest, report) = (unit.manifest, unit.report);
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
    let script = crate_name.starts_with("build_script_")
        || crate_root_rel.file_name() == Some(OsStr::new("build.rs"));

    let program = resolve_program_path(&job.request.program, &job.request.cwd, &job.request.env);
    if !script && is_clippy_program(&program) {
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
        if let Some(mode) = crate::overlay::unused_extern_mode(raw_args, i) {
            cleaned_args.push(mode);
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
    let primary_rlib_digest = recorded_rlib_digest(&primary_full, &primary_out.digest, stamps);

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
            // Cargo has not run this package's build script while
            // compiling the script itself. An inherited OUT_DIR is
            // never evidence of a script for the script compiler.
            if script {
                if watched_env_keys.contains(kb) {
                    return;
                }
                continue;
            }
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
        if !crate::overlay::plan_variable(kb, v, &job.roots, watched_env_keys.contains(kb)) {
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
            && let State::File(digest, _, _) = inp.state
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
    let Some(reads) = unit.target_files(&canon_target, store) else {
        return;
    };
    let mut target_deps: Vec<_> = reads
        .iter()
        .filter(|file| file.path.extension() != Some(OsStr::new("d")))
        .map(|file| {
            let rlib_digest = if file.path.extension() == Some(OsStr::new("rlib")) {
                recorded_rlib_digest(&canon_target.join(file.path), &file.digest, stamps)
            } else {
                None
            };
            TargetDep {
                rel_path: file.path.to_owned(),
                digest: file.digest,
                rlib_digest,
                size: file.size,
                mode: file.mode,
            }
        })
        .collect();
    target_deps.dedup_by(|a, b| a.rel_path == b.rel_path);

    let bs_meta = out_dir_rel
        .as_deref()
        .map(|out_rel| parse_build_script_output(&canon_target, out_rel))
        .unwrap_or_default();
    let mut guard_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in SELECTION_FILES {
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
    if !externs.is_empty()
        && crate::diag::guard_local_dependencies(&canon_work, &mut guard_files, stamps).is_none()
    {
        return;
    }
    let Ok(script_env) = observed_plan_guards(
        &mut guard_files,
        &canon_work,
        out.as_deref().map(|dir| (dir, package_manifest.as_path())),
        &bs_meta,
        manifest,
        store,
        guards,
        None,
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

    let Some(mut watched_env) =
        crate::overlay::watched_env(&job.roots, manifest, &bs_meta.rustc_env_keys, script_env)
    else {
        return;
    };
    let mut required_overrides = Vec::new();
    let Some(env_defaults) = crate::overlay::supplied_env(
        &canon_work,
        job,
        &bs_meta.rustc_env_keys,
        &guard_files,
        &mut env_pairs,
        &mut watched_env,
        &mut required_overrides,
    ) else {
        return;
    };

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
        // Unit recording sets this only for rendered diagnostics.
        compiler_messages: manifest.ansi.is_some(),
        script_warnings: bs_meta.emits_warning,
        version: plan_version(&cleaned_args, &required_overrides)
            | crate::diag::script_version(out_dir_rel.as_deref()),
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
        marker: crate::overlay::PackageMarker::capture(&bs_meta, manifest),
        env_defaults,
        required_overrides,
        out_dir_rel,
        sources,
        externs,
        target_deps,
        guard_files,
        external_guards,
        watched_env,
        target_alias: PlanLocation::new(&canon_work, job.roots.target.as_ref())
            .for_unit(out.is_some()),
        captured_target_dir: canon_target.clone(),
        state_recipe: job
            .state_travels()
            .then(|| crate::command::state_recipe(job, recipe)),
        captured_inc_mark,
        exec_target,
    };

    // The script check follows only the crate artifacts in target_deps.
    // Compare the list with what the compiler read. Even a .d file can
    // be a source, and target_deps deliberately leaves those out.
    if (script || plan.library())
        && manifest.inputs.iter().any(|input| {
            crate::diag::unguarded_target_read(manifest, input)
                && (artifact_crate_name(&input.path).is_none()
                    || plan
                        .target_deps
                        .binary_search_by(|d| d.rel_path.cmp(&input.path))
                        .is_err())
        })
    {
        plan.version |= crate::command::UNCHECKED_TARGET_READ;
    }

    if script {
        if plan.target_kind != "bin" {
            return;
        }
        let program = crate::scripts_cache::script_program(&primary_out.path, &primary_out.digest);
        let mut keys = Vec::new();
        for key in script_keys(&canon_work, &program) {
            if let Some(previous) = store
                .get_check_plan(&key)
                .and_then(|v| PlanRecord::read(&v)?.into_plan())
            {
                if report.is_none() {
                    enrich_plan_from_existing(&mut plan, &previous);
                }
                if crate::plans::fresh_enough(previous.recorded_at_secs, plan.recorded_at_secs)
                    && previous.same_content(&plan)
                {
                    continue;
                }
            }
            keys.push(key);
        }
        if !keys.is_empty()
            && let Some(encoded) = plan.into_record()
        {
            write.keys = keys;
            write.encoded = encoded;
        }
        return;
    }
    // Only a hit needs observations from a previous workspace plan.
    // A fresh compilation already has the full report. Both still check
    // the matching repository variant before replacing its record.
    if report.is_none() {
        let pkey = plan.plan_key_hash();
        let ws_key = build_ws_key(&canon_work, &pkey);
        let existing_ws = store
            .get_check_plan(&ws_key)
            .and_then(|b| BuildPlan::decode_indexed(&b, &ws_key, &canon_work));
        if let Some(existing) = existing_ws {
            if existing.version == plan.version
                && crate::plans::fresh_enough(existing.recorded_at_secs, plan.recorded_at_secs)
                && existing.target_alias == plan.target_alias
                && existing.marker == plan.marker
                && existing.compiler_messages == plan.compiler_messages
                && existing.script_warnings == plan.script_warnings
                && existing.primary_artifact_digest == plan.primary_artifact_digest
                && existing.target_deps.len() >= plan.target_deps.len()
                && check_plan_guards(
                    &existing,
                    &canon_work,
                    store,
                    false,
                    &mut Default::default(),
                )
                .is_ok()
            {
                return;
            }
            enrich_plan_from_existing(&mut plan, &existing);
        }
        if let Some(git_dir) = crate::ra::git_common_dir(&canon_work) {
            let repo_prefix = build_repo_plan_prefix(&git_dir, &plan.lock_hash(), &pkey);
            for (key, blob) in store.list_check_plan_entries(&repo_prefix) {
                if let Some(cand) = BuildPlan::decode_indexed(&blob, &key, &git_dir) {
                    enrich_plan_from_existing(&mut plan, &cand);
                }
            }
        }
    }
    prepare_build_plan(store, &canon_work, plan, write);
}

// ---- CLI parsing & DirectTestBinding ---------------------------------------

struct DirectTestArgs {
    dev: bool,
    toolchain: Option<String>,
    want_pkg: Option<String>,
    selector: TestSelector,
    profile_dir: String,
    cargo_options: Vec<OsString>,
    target_dir_override: Option<PathBuf>,
    quiet: bool,
    test_filter: Option<OsString>,
    test_extra_args: Vec<OsString>,
}

impl DirectTestArgs {
    fn package(&self, cwd: &Path) -> Option<String> {
        self.want_pkg
            .clone()
            .or_else(|| crate::direct_exec::implicit_test_package(cwd))
    }

    fn binding_sig(&self, resolved_pkg: &str, config: &crate::overlay::CargoConfig) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key(crate::command::DIRECT_TEST_BINDING_EPOCH);
        h.update(&[u8::from(self.dev)]);
        crate::command::field(&mut h, self.toolchain.as_deref().unwrap_or("").as_bytes());
        crate::command::field(&mut h, resolved_pkg.as_bytes());
        h.update(&(self.cargo_options.len() as u64).to_le_bytes());
        for option in &self.cargo_options {
            crate::command::field(&mut h, option.as_bytes());
        }
        // Hash build-affecting environment overrides so RUSTFLAGS /
        // CARGO_PROFILE_* / CARGO_BUILD_TARGET changes never reuse a binding.
        h.update(&config.digest);
        crate::command::hash_cargo_build_env(&mut h);
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }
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
    // Keep the original Cargo arguments and their boundaries. The
    // runtime filter, harness arguments and display verbosity can change
    // without changing the executable Cargo selected.
    let mut cargo_options = Vec::new();
    let mut start = at + 1;
    let mut single_target = None;
    let mut target_dir_override: Option<PathBuf> = None;
    let mut test_filter: Option<OsString> = None;

    let mut i = at + 1;
    while i < end {
        let s = args[i].to_str()?;
        if matches!(s, "-q" | "--quiet") || !s.starts_with('-') {
            if s.starts_with('-') {
                quiet = true;
            } else if test_filter.replace(args[i].clone()).is_some() {
                return None;
            }
            cargo_options.extend_from_slice(&args[start..i]);
            i += 1;
            start = i;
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
        if let Some(value) = take_opt(args, &mut i, end, "--target") {
            if single_target.replace(value).is_some() {
                return None;
            }
            continue;
        }
        if let Some(v) = take_opt(args, &mut i, end, "--target-dir") {
            target_dir_override = Some(PathBuf::from(v));
            continue;
        }
        if take_opt(args, &mut i, end, "-F").is_some()
            || take_opt(args, &mut i, end, "--features").is_some()
            || take_opt(args, &mut i, end, "-j").is_some()
            || take_opt(args, &mut i, end, "--jobs").is_some()
            || take_opt(args, &mut i, end, "--color").is_some()
        {
            continue;
        }
        if matches!(
            s,
            "--all-features"
                | "--no-default-features"
                | "--no-fail-fast"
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
        // Any other flag (`--no-run`, `--doc`, `--workspace`, `--all-targets`,
        // `--config`, `--manifest-path`, `--message-format`, `-Z`, `-C`, ...)
        // defers cleanly to Cargo.
        return None;
    }

    let selector = selector?;
    // A glob can reach several harnesses. In fail-fast mode observing
    // just the first one says nothing about which would run after it.
    if let TestSelector::Integration(name) | TestSelector::Bin(name) | TestSelector::Example(name) =
        &selector
        && name.contains(['*', '?', '['])
    {
        return None;
    }
    cargo_options.extend_from_slice(&args[start..end]);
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
        cargo_options,
        target_dir_override,
        quiet,
        test_filter,
        test_extra_args,
    })
}

/// Only a single selector can name a failed test without consulting
/// Cargo again. Do not manufacture a target name from a binary path.
pub(crate) fn rerun_options(args: &[OsString]) -> Option<String> {
    let (at, "test" | "t") = crate::subcommand(args)? else {
        return None;
    };
    let parsed = parse_direct_test_args(args, at, false)?;
    let mut rerun = String::new();
    if let Some(name) = parsed.want_pkg {
        if !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        {
            return None;
        }
        rerun = format!("-p {name} ");
    }
    let (flag, name) = match &parsed.selector {
        TestSelector::Integration(n) => ("--test ", n.as_str()),
        TestSelector::Lib => ("--lib", ""),
        TestSelector::Bin(n) => ("--bin ", n.as_str()),
        TestSelector::Example(n) => ("--example ", n.as_str()),
    };
    rerun.push_str(flag);
    rerun.push_str(name);
    Some(rerun)
}

fn target_matches_selector(t: &ExecTarget, pkg: &str, sel: &TestSelector) -> bool {
    if t.kind != "test" {
        return false;
    }
    if t.pkg_name != pkg {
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
    let Some(resolved_pkg) = parsed.package(&cwd) else {
        return;
    };
    let matches: Vec<&ExecTarget> = ready
        .targets
        .iter()
        .filter(|t| target_matches_selector(t, &resolved_pkg, &parsed.selector))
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
    if let Ok(store) = Store::open()
        && let Some(write) = prepare_binding(
            &store,
            &parsed,
            &canon_work,
            &ready.roots,
            stem,
            target.clone(),
            ready.has_warnings(),
        )
    {
        store.put_unit_plans(&[write]);
    }
}

fn prepare_binding(
    store: &Store,
    parsed: &DirectTestArgs,
    work: &Path,
    roots: &Roots,
    stem: &str,
    target: ExecTarget,
    needs_diagnostics: bool,
) -> Option<crate::cas::PlanWrite> {
    let config = crate::overlay::direct_config(&env::current_dir().ok()?)?;
    let selection = parsed.binding_sig(&target.pkg_name, &config);
    let discovery = WorkspaceDiscovery::capture(work, parsed, &config, store)?;
    // Remember the bytes of the executables selected by this Cargo
    // invocation, before another selection can replace the public paths.
    let mut binaries = Vec::new();
    let mut capture = |env: &[(Vec<u8>, Vec<u8>)]| {
        for (key, value) in env {
            if key.starts_with(b"CARGO_BIN_EXE_") {
                let path = roots.unmark(value)?;
                let path = Path::new(OsStr::from_bytes(&path));
                if path.starts_with(roots.path(roots::TARGET)?) {
                    binaries.push((key.clone(), digest_file_fast(path, store.stamps())?));
                }
            }
        }
        Some(())
    };
    capture(&target.extra_env)?;
    // Older Cargo (including 1.89) passes these paths only to the
    // compiler. Recover them from the exact harness that ran without
    // adding variables to its runtime environment.
    let compiler_only = matches!(parsed.selector, TestSelector::Integration(_))
        && !target
            .extra_env
            .iter()
            .any(|(key, _)| key.starts_with(b"CARGO_BIN_EXE_"));
    let dependencies = dependency_manifests(work, store, &discovery, |record| {
        if compiler_only
            && record.summary.produced_stem == stem
            && record.summary.package_name == target.pkg_name
            && record.summary.package_manifest == target.manifest_dir_rel.join("Cargo.toml")
        {
            let plan = record.into_plan()?;
            if plan.primary_artifact_rel == target.exe_rel
                && plan.primary_artifact_digest?
                    == digest_file_fast(
                        &roots.path(roots::TARGET)?.join(&target.exe_rel),
                        store.stamps(),
                    )?
            {
                capture(&plan.env)?;
            }
        }
        Some(())
    })?;
    let binding = DirectTestBinding {
        needs_diagnostics,
        binaries,
        version: DirectTestBinding::version_for(&target),
        recorded_at_secs: now_secs(),
        target_stem: stem.to_owned(),
        selection,
        dependencies,
        discovery,
        layout: target_layout(&work.join(&target.manifest_dir_rel))?,
        configuration: capture_configuration(work, &target.manifest_dir_rel, store)?,
        exec_target: target,
    };
    let mut keys = Vec::with_capacity(3);
    let ws_key = bind_ws_key(work, &selection);
    if !store
        .get_check_plan(&ws_key)
        .and_then(|b| DirectTestBinding::decode(&b))
        .is_some_and(|prev| {
            crate::plans::fresh_enough(prev.recorded_at_secs, binding.recorded_at_secs)
                && prev.same_content(&binding)
        })
    {
        keys.push(ws_key.to_vec());
    }
    let disc_key = WorkspaceDiscovery::key(work);
    if !store
        .get_check_plan(&disc_key)
        .and_then(|b| DirectTestBinding::decode(&b))
        .is_some_and(|prev| {
            crate::plans::fresh_enough(prev.recorded_at_secs, binding.recorded_at_secs)
                && prev.discovery == binding.discovery
        })
    {
        keys.push(disc_key.to_vec());
    }
    if let Some(git_dir) = crate::ra::git_common_dir(work) {
        let lock_hash = workspace_lock_hash(work, store.stamps()).unwrap_or([0u8; 8]);
        let repo_key = bind_repo_key(&git_dir, &lock_hash, &selection);
        if !store
            .get_check_plan(&repo_key)
            .and_then(|b| DirectTestBinding::decode(&b))
            .is_some_and(|prev| {
                crate::plans::fresh_enough(prev.recorded_at_secs, binding.recorded_at_secs)
                    && prev.same_content(&binding)
            })
        {
            keys.push(repo_key.to_vec());
        }
    }
    if keys.is_empty() {
        return None;
    }
    Some(crate::cas::PlanWrite {
        keys,
        encoded: binding.encode()?,
        deletes: Vec::new(),
    })
}

/// Capture the package while Cargo is launching the runner, before a
/// test can modify its own checkout. Publish only for a single runner.
#[allow(clippy::too_many_arguments)]
pub fn prepare_binding_from_observed(
    args: &[OsString],
    at: usize,
    dev: bool,
    binary: &Path,
    run_cwd: &Path,
    run_env: &crate::manifest::Env,
    parent_env: &crate::manifest::Env,
    threads_overridden: bool,
) -> Option<crate::cas::PlanWrite> {
    if !direct_test_enabled() {
        return None;
    }
    let parsed = parse_direct_test_args(args, at, dev)?;
    let cwd = env::current_dir().unwrap_or_else(|_| run_cwd.to_path_buf());
    let workspace_raw = roots::workspace_above(&cwd)?;
    let canon_work = fs::canonicalize(&workspace_raw).unwrap_or(workspace_raw);
    let effective_target =
        resolve_target_dir(&canon_work, &cwd, parsed.target_dir_override.as_deref())?;
    let canon_bin = fs::canonicalize(binary).unwrap_or_else(|_| binary.to_path_buf());
    let Ok(exe_rel) = canon_bin
        .strip_prefix(roots::canonical_target(&effective_target))
        .or_else(|_| binary.strip_prefix(&effective_target))
    else {
        return None;
    };
    let stem = exe_rel
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|s| !s.is_empty())?;
    let manifest_dir = run_env
        .get(OsStr::new("CARGO_MANIFEST_DIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| run_cwd.to_path_buf());
    let canon_manifest = fs::canonicalize(&manifest_dir).unwrap_or_else(|_| manifest_dir.clone());
    let Ok(manifest_dir_rel) = canon_manifest
        .strip_prefix(&canon_work)
        .or_else(|_| manifest_dir.strip_prefix(&canon_work))
    else {
        return None;
    };
    let manifest_dir_rel = manifest_dir_rel.to_path_buf();
    let pkg_name = parsed.package(&cwd)?;
    if run_env
        .get(OsStr::new("CARGO_PKG_NAME"))
        .is_some_and(|v| v != OsStr::new(&pkg_name))
    {
        return None;
    }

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
        if kb.starts_with(b"CARGO_BIN_EXE_") && !Path::new(v).starts_with(&effective_target) {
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

    let proxy_lib = crate::direct_exec::proxy_library(run_env, Some(parent_env), &reloc_roots)?;
    let lib_dirs = crate::direct_exec::observed_launch_dirs(
        run_env,
        parent_env,
        &reloc_roots,
        proxy_lib.as_deref(),
    )?;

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

    let target = ExecTarget {
        kind: "test".to_owned(),
        run_unit: None,
        target_name,
        crate_name,
        pkg_name,
        exe_rel: exe_rel.to_owned(),
        source_rel: None,
        manifest_dir_rel,
        test_label: None,
        cargo_exe,
        extra_env,
        env_defaults: Vec::new(),
        required_overrides: Vec::new(),
        lib_dirs,
        proxy_lib,
    };
    prepare_binding(
        &Store::open().ok()?,
        &parsed,
        &canon_work,
        &reloc_roots,
        stem,
        target,
        false,
    )
}

// ---- guard validation & loading --------------------------------------------

/// Keep the first failed check from ranking. Looking again when
/// reporting the fallback could observe a different edit.
#[derive(Clone, Copy)]
enum PlanMismatch {
    Location,
    Compiler,
    Input(usize),
    Linker,
    Environment,
    Selection,
}

fn plan_origin(relocated: bool) -> &'static str {
    if relocated { "repository" } else { "workspace" }
}

impl PlanMismatch {
    fn explain(self, plan: &BuildPlan, relocated: bool, workspace: &Path, target: &Path) -> String {
        let origin = plan_origin(relocated);
        let reason = match self {
            Self::Location => "location",
            Self::Compiler => "compiler",
            Self::Linker => "linker",
            Self::Environment => "environment",
            Self::Selection => "selection",
            Self::Input(i) => {
                let g = &plan.guard_files[i];
                let path = &g.rel_path;
                let root = if path.starts_with(target) {
                    "target"
                } else if path.is_relative() || path.starts_with(workspace) {
                    "workspace"
                } else {
                    "external"
                };
                let kind = if path == Path::new("Cargo.lock") {
                    "lock"
                } else if path.ends_with("Cargo.toml") {
                    "manifest"
                } else {
                    crate::manifest::path_kind(path)
                };
                let check = g.check;
                let present = g.digest.is_some();
                return format!(
                    "input origin={origin} root={root} kind={kind} check={check:?} recorded={present}"
                );
            }
        };
        format!("{reason} origin={origin}")
    }
}

struct BuildHeaders {
    git_dir: Option<PathBuf>,
    lock_hash: Option<[u8; 8]>,
    local: Vec<PlanHeader>,
    repo: Vec<PlanHeader>,
}

impl BuildHeaders {
    fn load(store: &Store, work: &Path) -> Option<Self> {
        let git_dir = crate::ra::git_common_dir(work);
        let lock_hash = git_dir
            .as_ref()
            .and_then(|_| workspace_lock_hash(work, store.stamps()));
        let local = PlanHeader::list(store, &build_ws_prefix(work))?;
        let repo = match (git_dir.as_deref(), lock_hash) {
            (Some(git), Some(hash)) => {
                PlanHeader::list(store, &build_repo_epoch_prefix(git, &hash))?
            }
            (Some(git), None) => PlanHeader::list(store, &build_repo_mode_prefix(git))?,
            (None, _) => Vec::new(),
        };
        Some(Self {
            git_dir,
            lock_hash,
            local,
            repo,
        })
    }
}

/// Only a script that read a local library needs this index. Share it
/// across the scripts checked in one workspace, including nested ones.
#[derive(Default)]
pub(crate) struct ScriptLibraries {
    git: Option<PathBuf>,
    producers: HashMap<String, Vec<(bool, PlanHeader)>>,
}

impl ScriptLibraries {
    fn load(store: &Store, work: &Path) -> Option<Self> {
        let BuildHeaders {
            local,
            repo,
            git_dir,
            ..
        } = BuildHeaders::load(store, work)?;
        let mut producers = HashMap::<_, Vec<_>>::new();
        for (other, root, records) in [
            (false, work, local),
            (true, git_dir.as_deref().unwrap_or(work), repo),
        ] {
            for header in records {
                if let Some(record) = header.indexed(root, store)
                    && record.summary.library
                {
                    producers
                        .entry(record.summary.produced_stem)
                        .or_default()
                        .push((other, header));
                }
            }
        }
        Some(Self {
            git: git_dir,
            producers,
        })
    }

    fn producer(
        &self,
        store: &Store,
        work: &Path,
        dep: &TargetDep,
        stem: &str,
        name: &str,
    ) -> Option<(BuildPlan, bool)> {
        self.producers
            .get(stem)?
            .iter()
            .find_map(|(other, header)| {
                let root = if *other { self.git.as_deref()? } else { work };
                let plan = header.indexed(root, store)?.into_plan()?;
                let output = (plan.primary_artifact_rel == dep.rel_path
                    && plan.primary_artifact_digest == Some(dep.digest))
                    || (plan.produced_rmeta_rel.as_ref() == Some(&dep.rel_path)
                        && plan.produced_rmeta_digest == Some(dep.digest));
                (output && plan.crate_name == name).then_some((plan, *other))
            })
    }
}

// A comment can change the program's sources without changing its
// bytes. Keep each checkout's own observations as well as a copy for
// another checkout that only restored the whole build.
fn script_keys(work: &Path, program: &Digest) -> [Vec<u8>; 2] {
    let shared = [&[SCOPE_SCRIPT][..], program].concat();
    let local = [
        shared.as_slice(),
        &root_hash("jato script workspace v1", work),
    ]
    .concat();
    [local, shared]
}

/// Match the program Cargo ran to the compiler output in that unit’s
/// directory. The recorders need only finish before the next command.
pub(crate) fn script_holds(
    store: &Store,
    work: &Path,
    package: &Path,
    program: Digest,
    relocated: bool,
    shared: &mut crate::diag::SharedGuards,
) -> Option<()> {
    let start = std::time::Instant::now();
    let mut rejected = None;
    for key in script_keys(work, &program) {
        let Some(bytes) = store.get_check_plan(&key) else {
            continue;
        };
        if rejected.as_ref() == Some(&bytes) {
            continue;
        }
        if let Some(script) = PlanRecord::read(&bytes).and_then(PlanRecord::into_plan)
            && check_script_plan(store, work, package, program, relocated, shared, script).is_some()
        {
            crate::command::log(
                "script-plan",
                format_args!("verified in {:?}", start.elapsed()),
            );
            return Some(());
        }
        rejected = Some(bytes);
    }
    None
}

fn check_script_plan(
    store: &Store,
    work: &Path,
    package: &Path,
    program: Digest,
    relocated: bool,
    shared: &mut crate::diag::SharedGuards,
    script: BuildPlan,
) -> Option<()> {
    if crate::scripts_cache::script_program(
        &script.primary_artifact_rel,
        &script.primary_artifact_digest?,
    ) != program
        || script.target_kind != "bin"
        || script.package_manifest != package
        || script.out_dir_rel.is_some()
    {
        return None;
    }
    let mut pending = vec![(script, relocated)];
    let mut checked = HashSet::new();
    let mut declared = None;
    while let Some((plan, moved)) = pending.pop() {
        if plan.version & crate::command::UNCHECKED_TARGET_READ != 0
            || plan.sources.is_empty()
            || now_secs().saturating_sub(plan.recorded_at_secs) > PLAN_MAX_AGE_SECS
            || check_plan_guards(&plan, work, store, moved, shared).is_err()
            || shared.script_sources_changed(&plan.sources, work, store)
        {
            return None;
        }
        // Consider artifacts the compiler actually read, including
        // transitive dependencies and procedural macros. As in the
        // ordinary test graph a local name can only demand proof.
        for dep in &plan.target_deps {
            let Some((stem, name)) = artifact_crate_name(&dep.rel_path) else {
                continue;
            };
            // The linker can examine its own previous output before
            // replacing it. That is not a second producer of this unit.
            if dep.rel_path == plan.primary_artifact_rel
                || plan.produced_rmeta_rel.as_ref() == Some(&dep.rel_path)
            {
                continue;
            }
            if declared.is_none() {
                let config = crate::overlay::cargo_config(&std::env::current_dir().ok()?)?;
                declared = Some(discover_local_repo_crates(
                    work,
                    &config.local_paths,
                    std::iter::once(work.join(package.parent()?)),
                    &BTreeMap::new(),
                ));
            }
            if !declared.as_ref()?.contains(name)
                || !checked.insert((dep.rel_path.clone(), dep.digest))
            {
                continue;
            }
            if checked.len() > 4096 {
                return None;
            }
            if shared.script_libraries.is_none() {
                shared.script_libraries = Some(ScriptLibraries::load(store, work)?);
            }
            let Some(producer) = shared
                .script_libraries
                .as_ref()?
                .producer(store, work, dep, stem, name)
            else {
                log(
                    "script-plan",
                    format_args!("no matching compiler plan for {stem}"),
                );
                return None;
            };
            // A compiler can open both the metadata and the archive.
            // The same producer proves the second file only by its digest.
            let library = &producer.0;
            if let Some(d) = library.primary_artifact_digest {
                checked.insert((library.primary_artifact_rel.clone(), d));
            }
            if let (Some(path), Some(d)) =
                (&library.produced_rmeta_rel, library.produced_rmeta_digest)
            {
                checked.insert((path.clone(), d));
            }
            pending.push(producer);
        }
    }
    Some(())
}

fn check_plan_guards(
    plan: &BuildPlan,
    workspace_root: &Path,
    store: &Store,
    relocated: bool,
    shared: &mut crate::diag::SharedGuards,
) -> Result<(), PlanMismatch> {
    let stamps = store.stamps();
    if shared.compiler_stamp(&plan.program) != Some(plan.rustc_stamp) {
        return Err(PlanMismatch::Compiler);
    }
    if let Some(i) = shared.first_changed(&plan.guard_files, workspace_root, store, relocated) {
        return Err(PlanMismatch::Input(i));
    }
    for guard in &plan.external_guards {
        if digest_file_fast(&guard.rel_path, stamps) != guard.digest {
            return Err(PlanMismatch::Linker);
        }
    }
    if !crate::overlay::has_overrides(&plan.required_overrides)
        || !crate::diag::watched_env_valid(&plan.watched_env, &plan.env)
    {
        return Err(PlanMismatch::Environment);
    }
    Ok(())
}

fn plan_sources_changed_cached(
    plan: &BuildPlan,
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
    cache: &mut SourceDigests,
) -> bool {
    crate::diag::sources_changed(
        &plan.sources,
        workspace_root,
        stamps,
        &BTreeMap::new(),
        Some(cache),
    )
}

struct LoadedBuildPlan {
    plan: BuildPlan,
    relocated: bool,
    mismatch: Option<PlanMismatch>,
    live_artifact_matches: bool,
    sources_match: bool,
}

fn load_workspace_build_plans(
    store: &Store,
    workspace_root: &Path,
    effective_target: &Path,
    requested: &str,
    workspace_crates: &mut HashSet<String>,
) -> Vec<LoadedBuildPlan> {
    let now = now_secs();
    let stamps = store.stamps();
    let mut candidates: Vec<(bool, BuildPlan)> = Vec::new();
    let Some(BuildHeaders {
        local,
        repo,
        git_dir,
        lock_hash,
    }) = BuildHeaders::load(store, workspace_root)
    else {
        return Vec::new();
    };
    let mut local_records = HashSet::new();
    let mut libraries = HashMap::<String, Vec<_>>::new();
    let mut launchers = Vec::new();
    let mut requested_packages = HashSet::new();
    for (relocated, root, records) in [
        (false, workspace_root, &local),
        (true, git_dir.as_deref().unwrap_or(workspace_root), &repo),
    ] {
        for header in records {
            if relocated && !local_records.is_empty() && local_records.contains(&header.checksum) {
                continue;
            }
            let Some(record) = header.indexed(root, store) else {
                continue;
            };
            let info = &record.summary;
            if now.saturating_sub(info.recorded_at_secs) > PLAN_MAX_AGE_SECS
                || !workspace_root.join(&info.crate_root).is_file()
                || !workspace_root.join(&info.package_manifest).is_file()
            {
                continue;
            }
            // Even omitted targets supply aliases for rejecting unverified
            // workspace dependencies.
            workspace_crates.insert(info.crate_name.clone());
            workspace_crates.insert(info.package_name.replace('-', "_"));
            if info.test_harness && info.produced_stem != requested {
                continue;
            }
            // Without a lockfile a relocated copy can still pass a
            // missing lockfile guard where a local copy cannot.
            if !relocated && lock_hash.is_some() {
                local_records.insert(header.checksum);
            }
            if info.library && info.produced_stem != requested {
                libraries
                    .entry(info.produced_stem.clone())
                    .or_default()
                    .push((relocated, record));
            } else {
                if info.produced_stem == requested {
                    requested_packages.insert(info.package_name.clone());
                }
                launchers.push((relocated, record));
            }
        }
    }
    // CARGO_BIN_EXE is resolved by the selected package's name. Keep
    // every possible owner of the requested stem, including variants
    // from another checkout. Unrelated binaries still supplied aliases
    // above, but neither they nor their private dependencies can be
    // launched by this test through that lookup.
    for (relocated, record) in launchers {
        if !requested_packages.contains(&record.summary.package_name) {
            continue;
        }
        let Some(plan) = record.into_plan() else {
            return Vec::new();
        };
        candidates.push((relocated, plan));
    }
    // Start with every candidate for the requested harness and every
    // potential CARGO_BIN_EXE. Follow both kinds of dependency evidence
    // through *all* variants before ranking them. A stem leaves this
    // map just once, including in cycles and diamond graphs.
    let mut i = 0;
    while i < candidates.len() && !libraries.is_empty() {
        let plan = &candidates[i].1;
        let stems = plan.externs.iter().map(|ext| ext.stem.as_str()).chain(
            plan.target_deps
                .iter()
                .filter_map(|dep| artifact_crate_name(&dep.rel_path).map(|(stem, _)| stem)),
        );
        let mut found = Vec::new();
        for stem in stems {
            if let Some(mut variants) = libraries.remove(stem) {
                found.append(&mut variants);
            }
        }
        for (relocated, record) in found {
            let Some(plan) = record.into_plan() else {
                return Vec::new();
            };
            candidates.push((relocated, plan));
        }
        i += 1;
    }
    drop(libraries);
    drop(local);
    drop(repo);
    let mut competing = HashMap::new();
    for (_, plan) in &candidates {
        competing
            .entry(plan.produced_stem.clone())
            .and_modify(|seen| *seen = true)
            .or_insert(false);
    }
    let mut live_src_cache = SourceDigests::default();
    let mut best: HashMap<_, LoadedBuildPlan> = HashMap::new();
    let mut shared = crate::diag::SharedGuards::default();
    let location = PlanLocation::new(workspace_root, Root::target(effective_target).as_ref());
    for (relocated, plan) in candidates {
        let mismatch = if plan.target_alias != location.for_unit(plan.out_dir_rel.is_some()) {
            Some(PlanMismatch::Location)
        } else {
            check_plan_guards(&plan, workspace_root, store, relocated, &mut shared).err()
        };
        // The live file checks here only break ties. A unique stem has
        // no competitor in either the target or library index. The
        // selected closure always checks its sources and artifacts again
        // before using any of them.
        let rank_files = mismatch.is_none() && competing[&plan.produced_stem];
        let live_artifact_matches = rank_files && {
            let path = effective_target.join(&plan.primary_artifact_rel);
            let usable_here =
                !plan.pinned || (!relocated && effective_target == plan.captured_target_dir);
            usable_here
                && (plan
                    .primary_artifact_digest
                    .is_some_and(|exp| digest_file_fast(&path, stamps) == Some(exp))
                    || plan
                        .primary_rlib_digest
                        .is_some_and(|exp| rlib_digest_fast(&path, stamps) == Some(exp)))
                && match (&plan.produced_rmeta_rel, plan.produced_rmeta_digest) {
                    (Some(rr), Some(rd)) => {
                        digest_file_fast(&effective_target.join(rr), stamps) == Some(rd)
                    }
                    _ => true,
                }
        };
        let sources_match = rank_files
            && !plan_sources_changed_cached(&plan, workspace_root, stamps, &mut live_src_cache);
        // Cargo can replace the same public program with another
        // selection. Keep each digest until the test binding picks one.
        let binary = (!plan.test_harness && plan.target_kind == "bin")
            .then_some(plan.primary_artifact_digest)
            .flatten();
        let key = (plan.target_id_hash(), plan.produced_stem.clone(), binary);
        let rank = (
            mismatch.is_none(),
            live_artifact_matches,
            sources_match,
            !relocated,
            plan.target_deps.len(),
            plan.recorded_at_secs,
        );
        match best.get(&key) {
            Some(prev)
                if (
                    prev.mismatch.is_none(),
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
                        mismatch,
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

pub(crate) fn overlays() -> crate::overlay::Pool {
    crate::overlay::Pool {
        folder: "direct-test",
        locks: "direct-test-overlay",
        domain: "jato direct_test overlay lock v1",
        max_dirs: OVERLAY_MAX_DIRS,
        max_age: Duration::from_secs(overlay_max_age_secs()),
        inc_bytes: DIRECT_TEST_OVERLAY_INC_MAX_BYTES,
        cache_bytes: DIRECT_TEST_OVERLAY_CACHE_MAX_BYTES,
        prune_shared: prune_shared_units,
    }
}

fn prune_shared_units(shared_root: &Path, now: SystemTime, max_age: Duration) {
    let Ok(shards) = fs::read_dir(shared_root) else {
        return;
    };
    let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for shard in shards.flatten() {
        let sp = shard.path();
        if !crate::sweep::is_real_dir(&sp)
            || !shard
                .file_name()
                .to_str()
                .is_some_and(|s| crate::overlay::hex_name(s, 2))
        {
            continue;
        }
        let Ok(dirs) = fs::read_dir(&sp) else {
            continue;
        };
        for d in dirs.flatten() {
            let dp = d.path();
            if !crate::sweep::is_real_dir(&dp)
                || !d.file_name().to_str().is_some_and(|s| {
                    crate::overlay::hex_name(s, 64) && OsStr::new(&s[..2]) == shard.file_name()
                })
            {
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
    diagnostics: &[&str],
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
    // rustc includes JSON artifact reporting in the incremental option
    // mark. Probe the same output options used by this compilation.
    argv.extend(diagnostics.iter().map(OsString::from));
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

    workspace_root: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    has_out_dir_materialized: bool,
    extra_link_args: Option<&[OsString; 2]>,
    diagnostics: &[&str],
) -> Option<IncIdentity> {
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
        diagnostics,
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
        && let Some(id) = IncIdentity::decode(&bytes)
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
        diagnostics,
    )?;
    let run_cwd = if plan.cwd.as_os_str().is_empty() {
        workspace_root.to_path_buf()
    } else {
        workspace_root.join(&plan.cwd)
    };

    let id = IncIdentity::probe(scratch, || {
        let mut cmd = Command::new(&plan.program);
        cmd.env_clear();
        crate::overlay::compiler_env(&mut cmd, &plan.env, &plan.env_defaults, reloc_roots);
        cmd.args(&base_argv).current_dir(&run_cwd);
        cmd
    })?;
    if let Some(encoded) = id.encode() {
        store.put_aux(crate::index::AUX_KIND_MARK, cache_key.as_bytes(), &encoded);
    }
    Some(id)
}

fn adopt_dep_graph_mark(
    dg_path: &Path,
    id: &IncIdentity,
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
    id: &IncIdentity,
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
    id: &IncIdentity,
    clones: bool,
) -> Option<Digest> {
    for (candidate, manifest) in
        crate::incremental::candidates(store, state_recipe, roots, None).records
    {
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
            return None;
        }
        let Ok(tmp) = tempfile::Builder::new()
            .prefix(".jato-dcas-")
            .tempdir_in(dst_crate_dir)
        else {
            return None;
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
            return Some(candidate.key);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn seed_inc_for_crate(
    store: &Store,
    overlay_inc: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    workspace_root: &Path,
    reloc_roots: &Roots,

    plan: &BuildPlan,
    has_out_dir_materialized: bool,
    clones: bool,
    extra_link_args: Option<&[OsString; 2]>,
    diagnostics: &[&str],
) -> Option<String> {
    let id = direct_inc_identity(
        store,
        plan,
        reloc_roots,
        workspace_root,
        effective_target,
        overlay_target,
        has_out_dir_materialized,
        extra_link_args,
        diagnostics,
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
        && let Some(key) = stage_full_inc_session_from_cas(
            store,
            state_recipe,
            reloc_roots,
            &dst_crate_dir,
            &id,
            clones,
        )
    {
        store.touch_if_free(&[key]);
    }
    Some(id.dir_name)
}

// ---- content-addressed unit fingerprint & shared cache ---------------------

// A linked library can supply two --extern files under one stem.
// The consumer must get the same key for them whether they were in
// the target already, compiled here or taken from the unit cache.
#[derive(Clone, Copy)]
struct UnitDigests {
    primary: Digest,
    metadata: Option<Digest>,
}

impl UnitDigests {
    fn read(
        primary: &Path,
        metadata: Option<&Path>,
        stamps: &crate::stamps::StampCache,
    ) -> Option<Self> {
        Some(Self {
            primary: rlib_digest_fast(primary, stamps)
                .or_else(|| digest_file_fast(primary, stamps))?,
            metadata: match metadata {
                Some(path) => Some(digest_file_fast(path, stamps)?),
                None => None,
            },
        })
    }

    fn record<'a>(self, plan: &'a BuildPlan, files: &mut HashMap<&'a Path, Digest>) {
        files.insert(&plan.primary_artifact_rel, self.primary);
        if let (Some(path), Some(digest)) = (&plan.produced_rmeta_rel, self.metadata) {
            files.insert(path, digest);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_unit_fingerprint<'a>(
    plan: &'a BuildPlan,
    sources: &mut FingerprintedSources<'a>,
    workspace_root: &Path,
    effective_target: &Path,
    stamps: &crate::stamps::StampCache,
    produced_digests: &HashMap<&Path, Digest>,
    verified_live_ws_deps: &HashMap<PathBuf, Digest>,
    materialized_digests: &HashMap<PathBuf, Digest>,
    rebuilt_stems: &HashSet<&str>,
    has_out_dir_materialized: bool,
    bin_env_overrides: &[(Vec<u8>, PathBuf, Digest)],
) -> Option<Digest> {
    let mut h = blake3::Hasher::new_derive_key("jato direct_test unit fp v1");
    crate::overlay::hash_compiler_env(&mut h, &plan.env_defaults);
    if let Some(alias) = plan.target_alias {
        h.update(&alias);
    }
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
        if has_out_dir_materialized {
            crate::command::REDIRECTED_OUT_DIR_EPOCH
        } else {
            0
        },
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
    sources.feed(
        &mut h,
        &plan.sources,
        workspace_root,
        stamps,
        &BTreeMap::new(),
    )?;

    // Hash every extern by its live/rebuilt content digest.
    h.update(&(plan.externs.len() as u64).to_le_bytes());
    for ext in &plan.externs {
        feed(&mut h, ext.name.as_bytes());
        feed(&mut h, ext.stem.as_bytes());
        let d = if rebuilt_stems.contains(ext.stem.as_str()) {
            *produced_digests.get(ext.target_rel.as_path())?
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
        // The linker can see the previous test executable with the
        // same stem. It is a file input, not the new crate's digest
        // (which is unavailable before compilation).
        let d = if let Some((st, _)) = artifact_crate_name(&dep.rel_path)
            && rebuilt_stems.contains(st)
        {
            *produced_digests.get(dep.rel_path.as_path())?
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

struct ReusedUnit {
    primary_path: PathBuf,
    rmeta_path: Option<PathBuf>,
    digests: UnitDigests,
    stderr: Vec<u8>,
}

// Only directories produced by the previous locked invocation qualify.
// Moving the directory preserves the checked file stamps. In particular
// never add the old dependency directory itself to a search path.
fn reuse_prior_unit(
    previous: &Path,
    unit: &Path,
    dest: &Path,
    plan: &BuildPlan,
    meta: &CachedBuildUnitMeta,
    store: &Store,
) -> Option<()> {
    let dir = previous.join(dest.file_name()?);
    if !crate::sweep::is_real_dir(&dir) {
        return None;
    }
    let depfile = format!("{}{}.d", plan.crate_name, plan.extra_filename);
    for entry in fs::read_dir(&dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if name == OsStr::new(&meta.primary.name)
            || meta
                .rmeta
                .as_ref()
                .is_some_and(|m| name == OsStr::new(&m.name))
        {
            continue;
        }
        // A compiler invocation also left its dependency list. A cache
        // hit doesn't publish that list, even if it's still here.
        if name != OsStr::new(&depfile) || !entry.file_type().ok()?.is_file() {
            return None;
        }
        fs::remove_file(entry.path()).ok()?;
    }
    let check = |part: &CachedArtifact, mode: u32| {
        store.verified_overlay_file(&dir.join(&part.name), part.size, part.digest, Some(mode))?;
        store.verified_overlay_file(&unit.join(&part.name), part.size, part.digest, None)
    };
    check(&meta.primary, meta.primary_mode)?;
    if let Some(part) = &meta.rmeta {
        check(part, 0o600)?;
    }
    fs::rename(dir, dest).ok()
}

#[allow(clippy::too_many_arguments)]
fn try_reuse_cached_unit(
    previous: Option<&Path>,
    unit_dir: &Path,
    expected_fp: Digest,
    dest_dir: &Path,
    workspace_root: &Path,
    effective_target: &Path,
    plan: &BuildPlan,
    store: &Store,
    sources: &FingerprintedSources<'_>,
) -> Option<ReusedUnit> {
    let stamps = store.stamps();
    let record = unit_dir.join("unit.meta");
    let (meta, stderr, access) = DirectRecord::TestUnit.load::<CachedBuildUnitMeta>(&record)?;
    if meta.version != UNIT_CACHE_VERSION
        || meta.fingerprint != expected_fp
        || meta
            .location
            .is_some_and(|loc| loc != crate::overlay::location(workspace_root, effective_target))
        || !meta.observed.holds_with_sources(
            workspace_root,
            effective_target,
            stamps,
            None,
            sources,
        )
    {
        return None;
    }
    // Verify every `.d` depfile workspace input (including newly added modules!).
    for (rel, exp_d) in &meta.dep_inputs {
        if sources
            .digest(rel)
            .or_else(|| digest_file_fast(&workspace_root.join(rel), stamps))
            != Some(*exp_d)
        {
            return None;
        }
    }
    // Only the current compiler plan can name an output in the overlay.
    // A missing partner in a library/metadata pair is a cache miss.
    let primary = plan.primary_artifact_rel.file_name()?;
    if primary != OsStr::new(&meta.primary.name) {
        return None;
    }
    let rmeta = match (&plan.produced_rmeta_rel, &meta.rmeta) {
        (None, None) => None,
        (Some(rel), Some(part))
            if rel.file_name()? == OsStr::new(&part.name) && rel.file_name()? != primary =>
        {
            Some(part)
        }
        _ => return None,
    };

    // Publish nothing until both artifacts have been copied and verified.
    // In particular a second lookup or a compiler after a miss must never
    // see half of another worktree's unit in its search directory.
    let restored =
        previous.and_then(|dir| reuse_prior_unit(dir, unit_dir, dest_dir, plan, &meta, store));
    if restored.is_none() {
        let staged = tempfile::Builder::new()
            .prefix(".jato-restore-")
            .tempdir_in(dest_dir.parent()?)
            .ok()?;
        store.restore_verified_file(
            &unit_dir.join(primary),
            &staged.path().join(primary),
            meta.primary.size,
            meta.primary.digest,
            Some(meta.primary_mode),
        )?;
        if let Some(part) = rmeta {
            store.restore_verified_file(
                &unit_dir.join(&part.name),
                &staged.path().join(&part.name),
                part.size,
                part.digest,
                None,
            )?;
        }
        fs::rename(staged.path(), dest_dir).ok()?;
        let _ = staged.keep();
    } else {
        crate::command::log("direct-test", "verified previous unit in place");
    }
    let dst_rmeta = rmeta.map(|part| dest_dir.join(&part.name));
    let dst_primary = dest_dir.join(primary);

    access.refresh(Duration::from_secs(overlay_max_age_secs()));
    Some(ReusedUnit {
        primary_path: dst_primary,
        rmeta_path: dst_rmeta,
        digests: UnitDigests {
            primary: meta.primary_rlib_digest.unwrap_or(meta.primary.digest),
            metadata: rmeta.map(|part| part.digest),
        },
        stderr,
    })
}

#[allow(clippy::too_many_arguments)]
fn save_cached_unit(
    local_unit: &Path,
    shared: Option<(&Path, &Path)>,
    fp: Digest,
    primary_path: &Path,
    rmeta_path: Option<&Path>,
    depfile: &Path,
    mut observed: CompilerInputs,
    stderr: &[u8],
    workspace_root: &Path,
    effective_target: &Path,
    stamps: &crate::stamps::StampCache,
) -> Option<Digest> {
    let primary_name = primary_path.file_name()?.to_str()?.to_owned();
    let primary_meta = fs::symlink_metadata(primary_path).ok()?;
    if !primary_meta.is_file() {
        return None;
    }
    let primary_mode = primary_meta.mode() & 0o777;
    let deps = parse_depfile_sources(depfile, workspace_root).ok()?;
    observed.guard_sources(&deps, workspace_root)?;

    // A portable Cargo plan can produce a location-specific test after
    // an edit. Include all diagnostics in this decision, even on a
    // quiet run. Publish exactly once, either here or across worktrees.
    let mut portable = shared.is_some() && !deps.location_dependent && observed.relocatable();
    let roots = [
        workspace_root,
        effective_target,
        shared.map_or(effective_target, |(_, overlay)| overlay),
    ];
    portable = portable && !crate::overlay::mentions_output_location(stderr, &roots);
    let needles = roots.map(|p| p.as_os_str().as_bytes());
    let mut artifact_digest = |path: &Path, meta: &fs::Metadata| -> Option<Digest> {
        if !portable {
            return digest_file_fast(path, stamps);
        }
        // Each path has its own flag. A scan with no match returns
        // all false flags, one for each path supplied to the scanner.
        let (digest, stamp, hits) = scan::digest_file(path, &needles).ok()?;
        if stamp != Stamp::of(meta) {
            return None;
        }
        portable = !hits.contains(&true);
        stamps.put(&stamp, digest);
        Some(digest)
    };
    let primary_digest = artifact_digest(primary_path, &primary_meta)?;
    let primary_rlib_digest = recorded_rlib_digest(primary_path, &primary_digest, stamps);

    let rmeta = if let Some(path) = rmeta_path {
        let file = fs::symlink_metadata(path).ok()?;
        if !file.is_file() {
            return None;
        }
        Some(CachedArtifact {
            name: path.file_name()?.to_str()?.to_owned(),
            size: file.len(),
            digest: artifact_digest(path, &file)?,
        })
    } else {
        None
    };
    let unit_dir = match shared {
        Some((unit, _)) if portable => unit,
        _ => local_unit,
    };
    // The edit can add inputs missing from the original Cargo plan.
    // A partial list lets an old executable stand in for a changed one.
    let mut dep_inputs = Vec::new();
    for abs in deps.files {
        let rel = abs.strip_prefix(workspace_root).ok()?;
        dep_inputs.push((rel.to_path_buf(), digest_file_fast(&abs, stamps)?));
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
    if let (Some(part), Some(rp)) = (&rmeta, rmeta_path) {
        crate::cas::clone_or_copy_file(rp, &tmp_path.join(&part.name)).ok()?;
    }
    let meta = CachedBuildUnitMeta {
        observed,
        version: UNIT_CACHE_VERSION,
        fingerprint: fp,
        location: (!portable).then(|| crate::overlay::location(workspace_root, effective_target)),
        primary: CachedArtifact {
            name: primary_name,
            size: primary_meta.len(),
            digest: primary_digest,
        },
        primary_rlib_digest,
        primary_mode,
        rmeta,
        dep_inputs,
    };
    let record = DirectRecord::TestUnit.encode(&meta, stderr)?;
    write_atomic_bytes(&tmp_path.join("unit.meta"), &record).ok()?;

    publish_unit(tmp, unit_dir)?;
    Some(primary_rlib_digest.unwrap_or(primary_digest))
}

// Two worktrees can finish the same unit together. Keep the old entry
// visible until we can replace all of it. A reader which straddles the
// exchange checks each file against the digest in the record it opened.
fn publish_unit(tmp: tempfile::TempDir, dest: &Path) -> Option<()> {
    match fs::rename(tmp.path(), dest) {
        Ok(()) => {
            let _ = tmp.keep();
            return Some(());
        }
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {}
        Err(_) => return None,
    }
    let from = std::ffi::CString::new(tmp.path().as_os_str().as_bytes()).ok()?;
    let to = std::ffi::CString::new(dest.as_os_str().as_bytes()).ok()?;
    // SAFETY: both path strings are NUL terminated and live for the call.
    // After an exchange the TempDir owns the previous entry. If the
    // filesystem cannot exchange, leave the existing entry intact.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    (rc == 0).then_some(())
}

// ---- rustc invocation helpers ----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildRustcFallback {
    None,
    Incremental,
    ExternOrLinker,
}

// A non-member dependency outside this root has its own compiler
// namespace. Only use a leaf library whose *live* artifact, producer
// and consumer all agree. Neither restore it from another checkout nor
// try to compile that package from the consumer's working directory.
fn verified_external_library(
    store: &Store,
    work: &Path,
    target: &Path,
    dir: &Path,
    consumer: &BuildPlan,
    dep: &TargetDep,
) -> Option<()> {
    let (stem, name) = artifact_crate_name(&dep.rel_path)?;
    let headers = PlanHeader::list(store, &build_ws_prefix(dir))?;
    let mut matches = headers
        .iter()
        .filter_map(|header| header.indexed(dir, store))
        .filter(|r| r.summary.produced_stem == stem && r.summary.library);
    let mut plan = matches.next()?.into_plan()?;
    let manifest = dir.join("Cargo.toml");
    let digest = package_digest(&plan)?;
    if matches.next().is_some()
        || plan.crate_name != name
        || !is_pure_library(&plan)
        || plan.package_manifest != Path::new("Cargo.toml")
        || plan.out_dir_rel.is_some()
        || !plan.externs.is_empty()
        || !plan.target_deps.is_empty()
        || now_secs().saturating_sub(plan.recorded_at_secs) > PLAN_MAX_AGE_SECS
        || plan.captured_target_dir != target
        || consumer.captured_target_dir != target
        || plan.target_alias != Root::target(target).as_ref().and_then(Root::alias_key)
        || plan.marker == crate::overlay::PackageMarker::Legacy
        || plan.marker.select(&mut plan.env, false)
        || !consumer.guard_files.iter().any(|g| {
            g.check == GuardCheck::Contents
                && g.digest == Some(digest)
                && g.rel_path.ends_with("Cargo.toml")
                && work.join(&g.rel_path).canonicalize().ok().as_ref() == Some(&manifest)
        })
    {
        return None;
    }
    let stamps = store.stamps();
    if check_plan_guards(
        &plan,
        dir,
        store,
        false,
        &mut crate::diag::SharedGuards::default(),
    )
    .is_err()
        || plan.sources.is_empty()
        || plan_sources_changed_cached(&plan, dir, stamps, &mut SourceDigests::default())
    {
        return None;
    }
    let primary = plan.primary_artifact_digest?;
    // With -Zembed-metadata=no the consumer opens the description and
    // the archive separately. Require both live files from this producer
    // even when checking just one of the consumer's reads.
    let expected = if dep.rel_path == plan.primary_artifact_rel {
        primary
    } else if plan.produced_rmeta_rel.as_ref() == Some(&dep.rel_path) {
        plan.produced_rmeta_digest?
    } else {
        return None;
    };
    if dep.digest != expected
        || digest_file_fast(&target.join(&plan.primary_artifact_rel), stamps)? != primary
    {
        return None;
    }
    if let Some(meta) = plan.produced_rmeta_rel
        && digest_file_fast(&target.join(meta), stamps)? != plan.produced_rmeta_digest?
    {
        return None;
    }
    Some(())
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
    let plain = crate::session::unstyled(stderr);
    let text = String::from_utf8_lossy(&plain);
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
        || text.contains("error[E0786]")
        || crate::command::crate_id_collision(&text)
        || text.contains("error[E0523]")
        || text.contains("can't find crate")
        || text.contains("required to be available in rlib format")
        || text.contains("found possibly newer version")
        || text.contains("cannot find -l")
        || (text.contains("extern location for ") && text.contains("does not exist"))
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

fn extern_json(arg: &[u8]) -> bool {
    matches!(
        arg,
        b"--json=unused-externs" | b"--json=unused-externs-silent"
    )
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
            || (a.starts_with(b"--json=") && !extern_json(a))
            || a == b"--color"
            || a.starts_with(b"--color=")
    })
}

#[derive(Debug, PartialEq, Eq)]
enum RustcJsonLine {
    MetadataArtifact(PathBuf),
    RenderedDiagnostic(String),
    Aborted(String),
    Ignore,
    Raw,
}

/// Cargo suppresses rustc's final count on success and reports it
/// after the explanations on failure. A source diagnostic can have the
/// same text. Require rustc's summary shape and exact count syntax.
fn compiler_summary(msg: &serde_json::Value) -> Option<RustcJsonLine> {
    if !msg.get("code")?.is_null()
        || !msg.get("spans")?.as_array()?.is_empty()
        || !msg.get("children")?.as_array()?.is_empty()
    {
        return None;
    }
    fn counted(text: &str, one: &str, many: &str) -> bool {
        text.split_once(' ')
            .is_some_and(|(count, noun)| match count.parse::<usize>() {
                Ok(1) => noun == one,
                Ok(n) if n > 1 => noun == many,
                _ => false,
            })
    }
    let warnings = |s: &str| counted(s, "warning emitted", "warnings emitted");
    let text = msg.get("message")?.as_str()?;
    match msg.get("level")?.as_str()? {
        "warning" if warnings(text) => Some(RustcJsonLine::Ignore),
        "error" => {
            let reason = text.strip_prefix("aborting due to ")?;
            let (errors, extra) = reason
                .split_once("; ")
                .map_or((reason, None), |(a, b)| (a, Some(b)));
            (counted(errors, "previous error", "previous errors") && extra.is_none_or(warnings))
                .then(|| RustcJsonLine::Aborted(reason.to_owned()))
        }
        _ => None,
    }
}

fn failed_unit_label(plan: &BuildPlan, selected: Option<&TestSelector>) -> String {
    let package = &plan.package_name;
    let test = if plan.test_harness { " test" } else { "" };
    let kind = match selected {
        Some(TestSelector::Integration(name)) => format!("test \"{name}\""),
        Some(TestSelector::Bin(name)) => format!("bin \"{name}\"{test}"),
        Some(TestSelector::Example(name)) => format!("example \"{name}\"{test}"),
        Some(TestSelector::Lib) => format!("lib{test}"),
        None if plan.target_kind == "bin" => {
            let name = plan
                .exec_target
                .as_ref()
                .map_or(&plan.crate_name, |exec| &exec.target_name);
            format!("bin \"{name}\"")
        }
        None => "lib".to_owned(),
    };
    format!("could not compile `{package}` ({kind})")
}

fn parse_rustc_json_line(line: &str) -> RustcJsonLine {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if !trimmed.starts_with('{') {
        return RustcJsonLine::Raw;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return RustcJsonLine::Raw;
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
            Some(rendered) => compiler_summary(&val)
                .unwrap_or_else(|| RustcJsonLine::RenderedDiagnostic(rendered.to_owned())),
            None => RustcJsonLine::Ignore,
        },
        Some("future_incompat" | "unused_extern") => RustcJsonLine::Ignore,
        _ => RustcJsonLine::Raw,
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

struct CompilerText {
    rendered: Vec<u8>,
    reason: Option<String>,
}

impl CompilerText {
    fn finish_failure(
        &mut self,
        plan: &BuildPlan,
        selector: Option<&TestSelector>,
        colour: bool,
    ) -> io::Result<()> {
        if let Some(reason) = self.reason.take() {
            let label = failed_unit_label(plan, selector);
            let error = if colour {
                "\x1b[1m\x1b[91merror\x1b[0m:"
            } else {
                "error:"
            };
            writeln!(self.rendered, "{error} {label} due to {reason}")?;
        }
        Ok(())
    }
}

fn read_compiler_text(
    stderr: impl Read,
    cwd: &Path,
    mut on_metadata: impl FnMut(&Path),
) -> io::Result<CompilerText> {
    let mut err_bytes = Vec::new();
    let mut notified = false;
    let mut reason = None;
    {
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
                RustcJsonLine::Aborted(summary) => reason = Some(summary),
                RustcJsonLine::Ignore => {}
                RustcJsonLine::Raw => err_bytes.extend_from_slice(&buf),
            }
        }
    }
    Ok(CompilerText {
        rendered: err_bytes,
        reason,
    })
}

fn capture_rustc(
    mut cmd: Command,
    cwd: &Path,
    compiler: &mut crate::overlay::CompilerReads<'_>,
) -> Result<(i32, bool, CompilerText)> {
    let mut stderr = tempfile::tempfile()?;
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?);
    let status = compiler
        .spawn(&mut cmd)
        .context(crate::overlay::CompilerStart("starting direct rustc"))?
        .wait()?;
    stderr.rewind()?;
    let text = read_compiler_text(stderr, cwd, |_| {})?;
    Ok((crate::command::exit_code(status), status.success(), text))
}

fn capture_rustc_pipelined(
    mut cmd: Command,
    cwd: &Path,
    compiler: &mut crate::overlay::CompilerReads<'_>,
    on_metadata: impl FnMut(&Path),
) -> Result<(i32, bool, CompilerText)> {
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = compiler
        .spawn(&mut cmd)
        .context(crate::overlay::CompilerStart(
            "starting pipelined direct rustc",
        ))?;
    let stderr = child.stderr.take().expect("piped compiler stderr");
    let text = read_compiler_text(stderr, cwd, on_metadata)?;
    let status = child.wait().context("waiting for pipelined direct rustc")?;
    Ok((crate::command::exit_code(status), status.success(), text))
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

// Keep the aggregate and its one detail together. Only fixed labels and
// guard categories reach the workspace report, never paths or env values.
fn plan_fallback(store: &mut Store, reason: TestFallback, message: impl std::fmt::Display) {
    let (counter, _, label) = reason.names();
    let detail = format!("{message} subreason={label}");
    store.stamps().note_test_fallback(reason);
    fallback_log(store, counter, &detail);
    crate::why::event(
        "direct-test",
        &format!("fallback to Cargo ({counter}): {detail}"),
    );
}

// Group each consumer's inputs once. Checking every producer against the
// entire dependency list for every consumer is cubic on a chain of crates.
// Preserve duplicate observations, even if their digests disagree.
#[derive(Default)]
struct ProducerInputs<'a> {
    reads: Vec<&'a TargetDep>,
    externs: Vec<&'a Path>,
}

fn producer_inputs<'a>(
    externs: &'a [PlanExtern],
    deps: &'a [TargetDep],
) -> HashMap<&'a str, ProducerInputs<'a>> {
    let mut inputs: HashMap<_, ProducerInputs<'a>> = HashMap::with_capacity(deps.len());
    for dep in deps {
        if let Some(stem) = dep.rel_path.file_stem().and_then(OsStr::to_str) {
            inputs.entry(stem).or_default().reads.push(dep);
        }
    }
    for ext in externs {
        inputs
            .entry(ext.stem.as_str())
            .or_default()
            .externs
            .push(&ext.target_rel);
    }
    inputs
}

impl ProducerInputs<'_> {
    fn covered_by(&self, primary: &Path, metadata: Option<&Path>) -> bool {
        self.reads
            .iter()
            .map(|td| td.rel_path.as_path())
            .chain(self.externs.iter().copied())
            .all(|path| path == primary || Some(path) == metadata)
    }

    fn agrees_with(&self, clean: &HashMap<PathBuf, Digest>) -> bool {
        self.reads.iter().all(|td| {
            let recorded = if td.rel_path.extension() == Some(OsStr::new("rlib")) {
                td.rlib_digest.unwrap_or(td.digest)
            } else {
                td.digest
            };
            clean.get(&td.rel_path) == Some(&recorded)
        })
    }

    fn all_externs_observed(&self, stem: &str, deps: &[TargetDep]) -> bool {
        self.externs.iter().all(|&path| {
            if path.file_stem().and_then(OsStr::to_str) == Some(stem) {
                self.reads.iter().any(|td| td.rel_path == path)
            } else {
                deps.iter().any(|td| td.rel_path == path)
            }
        })
    }
}

// ---- main entry point ------------------------------------------------------

/// Attempt direct Cargo-free single-target `jato test` using recorded
/// `BuildPlan`s and `DirectTestBinding`s.
///
/// Returns `Ok(Some(exit_code))` when handled completely (either a clean
/// instant run, an incremental direct build + run, or a direct compiler error).
/// Returns `Ok(None)` on any structural change, ambiguity, missing plan/CAS
/// object, or unsupported flag so the caller falls back transparently to Cargo.
pub fn try_run_direct_test(
    args: &[OsString],
    at: usize,
    dev: bool,
    index: &mut crate::cas::CommandIndex,
    verify_fallback: &mut bool,
) -> Result<Option<i32>> {
    if !direct_test_enabled() || !crate::observe::available() {
        return Ok(None);
    }
    let Some(mut parsed) = parse_direct_test_args(args, at, dev) else {
        return Ok(None);
    };
    let cwd = env::current_dir()?;
    let Some(display) = crate::session::direct_display(&cwd, args, parsed.quiet) else {
        return Ok(None);
    };
    parsed.quiet = display.quiet;
    let Some(resolved_pkg) = parsed.package(&cwd) else {
        return Ok(None);
    };
    if crate::tests_cache::has_custom_runner_for_args(args, &cwd) {
        return Ok(None);
    }
    let Some(config) = crate::overlay::direct_config(&cwd) else {
        return Ok(None);
    };
    if config.target_dir
        && parsed.target_dir_override.is_none()
        && env::var_os("CARGO_TARGET_DIR").is_none()
    {
        return Ok(None);
    }
    let Some(workspace_raw) = roots::workspace_above(&cwd) else {
        return Ok(None);
    };
    let workspace_root = fs::canonicalize(&workspace_raw).unwrap_or(workspace_raw);
    let Some(effective_target) =
        resolve_target_dir(&workspace_root, &cwd, parsed.target_dir_override.as_deref())
    else {
        return Ok(None);
    };
    // A sibling plan can contain NUL-delimited marks even when this
    // checkout needs escaping and cannot supply the corresponding roots.
    let reloc_roots = Roots {
        work: Root::new(&workspace_root),
        target: Root::target(&effective_target),
    };
    if reloc_roots.work.is_none() || reloc_roots.target.is_none() {
        return Ok(None);
    }
    let Ok(mut store) = Store::open() else {
        return Ok(None);
    };
    index.retain(&store);
    let stamps = store.stamps().clone();
    let git_dir = crate::ra::git_common_dir(&workspace_root);
    let lock_hash = workspace_lock_hash(&workspace_root, &stamps).unwrap_or([0u8; 8]);

    // A compiler plan alone cannot tell which Cargo selection produced
    // it. A unique plan can still use different features, or belong to
    // another target with the same normalized rustc crate name. Look up
    // Cargo's exact selection before loading any workspace plans.
    let sig = parsed.binding_sig(&resolved_pkg, &config);
    let binding = {
        let now = now_secs();
        store
            .get_check_plan(&bind_ws_key(&workspace_root, &sig))
            .and_then(|b| DirectTestBinding::decode(&b))
            .filter(|b| {
                b.selection == sig && now.saturating_sub(b.recorded_at_secs) <= PLAN_MAX_AGE_SECS
            })
            .or_else(|| {
                git_dir.as_deref().and_then(|gd| {
                    store
                        .get_check_plan(&bind_repo_key(gd, &lock_hash, &sig))
                        .and_then(|b| DirectTestBinding::decode(&b))
                        .filter(|b| {
                            b.selection == sig
                                && now.saturating_sub(b.recorded_at_secs) <= PLAN_MAX_AGE_SECS
                        })
                })
            })
    };

    let Some(bind) = binding else {
        // Preserve the distinction between a cold cache and a known
        // workspace for which this selection still needs Cargo.
        if store.has_check_plan_prefix(&build_ws_prefix(&workspace_root))
            || git_dir.as_deref().is_some_and(|gd| {
                store.has_check_plan_prefix(&build_repo_epoch_prefix(gd, &lock_hash))
            })
        {
            fallback_log(
                &mut store,
                "dt_fb_no_binding",
                "test selection requires Cargo binding first",
            );
        }
        return Ok(None);
    };

    if bind.needs_diagnostics {
        fallback_log(
            &mut store,
            "dt_fb_other",
            "test needs the complete build diagnostics",
        );
        return Ok(None);
    }

    let mut workspace_crates = HashSet::new();
    let loaded = load_workspace_build_plans(
        &store,
        &workspace_root,
        &effective_target,
        &bind.target_stem,
        &mut workspace_crates,
    );
    let mut matched = None;
    let mut stale = None;
    let taken = crate::settings::taken_in(&workspace_root.join(".cargo"));
    for (i, candidate) in loaded.iter().enumerate() {
        if candidate.plan.produced_stem != bind.target_stem
            || profile_dir_of(&candidate.plan.profile_deps_rel) != Path::new(&parsed.profile_dir)
        {
            continue;
        }
        let manifest = &candidate.plan.package_manifest;
        let configuration = selection_configuration(manifest, &taken, |rel| {
            candidate
                .plan
                .guard_files
                .iter()
                .find(|g| g.check == GuardCheck::Contents && g.rel_path == rel)
                .and_then(|g| g.digest)
        });
        if let Some(reason) = candidate.mismatch.or_else(|| {
            (configuration != Some(bind.configuration)).then_some(PlanMismatch::Selection)
        }) {
            // Prefer a local explanation when both a repository plan
            // and the plan from this workspace fail validation.
            if stale.is_none() || !candidate.relocated {
                stale = Some((candidate, reason));
            }
        } else if matched.replace(i).is_some() {
            fallback_log(&mut store, "dt_fb_no_plan", "ambiguous binding BuildPlan");
            return Ok(None);
        }
    }
    let Some(target_idx) = matched else {
        if let Some((item, reason)) = stale {
            plan_fallback(
                &mut store,
                TestFallback::Binding,
                format_args!(
                    "binding BuildPlan guard file changed reason={}",
                    reason.explain(
                        &item.plan,
                        item.relocated,
                        &workspace_root,
                        &effective_target
                    )
                ),
            );
        } else {
            fallback_log(
                &mut store,
                "dt_fb_no_plan",
                "binding stem missing BuildPlan",
            );
        }
        return Ok(None);
    };
    let manifest = &loaded[target_idx].plan.package_manifest;
    if manifest != &bind.exec_target.manifest_dir_rel.join("Cargo.toml")
        || target_layout(&workspace_root.join(&bind.exec_target.manifest_dir_rel))
            != Some(bind.layout)
    {
        plan_fallback(
            &mut store,
            TestFallback::TargetInventory,
            "package targets changed since Cargo selected this test",
        );
        return Ok(None);
    }
    if WorkspaceDiscovery::test_identity(&workspace_root, &parsed, &config)
        != Some(bind.discovery.identity)
        || !bind.discovery.holds(&workspace_root, &store)
    {
        plan_fallback(
            &mut store,
            TestFallback::Discovery,
            "workspace discovery changed since Cargo selected this test",
        );
        return Ok(None);
    }
    let mut exec_target = bind.exec_target;

    // A binding recorded by a test runner only sees the effective
    // values. Its matching compiler plan also knows which are defaults.
    let target_plan = &loaded[target_idx].plan;
    exec_target
        .env_defaults
        .clone_from(&target_plan.env_defaults);
    // A binding from a different run may still carry a value for
    // this key. The selected plan takes precedence in either direction.
    exec_target
        .required_overrides
        .clone_from(&target_plan.required_overrides);
    exec_target
        .extra_env
        .retain(|(k, _)| !target_plan.required_overrides.contains(k));
    if let Some(compiler_target) = &target_plan.exec_target {
        for (key, value) in &compiler_target.extra_env {
            if crate::overlay::ordinary(key) {
                exec_target.extra_env.retain(|(k, _)| k != key);
                exec_target.extra_env.push((key.clone(), value.clone()));
            }
        }
    }
    let primary_manifest = target_plan.package_manifest.clone();
    // 2. Index library & proc-macro BuildPlans by `produced_stem`, and resolve
    //    any `CARGO_BIN_EXE_*` binary targets referenced by this test target!
    let mut by_stem: HashMap<String, usize> = HashMap::new();
    let mut bin_plans_by_pkg_name: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (idx, item) in loaded.iter().enumerate() {
        let p = &item.plan;
        if p.library() {
            let rank = (
                item.mismatch.is_none(),
                item.live_artifact_matches,
                item.sources_match,
                !item.relocated,
                p.target_deps.len(),
                p.recorded_at_secs,
            );
            match by_stem.get(&p.produced_stem).copied() {
                Some(prev)
                    if (
                        loaded[prev].mismatch.is_none(),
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
            && item.mismatch.is_none()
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

    // Keep the first failed check from ranking. The selected closure can
    // explain it without a second read after moving the plans.
    let mismatches: Vec<_> = loaded.iter().map(|item| item.mismatch).collect();
    let relocated: Vec<_> = loaded.iter().map(|item| item.relocated).collect();
    let mut plans: Vec<_> = loaded.into_iter().map(|item| item.plan).collect();
    let mut selected: BTreeSet<usize> = BTreeSet::new();
    selected.insert(target_idx);
    // Once this selection needs its recorded dependencies checked, a
    // fallback must not accept Cargo timestamps alone. This includes
    // builds with whole-build storage disabled.
    *verify_fallback = true;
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
            // A changed environment can invalidate exactly the plan
            // Cargo used. Even the only surviving plan, or one whose
            // bytes match the current live file, can belong to another
            // feature selection. Only the original binding can tell.
            let chosen = cands.and_then(|c| {
                let (_, expected) = bind.binaries.iter().find(|(name, _)| name == k)?;
                let features = plan_feature_cfgs(&plans[target_idx]);
                let mut matching = c.iter().copied().filter(|&i| {
                    let plan = &plans[i];
                    plan.package_manifest == primary_manifest
                        && plan.primary_artifact_digest == Some(*expected)
                        && plan_feature_cfgs(plan) == features
                });
                let first = matching.next()?;
                matching.next().is_none().then_some(first)
            });
            let Some(bidx) = chosen else {
                plan_fallback(
                    &mut store,
                    TestFallback::BinaryBinding,
                    "missing matching BuildPlan for CARGO_BIN_EXE dependency",
                );
                return Ok(None);
            };
            selected.insert(bidx);
            bin_exe_deps.push((k.clone(), v.clone(), bidx));
        }
    }

    // 3. Walk transitive workspace DAG closure across `--extern`, `target_deps`,
    //    and `CARGO_BIN_EXE_*` binary dependencies (compile-time `env!()`).
    let member_crates = std::sync::OnceLock::new();
    let declared = || {
        member_crates.get_or_init(|| {
            discover_local_repo_crates(
                &workspace_root,
                &config.local_paths,
                bind.discovery.manifest_dirs(&workspace_root),
                &bind.discovery.declarations,
            )
        })
    };
    let mut is_workspace_crate =
        |name: &str| workspace_crates.contains(name) || declared().contains(name);
    let mut verified_external = HashMap::new();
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
            } else if is_workspace_crate(&ext.name)
                || artifact_crate_name(&ext.target_rel)
                    .is_some_and(|(_, name)| is_workspace_crate(name))
            {
                // The target_deps pass below verifies the actual bytes.
                if let Some((_, name)) = artifact_crate_name(&ext.target_rel)
                    && declared().external_directory(name).is_some()
                    && plans[idx]
                        .target_deps
                        .iter()
                        .any(|d| d.rel_path == ext.target_rel)
                {
                    continue;
                }
                plan_fallback(
                    &mut store,
                    TestFallback::DirectExtern,
                    format_args!(
                        "missing upstream workspace BuildPlan origin={} kind={}",
                        plan_origin(relocated[idx]),
                        crate::manifest::path_kind(&ext.target_rel)
                    ),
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
                    if !relocated[idx]
                        && !workspace_crates.contains(cname)
                        && let Some(dir) = declared().external_directory(cname)
                        && verified_external
                            .get(&dep.rel_path)
                            .is_none_or(|d| *d == dep.digest)
                        && verified_external_library(
                            &store,
                            &workspace_root,
                            &effective_target,
                            dir,
                            &plans[idx],
                            dep,
                        )
                        .is_some()
                    {
                        verified_external.insert(dep.rel_path.clone(), dep.digest);
                        continue;
                    }
                    store.count("unverified_ws_dep_fallback", 1);
                    plan_fallback(
                        &mut store,
                        TestFallback::TransitiveDep,
                        format_args!(
                            "missing transitive workspace BuildPlan origin={} kind={}",
                            plan_origin(relocated[idx]),
                            crate::manifest::path_kind(&dep.rel_path)
                        ),
                    );
                    return Ok(None);
                }
            }
        }
    }

    // Validate structural guards across the entire closure.
    for &idx in &closure {
        if let Some(reason) = mismatches[idx] {
            plan_fallback(
                &mut store,
                TestFallback::Closure,
                format_args!(
                    "structural guard file changed reason={}",
                    reason.explain(
                        &plans[idx],
                        relocated[idx],
                        &workspace_root,
                        &effective_target
                    )
                ),
            );
            return Ok(None);
        }
        let plan = &plans[idx];
        if plan.package_manifest != primary_manifest
            && !package_digest(plan).is_some_and(|digest| {
                bind.dependencies.get(&plan.package_manifest) == Some(&digest)
            })
        {
            plan_fallback(
                &mut store,
                TestFallback::DepManifest,
                "dependency manifest changed since Cargo selected this test",
            );
            return Ok(None);
        }
    }

    // 4. Determine dirty crates using BLAKE3 digests (zero mtime reliance!).
    // rustc can inspect older candidates while resolving rebuilt
    // --externs. If we could rebuild the whole graph ourselves, each
    // edge into the local graph has already been checked. An opaque
    // dependency can still refer to the version it compiled against.
    let has_opaque_dependency = closure.iter().any(|&idx| {
        plans[idx]
            .externs
            .iter()
            .any(|ext| !by_stem.contains_key(&ext.stem))
    });
    let mut dirty: BTreeSet<usize> = BTreeSet::new();
    let mut verified_live_ws_deps = verified_external;
    let mut expected_cas_ws_deps: HashMap<PathBuf, (Digest, u64, u32, Option<Digest>)> =
        HashMap::new();
    let mut clean_resolved_digests: HashMap<PathBuf, Digest> = HashMap::new();
    let mut live_src_cache = SourceDigests::default();

    for &idx in &closure {
        let p = &mut plans[idx];
        let primary = p.package_manifest == primary_manifest;
        let role_changed = p.marker.select(&mut p.env, primary);
        if role_changed
            || plan_sources_changed_cached(p, &workspace_root, &stamps, &mut live_src_cache)
        {
            dirty.insert(idx);
        }
    }
    let mut references = HashMap::new();
    let inputs_for = |idx: usize| {
        let plan = &plans[idx];
        producer_inputs(&plan.externs, &plan.target_deps)
    };
    for &idx in &closure {
        if dirty.contains(&idx) {
            continue;
        }
        let p = &plans[idx];
        // A relocated plan whose outputs embed `WORK`/`TARGET` (e.g.
        // `env!("CARGO_MANIFEST_DIR")`) can never satisfy this checkout from
        // CAS or foreign artifacts — always recompile it locally.
        let usable_here =
            !p.pinned || (!relocated[idx] && p.captured_target_dir == effective_target);
        if !usable_here {
            dirty.insert(idx);
            continue;
        }

        let live_path = effective_target.join(&p.primary_artifact_rel);
        if p.target_kind == "lib" {
            let live_raw = digest_file_fast(&live_path, &stamps);
            let live_rlib = live_raw
                .as_ref()
                .and_then(|raw| recorded_rlib_digest(&live_path, raw, &stamps));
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
            if rev_deps.get(&idx).is_some_and(|deps| {
                deps.iter().any(|&dep_idx| {
                    references
                        .entry(dep_idx)
                        .or_insert_with(|| inputs_for(dep_idx))
                        .get(p.produced_stem.as_str())
                        .is_some_and(|files| {
                            !files.covered_by(
                                &p.primary_artifact_rel,
                                p.produced_rmeta_rel.as_deref(),
                            )
                        })
                })
            }) {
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
                let stem = up.produced_stem.as_str();
                let Some(files) = references
                    .entry(dep_idx)
                    .or_insert_with(|| inputs_for(dep_idx))
                    .get(stem)
                else {
                    continue;
                };
                if !files.agrees_with(&clean_resolved_digests)
                    || (relocated[dep_idx]
                        && !files.all_externs_observed(stem, &plans[dep_idx].target_deps))
                {
                    stale_down.push(dep_idx);
                }
            }
        }
    }
    // The index can cover a large dependency graph. Release it before
    // compiling or waiting for a long-running test.
    drop(references);
    dirty.extend(stale_down);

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

    // A plan learned from a Cargo runner may have no transcript.
    // Rebuilding a dirty compiler reproduces its own messages only.
    if closure.iter().any(|idx| {
        (!dirty.contains(idx) && plans[*idx].compiler_messages)
            || (!parsed.quiet && plans[*idx].script_warnings)
            // Only Cargo can aggregate dependency warnings across a package.
            || (plans[*idx].version & !(crate::command::SCRIPT_PLAN | crate::command::UNCHECKED_TARGET_READ) == crate::command::TEST_EXTERN_EPOCH && plans[*idx].args.iter().any(|a| a == b"--json=unused-externs"))
    }) {
        fallback_log(
            &mut store,
            "dt_fb_other",
            "Cargo has build diagnostics to show",
        );
        return Ok(None);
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
    // A binding learned when Cargo dispatched the binary can also
    // select a custom test program built without rustc --test.
    let Some(test_args) = crate::direct_exec::harness_args(
        parsed.test_filter,
        parsed.test_extra_args,
        parsed.quiet && plans[target_idx].test_harness,
    ) else {
        return Ok(None);
    };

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
            Some(&mut store),
            args,
            &exe_path,
            &test_cwd,
            test_args,
            runtime_env,
            crate::tests_cache::LaunchOutput {
                header: header.as_deref(),
                test_harness: plans[target_idx].test_harness,
                ..Default::default()
            },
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

    if let Some(name) = pre_compile_unverified_upstream(
        has_opaque_dependency,
        &dirty,
        &closure,
        &plans,
        &by_stem,
        &expected_cas_ws_deps,
        &effective_target,
        || declared(),
    ) {
        let name = name.to_owned();
        store.count("unverified_ws_dep_fallback", 1);
        plan_fallback(
            &mut store,
            TestFallback::CompilerRead,
            format!(
                "rebuilt upstream crate `{name}` would be read from target behind an opaque dependency"
            ),
        );
        return Ok(None);
    }

    // 5. Prepare isolated overlay & materialize any missing clean target_deps
    //    (plus clean CAS-backed target binary if needed in a cold worktree).
    let overlay = overlays().acquire_for_test(&store.dir, &overlay_dir_name(&workspace_root))?;
    let previous_deps = overlay.previous_deps.as_deref();
    let overlay_deps = overlay.dir.join("deps");
    let overlay_meta = overlay.dir.join("meta");
    let overlay_inc = overlay.dir.join("inc");
    let overlay_target = overlay.dir.join("target");
    let overlay_cache = overlay.dir.join("cache");
    let shared_root = store.dir.join("direct-test/shared");

    crate::overlay::reset_dir(&overlay_meta)?;

    if dirty.iter().any(|&idx| {
        plans[idx].marker == crate::overlay::PackageMarker::Legacy
            && plans[idx].out_dir_rel.is_some()
    }) {
        plan_fallback(
            &mut store,
            TestFallback::LegacyScript,
            "missing build script package marker plan",
        );
        return Ok(None);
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
            if let Some((stem, _)) = artifact_crate_name(&dep.rel_path)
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
                    plan_fallback(
                        &mut store,
                        TestFallback::UnverifiedMaterialization,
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
                    plan_fallback(
                        &mut store,
                        TestFallback::ConflictingDigests,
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
                plan_fallback(
                    &mut store,
                    TestFallback::LiveShadow,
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

    let mut generated = HashMap::<&Path, Vec<usize>>::new();
    for &idx in &dirty {
        let plan = &plans[idx];
        let Some(out) = plan.out_dir_rel.as_deref() else {
            continue;
        };
        let inputs = plan
            .target_deps
            .iter()
            .map(|d| crate::overlay::GeneratedFile {
                rel: &d.rel_path,
                digest: d.digest,
                rlib_digest: d.rlib_digest,
                size: d.size,
                mode: d.mode,
            });
        match crate::overlay::complete_out_dir(
            out,
            inputs,
            &effective_target,
            &overlay_target,
            &mut materialized_digests,
        ) {
            Ok(true) => generated.entry(out).or_default().push(idx),
            Ok(false) => (),
            Err(path) => {
                fallback_log(
                    &mut store,
                    "dt_fb_missing_cas",
                    &format!("could not verify generated file {}", path.display()),
                );
                return Ok(None);
            }
        }
    }

    let redirected = match crate::overlay::out_dir_bindings(
        &store.dir,
        generated,
        &effective_target,
        &overlay_target,
    ) {
        Ok(bindings) => bindings,
        Err(reason) => {
            fallback_log(&mut store, "dt_fb_missing_cas", reason);
            return Ok(None);
        }
    };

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
        unverified: Option<String>,
        observed: Option<CompilerInputs>,
        code: i32,
        success: bool,
        stderr: Vec<u8>,
        fallback: BuildRustcFallback,
        primary_path: PathBuf,
        rmeta_path: Option<PathBuf>,
        depfile: PathBuf,
        digests: Option<UnitDigests>,
        pre_fp: Option<Digest>,
    }

    struct SchedState<'a> {
        unmet_deps: HashMap<usize, usize>,
        ready_queue: VecDeque<usize>,
        in_flight: usize,
        completed_idx: HashSet<usize>,
        rmeta_signaled: HashSet<usize>,
        produced_artifacts: HashMap<String, (PathBuf, Option<PathBuf>)>,
        produced_rmeta: HashMap<String, PathBuf>,
        produced_digests: HashMap<&'a Path, Digest>,
        compile_results: HashMap<usize, CompileResult>,
        reused_warnings: HashMap<usize, Vec<u8>>,
        unit_hits: u64,
        pipelined_starts: u64,
        stop_launching: bool,
        fatal_error: Option<(bool, anyhow::Error)>,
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
        reused_warnings: HashMap::new(),
        unit_hits: 0,
        pipelined_starts: 0,
        stop_launching: false,
        fatal_error: None,
    });
    let sched_cv = Condvar::new();

    let cache_dir_ref = store.dir.clone();
    let store_clones = store.supports_clones();
    let max_threads = thread::available_parallelism().map_or(8, |n| n.get());
    let total_dirty = topo_order.len();
    let workers = total_dirty.min(max_threads).max(1);

    let bin_overrides_for = |idx: usize,
                             produced_artifacts: &HashMap<String, (PathBuf, Option<PathBuf>)>,
                             produced_digests: &HashMap<&Path, Digest>|
     -> Vec<(Vec<u8>, PathBuf, Digest)> {
        let mut bin_ov = Vec::new();
        if idx == target_idx {
            for (env_key, _, bidx) in &bin_exe_deps {
                let bplan = &plans[*bidx];
                if let Some((p, _)) = produced_artifacts.get(&bplan.produced_stem)
                    && let Some(&d) = produced_digests.get(bplan.primary_artifact_rel.as_path())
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
            let has_out_dir_mat = redirected.contains_key(&idx);
            let bin_ov = bin_overrides_for(idx, &snap_artifacts, &snap_digests);

            // Synchronous unit-cache lookup whenever all direct upstreams have finished.
            let mut sources = FingerprintedSources::default();
            let pre_fp = if all_up_done {
                build_unit_fingerprint(
                    plan,
                    &mut sources,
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
                let hex = blake3::Hash::from(fp).to_hex();
                let shared_unit = shared_root.join(&hex[..2]).join(hex.as_str());
                let reused = try_reuse_cached_unit(
                    previous_deps,
                    &local_unit,
                    fp,
                    &stem_out,
                    &workspace_root,
                    &effective_target,
                    plan,
                    &store,
                    &sources,
                )
                .or_else(|| {
                    (!plan.pinned).then(|| {
                        try_reuse_cached_unit(
                            previous_deps,
                            &shared_unit,
                            fp,
                            &stem_out,
                            &workspace_root,
                            &effective_target,
                            plan,
                            &store,
                            &sources,
                        )
                    })?
                });
                if let Some(hit) = reused {
                    // A cache hit has both final artifacts. Only the
                    // early rustc notification needs a separate metadata
                    // link while the library is still being compiled.
                    let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight -= 1;
                    st.produced_artifacts.insert(
                        plan.produced_stem.clone(),
                        (hit.primary_path, hit.rmeta_path),
                    );
                    hit.digests.record(plan, &mut st.produced_digests);
                    st.completed_idx.insert(idx);
                    st.rmeta_signaled.insert(idx);
                    // Wait until we know Cargo is not going to replay these.
                    if !hit.stderr.is_empty() {
                        st.reused_warnings.insert(idx, hit.stderr);
                    }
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
            let pipeline = pipelined_dependents
                .get(&idx)
                .is_some_and(|v| !v.is_empty());

            // Like Cargo, keep the rendered diagnostics. The next
            // launch may request a different colour setting.
            let diagnostics: &[&str] = &[
                "--error-format=json",
                "--json=diagnostic-rendered-ansi,artifacts",
            ];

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

                let inc_dir_name = seed_inc_for_crate(
                    &store,
                    &overlay_inc,
                    &effective_target,
                    &overlay_target,
                    &workspace_root,
                    &reloc_roots,
                    plan,
                    has_out_dir_mat,
                    store_clones,
                    mold_threads_args.as_ref(),
                    diagnostics,
                );

                if !parsed.quiet {
                    if display.colour {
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

                let build_cmd = |use_inc: bool| -> Result<Command> {
                    let mut cmd = Command::new(&plan.program);
                    cmd.env_clear();
                    crate::overlay::compiler_env(
                        &mut cmd,
                        &plan.env,
                        &plan.env_defaults,
                        &reloc_roots,
                    );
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
                    cmd.args(diagnostics);
                    if let Some(ref margs) = mold_threads_args {
                        cmd.args(margs);
                    }
                    if use_inc {
                        cmd.arg("-C")
                            .arg(format!("incremental={}", overlay_inc.display()));
                    }
                    if let Some(binding) = redirected.get(&idx) {
                        crate::mount::attach_files(&mut cmd, std::slice::from_ref(binding))?;
                    }
                    crate::jobs::Place::attach(permit.as_ref(), &mut cmd);
                    Ok(cmd)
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

                let mut compiler = crate::overlay::CompilerReads::new(&cache_dir_ref);
                let (mut code, mut success, mut stderr) = if pipeline {
                    capture_rustc_pipelined(
                        build_cmd(true)?,
                        &run_cwd,
                        &mut compiler,
                        notify_metadata,
                    )?
                } else {
                    capture_rustc(build_cmd(true)?, &run_cwd, &mut compiler)?
                };
                let mut report = compiler.finish();
                let mut fb = if success {
                    BuildRustcFallback::None
                } else {
                    classify_rustc_failure(&stderr.rendered)
                };
                if fb == BuildRustcFallback::Incremental && !signaled_rmeta.load(Ordering::Relaxed)
                {
                    if let Some(ref dname) = inc_dir_name {
                        let _ = fs::remove_dir_all(overlay_inc.join(dname));
                    }
                    let retry = if pipeline {
                        capture_rustc_pipelined(
                            build_cmd(false)?,
                            &run_cwd,
                            &mut compiler,
                            notify_metadata,
                        )?
                    } else {
                        capture_rustc(build_cmd(false)?, &run_cwd, &mut compiler)?
                    };
                    report = compiler.finish();
                    code = retry.0;
                    success = retry.1;
                    stderr = retry.2;
                    fb = if success {
                        BuildRustcFallback::None
                    } else {
                        classify_rustc_failure(&stderr.rendered)
                    };
                }
                if !success {
                    let selector = (idx == target_idx).then_some(&parsed.selector);
                    stderr.finish_failure(plan, selector, display.colour)?;
                }
                let stderr = stderr.rendered;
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
                let digests = if success
                    && fb == BuildRustcFallback::None
                    && primary_path.is_file()
                    && plan.produced_rmeta_rel.is_some() == rmeta_path.is_some()
                {
                    UnitDigests::read(&primary_path, rmeta_path.as_deref(), &stamps)
                } else {
                    None
                };
                let depfile =
                    stem_out.join(format!("{}{}.d", plan.crate_name, plan.extra_filename));
                let unverified = crate::diag::unverified_local_read(
                    has_opaque_dependency,
                    report.as_ref(),
                    &effective_target,
                    |rel, stem, name| {
                        verified_live_ws_deps.contains_key(rel)
                            || (rebuilt_stems.contains(stem) && declared().only_local_edges(name))
                            || !(by_stem.contains_key(stem)
                                || workspace_crates.contains(name)
                                || declared().contains(name))
                    },
                );
                let observed = report.and_then(|r| {
                    CompilerInputs::collect(
                        r,
                        None,
                        &plan.guard_files,
                        &workspace_root,
                        &effective_target,
                        &stamps,
                    )
                });
                Ok(CompileResult {
                    unverified,
                    observed,
                    code,
                    success,
                    stderr,
                    fallback: fb,
                    primary_path,
                    rmeta_path,
                    depfile,
                    digests,
                    pre_fp,
                })
            };

            match run_one() {
                Ok(item) => {
                    let ok_with_digest = item.success
                        && item.fallback == BuildRustcFallback::None
                        && item.primary_path.is_file()
                        && item.digests.is_some();
                    let mut st = sched.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight -= 1;
                    if ok_with_digest {
                        let cd = item.digests.unwrap();
                        st.produced_artifacts.insert(
                            plan.produced_stem.clone(),
                            (item.primary_path.clone(), item.rmeta_path.clone()),
                        );
                        cd.record(plan, &mut st.produced_digests);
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
                        st.fatal_error = Some((has_out_dir_mat, e));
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
    if let Some((bound, err)) = st.fatal_error {
        if bound && err.is::<crate::overlay::CompilerStart>() {
            fallback_log(
                &mut store,
                "dt_fb_missing_cas",
                &format!("could not preserve the original OUT_DIR: {err:#}"),
            );
            return Ok(None);
        }
        return Err(err);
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
        if item.unverified.is_some() {
            plan_fallback(
                &mut store,
                TestFallback::CompilerRead,
                "direct compiler read unverified workspace dependency",
            );
            return Ok(None);
        }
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
            continue;
        }
        if !item.primary_path.is_file() {
            fallback_log(
                &mut store,
                "dt_fb_rustc_failed",
                "direct rustc did not emit expected primary artifact",
            );
            return Ok(None);
        }
        if item.digests.is_none() {
            fallback_log(
                &mut store,
                "dt_fb_rustc_failed",
                "failed to digest direct rustc output",
            );
            return Ok(None);
        }
    }

    // Do not interleave a cache hit with an unrelated compiler, or lose
    // warnings from a successful dependency when the test fails. Print
    // the diagnostics before waiting for publication.
    let mut failed = false;
    for &idx in &topo_order {
        if let Some(messages) = st.reused_warnings.remove(&idx) {
            let _ = io::stderr().write_all(&display.render(&messages));
        }
        if let Some(item) = st.compile_results.get(&idx) {
            if !item.success {
                failed = true;
                log(
                    "direct-test",
                    format_args!(
                        "direct rustc failed for {} (code={}, stderr={}B)",
                        plans[idx].crate_name,
                        item.code,
                        item.stderr.len()
                    ),
                );
            }
            if !item.stderr.is_empty() {
                let _ = io::stderr().write_all(&display.render(&item.stderr));
            }
        }
    }
    // A failed test still leaves useful dependencies for the next
    // edit. A pipelined child can finish before an upstream failure,
    // so require every producer to have finished successfully too.
    for &idx in &topo_order {
        let Some(item) = st.compile_results.remove(&idx) else {
            continue;
        };
        if !item.success
            || (failed
                && !plan_up_indices[&idx]
                    .iter()
                    .all(|up| st.completed_idx.contains(up)))
        {
            continue;
        }
        let plan = &plans[idx];
        let has_out_dir_mat = redirected.contains_key(&idx);
        let fp = item.pre_fp.or_else(|| {
            let bin_ov = bin_overrides_for(idx, &produced_artifacts, &produced_digests);
            build_unit_fingerprint(
                plan,
                &mut FingerprintedSources::default(),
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
        if let (Some(fp), Some(observed)) = (fp, item.observed) {
            let local_unit = overlay_cache.join(&plan.produced_stem);
            let hex = blake3::Hash::from(fp).to_hex();
            let shared_unit = shared_root.join(&hex[..2]).join(hex.as_str());
            let _ = save_cached_unit(
                &local_unit,
                (!plan.pinned).then_some((shared_unit.as_path(), overlay.dir.as_path())),
                fp,
                &item.primary_path,
                item.rmeta_path.as_deref(),
                &item.depfile,
                observed,
                &item.stderr,
                &workspace_root,
                &effective_target,
                &stamps,
            );
        }
    }

    if failed {
        store.count("direct_test_direct", 1);
        if unit_hits > 0 {
            store.count("direct_test_unit_hit", unit_hits);
        }
        if pipelined_starts > 0 {
            store.count("direct_test_pipelined", pipelined_starts);
        }
        store.settle();
        // This is a compilation failure, so return Cargo’s status even
        // when the compiler itself uses a different exit code.
        return Ok(Some(101));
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
        Some(&mut store),
        args,
        &exe_path,
        &test_cwd,
        test_args,
        runtime_env,
        crate::tests_cache::LaunchOutput {
            header: header.as_deref(),
            test_harness: plans[target_idx].test_harness,
            ..Default::default()
        },
    );
    // Keep `overlay` alive until `run_single_direct` completes!
    drop(overlay);
    result
}

#[allow(clippy::too_many_arguments)]
fn pre_compile_unverified_upstream<'a>(
    has_opaque_dependency: bool,
    dirty: &BTreeSet<usize>,
    closure: &BTreeSet<usize>,
    plans: &'a [BuildPlan],
    by_stem: &HashMap<String, usize>,
    expected_cas_ws_deps: &HashMap<PathBuf, (Digest, u64, u32, Option<Digest>)>,
    effective_target: &Path,
    declared: impl FnOnce() -> &'a crate::diag::LocalCrates,
) -> Option<&'a str> {
    if !has_opaque_dependency || dirty.is_empty() {
        return None;
    }
    let mut dirty_up: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut has_dirty_edge = false;
    for &idx in dirty {
        let mut seen = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(&ext.stem)
                && up_idx != idx
                && dirty.contains(&up_idx)
                && seen.insert(up_idx)
            {
                dirty_up.entry(idx).or_default().push(up_idx);
                has_dirty_edge = true;
            }
        }
        for dep in &plans[idx].target_deps {
            if let Some((stem, _)) = artifact_crate_name(&dep.rel_path)
                && let Some(&up_idx) = by_stem.get(stem)
                && up_idx != idx
                && dirty.contains(&up_idx)
                && seen.insert(up_idx)
            {
                dirty_up.entry(idx).or_default().push(up_idx);
                has_dirty_edge = true;
            }
        }
    }
    if !has_dirty_edge && expected_cas_ws_deps.is_empty() {
        return None;
    }
    let paths = declared();
    let mut local_extern_up: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in closure {
        let mut seen = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(&ext.stem)
                && up_idx != idx
                && closure.contains(&up_idx)
                && seen.insert(up_idx)
            {
                local_extern_up.entry(idx).or_default().push(up_idx);
            }
        }
    }
    let artifact_present_in_target = |up: &BuildPlan, dep: &BuildPlan| -> bool {
        if effective_target.join(&up.primary_artifact_rel).exists() {
            return true;
        }
        if up
            .produced_rmeta_rel
            .as_ref()
            .is_some_and(|r| effective_target.join(r).exists())
        {
            return true;
        }
        dep.target_deps.iter().any(|d| {
            artifact_crate_name(&d.rel_path).is_some_and(|(s, _)| s == up.produced_stem)
                && effective_target.join(&d.rel_path).exists()
        })
    };
    for &dep_idx in dirty {
        let mut visited: HashSet<usize> = HashSet::new();
        let mut ancestors: BTreeSet<usize> = BTreeSet::new();
        let mut stack = vec![dep_idx];
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if cur != dep_idx {
                ancestors.insert(cur);
            }
            if let Some(ups) = dirty_up.get(&cur) {
                stack.extend(ups.iter().copied());
            }
        }
        let direct_extern_stems: HashSet<&str> = plans[dep_idx]
            .externs
            .iter()
            .map(|e| e.stem.as_str())
            .collect();
        if !ancestors.is_empty() {
            let mut local_reachable: HashSet<usize> = HashSet::new();
            let mut lstack = vec![dep_idx];
            while let Some(cur) = lstack.pop() {
                if !local_reachable.insert(cur) {
                    continue;
                }
                if let Some(ups) = local_extern_up.get(&cur) {
                    lstack.extend(ups.iter().copied());
                }
            }
            for &up_idx in &ancestors {
                let up = &plans[up_idx];
                if paths.only_local_edges(&up.crate_name)
                    || direct_extern_stems.contains(up.produced_stem.as_str())
                {
                    continue;
                }
                if !local_reachable.contains(&up_idx)
                    || artifact_present_in_target(up, &plans[dep_idx])
                {
                    return Some(up.crate_name.as_str());
                }
            }
        }
        if !expected_cas_ws_deps.is_empty() {
            for d in &plans[dep_idx].target_deps {
                if expected_cas_ws_deps.contains_key(&d.rel_path)
                    && let Some((stem, name)) = artifact_crate_name(&d.rel_path)
                    && !direct_extern_stems.contains(stem)
                    && !paths.only_local_edges(name)
                    && effective_target.join(&d.rel_path).exists()
                {
                    return Some(name);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_direct_test_plan_fallback_counts_once_without_an_index_commit() {
        use TestFallback::*;
        let cases = [
            (BinaryBinding, "binary_binding"),
            (DirectExtern, "direct_extern"),
            (TransitiveDep, "transitive_dep"),
            (UnverifiedMaterialization, "unverified_materialization"),
            (ConflictingDigests, "conflicting_digests"),
            (LiveShadow, "live_shadow"),
            (CompilerRead, "compiler_read"),
            (Binding, "binding"),
            (TargetInventory, "target_inventory"),
            (Discovery, "discovery"),
            (Closure, "closure"),
            (DepManifest, "dep_manifest"),
            (LegacyScript, "legacy_script"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_at(dir.path().join("cache")).unwrap();
        let version = store.data_version();
        assert_eq!(TestFallback::ALL.len(), cases.len());
        for (i, (reason, name)) in cases.into_iter().enumerate() {
            let (parent, key, label) = reason.names();
            assert_eq!(reason as usize, i);
            assert_eq!(label, name);
            let prefix = if i < 7 {
                assert_eq!(parent, "dt_fb_upstream_plan");
                "dt_upstream_"
            } else {
                assert_eq!(parent, "dt_fb_guard");
                "dt_guard_"
            };
            assert_eq!(key, format!("{prefix}{name}"));
            plan_fallback(&mut store, reason, "test");
            let counts: HashMap<_, _> = store.stamps().read_counters().into_iter().collect();
            assert_eq!(counts["direct_test_cargo"], i as u64 + 1);
            for (j, (other, _)) in cases.iter().enumerate() {
                assert_eq!(counts[other.names().1], u64::from(j <= i));
            }
        }
        assert_eq!(store.data_version(), version);
        let stats = store.stats(false).unwrap();
        assert_eq!(stats.counters["dt_fb_upstream_plan"], 7);
        assert_eq!(stats.counters["dt_fb_guard"], 6);
        let text = crate::report(&stats);
        for (reason, name) in cases {
            let field = format!("{name}=1");
            assert_eq!(
                text.split([' ', '(', ')', ','])
                    .filter(|s| *s == field)
                    .count(),
                1,
                "{text}"
            );
            assert!(!text.contains(reason.names().1), "{text}");
        }
    }

    #[test]
    fn a_direct_test_guard_reports_the_recorded_check_without_its_path() {
        let mut plan = sample_build_plan();
        let index = plan.guard_files.len();
        plan.guard_files.push(GuardFile {
            rel_path: "/work/target/deps/libprivate.rlib".into(),
            check: GuardCheck::ObservedFile,
            digest: Some([7; 32]),
        });
        assert_eq!(
            PlanMismatch::Input(index).explain(
                &plan,
                true,
                Path::new("/work"),
                Path::new("/work/target")
            ),
            "input origin=repository root=target kind=rlib check=ObservedFile recorded=true"
        );
    }

    #[test]
    fn linked_source_digests_round_trip_in_each_plan_layout() {
        let mut plan = sample_build_plan();
        for n in 0..512 {
            plan.sources.push(SourceEntry {
                rel_path: format!("data/á b/{n}.bin").into(),
                digest: *blake3::hash(format!("item {n}").as_bytes()).as_bytes(),
            });
        }
        let json = serde_json::to_vec(&plan).unwrap();
        let mut previous =
            crate::wire::Writer(crate::command::LEGACY_TEST_PLAN_BODY_EPOCH.to_vec());
        previous.bytes(&json);
        previous.0.extend([0; 4]);
        let current = plan.clone().into_body().unwrap();
        assert!(current.len() * 2 < previous.0.len());
        for data in [&json, &previous.0, &current] {
            let decoded = BuildPlan::from_body(data).unwrap();
            assert_eq!(serde_json::to_vec(&decoded).unwrap(), json);
        }
        for missing in [1, 31, 32, 33] {
            assert!(BuildPlan::from_body(&current[..current.len() - missing]).is_none());
        }
        // The new layout must never accept two lists of source inputs.
        previous.0[..4].copy_from_slice(crate::command::TEST_PLAN_BODY_EPOCH);
        previous.0.push(0);
        assert!(BuildPlan::from_body(&previous.0).is_none());
        let mut bad = crate::wire::Writer(crate::command::TEST_PLAN_BODY_EPOCH.to_vec());
        bad.bytes(&serde_json::to_vec(&sample_build_plan()).unwrap());
        bad.0.extend([0, 0, 0, 0, 1, 1, 255]);
        bad.0.extend([0; 32]);
        assert!(BuildPlan::from_body(&bad.0).is_none());
    }

    #[test]
    fn direct_test_compact_inputs_keep_legacy_plans_and_reject_malformed_lists() {
        let mut p = sample_build_plan();
        p.args = vec![vec![0xff, 0x00], vec![], b"--edition=2024".to_vec()];
        p.env = vec![(b"FLAG".to_vec(), vec![]), (b"X".to_vec(), vec![0x81])];
        for check in [
            GuardCheck::Contents,
            GuardCheck::Directory,
            GuardCheck::Link,
            GuardCheck::Observed,
            GuardCheck::Program,
            GuardCheck::ObservedFile,
            GuardCheck::Attributes,
            GuardCheck::Update,
        ] {
            p.guard_files.push(GuardFile {
                check,
                rel_path: "some path/é".into(),
                digest: (check != GuardCheck::Observed).then_some([5; 32]),
            });
        }
        for rlib_digest in [None, Some([7; 32])] {
            p.target_deps.push(TargetDep {
                rel_path: "deps/libexample.rlib".into(),
                digest: [9; 32],
                rlib_digest,
                size: u64::MAX,
                mode: u32::MAX,
            });
        }
        let json = serde_json::to_vec(&p).unwrap();
        let compact = p.clone().into_body().unwrap();
        assert!(compact.len() < json.len());
        for raw in [&json, &compact] {
            let restored = BuildPlan::from_body(raw).unwrap();
            assert_eq!(serde_json::to_vec(&restored).unwrap(), json);
        }
        let record = p.encode().unwrap();
        let mut legacy = record.clone();
        let (_, _, body) = checked_parts(&record).unwrap();
        legacy.truncate(record.len() - body.len());
        legacy.extend(zstd::bulk::compress(&json, 1).unwrap());
        let h = blake3::hash(&legacy[36..]);
        legacy[4..36].copy_from_slice(h.as_bytes());
        for bytes in [record, legacy] {
            let restored = BuildPlan::decode(&bytes).unwrap();
            assert_eq!(serde_json::to_vec(&restored).unwrap(), json);
        }
        assert!(BuildPlan::from_body(&compact[..compact.len() - 1]).is_none());
        let mut extra = compact.clone();
        extra.push(0);
        assert!(BuildPlan::from_body(&extra).is_none());
        let mut bad = crate::wire::Writer(crate::command::TEST_PLAN_BODY_EPOCH.to_vec());
        bad.bytes(&json);
        bad.0.extend([0; 4]);
        assert!(BuildPlan::from_body(&bad.0).is_none());
        let mut bad = crate::wire::Writer(crate::command::TEST_PLAN_BODY_EPOCH.to_vec());
        bad.bytes(&serde_json::to_vec(&sample_build_plan()).unwrap());
        bad.0.extend([0, 0, 1, 255, 0, 0, 0]);
        assert!(BuildPlan::from_body(&bad.0).is_none());
        let mut count = crate::wire::Writer(crate::command::TEST_PLAN_BODY_EPOCH.to_vec());
        count.bytes(&serde_json::to_vec(&sample_build_plan()).unwrap());
        count.number(u64::MAX);
        assert!(BuildPlan::from_body(&count.0).is_none());
    }

    #[test]
    fn test_edges_preserve_every_artifact_and_consumer_observation() {
        let read = |path: &str, digest| TargetDep {
            rel_path: path.into(),
            digest: [digest; 32],
            rlib_digest: path.ends_with(".rlib").then_some([9; 32]),
            size: 1,
            mode: 0o644,
        };
        let external = |stem: &str, path: &str| PlanExtern {
            name: "alias".into(),
            target_rel: path.into(),
            stem: stem.into(),
        };
        let archive = Path::new("deps/liba.rlib");
        let metadata = Path::new("deps/liba.rmeta");
        let mut clean = HashMap::from([
            (archive.to_owned(), [9; 32]),
            (metadata.to_owned(), [2; 32]),
        ]);
        let mut deps = vec![
            read("deps/liba.rlib", 1),
            read("deps/liba.rmeta", 2),
            read("other/libb.rmeta", 3),
        ];
        let args = [
            external("liba", "deps/liba.rlib"),
            external("liba", "deps/liba.rmeta"),
            external("libb", "deps/libb.rmeta"),
            external("alias", "deps/liba.rmeta"),
        ];
        {
            let inputs = producer_inputs(&args, &deps);
            let a = &inputs["liba"];
            assert!(a.covered_by(archive, Some(metadata)));
            assert!(!a.covered_by(archive, None));
            assert!(a.agrees_with(&clean));
            assert!(a.all_externs_observed("liba", &deps));
            assert!(inputs["alias"].all_externs_observed("alias", &deps));
            let b = &inputs["libb"];
            assert!(!b.all_externs_observed("libb", &deps));
            assert!(!b.covered_by(Path::new("deps/libb.rmeta"), None));
            clean.insert(archive.to_owned(), [1; 32]);
            assert!(!a.agrees_with(&clean));
            clean.insert(archive.to_owned(), [9; 32]);
            clean.remove(metadata);
            assert!(!a.agrees_with(&clean));
        }
        clean.insert(metadata.to_owned(), [2; 32]);
        deps.push(read("deps/liba.rmeta", 4));
        assert!(!producer_inputs(&args, &deps)["liba"].agrees_with(&clean));
    }

    #[test]
    fn test_plans_never_pair_an_rlib_with_its_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libexample.rlib");
        let stamps = crate::stamps::StampCache::open(dir.path()).unwrap();
        let archive = |data: &str| {
            format!(
                "!<arch>\n{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}\x60\n{data}",
                "demo.1.a.rcgu.o/",
                0,
                0,
                0,
                100644,
                data.len()
            )
        };
        fs::write(&path, archive("original")).unwrap();
        let original = digest_file_fast(&path, &stamps).unwrap();
        let expected = scan::digest_rlib(&path).unwrap().unwrap().0;
        // Cargo can install a new file under the same name after the
        // compiler finished, but before its recording thread reaches it.
        let next = dir.path().join("next");
        fs::write(&next, archive("replaced")).unwrap();
        fs::rename(&next, &path).unwrap();
        let replacement = digest_file_fast(&path, &stamps).unwrap();
        let later = rlib_digest_fast(&path, &stamps).unwrap();
        assert_ne!(expected, later);
        assert_ne!(original, replacement);
        assert_eq!(recorded_rlib_digest(&path, &original, &stamps), None);
        assert_eq!(
            recorded_rlib_digest(&path, &replacement, &stamps),
            Some(later)
        );
        // A known mapping can still identify the exact bytes after the
        // original file disappeared.
        stamps.put(&crate::stamps::rlib_by_raw_key(&original), expected);
        assert_eq!(
            recorded_rlib_digest(&path, &original, &stamps),
            Some(expected)
        );
    }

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
        assert_eq!(p.cargo_options, words("-p shiftup-bdd --test bdd"));

        let b = words("test -p leaf --lib works --release -F extra -- --nocapture");
        let pb = parse_direct_test_args(&b, 0, false).expect("lib test");
        assert_eq!(pb.want_pkg.as_deref(), Some("leaf"));
        assert_eq!(pb.selector, TestSelector::Lib);
        assert_eq!(pb.profile_dir, "release");
        assert_eq!(pb.cargo_options, words("-p leaf --lib --release -F extra"));
        assert_eq!(pb.test_filter, Some(OsString::from("works")));
        assert_eq!(pb.test_extra_args, words("--nocapture"));

        let sig = |line: &str| {
            parse_direct_test_args(&words(line), 0, false)
                .unwrap()
                .binding_sig("leaf", &Default::default())
        };
        let baseline = sig("test -p leaf --lib");
        assert_eq!(baseline, sig("test -q name -p leaf --lib -- --nocapture"));
        for other in [
            "test -p leaf --lib --profile dev",
            "test -p leaf --lib --profile test",
            "test -p leaf --lib --ignore-rust-version",
            "test -p leaf --lib --features alt",
            "test -p leaf --lib --no-default-features",
            "test -p leaf --lib --target wasm32-unknown-unknown",
        ] {
            assert_ne!(baseline, sig(other), "{other}");
        }

        // Unsupported / multi-target / non-executing invocations defer to Cargo.
        for rejected in [
            "test",
            "test --workspace",
            "test -p leaf --test a --test b",
            "test -p leaf --test spec*",
            "test -p leaf --bin cli?",
            "test -p leaf --example e[12]",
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
        for message in [
            "error: found crates (`x` and `x`) with colliding StableCrateId values",
            "error: found crates `x` and `x` with colliding `StableCrateId` values",
        ] {
            assert_eq!(
                classify_rustc_failure(message.as_bytes()),
                BuildRustcFallback::ExternOrLinker,
                "{message}"
            );
        }
        assert_eq!(
            classify_rustc_failure(b"error: current compile error\n --> tests/verdict.rs:1:1"),
            BuildRustcFallback::None
        );
    }

    fn sample_build_plan() -> BuildPlan {
        BuildPlan {
            compiler_messages: false,
            script_warnings: false,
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
            marker: Default::default(),
            program: PathBuf::from("/usr/bin/rustc"),
            rustc_stamp: [1, 2, 3, 4],
            args: Vec::new(),
            cwd: PathBuf::new(),
            env: Vec::new(),
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: Vec::new(),
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            external_guards: Vec::new(),
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: PathBuf::from("/tmp/target"),
            state_recipe: None,
            captured_inc_mark: None,
            exec_target: None,
        }
    }

    #[test]
    fn a_rebuilt_library_has_the_same_fingerprint_as_its_two_verified_files() {
        let dir = tempfile::tempdir().unwrap();
        let stamps = crate::stamps::StampCache::open(dir.path()).unwrap();
        let upstream = sample_build_plan();
        let stem = &upstream.produced_stem;
        let archive = upstream.primary_artifact_rel.clone();
        let metadata = upstream.produced_rmeta_rel.clone().unwrap();
        let mut plan = sample_build_plan();
        let fingerprint = |plan: &BuildPlan, rebuilt: bool| {
            let mut produced = HashMap::new();
            let mut verified = HashMap::new();
            let mut changed = HashSet::new();
            if rebuilt {
                changed.insert(stem.as_str());
                UnitDigests {
                    primary: [1; 32],
                    metadata: Some([2; 32]),
                }
                .record(&upstream, &mut produced);
            } else {
                verified.insert(archive.clone(), [1; 32]);
                verified.insert(metadata.clone(), [2; 32]);
            }
            build_unit_fingerprint(
                plan,
                &mut Default::default(),
                dir.path(),
                dir.path(),
                &stamps,
                &produced,
                &verified,
                &HashMap::new(),
                &changed,
                false,
                &[],
            )
            .unwrap()
        };
        for path in [&archive, &metadata] {
            plan.externs.push(PlanExtern {
                name: "up".into(),
                stem: stem.clone(),
                target_rel: path.clone(),
            });
        }
        assert_eq!(fingerprint(&plan, true), fingerprint(&plan, false));
        plan.externs.clear();
        plan.target_deps.push(TargetDep {
            rel_path: metadata.clone(),
            digest: [0; 32],
            rlib_digest: None,
            size: 1,
            mode: 0o644,
        });
        assert_eq!(fingerprint(&plan, true), fingerprint(&plan, false));
    }

    #[test]
    fn test_unit_publication_swaps_both_files_and_retires_the_old_directory() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("published");
        for id in ["old", "new"] {
            let tmp = tempfile::tempdir_in(dir.path()).unwrap();
            let was = tmp.path().to_owned();
            fs::write(tmp.path().join("unit.meta"), id).unwrap();
            fs::write(tmp.path().join(id), id).unwrap();
            publish_unit(tmp, &dest).unwrap();
            assert!(!was.exists());
            assert_eq!(fs::read_to_string(dest.join("unit.meta")).unwrap(), id);
            assert_eq!(fs::read_to_string(dest.join(id)).unwrap(), id);
        }
        assert!(!dest.join("old").exists());
        fs::write(dir.path().join("occupied"), "keep").unwrap();
        let tmp = tempfile::tempdir_in(dir.path()).unwrap();
        assert!(publish_unit(tmp, &dir.path().join("occupied")).is_none());
        assert_eq!(fs::read(dir.path().join("occupied")).unwrap(), b"keep");
    }

    #[test]
    fn test_unit_warnings_keep_both_rendered_and_escaped_paths_local() {
        use crate::overlay::mentions_output_location;
        let root = Path::new("/a path/with \"quotes\" and a\\slash");
        let roots = [Path::new("/overlay"), root];
        let text = format!("included by {}/src/test.rs", root.display());
        assert!(mentions_output_location(text.as_bytes(), &roots));
        assert!(mentions_output_location(
            &serde_json::to_vec(&text).unwrap(),
            &roots
        ));
        assert!(mentions_output_location(
            b"warning /overlay/generated",
            &roots
        ));
        assert!(!mentions_output_location(b"unrelated warning", &roots));
    }

    #[test]
    fn cached_test_unit_needs_both_artifacts_from_the_requested_plan() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("cache")).unwrap();
        let plan = sample_build_plan();
        let unit = dir.path().join("unit");
        let out = dir.path().join("deps").join(&plan.produced_stem);
        let work = dir.path().join("work");
        let target = work.join("target");
        fs::create_dir_all(&unit).unwrap();
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        let prim = plan
            .primary_artifact_rel
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let other = plan
            .produced_rmeta_rel
            .as_ref()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let mut meta = CachedBuildUnitMeta {
            observed: Default::default(),
            version: UNIT_CACHE_VERSION,
            fingerprint: [33; 32],
            location: None,
            primary: CachedArtifact {
                name: prim.into(),
                size: 7,
                digest: *blake3::hash(b"primary").as_bytes(),
            },
            primary_mode: 0o755,
            primary_rlib_digest: None,
            rmeta: Some(CachedArtifact {
                name: other.into(),
                size: 8,
                digest: *blake3::hash(b"metadata").as_bytes(),
            }),
            dep_inputs: vec![],
        };
        let reuse = |record: &CachedBuildUnitMeta| {
            fs::write(
                unit.join("unit.meta"),
                DirectRecord::TestUnit.encode(record, b"warning").unwrap(),
            )
            .unwrap();
            try_reuse_cached_unit(
                None,
                &unit,
                [33; 32],
                &out,
                &work,
                &target,
                &plan,
                &store,
                &FingerprintedSources::default(),
            )
        };
        fs::write(unit.join(prim), b"primary").unwrap();
        fs::write(unit.join(other), b"mismatch").unwrap();
        assert!(reuse(&meta).is_none());
        assert!(!out.exists());
        fs::write(unit.join(other), b"metadata").unwrap();
        let part = meta.rmeta.take();
        assert!(
            reuse(&meta).is_none(),
            "a half record cannot restore just the primary"
        );
        assert!(!out.exists());
        meta.rmeta = part;
        fs::write(unit.join("other.rmeta"), b"metadata").unwrap();
        meta.rmeta.as_mut().unwrap().name = "other.rmeta".into();
        assert!(reuse(&meta).is_none());
        assert!(!out.exists());
        meta.rmeta.as_mut().unwrap().name = other.into();
        meta.primary.size += 1;
        assert!(reuse(&meta).is_none());
        assert!(!out.exists());
        meta.primary.size -= 1;
        let hit = reuse(&meta).unwrap();
        assert_eq!(hit.stderr, b"warning");
        assert_eq!(fs::read(&hit.primary_path).unwrap(), b"primary");
        assert_eq!(fs::read(hit.rmeta_path.unwrap()).unwrap(), b"metadata");
        assert_eq!(
            fs::metadata(&hit.primary_path).unwrap().mode() & 0o777,
            0o755
        );

        let previous = dir.path().join("previous-deps");
        fs::create_dir(&previous).unwrap();
        let old = previous.join(&plan.produced_stem);
        let again = || {
            try_reuse_cached_unit(
                Some(&previous),
                &unit,
                [33; 32],
                &out,
                &work,
                &target,
                &plan,
                &store,
                &FingerprintedSources::default(),
            )
        };
        let inode = |p: &Path| fs::metadata(p).unwrap().ino();
        let identities = (inode(&out.join(prim)), inode(&out.join(other)));
        fs::rename(&out, &old).unwrap();
        let depfile = format!("{}{}.d", plan.crate_name, plan.extra_filename);
        fs::write(old.join(&depfile), "temporary").unwrap();
        again().unwrap();
        assert!(!old.exists());
        assert!(!out.join(&depfile).exists());
        assert_eq!(
            identities,
            (inode(&out.join(prim)), inode(&out.join(other)))
        );

        // Never expose a foreign dependency through the directory rustc
        // will search. A bad previous unit still allows a normal restore.
        for case in ["sibling", "mode", "primary", "rmeta", "symlink", "hardlink"] {
            fs::rename(&out, &old).unwrap();
            let outside = dir.path().join("outside");
            fs::write(&outside, b"primary").unwrap();
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
            let old_primary = old.join(prim);
            match case {
                "sibling" => fs::write(old.join("foreign.rmeta"), "extra").unwrap(),
                "mode" => {
                    fs::set_permissions(&old_primary, fs::Permissions::from_mode(0o644)).unwrap()
                }
                "primary" => fs::write(&old_primary, b"changed").unwrap(),
                "rmeta" => fs::write(old.join(other), b"mismatch").unwrap(),
                _ => {
                    fs::remove_file(&old_primary).unwrap();
                    if case == "symlink" {
                        std::os::unix::fs::symlink(&outside, &old_primary).unwrap();
                    } else {
                        fs::hard_link(&outside, &old_primary).unwrap();
                    }
                }
            }
            again().unwrap();
            assert!(old.is_dir(), "{case}");
            assert_eq!(fs::read_dir(&out).unwrap().count(), 2, "{case}");
            assert_eq!(fs::read(out.join(prim)).unwrap(), b"primary");
            assert_eq!(fs::read(out.join(other)).unwrap(), b"metadata");
            assert_eq!(fs::metadata(out.join(prim)).unwrap().mode() & 0o777, 0o755);
            assert_ne!(inode(&out.join(prim)), inode(&old_primary));
            assert_eq!(fs::read(&outside).unwrap(), b"primary");
            fs::remove_dir_all(&old).unwrap();
        }
        // Both copies have to match. An intact overlay cannot mask
        // damage in the source record.
        fs::rename(&out, &old).unwrap();
        fs::write(unit.join(other), b"mismatch").unwrap();
        assert!(again().is_none());
        assert!(!out.exists());
        assert!(old.is_dir());
    }

    #[test]
    fn selection_reaches_library_variants_and_keeps_unrelated_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let store = Store::open_at(dir.path().join("cache")).unwrap();
        let mut plan = sample_build_plan();
        plan.recorded_at_secs = now_secs();
        fs::create_dir_all(root.join("up/src")).unwrap();
        fs::write(root.join(&plan.package_manifest), "").unwrap();
        fs::write(root.join(&plan.crate_root), "").unwrap();
        let record = |name: &str, mut plan: BuildPlan| {
            plan.produced_stem = name.to_owned();
            let key = build_ws_key(&root, &plan.plan_key_hash());
            store.put_check_plans(&[(&key, &plan.encode().unwrap())]);
        };
        let mut other = plan.clone();
        other.package_name = "another-package".into();
        other.crate_name = "alias".into();
        record("unrelated", other);
        record("libleaf-0123456789abcdef", plan.clone());
        let mut upstream = plan.clone();
        upstream.target_deps.push(TargetDep {
            rel_path: "debug/deps/libleaf-0123456789abcdef.rlib".into(),
            digest: [3; 32],
            rlib_digest: None,
            size: 5,
            mode: 0o644,
        });
        // Another checkout compiled the same stem with a different
        // dependency. Both variants must participate before ranking.
        fs::create_dir_all(root.join(".git")).unwrap();
        let git = crate::ra::git_common_dir(&root).unwrap();
        record("alternate", plan.clone());
        let mut variant = plan.clone();
        variant.produced_stem = "middle".into();
        variant.externs.push(PlanExtern {
            name: "alternate".into(),
            stem: "alternate".into(),
            target_rel: "debug/deps/alternate.rlib".into(),
        });
        let key = build_repo_key(
            &git,
            &variant.lock_hash(),
            &variant.plan_key_hash(),
            &variant.repo_variant_hash(),
        );
        store.put_check_plans(&[(&key, &variant.encode().unwrap())]);
        record("middle", upstream);
        let mut selected = plan.clone();
        selected.test_harness = true;
        selected.externs.push(PlanExtern {
            name: "up".into(),
            stem: "middle".into(),
            target_rel: "debug/deps/middle.rlib".into(),
        });
        record("focused", selected);
        let mut aliases = HashSet::new();
        let loaded = load_workspace_build_plans(
            &store,
            &root,
            &root.join("target"),
            "focused",
            &mut aliases,
        );
        let mut stems = loaded
            .iter()
            .map(|l| l.plan.produced_stem.as_str())
            .collect::<Vec<_>>();
        stems.sort_unstable();
        assert_eq!(
            stems,
            ["alternate", "focused", "libleaf-0123456789abcdef", "middle"]
        );
        assert!(aliases.contains("another_package") && aliases.contains("alias"));
    }

    #[test]
    fn focused_test_loads_only_its_packages_binaries_and_their_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let store = Store::open_at(dir.path().join("cache")).unwrap();
        let mut plan = sample_build_plan();
        plan.recorded_at_secs = now_secs();
        fs::create_dir_all(root.join("up/src")).unwrap();
        fs::write(root.join(&plan.package_manifest), "").unwrap();
        fs::write(root.join(&plan.crate_root), "").unwrap();
        let record = |name: &str, mut p: BuildPlan| {
            p.produced_stem = name.into();
            p.crate_name = name.into();
            let key = build_ws_key(&root, &p.plan_key_hash());
            store.put_check_plans(&[(&key, &p.encode().unwrap())]);
        };
        for (package, bin, library) in [
            ("selected", "wanted", "helper"),
            ("other-package", "unrelated", "other_helper"),
        ] {
            let mut executable = plan.clone();
            executable.package_name = package.into();
            executable.target_kind = "bin".into();
            executable.externs.push(PlanExtern {
                name: library.into(),
                stem: library.into(),
                target_rel: format!("debug/deps/{library}.rlib").into(),
            });
            record(bin, executable);
            record(library, plan.clone());
        }
        plan.package_name = "selected".into();
        plan.test_harness = true;
        record("scenario", plan);
        let mut aliases = HashSet::new();
        let loaded = load_workspace_build_plans(
            &store,
            &root,
            &root.join("target"),
            "scenario",
            &mut aliases,
        );
        let mut stems = loaded
            .iter()
            .map(|l| l.plan.produced_stem.as_str())
            .collect::<Vec<_>>();
        stems.sort_unstable();
        assert_eq!(stems, ["helper", "scenario", "wanted"]);
        for alias in ["other_package", "unrelated", "other_helper"] {
            assert!(aliases.contains(alias), "{alias}");
        }
    }

    #[test]
    fn focused_test_refuses_a_different_plan_after_selecting_its_summary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let store = Store::open_at(dir.path().join("cache")).unwrap();
        let mut plan = sample_build_plan();
        let key = build_ws_key(&root, &plan.plan_key_hash());
        let first = plan.encode().unwrap();
        store.put_check_plans(&[(&key, &first)]);
        let headers = PlanHeader::list(&store, &build_ws_prefix(&root)).unwrap();
        assert_eq!(headers.len(), 1);
        let header = &headers[0];
        let (_, summary, _) = checked_parts(&first).unwrap();
        assert_eq!(header.data, summary);
        let selected = header.indexed(&root, &store).unwrap();
        plan.captured_target_dir = dir.path().join("different-target");
        assert!(selected.summary == plan.summary());
        let mut second = plan.encode().unwrap();
        assert_ne!(first, second);
        store.put_check_plans(&[(&key, &second)]);
        assert!(selected.into_plan().is_none());
        let read = || PlanHeader::list(&store, &build_ws_prefix(&root)).unwrap();
        let loaded = read()[0]
            .indexed(&root, &store)
            .unwrap()
            .into_plan()
            .unwrap();
        assert_eq!(loaded.captured_target_dir, plan.captured_target_dir);
        *second.last_mut().unwrap() ^= 1;
        store.put_check_plans(&[(&key, &second)]);
        assert!(read().is_empty());

        let legacy = [
            LEGACY_BUILD_PLAN_MAGIC.as_slice(),
            &zstd::bulk::compress(&serde_json::to_vec(&plan).unwrap(), 1).unwrap(),
        ]
        .concat();
        store.put_check_plans(&[(&key, &legacy)]);
        let loaded = read()[0]
            .indexed(&root, &store)
            .unwrap()
            .into_plan()
            .unwrap();
        assert_eq!(loaded.captured_target_dir, plan.captured_target_dir);
    }

    #[test]
    fn only_a_test_plan_without_a_script_can_predate_the_program_guard() {
        let mut plan = sample_build_plan();
        assert!(BuildPlan::decode(&plan.encode().unwrap()).is_some());
        plan.out_dir_rel = Some("debug/build/demo-abc/out".into());
        assert!(BuildPlan::decode(&plan.encode().unwrap()).is_none());
        plan.version |= crate::command::SCRIPT_PLAN;
        assert!(BuildPlan::decode(&plan.encode().unwrap()).is_none());
        plan.guard_files.push(GuardFile {
            check: GuardCheck::Script,
            rel_path: plan.package_manifest.clone(),
            digest: Some([8; 32]),
        });
        assert!(BuildPlan::decode(&plan.encode().unwrap()).is_some());
    }

    #[test]
    fn test_plan_summaries_cover_the_body_and_support_old_plans() {
        let mut plan = sample_build_plan();
        let root = Path::new("root");
        let key = build_ws_key(root, &plan.plan_key_hash());
        let mut bytes = plan.encode().unwrap();
        let record = PlanRecord::indexed(&bytes, &key, root).unwrap();
        assert!(matches!(record.body, PlanBody::Compressed(_)));
        assert!(record.summary == plan.summary());
        let legacy = [
            LEGACY_BUILD_PLAN_MAGIC.as_slice(),
            &zstd::bulk::compress(&serde_json::to_vec(&plan).unwrap(), 1).unwrap(),
        ]
        .concat();
        let old = PlanRecord::indexed(&legacy, &key, root).unwrap();
        assert!(old.summary == plan.summary());
        assert_eq!(old.into_plan().unwrap().produced_stem, plan.produced_stem);

        for offset in [0, 4, 36, 48, bytes.len() - 1] {
            bytes[offset] ^= 1;
            assert!(PlanRecord::indexed(&bytes, &key, root).is_none());
            bytes[offset] ^= 1;
        }
        // Even a correctly checksummed record cannot supply another
        // harness under this key.
        let mut r = crate::wire::Reader(&bytes[36..]);
        r.bytes().unwrap();
        let len = bytes.len() - r.0.len();
        bytes.truncate(len);
        plan.produced_stem.push_str("-other");
        let other = plan.encode().unwrap();
        let mut r = crate::wire::Reader(&other[36..]);
        r.bytes().unwrap();
        bytes.extend_from_slice(r.0);
        let hash = blake3::hash(&bytes[36..]);
        bytes[4..36].copy_from_slice(hash.as_bytes());
        assert!(BuildPlan::decode_indexed(&bytes, &key, root).is_none());
    }

    #[test]
    fn direct_tests_ignore_a_plan_filed_under_another_target_or_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        let target = root.join("target");
        fs::create_dir_all(root.join(".git")).unwrap();
        let git = crate::ra::git_common_dir(&root).unwrap();
        let store = Store::open_at(dir.path().join("cache")).unwrap();
        let mut plan = sample_build_plan();
        plan.recorded_at_secs = now_secs();
        fs::create_dir_all(root.join("up/src")).unwrap();
        fs::write(root.join(&plan.package_manifest), "").unwrap();
        fs::write(root.join(&plan.crate_root), "").unwrap();
        let load = || {
            load_workspace_build_plans(
                &store,
                &root,
                &target,
                &plan.produced_stem,
                &mut HashSet::new(),
            )
        };
        let key = plan.plan_key_hash();
        let var = plan.repo_variant_hash();
        let wrong = [
            build_ws_key(&root, &[9; 16]).to_vec(),
            build_repo_key(&git, &[9; 8], &key, &var).to_vec(),
            build_repo_key(&git, &plan.lock_hash(), &key, &[9; 4]).to_vec(),
            build_repo_key(&git, &plan.lock_hash(), &[9; 16], &var).to_vec(),
        ];
        let bytes = plan.encode().unwrap();
        for k in wrong {
            store.put_check_plans(&[(&k, &bytes)]);
            assert!(load().is_empty(), "accepted a record at {k:?}");
        }
        let repo_key = build_repo_key(&git, &plan.lock_hash(), &key, &var);
        store.put_check_plans(&[(&repo_key, &bytes)]);
        assert!(load()[0].relocated);
        store.put_check_plans(&[(&build_ws_key(&root, &key), &bytes)]);
        assert!(!load()[0].relocated);
    }

    #[test]
    fn build_plan_v2_preserves_pinned_and_rmeta_and_refuses_unverified_ws_deps() {
        let mut plan = sample_build_plan();
        let enc = plan.encode().expect("encode v2 BuildPlan");
        let dec = BuildPlan::decode(&enc).expect("decode v2 BuildPlan");
        assert!(dec.pinned);
        assert_eq!(dec.produced_rmeta_size, 1024);
        assert_eq!(dec.produced_rmeta_mode, 0o644);
        assert_eq!(dec.produced_rmeta_digest, Some([0x33; 32]));

        let mut old = plan.clone();
        old.args
            .push(b"--force-warn=unused_crate_dependencies".to_vec());
        assert!(BuildPlan::decode(&old.encode().unwrap()).is_none());
        old.args.push(b"--json=unused-externs-silent".to_vec());
        old.version = plan_version(&old.args, &old.required_overrides);
        assert!(BuildPlan::decode(&old.encode().unwrap()).is_some());

        // Legacy v1 `BuildPlan`s lacking `pinned` / `produced_rmeta_size` are rejected.
        plan.version = 1;
        let legacy_enc = plan.encode().expect("encode v1 BuildPlan");
        assert!(BuildPlan::decode(&legacy_enc).is_none());

        for version in [3, 4] {
            plan.version = version;
            assert!(BuildPlan::decode(&plan.encode().unwrap()).is_none());
        }

        let mut binding = DirectTestBinding {
            needs_diagnostics: false,
            version: BINDING_VERSION,
            recorded_at_secs: 1_700_000_000,
            target_stem: "suite-0123456789abcdef".into(),
            selection: [1; 16],
            discovery: WorkspaceDiscovery::default(),
            layout: [2; 32],
            configuration: [8; 32],
            dependencies: BTreeMap::new(),
            binaries: Vec::new(),
            exec_target: ExecTarget {
                kind: "test".into(),
                run_unit: None,
                target_name: "suite".into(),
                crate_name: "suite".into(),
                pkg_name: "app".into(),
                exe_rel: PathBuf::from("debug/deps/suite-0123456789abcdef"),
                source_rel: None,
                manifest_dir_rel: PathBuf::from("app"),
                test_label: None,
                cargo_exe: None,
                extra_env: Vec::new(),
                env_defaults: Vec::new(),
                required_overrides: Vec::new(),
                lib_dirs: Vec::new(),
                proxy_lib: None,
            },
        };
        let b_enc = binding.encode().expect("encode DirectTestBinding");
        assert!(DirectTestBinding::decode(&b_enc).is_some());
        binding.version = 1;
        assert!(DirectTestBinding::decode(&binding.encode().unwrap()).is_none());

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
            compiler_messages: false,
            script_warnings: false,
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
            marker: Default::default(),
            program: PathBuf::from("/usr/bin/rustc"),
            rustc_stamp: [1, 2, 3, 4],
            args: vec![b"--crate-type".to_vec(), b"lib".to_vec()],
            cwd: PathBuf::new(),
            env: Vec::new(),
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: Vec::new(),
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            external_guards: Vec::new(),
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: PathBuf::from("/tmp/target"),
            state_recipe: None,
            captured_inc_mark: None,
            exec_target: None,
        };
        assert!(is_pure_library(&plan));
        assert!(can_emit_pipelined_rmeta(&plan));

        let json = [
            OsString::from("--json"),
            OsString::from("artifacts,unused-externs-silent"),
        ];
        let mode = crate::overlay::unused_extern_mode(&json, 0).unwrap();
        assert_eq!(mode, b"--json=unused-externs-silent");
        plan.args.push(mode);
        assert!(can_emit_pipelined_rmeta(&plan));
        assert_eq!(
            parse_rustc_json_line(
                r#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":["dep"]}"#
            ),
            RustcJsonLine::Ignore
        );
        plan.args.push(b"--json=unknown".to_vec());
        assert!(!can_emit_pipelined_rmeta(&plan));
        plan.args.pop();
        plan.args.pop();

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

        let raw = b"\nld: \xff no final newline";
        let text = read_compiler_text(&raw[..], Path::new("."), |_| panic!()).unwrap();
        assert_eq!(text.rendered, raw);
        assert!(text.reason.is_none());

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
            RustcJsonLine::Raw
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
        let (code, ok, stderr) = capture_rustc_pipelined(
            cmd,
            dir.path(),
            &mut crate::overlay::CompilerReads::new(dir.path()),
            |p| {
                callback_seen = Some(p.to_path_buf());
                let _ = fs::write(&gate, b"go");
            },
        )
        .unwrap();

        assert_eq!(code, 0);
        assert!(ok, "child should see gate file created during callback");
        assert_eq!(callback_seen.as_deref(), Some(rmeta.as_path()));
        assert_eq!(String::from_utf8_lossy(&stderr.rendered), "warning: demo\n");
    }

    #[test]
    fn redundant_build_plan_writes_are_skipped_until_changed_or_stale() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_at(dir.path().join("cache")).unwrap();
        let writes = || store.stamps().index_writers()["check_plans"].writes;

        let wt1 = dir.path().join("wt1");
        let wt2 = dir.path().join("wt2");
        let git_dir = wt1.join(".git");
        fs::create_dir_all(git_dir.join("worktrees/wt2")).unwrap();
        fs::create_dir_all(wt1.join("target")).unwrap();
        fs::create_dir_all(wt2.join("target")).unwrap();
        fs::write(
            wt2.join(".git"),
            format!("gitdir: {}\n", git_dir.join("worktrees/wt2").display()),
        )
        .unwrap();
        fs::write(git_dir.join("worktrees/wt2/commondir"), "../..\n").unwrap();

        let base_ts = now_secs();
        let mut p1 = sample_build_plan();
        p1.pinned = false;
        p1.recorded_at_secs = base_ts;
        p1.captured_target_dir = wt1.join("target");
        p1.captured_inc_mark = Some([5; 8]);

        let mut w1 = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &wt1, p1.clone(), &mut w1);
        assert_eq!(w1.keys.len(), 2);
        store.put_unit_plans(&[w1]);
        assert_eq!(writes(), 1);

        // Repeat in wt1 within REFRESH_AFTER -> 0 writes.
        let mut p1_repeat = p1.clone();
        p1_repeat.recorded_at_secs = base_ts + 45;
        let mut w1_repeat = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &wt1, p1_repeat, &mut w1_repeat);
        assert!(w1_repeat.keys.is_empty() && w1_repeat.deletes.is_empty());
        assert!(w1_repeat.encoded.is_empty());
        store.put_unit_plans(&[w1_repeat]);
        assert_eq!(writes(), 1);

        // Sibling worktree wt2 writes only its own ws_key, skipping repo_key.
        let mut p2 = p1.clone();
        p2.recorded_at_secs = base_ts + 90;
        p2.captured_target_dir = wt2.join("target");
        p2.captured_inc_mark = Some([6; 8]);
        let mut w2 = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &wt2, p2.clone(), &mut w2);
        assert_eq!(
            w2.keys,
            vec![build_ws_key(&wt2, &p2.plan_key_hash()).to_vec()]
        );
        store.put_unit_plans(&[w2]);
        assert_eq!(writes(), 2);

        // Repeat in wt2 -> 0 writes.
        let mut p2_repeat = p2.clone();
        p2_repeat.recorded_at_secs = base_ts + 120;
        let mut w2_repeat = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &wt2, p2_repeat, &mut w2_repeat);
        assert!(w2_repeat.keys.is_empty());
        store.put_unit_plans(&[w2_repeat]);
        assert_eq!(writes(), 2);

        // Deleting wt1/target causes wt2 to refresh repo_key.
        fs::remove_dir_all(wt1.join("target")).unwrap();
        let mut p2_live = p2.clone();
        p2_live.recorded_at_secs = base_ts + 150;
        let mut w2_live = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &wt2, p2_live, &mut w2_live);
        assert_eq!(w2_live.keys.len(), 1);
        assert_ne!(w2_live.keys[0], build_ws_key(&wt2, &p2.plan_key_hash()));
        store.put_unit_plans(&[w2_live]);
        assert_eq!(writes(), 3);

        // Aging past REFRESH_AFTER refreshes both ws_key and repo_key.
        let mut p2_aged = p2.clone();
        p2_aged.recorded_at_secs = base_ts + crate::plans::REFRESH_AFTER + 150;
        let mut w2_aged = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &wt2, p2_aged, &mut w2_aged);
        assert_eq!(w2_aged.keys.len(), 2);

        // Non-git workspace also skips redundant writes until aged or changed.
        let nongit = dir.path().join("nongit");
        fs::create_dir_all(nongit.join("target")).unwrap();
        let mut ng = p1.clone();
        ng.captured_target_dir = nongit.join("target");
        let mut wn1 = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &nongit, ng.clone(), &mut wn1);
        assert_eq!(wn1.keys.len(), 1);
        store.put_unit_plans(&[wn1]);
        let before = writes();

        let mut ng_repeat = ng.clone();
        ng_repeat.recorded_at_secs = base_ts + 30;
        let mut wn2 = crate::cas::PlanWrite::default();
        prepare_build_plan(&store, &nongit, ng_repeat, &mut wn2);
        assert!(wn2.keys.is_empty());
        store.put_unit_plans(&[wn2]);
        assert_eq!(writes(), before);
    }
}
