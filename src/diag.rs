//! Direct incremental `rustc` / `clippy-driver` diagnostics (`jato diag`).
//!
//! Decoupled completely from `rust-analyzer`:
//! - Every successful workspace `rustc` or `clippy-driver` compilation records a
//!   compact `CheckPlan` into `index-v3.mdbx` (`check_plans`), keyed by both the
//!   workspace root and (when in git) the repository's git common directory so
//!   sibling worktrees inherit warm plans immediately.
//! - `jato diag` validates structural guard files (`Cargo.toml`, `Cargo.lock`,
//!   `.cargo/config.toml`, `rust-toolchain.toml`, `build.rs`, `env!()` vars) in
//!   <1 ms via `stamps-v3.cache`, materializes any missing upstream `.rmeta`/
//!   `.rlib`/`.so`/`OUT_DIR` files from Jato's CAS via reflinks in cold
//!   worktrees, and invokes `rustc --emit=dep-info,metadata --error-format=json`
//!   (or `clippy-driver` for `--clippy`) directly in parallel waves inside an
//!   isolated per-worktree overlay (`<cache>/diag/<hash>/`) with zero Cargo,
//!   zero `rust-analyzer`, zero `seccomp`, and zero `.cargo-lock` contention.
//! - Whenever no valid `CheckPlan` exists, a guard file changed, a new target
//!   was added, a proc-macro was edited, or a dependency is missing from CAS,
//!   `jato diag` transparently falls back to targeted `jato check` (or
//!   `jato clippy`), which refreshes `CheckPlan` so the next edit takes the
//!   sub-second direct path.

use crate::cas::{Store, cache_dir};
use crate::command::{Job, Scope, program_stamp, try_digest_stamped_file};
use crate::discovery::WorkspaceDiscovery;
use crate::manifest::{Manifest, State};
use crate::observe::{Kind, Report, Stamp};
use crate::ofd_lock::{OfdLock, key_offset};
use crate::overlay::{DirectRecord, IncIdentity, WorkspaceWrapper};
use crate::roots::{self, PlanLocation, Root, Roots};
use crate::scan::{self, Digest};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Old plans could omit a caller variable read for the first time on an edit.
const CHECK_PLAN_VERSION: u32 = crate::command::SUPPLIED_ENV_EPOCH;
use crate::command::{
    DIAG_EXTERN_EPOCH, DIAG_INTEGRATION_EPOCH, DIAG_OVERRIDE_EPOCH, DIAG_RESULT_EPOCH,
};

// Cargo sets CARGO_TARGET_TMPDIR for integration tests and benches,
// even when it passes placeholders instead of paths for their binaries.
// Older plans already kept that marker but could omit the binaries.
fn plan_version(env: &[(Vec<u8>, Vec<u8>)], overrides: &[Vec<u8>], args: &[Vec<u8>]) -> u32 {
    if crate::overlay::tracks_unused_externs(args) {
        DIAG_EXTERN_EPOCH
    } else if env.iter().any(|(k, _)| k == b"CARGO_TARGET_TMPDIR") {
        DIAG_INTEGRATION_EPOCH
    } else if overrides.is_empty() {
        CHECK_PLAN_VERSION
    } else {
        DIAG_OVERRIDE_EPOCH
    }
}

pub(crate) fn script_version(out: Option<&Path>) -> u32 {
    if out.is_some() {
        crate::command::SCRIPT_PLAN
    } else {
        0
    }
}

pub(crate) fn has_script_guard(guards: &[GuardFile], manifest: &Path) -> bool {
    guards
        .iter()
        .any(|g| g.check == GuardCheck::Script && g.rel_path == manifest && g.digest.is_some())
}

/// A plain diagnostic can't request a different Cargo profile, target,
/// feature set or command-line configuration. Don't let such a build
/// replace the ordinary plan, even on a compiler cache hit. Only accept
/// options whose effect is already handled by the diagnostic selection.
/// This gates learning plans, never what the compiler is observed to read.
fn can_record_plans(args: &[OsString], work: &Path) -> bool {
    let Some((at, sub)) = crate::subcommand(args) else {
        return false;
    };
    if !matches!(sub, "build" | "b" | "check" | "c" | "clippy" | "test" | "t") {
        return false;
    }
    let mut manifest = false;
    let mut i = 0;
    while i < args.len() {
        if i == at {
            i += 1;
            continue;
        }
        let Some(word) = args[i].to_str() else {
            return false;
        };
        i += 1;
        if word == "--" {
            return sub == "clippy" && extra_args_are_lint_only(&args[i..]);
        }
        if matches!(
            word,
            "--all-features"
                | "--no-default-features"
                | "--release"
                | "-r"
                | "--ignore-rust-version"
        ) {
            return false;
        }
        if crate::ALONE.contains(&word) || word == "--no-deps" {
            continue;
        }
        // In a compact argument like -qr or -qFextra the second flag
        // still changes the compilation. Accept only simple -jN and -pNAME.
        if word.len() > 2 && (word.starts_with("-j") || word.starts_with("-p")) {
            continue;
        }
        let (option, inline) = word
            .split_once('=')
            .map_or((word, None), |(k, v)| (k, Some(v)));
        if !matches!(
            option,
            "-p" | "--package"
                | "--exclude"
                | "-j"
                | "--jobs"
                | "--bin"
                | "--example"
                | "--test"
                | "--bench"
                | "--manifest-path"
                | "--target-dir"
                | "--message-format"
                | "--color"
        ) {
            return false;
        }
        let value = if let Some(value) = inline {
            OsStr::new(value)
        } else {
            if i == at || i == args.len() || args[i].as_encoded_bytes().starts_with(b"-") {
                return false;
            }
            i += 1;
            args[i - 1].as_os_str()
        };
        if option == "--manifest-path" {
            // PlanSelection asks for metadata at WORK and infers the default
            // members from cwd. Both must still describe Cargo's invocation.
            // A link in another package could name the same manifest bytes.
            let root = work.join("Cargo.toml");
            if manifest
                || env::current_dir().ok().as_deref() != Some(work)
                || work.join(value) != root
                || fs::canonicalize(value).ok().as_ref() != Some(&root)
            {
                return false;
            }
            manifest = true;
        }
    }
    true
}

fn cargo_build_env() -> Digest {
    cargo_build_env_along(env::var_os("PATH").as_deref())
}

fn cargo_build_env_along(search: Option<&OsStr>) -> Digest {
    let mut h = blake3::Hasher::new_derive_key(crate::command::DIAG_ENV_EPOCH);
    if let Some(config) = std::env::current_dir()
        .ok()
        .and_then(|cwd| crate::overlay::cargo_config(&cwd))
    {
        h.update(&config.digest);
    }
    crate::command::hash_cargo_build_env_along(&mut h, search);
    *h.finalize().as_bytes()
}

/// The same with a search path known by the programs it finds, where that
/// says enough.
fn cargo_build_env_by_finds(search: Option<&OsStr>) -> Option<Digest> {
    let mut h = blake3::Hasher::new_derive_key(crate::command::DIAG_FINDS_EPOCH);
    if let Some(config) = std::env::current_dir()
        .ok()
        .and_then(|cwd| crate::overlay::cargo_config(&cwd))
    {
        h.update(&config.digest);
    }
    crate::command::hash_cargo_build_env_by_finds(&mut h, search)?;
    Some(*h.finalize().as_bytes())
}
const DIAG_SLOW_GOAL_SECS: u64 = 600;
const MAX_TIMEOUT_SECS: u64 = 86_400;
const PLAN_MAX_AGE_SECS: u64 = crate::plans::KEPT_FOR;
const DIAG_OVERLAY_MAX_AGE_SECS: u64 = 48 * 3600;
const DIAG_OVERLAY_MAX_DIRS: usize = 64;
/// Two large crates have 2 GiB of state between them, and one check in three
/// goes on from state that is more than an hour old.
const DIAG_OVERLAY_INC_MAX_BYTES: u64 = 8 << 30;
const DIAG_OVERLAY_CACHE_MAX_BYTES: u64 = 512 << 20;
const DIAG_SHARED_MAX_ENTRIES: usize = 256;
const DIAG_SHARED_MAX_BYTES: u64 = 2 << 30;
const DIAG_SHARED_MAX_VERDICTS: usize = 1024;
const DIAG_SHARED_MAX_VERDICT_BYTES: u64 = 64 << 20;
const DIAG_INC_COPY_CAP_BYTES: u64 = 64 << 20;
const DIAG_INC_VERSION_MARKER: &str = ".jato-inc-v2";
const DIAG_INC_OPTS_FILE: &str = ".jato-opts";
/// Seconds between a compilation's plan and the state kept of it.
const SAVED_WITH_ITS_PLAN: u64 = 600;
/// Beside a crate's saved state: which sources it was made of.
const DIAG_INC_SEEN_FILE: &str = ".jato-seen";
/// Everything a check writes into a crate's directory of compiler state.
/// A sweep that finds a file it doesn't know there leaves the state alone.
pub(crate) const INC_NOTES: [&str; 2] = [DIAG_INC_OPTS_FILE, DIAG_INC_SEEN_FILE];
// Cannot match a 32-byte options digest. Until a local compilation
// succeeds, leave this overlay cold instead of importing the same donor.
const REJECTED_SESSION: &[u8] = b"rejected";
const CHECK_PLAN_BIN_MAGIC: &[u8; 4] = crate::command::DIAG_PLAN_MAGIC;
/// What cargo-clippy writes after each argument it hands to its driver.
const CLIPPY_ARGS_END: &str = "__CLIPPY_HACKERY__";
const REPO_GUARD_VARIANTS: usize = 48;
const LOCAL_SELECTIONS: usize = 8;

const SCOPE_WORKSPACE: u8 = 0;
const SCOPE_REPO: u8 = 1;
const SCOPE_WORKSPACE_V2: u8 = 3;
const SCOPE_REPO_V2: u8 = 4;
const SCOPE_REPO_BY_RMETA: u8 = 5;
const SCOPE_MIGRATED: u8 = 6;

const DIAG_HELP: &str = "\
Usage: jato diag [OPTIONS] [FILE...] [-- CLIPPY_ARGS...]

Fast incremental compiler diagnostics via direct `rustc` (or `clippy-driver`
with `--clippy`), backed by automatically recorded `CheckPlan`s and Jato's
object cache. Jato can ask Cargo for metadata to verify the workspace. When
a compiler plan is unavailable it falls back to `jato check` or `jato clippy`.
Specifying files with --workspace or -p keeps the requested package scope.
An unverified file makes a successful compiler check incomplete (exit 2).

Options:
  --workspace, --all          Check all workspace packages (lib and bins)
  --all-targets               Also check test, example, and bench targets
  --clippy                    Run clippy lint diagnostics (`clippy-driver` / `jato clippy`)
  --no-deps                   With `--clippy`, skip linting dependency crates
  --no-fallback               Skip the Cargo check or clippy fallback (exit 2 if direct diagnostics are unavailable)
  --check, --rustc            Force a full Cargo check on saved files on disk
  -p, --package SPEC          Check specific Cargo package(s) (repeatable; lib and bins unless --all-targets)
  --errors-only               Only report error-severity diagnostics
  --severity LEVEL            Minimum severity: error, warning (default), info, hint
  --manifest-path PATH        Locate workspace from PATH instead of current directory
  --timeout SECS              Hard max seconds to wait before aborting (1..=86400; default: none; reports if still running after 600 s)
  --json                      Emit structured JSON output
  -- CLIPPY_ARGS...           Extra lint flags forwarded to `clippy-driver` / `jato clippy` (e.g. `-- -D warnings`)
                              Without `--`, files are linted with the flags of the last Clippy command
                              that compiled them; `--` alone asks for Clippy's own levels
  -h, --help                  Show this help

When no FILE, -p, or --workspace is given, checks modified/untracked `.rs`
files from `git status`, or the current crate's `.rs` files when clean.
A deletion, rename or symlink change checks all targets of the affected packages.
An explicit directory must contain Rust files.
";

// ---- persisted CheckPlan schema --------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PlanExtern {
    /// Rust crate name passed to `--extern <name>=<path>`.
    name: String,
    /// `TARGET`-relative path of the extern artifact (e.g. `debug/deps/libfoo-abc.rmeta`).
    target_rel: PathBuf,
    /// Stem without extension (e.g. `libfoo-abc`) for matching upstream workspace plans.
    stem: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TargetDep {
    /// `TARGET`-relative path read by `rustc` (`.rmeta`, `.rlib`, `.so`, `OUT_DIR` files, etc.).
    rel_path: PathBuf,
    /// Raw CAS object digest (`objects/`).
    digest: Digest,
    size: u64,
    mode: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub(crate) enum GuardCheck {
    #[default]
    Contents,
    Directory,
    Link,
    Observed,
    Program,
    /// Contents, permissions and link count, including a build script’s files.
    #[serde(alias = "ScriptFile")]
    ObservedFile,
    Attributes,
    Update,
    Probed,
    LinkProbed,
    /// What the search path finds for a name. Only in plans that go by
    /// what it finds.
    Found,
    /// The compiler that made the build script for this package.
    Script,
}

impl GuardCheck {
    pub(crate) fn decode(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => GuardCheck::Contents,
            1 => GuardCheck::Directory,
            2 => GuardCheck::Link,
            3 => GuardCheck::Observed,
            4 => GuardCheck::Program,
            5 => GuardCheck::ObservedFile,
            6 => GuardCheck::Attributes,
            7 => GuardCheck::Update,
            8 => GuardCheck::Probed,
            9 => GuardCheck::LinkProbed,
            10 => GuardCheck::Found,
            11 => GuardCheck::Script,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct GuardFile {
    #[serde(default)]
    pub(crate) check: GuardCheck,
    /// A path relative to the workspace, or an absolute path for an
    /// input outside it.
    pub(crate) rel_path: PathBuf,
    /// BLAKE3 digest when present, or `None` when absent at capture time.
    pub(crate) digest: Option<Digest>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceEntry {
    /// Workspace-relative path of a source or included file.
    pub(crate) rel_path: PathBuf,
    /// BLAKE3 digest at capture time (for upstream dirty detection).
    pub(crate) digest: Digest,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CheckPlan {
    version: u32,
    recorded_at_secs: u64,
    is_clippy: bool,
    package_name: String,
    package_manifest: PathBuf,
    crate_name: String,
    target_kind: String,
    test_harness: bool,
    crate_root: PathBuf,
    extra_filename: String,
    /// Primary metadata filename, relative to profile_deps_rel.
    /// For a procedural macro this is the shared library rustc loads.
    produced_rmeta_name: String,
    /// File stem of produced artifact without extension (e.g. `libfoo-abc`).
    produced_stem: String,
    /// Raw BLAKE3 digest of that output as captured from the compiler,
    /// used to verify that downstream crates read matching upstream metadata.
    #[serde(default)]
    produced_rmeta_digest: Option<Digest>,
    /// Only the archive written alongside that exact metadata can
    /// satisfy a linked --extern. Older plans prove the metadata alone.
    #[serde(default)]
    produced_rlib_digest: Option<Digest>,
    /// Profile deps relative directory inside `TARGET` (e.g. `debug/deps`).
    profile_deps_rel: PathBuf,
    program: PathBuf,
    rustc_stamp: Digest,
    /// Original `rustc` args with `WORK`/`TARGET` marked via `Roots::mark` and
    /// `--out-dir`/`-o`/`--emit`/`-C incremental=`/`--error-format`/`--json`/
    /// `--diagnostic-width`/`--color` stripped.
    args: Vec<Vec<u8>>,
    /// Workspace-relative cwd.
    cwd: PathBuf,
    /// Filtered env vars with values marked via `Roots::mark`.
    env: Vec<(Vec<u8>, Vec<u8>)>,
    #[serde(default)]
    env_defaults: Vec<Vec<u8>>,
    /// Caller-supplied keys that masked unforced Cargo defaults. The
    /// actual compiler reads still have their ordinary equality guards.
    #[serde(default)]
    required_overrides: Vec<Vec<u8>>,
    /// `TARGET`-relative `OUT_DIR` if the crate had a build script `OUT_DIR`.
    out_dir_rel: Option<PathBuf>,
    sources: Vec<SourceEntry>,
    externs: Vec<PlanExtern>,
    target_deps: Vec<TargetDep>,
    guard_files: Vec<GuardFile>,
    cargo_env: Digest,
    selection: Digest,
    watched_env: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// The target alias and, for packages with a build script, both roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_alias: Option<Digest>,
    captured_target_dir: PathBuf,
    /// `command::state_recipe` key for Jato's CAS-stored `rustc` incremental
    /// saved state (populated only when `is_metadata_only` is true), allowing
    /// cold/restored sibling worktrees to seed `.bin` query tables even if
    /// `captured_target_dir` was removed.
    #[serde(default)]
    state_recipe: Option<Digest>,
    /// True when the recorded compilation emitted ONLY `metadata` / `dep-info`
    /// (`cargo check` / `clippy`, with no `link`/`obj`/`llvm-ir`/`llvm-bc`/
    /// `asm`/`mir`). Only metadata-only plans may seed `overlay/inc/` from
    /// Cargo's incremental dir or CAS `saved state`, because `--emit=link`
    /// `dep-graph.bin` files carry codegen/monomorphization edges (such as
    /// `optimized_mir`) that fail with `missing optimized MIR` when replayed
    /// against metadata-only upstream `.rmeta`s.
    #[serde(default)]
    is_metadata_only: bool,
    /// Exact 8-byte `tracked_options_hash` read from `dep-graph.bin` when this
    /// metadata-only plan was recorded in `captured_target_dir`. Authenticates
    /// that a seeded `dep-graph.bin` came from this exact metadata-only command
    /// (differing at most in `--remap-path-prefix`) before adopting `id.mark`.
    #[serde(default)]
    captured_inc_mark: Option<[u8; 8]>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    marker: crate::overlay::PackageMarker,
    /// Whether `cargo_env` and the guards go by what the search path of the
    /// compilation found. The path in `env` is then only that of whoever
    /// had it recorded, and `watched_env` says where the source asks for it.
    #[serde(default)]
    by_finds: bool,
}

/// Negative filters only. A retained record still needs complete decoding,
/// a matching index key and the usual guards.
#[derive(Clone, Copy)]
enum PlanInterest<'a> {
    All,
    Enrich(&'a CheckPlan),
    Upstream(&'a HashSet<String>),
}

impl CheckPlan {
    // A harness-free benchmark or test is compiled without --test.
    // Cargo omits the normal --crate-type and supplies --cfg test.
    // The crate-type distinction matters because a user can also pass
    // --cfg test to the ordinary library or binary via rustflags.
    fn test_profile(&self) -> bool {
        self.test_harness
            || (self.target_kind == "other"
                && self
                    .args
                    .windows(2)
                    .any(|a| a[0] == b"--cfg" && a[1] == b"test"))
    }

    fn upstream_library(&self) -> bool {
        !self.test_profile() && matches!(self.target_kind.as_str(), "lib" | "proc-macro")
    }

    fn target_id_hash(&self) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key("jato check_plan target v1");
        h.update(&[u8::from(self.is_clippy), u8::from(self.test_harness)]);
        h.update(self.package_name.as_bytes());
        h.update(&[0]);
        h.update(self.crate_name.as_bytes());
        h.update(&[0]);
        h.update(self.target_kind.as_bytes());
        h.update(&[0]);
        h.update(self.crate_root.as_os_str().as_bytes());
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    // Cargo sets this marker only for primary packages. Without it
    // clippy-driver can silently skip all lints under --no-deps. A
    // dependency plan (or an older plan missing the marker) can still
    // supply upstream metadata, but cannot verify a selected target.
    fn supports_primary(&self) -> bool {
        !self.is_clippy || self.env.iter().any(|(k, _)| k == b"CARGO_PRIMARY_PACKAGE")
    }

    /// Whether this plan can stand for a crate somebody asks about: the
    /// lints were in force. Clippy lints what a package needs as it lints
    /// the package, unless told `--no-deps`, and so does a build that
    /// lints. Whether the package is the one asked for, `restate` tells
    /// the next compiler.
    fn verifies(&self) -> bool {
        self.supports_primary() || matches!(self.lints_in_force(), Some(Some(_)))
    }

    /// Whether a macro may have run in this compilation, and with it code
    /// that reads what it likes without the compiler saying so.
    fn may_run_macros(&self) -> bool {
        let shared = |path: &Path| path.extension() == Some(OsStr::new("so"));
        self.externs.iter().any(|ext| shared(&ext.target_rel))
            || self.target_deps.iter().any(|dep| shared(&dep.rel_path))
    }

    /// The options a saved state was made under describe the invocation
    /// that was recorded. Once this plan stands for another one, keep
    /// rustc's own check and take that state from nowhere.
    fn forget_saved_state(&mut self) {
        self.captured_inc_mark = None;
        self.state_recipe = None;
    }

    /// Have this plan compile its crate as the command at hand would:
    /// told whether its package is primary, and with Clippy's options,
    /// `--no-deps` first. Says why what the crate was compiled to before
    /// is not to be used then, if it is not. None where Clippy was given
    /// something only Cargo can repeat.
    fn restate(
        &mut self,
        primary: bool,
        lints: Option<(bool, &[OsString])>,
    ) -> Option<Option<&'static str>> {
        let lints = lints.filter(|_| self.is_clippy);
        let before = match lints {
            Some(_) => self.lints_in_force()?,
            None => None,
        };
        // With --no-deps, clippy-driver itself checks whether the
        // marker exists. This can change even when the crate never
        // read the variable, for example when the caller exports it.
        let told = self.supports_primary();
        let selected_anew = self.marker.select(&mut self.env, primary);
        // Its source asks for the marker. Whether a macro did, nothing
        // says, and Cargo goes on using what it finds.
        let mut why = (selected_anew && !self.may_run_macros())
            .then_some("its source asks whether its package is primary");
        if let Some((no_deps, options)) = lints {
            let changed = self.set_clippy_lints(no_deps, options)?;
            if no_deps && told != self.supports_primary() {
                why = Some("it was told otherwise whether its package is primary");
            } else if changed {
                why.get_or_insert("it was linted with other options");
            }
            if self.lints_in_force()? != before {
                // What Cargo's run saved was made under the options of
                // that run. Its mark is never rewritten for others.
                self.forget_saved_state();
            }
        }
        Some(why)
    }

    /// What cargo-clippy handed to its driver: whether `--no-deps` was
    /// said, and the lint options. None where it was anything else, which
    /// only Cargo can repeat.
    ///
    /// A build whose settings have Clippy's driver compile the workspace
    /// hands it nothing, and the driver does as it does when told nothing.
    fn clippy_arguments(&self) -> Option<(bool, Vec<OsString>)> {
        let Some((_, flags)) = self.env.iter().find(|(k, _)| k == b"CLIPPY_ARGS") else {
            return Some((false, Vec::new()));
        };
        let flags = std::str::from_utf8(flags).ok()?;
        if !flags.is_empty() && !flags.ends_with(CLIPPY_ARGS_END) {
            return None;
        }
        let mut no_deps = false;
        let mut lints = Vec::new();
        for arg in flags.split(CLIPPY_ARGS_END).filter(|arg| !arg.is_empty()) {
            if arg == "--no-deps" {
                no_deps = true;
            } else {
                lints.push(OsString::from(arg));
            }
        }
        extra_args_are_lint_only(&lints).then_some((no_deps, lints))
    }

    /// The lint options that reach the compiler. Under `--no-deps` a
    /// clippy-driver that isn't told its package is primary compiles as the
    /// plain compiler: without any, and without the lints Clippy knows.
    fn lints_in_force(&self) -> Option<Option<Vec<OsString>>> {
        let (no_deps, lints) = self.clippy_arguments()?;
        Some((!no_deps || self.supports_primary()).then_some(lints))
    }

    /// cargo-clippy passes lint arguments in the environment. Leaving
    /// a previous -A there can even override a new -D on the command line.
    /// Only replace a known lint-only invocation. Other driver settings
    /// may affect compilation, so leave those invocations to Cargo.
    fn set_clippy_lints(&mut self, no_deps: bool, extra: &[OsString]) -> Option<bool> {
        let mut current = Vec::new();
        for arg in no_deps
            .then_some(OsStr::new("--no-deps"))
            .into_iter()
            .chain(extra.iter().map(OsString::as_os_str))
        {
            if memchr::memmem::find(arg.as_bytes(), CLIPPY_ARGS_END.as_bytes()).is_some() {
                return None;
            }
            current.extend_from_slice(arg.as_bytes());
            current.extend_from_slice(CLIPPY_ARGS_END.as_bytes());
        }
        let Some((_, flags)) = self.env.iter_mut().find(|(k, _)| k == b"CLIPPY_ARGS") else {
            let changed = !current.is_empty();
            self.env.push((b"CLIPPY_ARGS".to_vec(), current));
            self.env.sort_unstable();
            return Some(changed);
        };
        let changed = *flags != current;
        *flags = current;
        Some(changed)
    }

    // Cargo may use an identical stem inside the workspace when only
    // one invocation lints the crate as a primary package. Keep that
    // plan across subsequent builds of its consumers.
    fn plan_key_hash(&self) -> [u8; 16] {
        self.index_key_hash(!self.supports_primary())
    }

    fn index_key_hash(&self, dependency: bool) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key(if dependency {
            "jato check_plan Clippy dependency v1"
        } else {
            "jato check_plan key v2"
        });
        h.update(&self.target_id_hash());
        h.update(&[0]);
        // Distinguish feature-unified variants of the same target.
        h.update(self.produced_stem.as_bytes());
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }

    /// Compact hash of structural guards (`Cargo.toml`, `Cargo.lock`, `build.rs`,
    /// `watched_env`) used to keep multiple concurrent `Cargo.lock`/guard epochs
    /// alive in `SCOPE_REPO` so lanes on different commits never overwrite each
    /// other's repo-scoped plans.
    fn guard_hash(&self) -> [u8; 4] {
        let mut h = blake3::Hasher::new_derive_key("jato check_plan guard v1");
        h.update(&(self.guard_files.len() as u64).to_le_bytes());
        for g in &self.guard_files {
            h.update(&[g.check as u8]);
            h.update(&(g.rel_path.as_os_str().as_bytes().len() as u64).to_le_bytes());
            h.update(g.rel_path.as_os_str().as_bytes());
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
        h.update(&self.cargo_env);
        h.update(&self.selection);
        if let Some(alias) = self.target_alias {
            h.update(&alias);
        }
        if !self.required_overrides.is_empty() {
            h.update(&DIAG_OVERRIDE_EPOCH.to_le_bytes());
            for key in &self.required_overrides {
                crate::command::field(&mut h, key);
            }
        }
        h.update(&(self.watched_env.len() as u64).to_le_bytes());
        for (k, v) in &self.watched_env {
            h.update(&(k.len() as u64).to_le_bytes());
            h.update(k);
            match v {
                Some(val) => {
                    h.update(&[1]);
                    h.update(&(val.len() as u64).to_le_bytes());
                    h.update(val);
                }
                None => {
                    h.update(&[0]);
                }
            }
        }
        h.finalize().as_bytes()[..4].try_into().unwrap()
    }

    /// Repo-wide variant hash mixing structural guards (`guard_hash`) AND
    /// `produced_rmeta_digest` so sibling branches editing `.rs` files under
    /// the same `Cargo.lock` never overwrite `main`'s `CheckPlan` in
    /// `SCOPE_REPO`.
    fn repo_variant_hash(&self) -> [u8; 4] {
        let mut h = blake3::Hasher::new_derive_key("jato check_plan repo variant v1");
        h.update(&self.guard_hash());
        match self.produced_rmeta_digest {
            Some(d) => {
                h.update(&[1]);
                h.update(&d);
            }
            None => {
                h.update(&[0]);
            }
        }
        h.finalize().as_bytes()[..4].try_into().unwrap()
    }

    fn lock_hash(&self) -> [u8; 8] {
        self.guard_files
            .iter()
            .find(|g| g.rel_path == Path::new("Cargo.lock"))
            .and_then(|g| g.digest)
            .map_or([0u8; 8], |d| d[..8].try_into().unwrap())
    }

    fn plan_rank(&self) -> (bool, bool, usize, bool, bool, u64) {
        (
            self.is_metadata_only,
            self.target_deps.len() > self.externs.len(),
            self.target_deps.len(),
            self.captured_inc_mark.is_some(),
            self.state_recipe.is_some(),
            self.recorded_at_secs,
        )
    }

    fn has_target_guard(&self) -> bool {
        !self.captured_target_dir.as_os_str().is_empty()
            && self.guard_files.iter().any(|g| {
                g.rel_path.is_absolute() && g.rel_path.starts_with(&self.captured_target_dir)
            })
    }

    /// Compare every field except `recorded_at_secs` (and optionally
    /// `captured_target_dir`/`captured_inc_mark` for repo-shared keys).
    /// Destructuring every field exhaustively keeps new fields covered.
    fn eq_fields(&self, other: &Self, shared: bool) -> bool {
        let Self {
            version,
            recorded_at_secs: _,
            is_clippy,
            package_name,
            package_manifest,
            crate_name,
            target_kind,
            test_harness,
            crate_root,
            extra_filename,
            produced_rmeta_name,
            produced_stem,
            produced_rmeta_digest,
            produced_rlib_digest,
            profile_deps_rel,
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
            cargo_env,
            selection,
            watched_env,
            target_alias,
            captured_target_dir,
            state_recipe,
            is_metadata_only,
            captured_inc_mark,
            pinned,
            marker,
            by_finds,
        } = self;
        *version == other.version
            && *is_clippy == other.is_clippy
            && *package_name == other.package_name
            && *package_manifest == other.package_manifest
            && *crate_name == other.crate_name
            && *target_kind == other.target_kind
            && *test_harness == other.test_harness
            && *crate_root == other.crate_root
            && *extra_filename == other.extra_filename
            && *produced_rmeta_name == other.produced_rmeta_name
            && *produced_stem == other.produced_stem
            && *produced_rmeta_digest == other.produced_rmeta_digest
            && *produced_rlib_digest == other.produced_rlib_digest
            && *profile_deps_rel == other.profile_deps_rel
            && *program == other.program
            && *rustc_stamp == other.rustc_stamp
            && *args == other.args
            && *cwd == other.cwd
            && *by_finds == other.by_finds
            && (*env == other.env
                || (*by_finds
                    && env
                        .iter()
                        .filter(|(k, _)| k != b"PATH")
                        .eq(other.env.iter().filter(|(k, _)| k != b"PATH"))))
            && *env_defaults == other.env_defaults
            && *required_overrides == other.required_overrides
            && *out_dir_rel == other.out_dir_rel
            && *sources == other.sources
            && *externs == other.externs
            && *target_deps == other.target_deps
            && *guard_files == other.guard_files
            && *cargo_env == other.cargo_env
            && *selection == other.selection
            && *watched_env == other.watched_env
            && *target_alias == other.target_alias
            && *state_recipe == other.state_recipe
            && *is_metadata_only == other.is_metadata_only
            && *pinned == other.pinned
            && *marker == other.marker
            && (shared
                || (*captured_target_dir == other.captured_target_dir
                    && *captured_inc_mark == other.captured_inc_mark))
    }

    fn same_content(&self, other: &Self) -> bool {
        self.eq_fields(other, false)
    }

    /// True when `self` (already stored under a repo-shared key) freshly
    /// covers `other` so sibling worktrees do not ping-pong shared rows.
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

    fn encode(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(4096);
        let push_bytes = |b: &mut Vec<u8>, data: &[u8]| {
            b.extend_from_slice(&(data.len() as u32).to_le_bytes());
            b.extend_from_slice(data);
        };
        let push_path = |b: &mut Vec<u8>, p: &Path| {
            push_bytes(b, p.as_os_str().as_bytes());
        };
        let push_str = |b: &mut Vec<u8>, s: &str| {
            push_bytes(b, s.as_bytes());
        };
        buf.extend_from_slice(if self.by_finds {
            crate::command::DIAG_FINDS_MAGIC
        } else {
            CHECK_PLAN_BIN_MAGIC
        });
        buf.extend_from_slice(&self.version.to_le_bytes());
        buf.extend_from_slice(&self.recorded_at_secs.to_le_bytes());
        let flags = u8::from(self.is_clippy)
            | (u8::from(self.test_harness) << 1)
            | (u8::from(self.is_metadata_only) << 2)
            | (u8::from(self.pinned) << 3)
            | ((self.marker as u8) << 4)
            | (u8::from(self.target_alias.is_some()) << 6)
            | (u8::from(self.produced_rlib_digest.is_some()) << 7);
        buf.push(flags);
        push_str(&mut buf, &self.package_name);
        push_path(&mut buf, &self.package_manifest);
        push_str(&mut buf, &self.crate_name);
        push_str(&mut buf, &self.target_kind);
        push_path(&mut buf, &self.crate_root);
        push_str(&mut buf, &self.extra_filename);
        push_str(&mut buf, &self.produced_rmeta_name);
        push_str(&mut buf, &self.produced_stem);
        match self.produced_rmeta_digest {
            Some(d) => {
                buf.push(1);
                buf.extend_from_slice(&d);
            }
            None => buf.push(0),
        }
        push_path(&mut buf, &self.profile_deps_rel);
        push_path(&mut buf, &self.program);
        buf.extend_from_slice(&self.rustc_stamp);
        buf.extend_from_slice(&(self.args.len() as u32).to_le_bytes());
        for a in &self.args {
            push_bytes(&mut buf, a);
        }
        push_path(&mut buf, &self.cwd);
        buf.extend_from_slice(&(self.env.len() as u32).to_le_bytes());
        for (k, v) in &self.env {
            push_bytes(&mut buf, k);
            push_bytes(&mut buf, v);
        }
        match &self.out_dir_rel {
            Some(p) => {
                buf.push(1);
                push_path(&mut buf, p);
            }
            None => buf.push(0),
        }
        buf.extend_from_slice(&(self.sources.len() as u32).to_le_bytes());
        for s in &self.sources {
            push_path(&mut buf, &s.rel_path);
            buf.extend_from_slice(&s.digest);
        }
        buf.extend_from_slice(&(self.externs.len() as u32).to_le_bytes());
        for e in &self.externs {
            push_str(&mut buf, &e.name);
            push_path(&mut buf, &e.target_rel);
            push_str(&mut buf, &e.stem);
        }
        buf.extend_from_slice(&(self.target_deps.len() as u32).to_le_bytes());
        for d in &self.target_deps {
            push_path(&mut buf, &d.rel_path);
            buf.extend_from_slice(&d.digest);
            buf.extend_from_slice(&d.size.to_le_bytes());
            buf.extend_from_slice(&d.mode.to_le_bytes());
        }
        buf.extend_from_slice(&(self.guard_files.len() as u32).to_le_bytes());
        for g in &self.guard_files {
            buf.push(g.check as u8);
            push_path(&mut buf, &g.rel_path);
            match g.digest {
                Some(d) => {
                    buf.push(1);
                    buf.extend_from_slice(&d);
                }
                None => buf.push(0),
            }
        }
        buf.extend_from_slice(&self.cargo_env);
        buf.extend_from_slice(&self.selection);
        buf.extend_from_slice(&(self.watched_env.len() as u32).to_le_bytes());
        for (k, v) in &self.watched_env {
            push_bytes(&mut buf, k);
            match v {
                Some(val) => {
                    buf.push(1);
                    push_bytes(&mut buf, val);
                }
                None => buf.push(0),
            }
        }
        if let Some(alias) = self.target_alias {
            buf.extend_from_slice(&alias);
        }
        push_path(&mut buf, &self.captured_target_dir);
        match self.state_recipe {
            Some(d) => {
                buf.push(1);
                buf.extend_from_slice(&d);
            }
            None => buf.push(0),
        }
        match self.captured_inc_mark {
            Some(m) => {
                buf.push(1);
                buf.extend_from_slice(&m);
            }
            None => buf.push(0),
        }
        buf.extend_from_slice(&(self.env_defaults.len() as u32).to_le_bytes());
        for k in &self.env_defaults {
            push_bytes(&mut buf, k);
        }
        if matches!(
            self.version & !crate::command::SCRIPT_PLAN,
            DIAG_OVERRIDE_EPOCH | DIAG_INTEGRATION_EPOCH | DIAG_EXTERN_EPOCH
        ) {
            buf.extend_from_slice(&(self.required_overrides.len() as u32).to_le_bytes());
            for key in &self.required_overrides {
                push_bytes(&mut buf, key);
            }
        }
        if let Some(digest) = self.produced_rlib_digest {
            buf.extend_from_slice(&digest);
        }
        let mut comp = zstd::bulk::Compressor::new(1)?;
        comp.include_checksum(true)?;
        Ok(comp.compress(&buf)?)
    }

    fn decode_bin(raw: &[u8], interest: PlanInterest<'_>) -> Option<Self> {
        let (mut cur, by_finds) = match raw.strip_prefix(CHECK_PLAN_BIN_MAGIC) {
            Some(rest) => (rest, false),
            None => (raw.strip_prefix(crate::command::DIAG_FINDS_MAGIC)?, true),
        };
        fn take<'a>(c: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
            if c.len() < n {
                return None;
            }
            let (head, tail) = c.split_at(n);
            *c = tail;
            Some(head)
        }
        fn u8_v(c: &mut &[u8]) -> Option<u8> {
            Some(take(c, 1)?[0])
        }
        fn u32_v(c: &mut &[u8]) -> Option<u32> {
            Some(u32::from_le_bytes(take(c, 4)?.try_into().ok()?))
        }
        fn u64_v(c: &mut &[u8]) -> Option<u64> {
            Some(u64::from_le_bytes(take(c, 8)?.try_into().ok()?))
        }
        fn bytes_v(c: &mut &[u8]) -> Option<Vec<u8>> {
            let len = u32_v(c)? as usize;
            Some(take(c, len)?.to_vec())
        }
        fn path_v(c: &mut &[u8]) -> Option<PathBuf> {
            Some(PathBuf::from(OsString::from_vec(bytes_v(c)?)))
        }
        fn str_v(c: &mut &[u8]) -> Option<String> {
            String::from_utf8(bytes_v(c)?).ok()
        }
        fn digest_v(c: &mut &[u8]) -> Option<Digest> {
            take(c, 32)?.try_into().ok()
        }

        let version = u32_v(&mut cur)?;
        if !matches!(
            version & !crate::command::SCRIPT_PLAN,
            CHECK_PLAN_VERSION | DIAG_OVERRIDE_EPOCH | DIAG_INTEGRATION_EPOCH | DIAG_EXTERN_EPOCH
        ) {
            return None;
        }
        let recorded_at_secs = u64_v(&mut cur)?;
        let flags = u8_v(&mut cur)?;
        let is_clippy = flags & 1 != 0;
        let test_harness = flags & 2 != 0;
        let is_metadata_only = flags & 4 != 0;
        let pinned = flags & 8 != 0;
        let package_name = str_v(&mut cur)?;
        let package_manifest = path_v(&mut cur)?;
        let crate_name = str_v(&mut cur)?;
        let target_kind = str_v(&mut cur)?;
        let crate_root = path_v(&mut cur)?;
        let extra_filename = str_v(&mut cur)?;
        let produced_rmeta_name = str_v(&mut cur)?;
        let produced_stem = str_v(&mut cur)?;
        let produced_rmeta_digest = match u8_v(&mut cur)? {
            0 => None,
            1 => Some(digest_v(&mut cur)?),
            _ => return None,
        };
        // Skip the vectors of arguments, sources and dependencies for
        // unrelated variants before allocating them.
        match interest {
            PlanInterest::Enrich(plan)
                if plan.is_metadata_only != is_metadata_only
                    || plan.produced_rmeta_digest != produced_rmeta_digest
                    || plan.produced_stem != produced_stem =>
            {
                return None;
            }
            PlanInterest::Upstream(stems) if !stems.contains(&produced_stem) => return None,
            _ => (),
        }
        let profile_deps_rel = path_v(&mut cur)?;
        let program = path_v(&mut cur)?;
        let rustc_stamp = digest_v(&mut cur)?;
        let n_args = u32_v(&mut cur)? as usize;
        let mut args = Vec::with_capacity(n_args.min(4096));
        for _ in 0..n_args {
            args.push(bytes_v(&mut cur)?);
        }
        let cwd = path_v(&mut cur)?;
        let n_env = u32_v(&mut cur)? as usize;
        let mut env = Vec::with_capacity(n_env.min(1024));
        for _ in 0..n_env {
            env.push((bytes_v(&mut cur)?, bytes_v(&mut cur)?));
        }
        let out_dir_rel = match u8_v(&mut cur)? {
            0 => None,
            1 => Some(path_v(&mut cur)?),
            _ => return None,
        };
        let n_sources = u32_v(&mut cur)? as usize;
        let mut sources = Vec::with_capacity(n_sources.min(4096));
        for _ in 0..n_sources {
            sources.push(SourceEntry {
                rel_path: path_v(&mut cur)?,
                digest: digest_v(&mut cur)?,
            });
        }
        let n_externs = u32_v(&mut cur)? as usize;
        let mut externs = Vec::with_capacity(n_externs.min(1024));
        for _ in 0..n_externs {
            externs.push(PlanExtern {
                name: str_v(&mut cur)?,
                target_rel: path_v(&mut cur)?,
                stem: str_v(&mut cur)?,
            });
        }
        let n_deps = u32_v(&mut cur)? as usize;
        let mut target_deps = Vec::with_capacity(n_deps.min(4096));
        for _ in 0..n_deps {
            target_deps.push(TargetDep {
                rel_path: path_v(&mut cur)?,
                digest: digest_v(&mut cur)?,
                size: u64_v(&mut cur)?,
                mode: u32_v(&mut cur)?,
            });
        }
        let n_guards = u32_v(&mut cur)? as usize;
        let mut guard_files = Vec::with_capacity(n_guards.min(1024));
        for _ in 0..n_guards {
            let check = GuardCheck::decode(u8_v(&mut cur)?)?;
            let rel_path = path_v(&mut cur)?;
            let digest = match u8_v(&mut cur)? {
                0 => None,
                1 => Some(digest_v(&mut cur)?),
                _ => return None,
            };
            guard_files.push(GuardFile {
                check,
                rel_path,
                digest,
            });
        }
        let cargo_env = digest_v(&mut cur)?;
        let selection = digest_v(&mut cur)?;
        let n_watched = u32_v(&mut cur)? as usize;
        let mut watched_env = Vec::with_capacity(n_watched.min(1024));
        for _ in 0..n_watched {
            let k = bytes_v(&mut cur)?;
            let v = match u8_v(&mut cur)? {
                0 => None,
                1 => Some(bytes_v(&mut cur)?),
                _ => return None,
            };
            watched_env.push((k, v));
        }
        let target_alias = if flags & 64 != 0 {
            Some(digest_v(&mut cur)?)
        } else {
            None
        };
        let captured_target_dir = path_v(&mut cur)?;
        let state_recipe = match u8_v(&mut cur)? {
            0 => None,
            1 => Some(digest_v(&mut cur)?),
            _ => return None,
        };
        let captured_inc_mark = match u8_v(&mut cur)? {
            0 => None,
            1 => Some(take(&mut cur, 8)?.try_into().ok()?),
            _ => return None,
        };
        let n_defaults = u32_v(&mut cur)? as usize;
        let mut env_defaults = Vec::with_capacity(n_defaults.min(1024));
        for _ in 0..n_defaults {
            env_defaults.push(bytes_v(&mut cur)?);
        }
        let mut required_overrides = Vec::new();
        if matches!(
            version & !crate::command::SCRIPT_PLAN,
            DIAG_OVERRIDE_EPOCH | DIAG_INTEGRATION_EPOCH | DIAG_EXTERN_EPOCH
        ) {
            for _ in 0..u32_v(&mut cur)? {
                required_overrides.push(bytes_v(&mut cur)?);
            }
        }
        let produced_rlib_digest = if flags & 128 != 0 {
            Some(digest_v(&mut cur)?)
        } else {
            None
        };
        // A later Jato may write more behind the newer form.
        if !cur.is_empty() && !by_finds {
            return None;
        }
        Some(Self {
            version,
            recorded_at_secs,
            is_clippy,
            package_name,
            package_manifest,
            crate_name,
            target_kind,
            test_harness,
            crate_root,
            extra_filename,
            produced_rmeta_name,
            produced_stem,
            produced_rmeta_digest,
            produced_rlib_digest,
            profile_deps_rel,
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
            cargo_env,
            selection,
            watched_env,
            target_alias,
            captured_target_dir,
            state_recipe,
            is_metadata_only,
            captured_inc_mark,
            pinned,
            marker: match (flags & 0x30) >> 4 {
                0 => crate::overlay::PackageMarker::Legacy,
                1 => crate::overlay::PackageMarker::Cargo,
                2 => crate::overlay::PackageMarker::Observed,
                3 => crate::overlay::PackageMarker::Script,
                _ => return None,
            },
            by_finds,
        })
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let raw = crate::wire::decompress_record(bytes, 16 << 20).ok()?;
        Self::decode_raw(&raw, PlanInterest::All)
    }

    fn decode_raw(raw: &[u8], interest: PlanInterest<'_>) -> Option<Self> {
        let binary = [CHECK_PLAN_BIN_MAGIC, crate::command::DIAG_FINDS_MAGIC];
        let plan: Self = if binary.iter().any(|magic| raw.starts_with(*magic)) {
            Self::decode_bin(raw, interest)?
        } else {
            serde_json::from_slice(raw).ok()?
        };
        // Metadata rescue finds a record by its live file and digest.
        // Only the stem of that same file may participate in dependency
        // selection. Check this on both the binary and legacy paths.
        let suffix = if plan.target_kind == "proc-macro" {
            ".so"
        } else {
            ".rmeta"
        };
        if plan.produced_stem.is_empty()
            || plan.produced_stem.contains('/')
            || plan.produced_rmeta_name.strip_suffix(suffix) != Some(&plan.produced_stem)
        {
            return None;
        }
        let expected = plan_version(&plan.env, &plan.required_overrides, &plan.args)
            | script_version(plan.out_dir_rel.as_deref());
        let matches = match interest {
            PlanInterest::All => true,
            PlanInterest::Enrich(hit) => hit.can_enrich_from(&plan),
            PlanInterest::Upstream(wanted) => wanted.contains(&plan.produced_stem),
        };
        (plan.version == expected
            && matches
            && (plan.out_dir_rel.is_none()
                || has_script_guard(&plan.guard_files, &plan.package_manifest)))
        .then_some(plan)
    }

    // A well-formed record found under a prefix can still belong to a
    // different target, compiler mode or set of structural inputs.
    fn decode_indexed(bytes: &[u8], key: &[u8], root: &Path) -> Option<Self> {
        Self::candidate(bytes, key, root, PlanInterest::All)
    }

    fn candidate(
        bytes: &[u8],
        key: &[u8],
        root: &Path,
        interest: PlanInterest<'_>,
    ) -> Option<Self> {
        let raw = crate::wire::decompress_record(bytes, 16 << 20).ok()?;
        Self::decode_indexed_raw(&raw, key, root, interest)
    }

    fn decode_indexed_raw(
        raw: &[u8],
        key: &[u8],
        root: &Path,
        interest: PlanInterest<'_>,
    ) -> Option<Self> {
        let plan = Self::decode_raw(raw, interest)?;
        let scope = *key.first()?;
        let matches = |id: &[u8; 16]| match scope {
            SCOPE_WORKSPACE_V2 => {
                let local = plan_ws_key_v2(root, plan.is_clippy, id);
                key == local
                    || key.strip_prefix(local.as_slice()) == Some(plan.selection.as_slice())
            }
            SCOPE_REPO_V2 => {
                key == plan_repo_key_v2(
                    root,
                    plan.is_clippy,
                    &plan.lock_hash(),
                    id,
                    &plan.repo_variant_hash(),
                )
            }
            _ => false,
        };
        // A dependency may still occupy the former shared slot. Check
        // its complete old identity too. A primary never uses the new
        // dependency slot, even when it produced identical metadata.
        (matches(&plan.plan_key_hash())
            || (!plan.supports_primary() && matches(&plan.index_key_hash(false))))
        .then_some(plan)
    }

    fn can_enrich_from(&self, existing: &Self) -> bool {
        self.target_alias == existing.target_alias
            && self.cargo_env == existing.cargo_env
            && self.supports_primary() == existing.supports_primary()
            && self.produced_stem == existing.produced_stem
            && self.produced_rmeta_digest == existing.produced_rmeta_digest
            && self.produced_rlib_digest == existing.produced_rlib_digest
            && self.is_metadata_only == existing.is_metadata_only
            && (existing.target_deps.len() > self.target_deps.len()
                || (self.captured_inc_mark.is_none() && existing.captured_inc_mark.is_some()))
    }

    fn artifact_path(&self) -> PathBuf {
        self.profile_deps_rel.join(&self.produced_rmeta_name)
    }

    fn artifact_key(&self, git_dir: &Path, digest: &Digest) -> Vec<u8> {
        artifact_key(git_dir, self.is_clippy, digest, &self.artifact_path())
    }

    /// A metadata index lookup must agree with the record itself.
    /// A damaged secondary key must not supply a different command.
    fn decode_for_rmeta(bytes: &[u8], is_clippy: bool, digest: Digest) -> Option<Self> {
        let plan = Self::decode(bytes)?;
        (plan.is_clippy == is_clippy && plan.produced_rmeta_digest == Some(digest)).then_some(plan)
    }

    /// Fast header-only peek of `recorded_at_secs` without deserializing full
    /// `args`/`target_deps` vectors.
    fn recorded_at_raw(raw: &[u8]) -> u64 {
        if raw.starts_with(b"JCP") && raw.len() >= 16 {
            return u64::from_le_bytes(raw[8..16].try_into().unwrap());
        }
        serde_json::from_slice::<Self>(raw).map_or(0, |p| p.recorded_at_secs)
    }
}

/// When a plan in the index says it was made, by the head of the record.
pub(crate) fn plan_made_at(stored: &[u8]) -> Option<u64> {
    let mut head = [0u8; 16];
    zstd::stream::read::Decoder::with_buffer(stored)
        .ok()?
        .read_exact(&mut head)
        .ok()?;
    head.starts_with(b"JCP")
        .then(|| u64::from_le_bytes(head[8..16].try_into().unwrap()))
}

/// Keep every plan index, including the legacy migration and metadata
/// lookup paths, in the generation that observed the plan's inputs.
pub(crate) fn root_hash(ctx: &str, root: &Path) -> Digest {
    let mut h = crate::command::observed_hasher(ctx);
    h.update(root.as_os_str().as_bytes());
    *h.finalize().as_bytes()
}

fn scope_prefix(scope_tag: u8, root: &Path) -> [u8; 33] {
    let ctx = if scope_tag == SCOPE_WORKSPACE || scope_tag == SCOPE_WORKSPACE_V2 {
        "jato check_plan ws v1"
    } else {
        "jato check_plan repo v1"
    };
    let mut out = [0u8; 33];
    out[0] = scope_tag;
    out[1..33].copy_from_slice(&root_hash(ctx, root));
    out
}

fn plan_ws_prefix_v2(work: &Path, is_clippy: bool) -> [u8; 34] {
    let mut out = [0u8; 34];
    out[0] = SCOPE_WORKSPACE_V2;
    out[1..33].copy_from_slice(&root_hash("jato check_plan ws v1", work));
    out[33] = u8::from(is_clippy);
    out
}

fn plan_ws_key_v2(work: &Path, is_clippy: bool, pkey: &[u8; 16]) -> [u8; 50] {
    let pref = plan_ws_prefix_v2(work, is_clippy);
    let mut out = [0u8; 50];
    out[0..34].copy_from_slice(&pref);
    out[34..50].copy_from_slice(pkey);
    out
}

// Keep the ordinary workspace key for the first selection. Outside Git
// there is no repository index to recover it from after a narrow check.
// Only allocate a second slot on an actual collision. Include the full
// selection digest in its key and validate it on every read.
fn local_selection_key(base: &[u8; 50], selection: &Digest) -> Vec<u8> {
    [base.as_slice(), selection.as_slice()].concat()
}

fn local_key_for_write(
    store: &Store,
    work: &Path,
    base: &[u8; 50],
    selection: &Digest,
    deletes: &mut Vec<Vec<u8>>,
) -> (Vec<u8>, Option<CheckPlan>) {
    let base_plan = store
        .get_check_plan(base)
        .and_then(|blob| CheckPlan::decode_indexed(&blob, base, work));
    match base_plan {
        None => return (base.to_vec(), None),
        Some(prev) if prev.selection == *selection => return (base.to_vec(), Some(prev)),
        Some(_) => {}
    }
    let key = local_selection_key(base, selection);
    let others = store.plan_variants_for_write(base, &key, LOCAL_SELECTIONS);
    let mut existing = None;
    let mut by_age = Vec::new();
    let trim = others.len() >= LOCAL_SELECTIONS;
    for (k, bytes) in others {
        if k == key {
            existing = CheckPlan::decode_indexed(&bytes, &key, work);
        } else if trim && k.as_slice() != base {
            let raw = crate::wire::decompress_record(&bytes, 16 << 20).unwrap_or_default();
            by_age.push((CheckPlan::recorded_at_raw(&raw), k));
        }
    }
    if trim {
        by_age.sort_unstable_by_key(|(t, _)| std::cmp::Reverse(*t));
        // Leave room for the unsuffixed key and the new selection.
        deletes.extend(
            by_age
                .into_iter()
                .skip(LOCAL_SELECTIONS - 2)
                .map(|(_, k)| k),
        );
    }
    (key, existing)
}

fn plan_repo_mode_prefix_v2(git_dir: &Path, is_clippy: bool) -> [u8; 34] {
    let mut out = [0u8; 34];
    out[0] = SCOPE_REPO_V2;
    out[1..33].copy_from_slice(&root_hash("jato check_plan repo v1", git_dir));
    out[33] = u8::from(is_clippy);
    out
}

fn plan_repo_epoch_prefix_v2(git_dir: &Path, is_clippy: bool, lock_hash: &[u8; 8]) -> [u8; 42] {
    let mut out = [0u8; 42];
    out[0..34].copy_from_slice(&plan_repo_mode_prefix_v2(git_dir, is_clippy));
    out[34..42].copy_from_slice(lock_hash);
    out
}

fn plan_repo_prefix_v2(
    git_dir: &Path,
    is_clippy: bool,
    lock_hash: &[u8; 8],
    pkey: &[u8; 16],
) -> [u8; 58] {
    let pref = plan_repo_epoch_prefix_v2(git_dir, is_clippy, lock_hash);
    let mut out = [0u8; 58];
    out[0..42].copy_from_slice(&pref);
    out[42..58].copy_from_slice(pkey);
    out
}

fn plan_repo_key_v2(
    git_dir: &Path,
    is_clippy: bool,
    lock_hash: &[u8; 8],
    pkey: &[u8; 16],
    variant: &[u8; 4],
) -> [u8; 62] {
    let pref = plan_repo_prefix_v2(git_dir, is_clippy, lock_hash, pkey);
    let mut out = [0u8; 62];
    out[0..58].copy_from_slice(&pref);
    out[58..62].copy_from_slice(variant);
    out
}

fn plan_rmeta_key(git_dir: &Path, is_clippy: bool, rmeta_digest: &Digest) -> [u8; 66] {
    let mut out = [0u8; 66];
    out[0] = SCOPE_REPO_BY_RMETA;
    out[1..33].copy_from_slice(&root_hash("jato check_plan repo v1", git_dir));
    out[33] = u8::from(is_clippy);
    out[34..66].copy_from_slice(rmeta_digest);
    out
}

/// Cargo check can emit the same zero-byte metadata for every binary
/// and test harness. Keep the repository/mode prefix, but give those
/// targets distinct slots. Old digest-only rows remain harmless hints
/// for nonempty metadata. Always compare the artifact path on a read.
fn artifact_key(git_dir: &Path, is_clippy: bool, digest: &Digest, rel: &Path) -> Vec<u8> {
    let base = plan_rmeta_key(git_dir, is_clippy, digest);
    if empty_metadata(digest) {
        let id = blake3::derive_key("jato empty metadata path v1", rel.as_os_str().as_bytes());
        [base.as_slice(), id.as_slice()].concat()
    } else {
        base.to_vec()
    }
}

fn empty_metadata(digest: &Digest) -> bool {
    static EMPTY: std::sync::OnceLock<Digest> = std::sync::OnceLock::new();
    digest == EMPTY.get_or_init(|| *blake3::hash(b"").as_bytes())
}

fn migrated_sentinel_key(is_repo: bool, root: &Path) -> [u8; 34] {
    let ctx = if is_repo {
        "jato check_plan repo v1"
    } else {
        "jato check_plan ws v1"
    };
    let mut out = [0u8; 34];
    out[0] = SCOPE_MIGRATED;
    out[1] = u8::from(is_repo);
    out[2..34].copy_from_slice(&root_hash(ctx, root));
    out
}

fn workspace_lock_hash(
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
) -> Option<[u8; 8]> {
    digest_file_fast(&workspace_root.join("Cargo.lock"), stamps).map(|d| d[..8].try_into().unwrap())
}

#[cfg(test)]
fn plan_db_key(scope_tag: u8, root: &Path, target_hash: &[u8; 16]) -> [u8; 49] {
    let pref = scope_prefix(scope_tag, root);
    let mut out = [0u8; 49];
    out[0..33].copy_from_slice(&pref);
    out[33..49].copy_from_slice(target_hash);
    out
}

/// One-time seamless migration of legacy JSON `SCOPE_WORKSPACE` (`tag=0`) and
/// `SCOPE_REPO` (`tag=1`) plans into binary `SCOPE_WORKSPACE_V2`,
/// `SCOPE_REPO_V2`, and `SCOPE_REPO_BY_RMETA`. Serialized across processes via
/// an OFD lock so only a single process pays the one-time conversion per repo,
/// avoiding cold starts on existing worktrees.
fn ensure_plans_migrated(store: &Store, workspace_root: &Path, git_dir: Option<&Path>) {
    let now = now_secs();
    let ws_sentinel = migrated_sentinel_key(false, workspace_root);
    if store.get_check_plan(&ws_sentinel).is_none() {
        let legacy = store.list_check_plan_entries(&scope_prefix(SCOPE_WORKSPACE, workspace_root));
        // On a new workspace there is nothing to migrate. Writing a
        // sentinel alone would queue the first hit behind every publisher.
        if !legacy.is_empty() {
            let mut puts: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(legacy.len() + 1);
            let mut deletes: Vec<Vec<u8>> = Vec::with_capacity(legacy.len());
            for (k, v) in legacy {
                deletes.push(k);
                if let Some(plan) = CheckPlan::decode(&v)
                    && now.saturating_sub(plan.recorded_at_secs) <= PLAN_MAX_AGE_SECS
                {
                    let ws_key =
                        plan_ws_key_v2(workspace_root, plan.is_clippy, &plan.plan_key_hash());
                    if store.get_check_plan(&ws_key).is_none()
                        && let Ok(enc) = plan.encode()
                    {
                        puts.push((ws_key.to_vec(), enc));
                    }
                }
            }
            puts.push((ws_sentinel.to_vec(), vec![1]));
            let put_refs: Vec<(&[u8], &[u8])> = puts
                .iter()
                .map(|(k, v)| (k.as_slice(), v.as_slice()))
                .collect();
            let del_refs: Vec<&[u8]> = deletes.iter().map(Vec::as_slice).collect();
            store.put_check_plans_with_deletes(&put_refs, &del_refs);
        }
    }

    let Some(git_dir) = git_dir else {
        return;
    };
    let repo_sentinel = migrated_sentinel_key(true, git_dir);
    let prefix = scope_prefix(SCOPE_REPO, git_dir);
    if store.get_check_plan(&repo_sentinel).is_some() || !store.has_check_plan_prefix(&prefix) {
        return;
    }
    let _guard = OfdLock::lock(
        &store.dir,
        "plan-migrate",
        key_offset("jato plan migrate v1", &repo_sentinel),
    )
    .ok();
    if store.get_check_plan(&repo_sentinel).is_some() {
        return;
    }
    let legacy = store.list_check_plan_entries(&prefix);
    if legacy.is_empty() {
        return;
    }
    let started = Instant::now();
    let total_legacy = legacy.len();
    type RepoBucketKey = (bool, [u8; 8], [u8; 16]);
    let mut by_bucket: HashMap<RepoBucketKey, HashMap<[u8; 4], CheckPlan>> = HashMap::new();
    let mut by_rmeta: HashMap<Vec<u8>, CheckPlan> = HashMap::new();
    let mut deletes: Vec<Vec<u8>> = Vec::with_capacity(total_legacy);
    for (k, v) in legacy {
        deletes.push(k);
        let Some(plan) = CheckPlan::decode(&v) else {
            continue;
        };
        if now.saturating_sub(plan.recorded_at_secs) > PLAN_MAX_AGE_SECS {
            continue;
        }
        let bkey = (plan.is_clippy, plan.lock_hash(), plan.plan_key_hash());
        let var = plan.repo_variant_hash();
        let entry = by_bucket.entry(bkey).or_default();
        match entry.get_mut(&var) {
            Some(prev) => {
                if plan.plan_rank() > prev.plan_rank() {
                    let mut newer = plan.clone();
                    enrich_plan_from_existing(&mut newer, prev, store);
                    *prev = newer;
                } else {
                    enrich_plan_from_existing(prev, &plan, store);
                }
            }
            None => {
                entry.insert(var, plan.clone());
            }
        }
        if let Some(d) = plan.produced_rmeta_digest {
            let rkey = plan.artifact_key(git_dir, &d);
            match by_rmeta.get_mut(&rkey) {
                Some(prev) => {
                    if plan.plan_rank() > prev.plan_rank() {
                        let mut newer = plan;
                        enrich_plan_from_existing(&mut newer, prev, store);
                        *prev = newer;
                    } else {
                        enrich_plan_from_existing(prev, &plan, store);
                    }
                }
                None => {
                    by_rmeta.insert(rkey, plan);
                }
            }
        }
    }
    let mut puts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for ((is_clippy, lock_hash, pkey), vars) in by_bucket {
        let mut ranked: Vec<([u8; 4], CheckPlan)> = vars.into_iter().collect();
        ranked.sort_by_key(|(_, p)| std::cmp::Reverse(p.recorded_at_secs));
        for (var, plan) in ranked.into_iter().take(REPO_GUARD_VARIANTS) {
            let key = plan_repo_key_v2(git_dir, is_clippy, &lock_hash, &pkey, &var);
            if store.get_check_plan(&key).is_none()
                && let Ok(enc) = plan.encode()
            {
                puts.push((key.to_vec(), enc));
            }
        }
    }
    for (key, plan) in by_rmeta {
        if store.get_check_plan(&key).is_none()
            && let Ok(enc) = plan.encode()
        {
            puts.push((key.to_vec(), enc));
        }
    }
    let migrated_count = puts.len();
    for chunk in puts.chunks(256) {
        let refs: Vec<(&[u8], &[u8])> = chunk
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        store.put_check_plans(&refs);
    }
    for chunk in deletes.chunks(512) {
        let refs: Vec<&[u8]> = chunk.iter().map(Vec::as_slice).collect();
        store.put_check_plans_with_deletes(&[], &refs);
    }
    store.put_check_plans(&[(&repo_sentinel, &[1])]);
    crate::command::log(
        "diag-migrate",
        format_args!(
            "migrated {} legacy JSON plans into {} binary plans in {} ms",
            total_legacy,
            migrated_count,
            started.elapsed().as_millis()
        ),
    );
}

/// Extract `(stem, crate_name)` from a `TARGET`-relative compiled crate
/// artifact (`.rmeta`, `.rlib`, or proc-macro `.so`) carrying Cargo's
/// `-<16-hex>` metadata suffix.
pub(crate) fn artifact_crate_name(rel_path: &Path) -> Option<(&str, &str)> {
    let ext = rel_path.extension()?.to_str()?;
    if !matches!(ext, "rmeta" | "rlib" | "so") {
        return None;
    }
    let stem = rel_path.file_stem()?.to_str()?;
    let (prefix, hash) = stem.rsplit_once('-')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let crate_name = prefix.strip_prefix("lib").unwrap_or(prefix);
    (!crate_name.is_empty()).then_some((stem, crate_name))
}

/// Under pre-per-unit-dir Cargo (e.g. Rust 1.89), `cargo check --workspace`
/// emits both `debug/deps/lib<mac>-<h_so>.so` (`--emit=link`, recorded as a
/// `proc-macro` `CheckPlan`) and `debug/deps/lib<mac>-<h_rmeta>.rmeta`
/// (`--emit=metadata`, skipped by `prepare_unit_plan` so it never overwrites
/// the `.so` plan) into the same `deps/` directory. A downstream crate whose
/// transitive dependency uses `<mac>` can probe the sibling `.rmeta` in that
/// shared directory before loading the real `.so`.
///
/// Treat `dep_rel` as a benign probed sibling `.rmeta` only when:
/// 1. `dep_rel` is an `.rmeta` whose stem is not in `by_stem`,
/// 2. `cname` is not declared as any non-`proc-macro` library target in the
///    workspace (`!non_proc_macro_libs.contains(cname)`), and
/// 3. the same `plan` also observed a sibling `.so` in the exact same target
///    subdirectory for `cname` whose stem is in `by_stem` as a `proc-macro`
///    `CheckPlan` (so any edit to the proc-macro still enters `closure`, marks
///    it dirty, and falls back to Cargo).
fn is_probed_proc_macro_rmeta(
    plan: &CheckPlan,
    dep_rel: &Path,
    plans: &[&CheckPlan],
    by_stem: &HashMap<String, usize>,
    non_proc_macro_libs: &BTreeSet<String>,
) -> bool {
    if dep_rel.extension() != Some(OsStr::new("rmeta")) {
        return false;
    }
    let Some((stem, cname)) = artifact_crate_name(dep_rel) else {
        return false;
    };
    if by_stem.contains_key(stem) || non_proc_macro_libs.contains(cname) {
        return false;
    }
    let dir = dep_rel.parent();
    let matches_macro_so = |rel: &Path| -> bool {
        rel.extension() == Some(OsStr::new("so"))
            && rel.parent() == dir
            && artifact_crate_name(rel).is_some_and(|(so_stem, so_cname)| {
                so_cname == cname
                    && by_stem.get(so_stem).is_some_and(|&so_idx| {
                        plans[so_idx].target_kind == "proc-macro"
                            && plans[so_idx].crate_name == cname
                    })
            })
    };
    plan.target_deps
        .iter()
        .any(|other| matches_macro_so(&other.rel_path))
        || plan
            .externs
            .iter()
            .any(|ext| matches_macro_so(&ext.target_rel))
}

// Preserve path order and keep the first available copy of each dependency.
fn order_deps(deps: &mut Vec<TargetDep>) {
    deps.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    deps.dedup_by(|a, b| a.rel_path == b.rel_path);
}

struct DependencyRead<'a> {
    path: &'a Path,
    recorded: Option<&'a TargetDep>,
}

// A consumer can name the same producer both directly and through a search
// directory. Index that consumer once. Keep all companion files and compare
// the consumer's own digest even when several plans use the same live file.
fn dependency_reads<'a>(
    externs: &'a [PlanExtern],
    deps: &'a [TargetDep],
) -> HashMap<&'a str, Vec<DependencyRead<'a>>> {
    let mut reads: HashMap<_, Vec<DependencyRead<'a>>> = HashMap::with_capacity(deps.len());
    for dep in deps {
        let path = dep.rel_path.as_path();
        if let Some(stem) = path.file_stem().and_then(OsStr::to_str) {
            let group = reads.entry(stem).or_default();
            if !group.iter().any(|r| r.path == path) {
                group.push(DependencyRead {
                    path,
                    recorded: Some(dep),
                });
            }
        }
    }
    for ext in externs {
        let path = ext.target_rel.as_path();
        let group = reads.entry(ext.stem.as_str()).or_default();
        if !group.iter().any(|r| r.path == path) {
            let recorded = if path.file_stem().and_then(OsStr::to_str) == Some(&ext.stem) {
                None
            } else {
                deps.iter().find(|dep| dep.rel_path == path)
            };
            group.push(DependencyRead { path, recorded });
        }
    }
    reads
}

fn live_dependency(
    target: &Path,
    rel: &Path,
    expected: Digest,
    archive: Option<Digest>,
    stamps: &crate::stamps::StampCache,
) -> Option<Digest> {
    let live = target.join(rel);
    if rel.extension() == Some(OsStr::new("rlib")) {
        if digest_file_fast(&live.with_extension("rmeta"), stamps) != Some(expected) {
            return None;
        }
        // rewrite_extern_arg can use the sibling only if the archive
        // is absent. An unreadable file cannot establish absence.
        return match fs::symlink_metadata(&live) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(expected),
            Ok(meta) if meta.is_file() => {
                let wanted = archive?;
                digest_stamped_file(&live, Stamp::of(&meta), stamps).filter(|d| *d == wanted)
            }
            _ => None,
        };
    }
    digest_file_fast(&live, stamps).filter(|d| *d == expected)
}

/// Merge observed transitive `target_deps` and `captured_inc_mark` from a
/// fuller matching `CheckPlan` so a hit (`report = None`, where
/// `manifest.inputs` omits non-`--extern` `-L dependency=` files) never
/// truncates a crate's transitive dependency set or drops its incremental
/// option mark.
fn enrich_plan_from_existing(plan: &mut CheckPlan, existing: &CheckPlan, store: &Store) {
    if !plan.can_enrich_from(existing) {
        return;
    }
    if existing.target_deps.len() > plan.target_deps.len() {
        // Keep the hit's own observations. Borrow the paths until we
        // know which additional files are still available.
        let present: HashSet<&Path> = plan
            .target_deps
            .iter()
            .map(|d| d.rel_path.as_path())
            .collect();
        let mut additions: Vec<&TargetDep> = existing
            .target_deps
            .iter()
            .filter(|d| !present.contains(d.rel_path.as_path()))
            .collect();
        store.retain_indexed(&mut additions, |d| Some(&d.digest));
        if !additions.is_empty() {
            plan.target_deps.extend(additions.into_iter().cloned());
            order_deps(&mut plan.target_deps);
        }
    }
    if plan.captured_inc_mark.is_none() && existing.captured_inc_mark.is_some() {
        plan.captured_inc_mark = existing.captured_inc_mark;
        plan.captured_target_dir = existing.captured_target_dir.clone();
    }
}

/// Persist `plan` to `SCOPE_WORKSPACE_V2` and (when in git) multi-guard
/// `SCOPE_REPO_V2` + O(1) `SCOPE_REPO_BY_RMETA`, keeping at most
/// `REPO_GUARD_VARIANTS` distinct guard/rmeta variants per
/// `(repo, is_clippy, lock_hash, plan_key_hash)`.
#[cfg(test)]
fn store_check_plan(store: &Store, canon_work: &Path, plan: &CheckPlan) {
    let mut write = crate::cas::PlanWrite::default();
    prepare_check_plan(store, canon_work, plan.clone(), false, &mut write);
    store.put_unit_plans(&[write]);
}

fn prepare_check_plan(
    store: &Store,
    canon_work: &Path,
    mut plan: CheckPlan,
    recover_variants: bool,
    write: &mut crate::cas::PlanWrite,
) {
    let pkey = plan.plan_key_hash();
    let ws_key = plan_ws_key_v2(canon_work, plan.is_clippy, &pkey);
    if let Some(git_dir) = crate::ra::git_common_dir(canon_work) {
        let lock_hash = plan.lock_hash();
        let repo_prefix = plan_repo_prefix_v2(&git_dir, plan.is_clippy, &lock_hash, &pkey);
        let repo_key = plan_repo_key_v2(
            &git_dir,
            plan.is_clippy,
            &lock_hash,
            &pkey,
            &plan.repo_variant_hash(),
        );
        let rmeta_key = plan
            .produced_rmeta_digest
            .map(|d| plan.artifact_key(&git_dir, &d));
        let by_rmeta = rmeta_key
            .as_ref()
            .zip(plan.produced_rmeta_digest)
            .and_then(|(key, digest)| {
                let bytes = store.get_check_plan(key)?;
                CheckPlan::decode_for_rmeta(&bytes, plan.is_clippy, digest)
            })
            .filter(|prev| prev.artifact_path() == plan.artifact_path());
        // A manifest hit may need observations from another guard
        // variant. Prefer the artifact record before those variants.
        if recover_variants && let Some(prev) = &by_rmeta {
            enrich_plan_from_existing(&mut plan, prev, store);
        }
        let existing = if recover_variants {
            store.list_check_plan_entries(&repo_prefix)
        } else {
            store.plan_variants_for_write(&repo_prefix, &repo_key, REPO_GUARD_VARIANTS)
        };
        // Reuse this prefix scan and its decompressed records if trimming
        // is due. A replacement does not consume a second variant slot.
        let trim = existing
            .iter()
            .filter(|(k, _)| k.as_slice() != repo_key)
            .count()
            >= REPO_GUARD_VARIANTS;
        let mut keep_others = Vec::new();
        let mut deletes = Vec::new();
        let mut candidates = Vec::new();
        let mut existing_repo = None;
        for (key, bytes) in existing {
            let replacing = key.as_slice() == repo_key;
            let raw = crate::wire::decompress_record(&bytes, 16 << 20).unwrap_or_default();
            if replacing {
                if let Some(prev) =
                    CheckPlan::decode_indexed_raw(&raw, &key, &git_dir, PlanInterest::All)
                {
                    if plan.can_enrich_from(&prev) {
                        candidates.push(prev.clone());
                    }
                    existing_repo = Some(prev);
                }
            } else if recover_variants
                && let Some(prev) =
                    CheckPlan::decode_indexed_raw(&raw, &key, &git_dir, PlanInterest::Enrich(&plan))
            {
                candidates.push(prev);
            }
            if trim && !replacing {
                keep_others.push((CheckPlan::recorded_at_raw(&raw), key));
            }
        }
        candidates.sort_by_key(|p| {
            std::cmp::Reverse((
                p.target_deps.len(),
                p.captured_inc_mark.is_some(),
                p.recorded_at_secs,
            ))
        });
        for candidate in candidates {
            enrich_plan_from_existing(&mut plan, &candidate, store);
        }
        let mut write_rmeta = rmeta_key.is_some();
        if let Some(prev) = &by_rmeta {
            if !recover_variants {
                enrich_plan_from_existing(&mut plan, prev, store);
            }
            if prev.plan_rank() > plan.plan_rank() || prev.covers_shared(&plan) {
                write_rmeta = false;
            }
        }
        let write_repo = !existing_repo
            .as_ref()
            .is_some_and(|prev| prev.covers_shared(&plan));
        let write_ws = !store
            .get_check_plan(&ws_key)
            .and_then(|b| CheckPlan::decode_indexed(&b, &ws_key, canon_work))
            .is_some_and(|prev| {
                crate::plans::fresh_enough(prev.recorded_at_secs, plan.recorded_at_secs)
                    && prev.same_content(&plan)
            });
        if keep_others.len() >= REPO_GUARD_VARIANTS {
            keep_others.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, old_k) in keep_others.into_iter().skip(REPO_GUARD_VARIANTS - 1) {
                deletes.push(old_k);
            }
        }
        let mut keys = Vec::with_capacity(3);
        if write_ws {
            keys.push(ws_key.to_vec());
        }
        if write_repo {
            keys.push(repo_key.to_vec());
        }
        if write_rmeta && let Some(rk) = rmeta_key {
            keys.push(rk);
        }
        if keys.is_empty() && deletes.is_empty() {
            return;
        }
        let encoded = if keys.is_empty() {
            Vec::new()
        } else {
            match plan.encode() {
                Ok(b) => b,
                Err(e) => {
                    crate::command::log("diag-rec", format_args!("skip: encode failed: {e:#}"));
                    return;
                }
            }
        };
        crate::command::log(
            "diag-rec",
            format_args!(
                "prepared CheckPlan pkg={} crate={} clippy={} ws={} keys={} bytes={}",
                plan.package_name,
                plan.crate_name,
                plan.is_clippy,
                canon_work.display(),
                keys.len(),
                encoded.len()
            ),
        );
        write.keys = keys;
        write.deletes = deletes;
        write.encoded = encoded;
    } else {
        let mut deletes = Vec::new();
        let (local_key, existing_local) =
            local_key_for_write(store, canon_work, &ws_key, &plan.selection, &mut deletes);
        let write_local = !existing_local.is_some_and(|prev| {
            crate::plans::fresh_enough(prev.recorded_at_secs, plan.recorded_at_secs)
                && prev.same_content(&plan)
        });
        if !write_local && deletes.is_empty() {
            return;
        }
        let encoded = if !write_local {
            Vec::new()
        } else {
            match plan.encode() {
                Ok(b) => b,
                Err(e) => {
                    crate::command::log("diag-rec", format_args!("skip: encode failed: {e:#}"));
                    return;
                }
            }
        };
        crate::command::log(
            "diag-rec",
            format_args!(
                "prepared CheckPlan pkg={} crate={} clippy={} ws={} keys={} bytes={}",
                plan.package_name,
                plan.crate_name,
                plan.is_clippy,
                canon_work.display(),
                usize::from(write_local),
                encoded.len()
            ),
        );
        if write_local {
            write.keys.push(local_key);
        }
        write.deletes = deletes;
        write.encoded = encoded;
    }
}

pub(crate) fn resolve_program_path(
    program: &OsStr,
    cwd: &Path,
    env_map: &BTreeMap<OsString, OsString>,
) -> PathBuf {
    let path = Path::new(program);
    let found = if path.components().count() > 1 {
        cwd.join(path)
    } else {
        let dirs = crate::manifest::path_dirs(cwd, env_map);
        crate::manifest::which(program, &dirs).unwrap_or_else(|| path.to_owned())
    };
    // Multicall programs such as rustup dispatch on argv[0]. Resolve the
    // parent, but invoke the compiler under the name Cargo used.
    match (
        found.parent().and_then(|p| p.canonicalize().ok()),
        found.file_name(),
    ) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => found,
    }
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Default)]
pub(crate) struct BuildScriptMeta {
    stdout_digest: Option<Digest>,
    pub(crate) rustc_env_keys: HashSet<Vec<u8>>,
    pub(crate) emits_cfg_or_flags: bool,
    pub(crate) emits_warning: bool,
    pub(crate) rerun_if_changed: Vec<PathBuf>,
}

pub(crate) fn build_script_stdout(out: &Path) -> Option<Vec<u8>> {
    let parent = out.parent()?;
    let file = File::open(parent.join("run/stdout"))
        .or_else(|_| File::open(parent.join("output")))
        .ok()?;
    let mut buf = Vec::new();
    file.take((4 << 20) + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= 4 << 20).then_some(buf)
}

/// Inspect Cargo's build-script stdout file (`<target>/<out_dir>/../run/stdout`
/// in modern Cargo build-dir layout, or `<target>/<out_dir>/../output` in legacy
/// layout) to distinguish `cargo:rustc-env=` variables (injected by Cargo from
/// `build.rs`, never set in the caller's shell) from user shell `env!()` vars,
/// and to collect `rerun-if-changed` paths when `build.rs` emits `rustc-cfg`/
/// `rustc-flags` or generates `OUT_DIR` files read by `rustc`.
pub(crate) fn parse_build_script_output(target_dir: &Path, out_dir_rel: &Path) -> BuildScriptMeta {
    let mut meta = BuildScriptMeta::default();
    let Some(buf) = build_script_stdout(&target_dir.join(out_dir_rel)) else {
        return meta;
    };
    meta.stdout_digest = Some(*blake3::hash(&buf).as_bytes());
    for raw_line in buf.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Some(rest) = line
            .strip_prefix(b"cargo::")
            .or_else(|| line.strip_prefix(b"cargo:"))
        else {
            continue;
        };
        if let Some(env_kv) = rest.strip_prefix(b"rustc-env=") {
            if let Some(eq) = env_kv.iter().position(|&b| b == b'=')
                && eq > 0
            {
                meta.rustc_env_keys.insert(env_kv[..eq].to_vec());
            }
        } else if rest.starts_with(b"warning=") {
            meta.emits_warning = true;
        } else if rest.starts_with(b"rustc-cfg=") || rest.starts_with(b"rustc-flags=") {
            meta.emits_cfg_or_flags = true;
        } else if let Some(path_bytes) = rest.strip_prefix(b"rerun-if-changed=")
            && !path_bytes.is_empty()
        {
            meta.rerun_if_changed
                .push(PathBuf::from(OsStr::from_bytes(path_bytes)));
        }
    }
    meta
}

pub(crate) type WatchedEnv = Vec<(Vec<u8>, Option<Vec<u8>>)>;

fn guarded_file(digest: Digest, mode: u16, links: u64) -> Digest {
    let mut hash = blake3::Hasher::new();
    hash.update(&digest);
    hash.update(&mode.to_le_bytes());
    hash.update(&links.to_le_bytes());
    *hash.finalize().as_bytes()
}

/// A direct compiler can expand a macro which reads a new file without
/// ever mentioning it in dep-info. Carry its observations with the result,
/// independently of the Cargo plan and of the source coverage list.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CompilerInputs {
    files: Vec<GuardFile>,
    target: Vec<GuardFile>,
    location: Option<Digest>,
    #[serde(default)]
    loader_probe: Option<PathBuf>,
    /// The variables its source asked for, by the compiler's own list, and
    /// what the caller gave for each.
    #[serde(default)]
    asked: Vec<(Vec<u8>, Option<Digest>)>,
}

/// An edit can make the compiler open a transitive dependency for the
/// first time. A registry re-export can also lead it back to the target
/// directory even after we rebuilt the local library in the overlay.
pub(crate) fn unverified_local_read(
    has_opaque_dependency: bool,
    report: Option<&Report>,
    target: &Path,
    mut accepts: impl FnMut(&Path, &str, &str) -> bool,
) -> Option<String> {
    if !has_opaque_dependency {
        return None;
    }
    let Some(report) = report.filter(|r| r.incomplete.is_none()) else {
        return Some("local path dependency".to_owned());
    };
    for (path, access) in &report.paths {
        if access.read
            && access.kind == crate::observe::Kind::File
            && let Ok(rel) = path.strip_prefix(target)
            && let Some((stem, name)) = artifact_crate_name(rel)
            && !accepts(rel, stem, name)
        {
            return Some(name.to_owned());
        }
    }
    None
}

impl CompilerInputs {
    pub(crate) fn relocatable(&self) -> bool {
        self.location.is_none()
    }

    pub(crate) fn collect(
        report: Report,
        profile_search: Option<&Path>,
        plan_guards: &[GuardFile],
        work: &Path,
        target: &Path,
        stamps: &crate::stamps::StampCache,
    ) -> Option<Self> {
        // The next check of the same sources compiles them again then.
        let not_kept = |why: &str, path: &Path| {
            crate::command::log(
                "direct-input",
                format_args!("not kept for the next check: {why} {}", path.display()),
            );
            None
        };
        if report.incomplete.is_some()
            || report.network
            || !report.sockets.is_empty()
            || !report.bound_sockets.is_empty()
            || report.survivors
            || report.paths.is_empty()
            || report.paths.len() > 32768
        {
            return not_kept("the compiler was not seen completely", Path::new(""));
        }
        let mut inputs = Self::default();
        if let Some(rel) = profile_search
            && report.driver_search_only(&target.join(rel))
        {
            inputs.loader_probe = Some(rel.to_path_buf());
        }
        let mut bytes = 0usize;
        // The plan guards are already verified and hashed into the
        // fingerprint. Keep only additional observations in the sidecar.
        let known: HashSet<_> = plan_guards.iter().collect();
        let env = [
            "HOME",
            "LD_LIBRARY_PATH",
            "RUSTUP_HOME",
            "CARGO_HOME",
            "PATH",
        ]
        .into_iter()
        .filter_map(|k| env::var_os(k).map(|v| (OsString::from(k), v)))
        .collect();
        let surroundings = roots::Surroundings::of(work, &env);
        for (path, a) in report.paths {
            bytes += path.as_os_str().len();
            if bytes > 4 << 20 || !path.is_absolute() || a.appeared {
                return not_kept("too many names, or a file came meanwhile:", &path);
            }
            // Linker scratch files created and removed in the same
            // invocation are still checked for absence.
            if (a.written || a.removed) && (a.kind != Kind::Absent || !a.created || !a.removed) {
                return not_kept("the compiler wrote", &path);
            }
            // realpath probes each parent on its way to the file.
            // Neither an ordinary directory containing the workspace
            // nor one containing the target is an input.
            if a.kind == Kind::Dir
                && a.listing.is_none()
                && a.link.is_none()
                && (work.starts_with(&path)
                    || target.starts_with(&path)
                    || roots::own_jato_paths().iter().any(|p| p.starts_with(&path)))
            {
                continue;
            }
            let (files, name) = if let Ok(rel) = path.strip_prefix(target) {
                (&mut inputs.target, rel)
            } else if let Ok(rel) = path.strip_prefix(work) {
                (&mut inputs.files, rel)
            } else {
                if surroundings.beside(&path)
                    && !surroundings.kept(&path)
                    && !surroundings.named(&path)
                    && !(a.kind == Kind::Dir
                        && a.link_only
                        && a.link.is_none()
                        && surroundings.leads_to_named(&path))
                {
                    inputs.location = Some(crate::overlay::location(work, target));
                }
                (&mut inputs.files, path.as_path())
            };
            let (check, digest) = match a.kind {
                Kind::Absent => (GuardCheck::Observed, None),
                Kind::Failed(cause) => GuardFile::lookup_failure(cause),
                Kind::Dir => {
                    GuardFile::directory(a.listing.map(crate::observe::listing_digest), a.mode)
                }
                Kind::File => {
                    let Some(raw) = a
                        .stamp
                        .and_then(|stamp| digest_stamped_file(&path, stamp, stamps))
                    else {
                        return not_kept("another file by now:", &path);
                    };
                    let check = if a.executed {
                        GuardCheck::Program
                    } else {
                        GuardCheck::ObservedFile
                    };
                    (check, Some(guarded_file(raw, a.mode, a.links)))
                }
                Kind::Other => return not_kept("neither a file nor a directory:", &path),
            };
            files.push(GuardFile::observation(
                name,
                check,
                digest,
                a.link.as_ref().map(|p| p.as_os_str().as_bytes()),
            ));
        }
        if !inputs.holds(work, target, stamps, None) {
            return not_kept("changed meanwhile", Path::new(""));
        }
        inputs.files.retain(|g| !known.contains(g));
        Some(inputs)
    }

    pub(crate) fn holds(
        &self,
        work: &Path,
        target: &Path,
        stamps: &crate::stamps::StampCache,
        editor: Option<&BTreeMap<PathBuf, String>>,
    ) -> bool {
        self.holds_with_sources(
            work,
            target,
            stamps,
            editor,
            &FingerprintedSources::default(),
        )
    }

    pub(crate) fn holds_with_sources(
        &self,
        work: &Path,
        target: &Path,
        stamps: &crate::stamps::StampCache,
        editor: Option<&BTreeMap<PathBuf, String>>,
        sources: &FingerprintedSources<'_>,
    ) -> bool {
        if self
            .location
            .is_some_and(|d| d != crate::overlay::location(work, target))
        {
            return false;
        }
        for (name, value) in &self.asked {
            if crate::overlay::asked_env(name) != *value {
                crate::command::log(
                    "direct-input",
                    format_args!("changed variable {}", String::from_utf8_lossy(name)),
                );
                return false;
            }
        }
        for (guards, base, known) in [
            (&self.files, work, Some(sources)),
            (&self.target, target, None),
        ] {
            for g in guards {
                let path = base.join(&g.rel_path);
                if base == target
                    && g.check == GuardCheck::Directory
                    && self.loader_probe.as_ref() == Some(&g.rel_path)
                    && editor.is_none_or(|bufs| !bufs.contains_key(&path))
                    && matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
                {
                    continue;
                }
                if editor.is_some_and(|bufs| bufs.contains_key(&path))
                    || !known.and_then(|s| s.matches_guard(g)).unwrap_or_else(|| {
                        g.current(&path, stamps)
                            .is_ok_and(|digest| digest == g.digest)
                    })
                {
                    crate::command::log(
                        "direct-input",
                        format_args!("changed {:?} {}", g.check, path.display()),
                    );
                    return false;
                }
            }
        }
        true
    }
}

/// Structural guards retain the names the compiler enumerated, including
/// the empty set, and probes whose success would change macro expansion.
impl GuardFile {
    fn matches_live(&self, actual: io::Result<Option<Digest>>, relocated: bool) -> bool {
        let Ok(cur) = actual else {
            return false;
        };
        // A fresh sibling worktree can lack a gitignored Cargo.lock.
        cur == self.digest
            || (relocated
                && self.check == GuardCheck::Contents
                && self.rel_path == Path::new("Cargo.lock")
                && self.digest.is_some()
                && cur.is_none())
    }

    // A macro can inspect a name with symlink_metadata before following
    // it. Distinguish a link to unchanged bytes, and even a dangling link,
    // from an ordinary file or a missing name.
    pub(crate) fn observation(
        path: &Path,
        check: GuardCheck,
        digest: Option<Digest>,
        link: Option<&[u8]>,
    ) -> Self {
        Self {
            rel_path: path.to_owned(),
            check,
            digest: Self::with_link(digest, link),
        }
    }

    pub(crate) fn lookup_failure(
        cause: crate::observe::LookupError,
    ) -> (GuardCheck, Option<Digest>) {
        let digest = blake3::derive_key("jato observed lookup failure v1", &[cause as u8]);
        (GuardCheck::Observed, Some(digest))
    }

    pub(crate) fn directory(names: Option<Digest>, mode: u16) -> (GuardCheck, Option<Digest>) {
        let check = if names.is_some() {
            GuardCheck::Observed
        } else {
            GuardCheck::Directory
        };
        (
            check,
            Some(guarded_file(names.unwrap_or_default(), mode, 0)),
        )
    }

    /// What a search path finds for a name. A program in the workspace is
    /// known by its place there.
    fn found(name: &OsStr, dirs: &[PathBuf], work: &Path) -> Self {
        let place = crate::manifest::which(name, dirs).map(|path| {
            let mut h = blake3::Hasher::new_derive_key("jato diagnostic program found v1");
            let (own, path) = match path.strip_prefix(work) {
                Ok(rel) => (true, rel),
                Err(_) => (false, path.as_path()),
            };
            h.update(&[u8::from(own)]);
            crate::command::field(&mut h, path.as_os_str().as_bytes());
            *h.finalize().as_bytes()
        });
        Self {
            check: GuardCheck::Found,
            rel_path: name.into(),
            digest: place,
        }
    }

    fn with_link(digest: Option<Digest>, link: Option<&[u8]>) -> Option<Digest> {
        let Some(link) = link else {
            return digest;
        };
        let mut h = blake3::Hasher::new_derive_key("jato direct observed symlink v1");
        crate::command::field(&mut h, link);
        if let Some(digest) = digest {
            h.update(&digest);
        }
        Some(*h.finalize().as_bytes())
    }

    pub(crate) fn current(
        &self,
        path: &Path,
        stamps: &crate::stamps::StampCache,
    ) -> io::Result<Option<Digest>> {
        self.current_and_source(path, stamps, None)
    }

    fn current_and_source(
        &self,
        path: &Path,
        stamps: &crate::stamps::StampCache,
        source: Option<&mut Option<Digest>>,
    ) -> io::Result<Option<Digest>> {
        let meta = match self.check {
            GuardCheck::Found => {
                let (Some(work), Some(search)) = (path.parent(), env::var_os("PATH")) else {
                    return Err(io::Error::other("no search path"));
                };
                let dirs = crate::command::search_dirs(&search)
                    .ok_or_else(|| io::Error::other("search path with a relative directory"))?;
                return Ok(Self::found(self.rel_path.as_os_str(), &dirs, work).digest);
            }
            GuardCheck::Link => {
                return fs::read_link(path)
                    .map(|p| Some(*blake3::hash(p.as_os_str().as_bytes()).as_bytes()));
            }
            GuardCheck::Contents => fs::metadata(path),
            _ => fs::symlink_metadata(path),
        };
        if meta.as_ref().is_ok_and(|m| m.is_symlink()) {
            let link = fs::read_link(path)?;
            let digest = self.referent(path, fs::metadata(path), stamps)?;
            return Ok(Self::with_link(digest, Some(link.as_os_str().as_bytes())));
        }
        // Attribute guards on ordinary source files already obtained
        // the exact stamp a second metadata call would provide. Keep
        // only cached bytes here. A cache miss still needs the usual
        // race-checked read, if this plan survives the other guards.
        if let Some(slot) = source
            && let Ok(file) = &meta
            && file.is_file()
            && let Some(digest) = stamps.get(&Stamp::of(file))
        {
            *slot = Some(digest);
        }
        self.referent(path, meta, stamps)
    }

    fn referent(
        &self,
        path: &Path,
        meta: io::Result<fs::Metadata>,
        stamps: &crate::stamps::StampCache,
    ) -> io::Result<Option<Digest>> {
        match self.check {
            GuardCheck::Attributes => {
                let meta = meta?;
                return Ok(meta.is_file().then(|| {
                    guarded_file(
                        [0; 32],
                        crate::observe::file_mode(&meta),
                        std::os::unix::fs::MetadataExt::nlink(&meta),
                    )
                }));
            }
            GuardCheck::Probed => {
                let meta = match meta {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => return Err(err),
                };
                return Ok(meta.is_file().then(|| {
                    let mut size = [0u8; 32];
                    size[..8].copy_from_slice(&meta.len().to_le_bytes());
                    guarded_file(
                        size,
                        crate::observe::file_mode(&meta),
                        std::os::unix::fs::MetadataExt::nlink(&meta),
                    )
                }));
            }
            GuardCheck::LinkProbed => {
                let meta = match meta {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => return Err(err),
                };
                return Ok(meta.is_file().then_some([0; 32]));
            }
            GuardCheck::Directory => {
                let meta = meta?;
                return Ok(if meta.is_dir() {
                    Self::directory(None, crate::observe::file_mode(&meta)).1
                } else {
                    None
                });
            }
            GuardCheck::Link | GuardCheck::Found => unreachable!(),
            GuardCheck::Script => return Err(io::Error::other("script needs its compiler plan")),
            GuardCheck::Program if !crate::manifest::executable(path) => {
                return Err(io::Error::other("program is not executable"));
            }
            GuardCheck::Update if !crate::manifest::updatable(path) => {
                return Err(io::Error::other("cannot open script input for update"));
            }
            GuardCheck::Contents
            | GuardCheck::Update
            | GuardCheck::Observed
            | GuardCheck::Program
            | GuardCheck::ObservedFile => (),
        }
        match meta {
            Ok(meta) if meta.is_dir() => {
                let names = crate::manifest::list(path, &[])?;
                Ok(Self::directory(Some(names), crate::observe::file_mode(&meta)).1)
            }
            Ok(meta) if meta.is_file() => {
                let stamp = Stamp::of(&meta);
                let digest = match try_digest_stamped_file(path, stamp, stamps) {
                    // As in Store::digest_seen, an observed script can
                    // stat a file while searching for a library without
                    // having permission to read it. Never cache this as a
                    // byte digest or accept it for programs or sources.
                    Err(e)
                        if self.check == GuardCheck::ObservedFile
                            && e.kind() == io::ErrorKind::PermissionDenied
                            && Stamp::of(&fs::metadata(path)?) == stamp =>
                    {
                        crate::cas::unreadable_digest(stamp)
                    }
                    other => other?,
                };
                Ok(Some(
                    if matches!(
                        self.check,
                        GuardCheck::Program | GuardCheck::ObservedFile | GuardCheck::Update
                    ) {
                        guarded_file(
                            digest,
                            crate::observe::file_mode(&meta),
                            std::os::unix::fs::MetadataExt::nlink(&meta),
                        )
                    } else {
                        digest
                    },
                ))
            }
            Err(err) => match Kind::lookup_error(&err) {
                Some(Kind::Absent) => Ok(None),
                Some(Kind::Failed(cause)) if self.check == GuardCheck::Observed => {
                    Ok(Self::lookup_failure(cause).1)
                }
                _ => Err(err),
            },
            _ => Err(io::Error::other("unreadable plan input")),
        }
    }
}

/// Both plans for a linked compilation can use the same filesystem
/// observations. Each still loads its own script binding and compares
/// every expected digest. Keep the scope to one unit and one root.
pub(crate) struct UnitGuards<'a> {
    work: &'a Path,
    shared: SharedGuards<'a>,
}

impl<'a> UnitGuards<'a> {
    pub(crate) fn new(job: &'a Job) -> Option<Self> {
        if !job.facts.emits_link || job.record_check_plan.is_none() {
            return None;
        }
        Some(Self {
            work: job.roots.work.as_ref()?.resolved(),
            shared: SharedGuards::default(),
        })
    }
}

/// Say what a search path finds for the names that were looked for along
/// it, and no longer what each of its directories lacks: a shell and a job
/// have different ones and find the same programs. `recorded` is the path
/// the guards were observed along. False if this one finds another program
/// for one of the names.
fn go_by_finds(
    guards: &mut Vec<GuardFile>,
    mut names: BTreeSet<OsString>,
    recorded: &[PathBuf],
    here: &[PathBuf],
    work: &Path,
) -> bool {
    let along = |guard: &GuardFile| {
        let path = &guard.rel_path;
        let dir = path.parent()?;
        (path.is_absolute() && recorded.iter().any(|d| d == dir))
            .then(|| path.file_name().map(OsStr::to_owned))
            .flatten()
    };
    names.extend(guards.iter().filter_map(along));
    if recorded != here
        && names.iter().any(|name| {
            crate::manifest::which(name, recorded) != crate::manifest::which(name, here)
        })
    {
        return false;
    }
    guards.retain(|guard| {
        guard.check != GuardCheck::Observed || guard.digest.is_some() || along(guard).is_none()
    });
    guards.extend(names.iter().map(|name| GuardFile::found(name, here, work)));
    guards.sort_by(|a, b| (&a.rel_path, a.check as u8).cmp(&(&b.rel_path, b.check as u8)));
    true
}

/// A file already present in the target can be an input to the script
/// or to its compiler. A unit's own outputs, directories and Cargo's
/// note of when it started the script do not supply such an input.
pub(crate) fn unguarded_target_read(record: &Manifest, input: &crate::manifest::Input) -> bool {
    input.root == roots::TARGET
        && matches!(
            input.state,
            State::File(..) | State::Update(..) | State::Replaced
        )
        && crate::command::script_transcript(&input.path) != Some("script_timestamp")
        && !record
            .outputs
            .iter()
            .any(|o| o.root == roots::TARGET && o.path == input.path)
}

// A direct plan never runs the build script. Carry what the observed script
// actually read into its structural guards, even when it emitted only env
// directives or the watched directory was empty. A missing observation
// leaves the package to Cargo.
#[allow(clippy::too_many_arguments)]
pub(crate) fn observed_plan_guards(
    files: &mut Vec<GuardFile>,
    work: &Path,
    out: Option<(&Path, &Path)>,
    meta: &BuildScriptMeta,
    unit: &Manifest,
    store: &Store,
    guards: Option<&mut UnitGuards<'_>>,
    along: Option<&[PathBuf]>,
) -> Result<WatchedEnv, &'static str> {
    let mut shared = guards.filter(|g| g.work.as_os_str() == work.as_os_str());
    let binding = match out {
        Some((out, package)) => {
            let (script, program) = crate::scripts_cache::plan_inputs(
                work,
                out,
                &meta.stdout_digest.ok_or("script_output")?,
                store,
            )
            .ok_or("script_inputs")?;
            Some((script, package, program))
        }
        None => None,
    };
    let script = binding.as_ref().map(|(record, _, _)| record);
    for (record, is_script) in std::iter::once((unit, false)).chain(script.map(|s| (s, true))) {
        for input in &record.inputs {
            // The overlay can relocate target files. A direct plan cannot
            // certify the execution of a helper from the original target.
            let program = matches!(input.state, State::Program(..));
            if program && input.root == roots::TARGET {
                return Err("target_program");
            }
            // A dependency can read an absolute include or a procedural
            // macro fixture outside the checkout. The recorded unit's
            // workspace sources alone cannot prove it fresh.
            if input.root == roots::TARGET {
                if is_script && unguarded_target_read(record, input) {
                    return Err("script_target_input");
                }
                continue;
            }
            if input.path.components().any(|c| c.as_os_str() == ".git")
                && (!matches!(
                    input.state,
                    State::Absent | State::RequiresAbsence | State::Dir(None, _)
                ) || input.link.is_some())
            {
                return Err("git_input");
            }
            // A compiler's absolute link check can name the very
            // source it opened relative to this workspace. Keep the
            // absolute guard on type, mode, link count and link text,
            // but let the verified source drive the edit. No such
            // relaxation for scripts, other checkouts or target files.
            let same_source = || {
                input.root == roots::ORIGINAL
                    && input.link.is_none()
                    && input.path.strip_prefix(work).is_ok_and(|rel| {
                        !rel.components()
                            .any(|c| c == std::path::Component::ParentDir)
                            && record
                                .inputs
                                .binary_search_by(|item| {
                                    (item.root, item.path.as_path()).cmp(&(roots::WORK, rel))
                                })
                                .is_ok_and(|n| {
                                    record.inputs[n].state == input.state
                                        && record.inputs[n].link.is_none()
                                })
                    })
            };
            let (check, digest) = match input.state {
                State::Absent | State::RequiresAbsence => (GuardCheck::Observed, None),
                State::Failed(cause) => GuardFile::lookup_failure(cause),
                State::Dir(names, dir) => GuardFile::directory(names, dir.mode),
                State::Program(hash, mode, links) => {
                    (GuardCheck::Program, Some(guarded_file(hash, mode, links)))
                }
                State::Update(hash, mode, links) => {
                    (GuardCheck::Update, Some(guarded_file(hash, mode, links)))
                }
                State::File(hash, mode, links)
                    if is_script
                        || input.root == roots::ABSOLUTE
                        || input.root == roots::ORIGINAL && !same_source() =>
                {
                    (
                        GuardCheck::ObservedFile,
                        Some(guarded_file(hash, mode, links)),
                    )
                }
                // A macro may inspect a fixture's metadata. Source edits
                // alone must still be able to use this plan.
                State::File(_, mode, links) => (
                    GuardCheck::Attributes,
                    Some(guarded_file([0; 32], mode, links)),
                ),
                State::Probed(Some(file)) => {
                    let mut size = [0u8; 32];
                    size[..8].copy_from_slice(&file.size.to_le_bytes());
                    (
                        GuardCheck::Probed,
                        Some(guarded_file(size, file.mode, file.links)),
                    )
                }
                State::Probed(None) => (GuardCheck::LinkProbed, Some([0; 32])),
                _ => continue,
            };
            let guard = GuardFile::observation(&input.path, check, digest, input.link.as_deref());
            let current = match shared.as_deref_mut() {
                Some(g) => g.shared.current_named(
                    &guard,
                    work,
                    store.stamps(),
                    guard.rel_path.as_os_str(),
                    None,
                ),
                None => guard.current(&work.join(&input.path), store.stamps()),
            };
            if current.map_err(|_| "guard_unreadable")? != guard.digest {
                return Err("guard_changed");
            }
            files.push(guard);
        }
    }
    if let Some(dirs) = along {
        let mut names = BTreeSet::new();
        for (name, place) in std::iter::once(unit)
            .chain(script)
            .flat_map(|record| &record.which)
        {
            let name = OsStr::from_bytes(name);
            let found = crate::manifest::which(name, dirs);
            let same = match place {
                None => found.is_none(),
                Some((roots::WORK, rel)) => found.as_deref() == Some(work.join(rel).as_path()),
                Some((roots::TARGET, _)) => false,
                Some((_, path)) => found.as_deref() == Some(path.as_path()),
            };
            if !same {
                return Err("program_moved");
            }
            names.insert(name.to_owned());
        }
        go_by_finds(files, names, dirs, dirs, work);
    }
    files.sort_by(|a, b| (&a.rel_path, a.check as u8).cmp(&(&b.rel_path, b.check as u8)));
    files.dedup_by(|a, b| a.rel_path == b.rel_path && a.check == b.check && a.digest == b.digest);
    // Check the named files first so that an edit to build.rs still
    // names that file. The script compiler may still be recording.
    // Follow the reference on use, after the recorders have joined.
    if let Some((mut script, package, program)) = binding {
        files.push(GuardFile {
            check: GuardCheck::Script,
            rel_path: package.to_owned(),
            digest: Some(program),
        });
        script
            .env
            .retain(|(k, _)| k != crate::manifest::LIBRARY_PATH);
        return Ok(script.env);
    }
    Ok(Vec::new())
}

/// Normalize a `rustc` path from `--error-format=json` or `.d` depfiles,
/// resolving `--remap-path-prefix=<WORK>=/proc/self/cwd` back to `workspace_root`
/// instead of letting `/proc/self/cwd` follow `jato`'s own working directory.
pub(crate) fn resolve_rustc_path(raw: &Path, workspace_root: &Path) -> PathBuf {
    let joined = join_rustc_path(raw, workspace_root);
    fs::canonicalize(&joined).unwrap_or(joined)
}

fn join_rustc_path(raw: &Path, workspace_root: &Path) -> PathBuf {
    if let Ok(rel) = raw.strip_prefix("/proc/self/cwd") {
        workspace_root.join(rel)
    } else if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        workspace_root.join(raw)
    }
}

/// Cargo uses the standard cache directory signature. A Rust module
/// can itself be named target or contain an unrelated file of this name.
fn is_cache_directory(dir: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
    let tag = dir.join("CACHEDIR.TAG");
    let mut prefix = [0; SIGNATURE.len()];
    fs::symlink_metadata(&tag).is_ok_and(|m| m.is_file())
        && fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(tag)
            .and_then(|mut f| f.read_exact(&mut prefix))
            .is_ok()
        && prefix == SIGNATURE
}

fn is_inside_cargo_target_dir(
    path: &Path,
    workspace_root: &Path,
    cache: &mut HashMap<PathBuf, bool>,
) -> bool {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == workspace_root || !dir.starts_with(workspace_root) {
            break;
        }
        if let Some(&cached) = cache.get(dir) {
            if cached {
                return true;
            }
        } else {
            let is_target = is_cache_directory(dir);
            cache.insert(dir.to_path_buf(), is_target);
            if is_target {
                return true;
            }
        }
        cur = dir.parent();
    }
    false
}

// ---- recording CheckPlan from observed workspace unit compilation ----------

/// A restored profile may share its workspace slot with another profile.
/// Check sources before copying a plan or letting it displace a contender.
/// When a lone plan is already present, the normal checks at diagnostic
/// time suffice. This comparison never authorizes running a plan.
fn restored_plans_to_adopt<'a>(
    store: &Store,
    work: &Path,
    git_dir: &Path,
    location: PlanLocation,
    now: u64,
    restored_rmetas: impl IntoIterator<Item = (&'a PathBuf, &'a Digest)>,
    mut eligible: impl FnMut(&CheckPlan) -> bool,
) -> Vec<([u8; 50], CheckPlan)> {
    let mut best: HashMap<[u8; 50], (CheckPlan, bool)> = HashMap::new();
    // O(1) point lookup per restored `.rmeta` via `SCOPE_REPO_BY_RMETA` —
    // replaces the multi-second full `SCOPE_REPO` scan and never loses plans to
    // variant-cap eviction.
    for (rmeta_rel, expected_rmeta) in restored_rmetas {
        for is_clippy in [false, true] {
            let rk = artifact_key(git_dir, is_clippy, expected_rmeta, rmeta_rel);
            let Some(blob) = store.get_check_plan(&rk) else {
                continue;
            };
            let Some(plan) = CheckPlan::decode_for_rmeta(&blob, is_clippy, *expected_rmeta) else {
                continue;
            };
            if now.saturating_sub(plan.recorded_at_secs) > PLAN_MAX_AGE_SECS {
                continue;
            }
            if plan.artifact_path() != *rmeta_rel {
                continue;
            }
            if plan.target_alias != location.for_unit(plan.out_dir_rel.is_some()) {
                continue;
            }
            let key = plan_ws_key_v2(work, is_clippy, &plan.plan_key_hash());
            let prior = best.get(&key);
            if let Some((prev, present)) = prior
                && prev.plan_rank() >= plan.plan_rank()
                && (!*present || eligible(prev))
            {
                continue;
            }
            let present = store.has_check_plan(&key, &blob);
            if (prior.is_some() || !present) && !eligible(&plan) {
                continue;
            }
            best.insert(key, (plan, present));
        }
    }
    best.into_iter()
        .filter_map(|(key, (plan, present))| (!present).then_some((key, plan)))
        .collect()
}

/// After a `Scope::Build` whole-build restore (full `build_hit`, `build_near`,
/// `continue_from_cached`, or `seed_from`) places or keeps `.rmeta` files in
/// `TARGET` without running `rustc`, adopt the matching `SCOPE_REPO`
/// `CheckPlan`s whose `produced_rmeta_digest` and sources match this worktree
/// verbatim into `SCOPE_WORKSPACE` (keeping the original `captured_target_dir`,
/// `captured_inc_mark`, and `state_recipe` so `jato diag` can seed incremental
/// query tables warm and stale pre-merge `SCOPE_WORKSPACE` plans never shadow
/// restored artifacts).
pub fn adopt_plans_after_whole_build_restore(
    job: &Job,
    store: &Store,
    manifest: &Manifest,
    leave: Option<&[bool]>,
) {
    let (Some(work), Some(_)) = (job.roots.path(roots::WORK), job.roots.path(roots::TARGET)) else {
        return;
    };
    let canon_work = fs::canonicalize(work).unwrap_or_else(|_| work.to_path_buf());
    let Some(git_dir) = crate::ra::git_common_dir(&canon_work) else {
        return;
    };
    let mut restored_rmetas: HashMap<PathBuf, Digest> = HashMap::new();
    for (idx, out) in manifest.outputs.iter().enumerate() {
        if leave.is_some_and(|l| l.get(idx).copied().unwrap_or(false)) {
            continue;
        }
        if out.root == roots::TARGET
            && out.path.extension() == Some(OsStr::new("rmeta"))
            && out.encoding == crate::manifest::Encoding::Raw
        {
            restored_rmetas.insert(out.path.clone(), out.digest);
        }
    }
    if restored_rmetas.is_empty() {
        return;
    }
    ensure_plans_migrated(store, &canon_work, Some(&git_dir));
    let now = now_secs();
    let stamps = store.stamps();
    let empty_bufs = BTreeMap::new();
    let mut shared = SharedGuards::on_disk();
    let best = restored_plans_to_adopt(
        store,
        &canon_work,
        &git_dir,
        PlanLocation::new(&canon_work, job.roots.target.as_ref()),
        now,
        &restored_rmetas,
        |plan| {
            canon_work.join(&plan.crate_root).is_file()
                && canon_work.join(&plan.package_manifest).is_file()
                && plan_guard_failure(plan, &canon_work, store, true, &mut shared).is_none()
                && !plan_sources_changed_cached(
                    plan,
                    &canon_work,
                    stamps,
                    &empty_bufs,
                    &mut shared.sources,
                )
        },
    );
    let mut encoded_pairs = Vec::new();
    for (ws_key, mut plan) in best {
        if let Some(existing) = store
            .get_check_plan(&ws_key)
            .and_then(|b| CheckPlan::decode_indexed(&b, &ws_key, &canon_work))
            && existing.produced_rmeta_digest == plan.produced_rmeta_digest
            && existing.produced_rlib_digest == plan.produced_rlib_digest
            && existing.is_metadata_only == plan.is_metadata_only
            && existing.target_deps.len() >= plan.target_deps.len()
            && (existing.captured_inc_mark.is_some() || plan.captured_inc_mark.is_none())
            && now.saturating_sub(existing.recorded_at_secs) <= PLAN_MAX_AGE_SECS
            && existing.target_alias == plan.target_alias
            && existing.marker == plan.marker
            && existing.supports_primary() == plan.supports_primary()
            && plan_guard_failure(&existing, &canon_work, store, false, &mut shared).is_none()
            && !plan_sources_changed_cached(
                &existing,
                &canon_work,
                stamps,
                &empty_bufs,
                &mut shared.sources,
            )
        {
            continue;
        }
        plan.recorded_at_secs = now;
        if let Ok(encoded) = plan.encode() {
            encoded_pairs.push((ws_key, encoded));
        }
    }
    if !encoded_pairs.is_empty() {
        let refs: Vec<(&[u8], &[u8])> = encoded_pairs
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        store.put_check_plans(&refs);
    }
}

/// A diagnostic plan and a test plan for one compiler can read the
/// same target files. Sort once, but keep all reads until each plan
/// applies its filters. Nothing here survives the unit or enters the index.
pub(crate) struct UnitInputs<'a> {
    roots: &'a Roots,
    pub manifest: &'a Manifest,
    pub report: Option<&'a Report>,
    files: std::cell::OnceCell<(PathBuf, Vec<TargetRead<'a>>)>,
}

pub(crate) struct TargetRead<'a> {
    pub path: &'a Path,
    pub digest: Digest,
    pub size: u64,
    pub mode: u32,
    stamped: bool,
}

impl<'a> UnitInputs<'a> {
    pub fn new(roots: &'a Roots, manifest: &'a Manifest, report: Option<&'a Report>) -> Self {
        Self {
            roots,
            manifest,
            report,
            files: std::cell::OnceCell::new(),
        }
    }

    pub fn target_files(&self, target: &Path, store: &Store) -> Option<&[TargetRead<'a>]> {
        let (root, files) = self
            .files
            .get_or_init(|| (target.to_owned(), self.collect(target, store.stamps())));
        (root == target).then_some(files.as_slice())
    }

    fn collect(&self, target: &Path, stamps: &crate::stamps::StampCache) -> Vec<TargetRead<'a>> {
        let mut files = Vec::new();
        let mut record = |path: &Path, rel: &'a Path, stamp: Option<Stamp>| {
            if rel
                .components()
                .any(|c| c.as_os_str() == OsStr::new("incremental"))
            {
                return;
            }
            let Ok(meta) = fs::symlink_metadata(path) else {
                return;
            };
            if !meta.is_file() {
                return;
            }
            // The compilers need literal bytes, even if the manifest
            // compares this file with relocated paths or as an archive.
            let digest = stamp.and_then(|s| stamps.get(&s)).or_else(|| {
                let live = Stamp::of(&meta);
                if stamp.is_some_and(|s| !s.same_contents(&live)) {
                    return None;
                }
                digest_stamped_file(path, live, stamps)
            });
            if let Some(digest) = digest {
                files.push(TargetRead {
                    path: rel,
                    digest,
                    size: meta.len(),
                    mode: meta.mode() & 0o777,
                    stamped: self.report.is_none() || stamp.is_some(),
                });
            }
        };
        if let Some(report) = self.report {
            for (path, access) in &report.paths {
                if access.read
                    && let (roots::TARGET, rel) = self.roots.split(path)
                {
                    record(path, rel, access.stamp);
                }
            }
        } else {
            for input in &self.manifest.inputs {
                if input.root == roots::TARGET && matches!(input.state, State::File(..)) {
                    record(&target.join(&input.path), &input.path, None);
                }
            }
        }
        // A stable sort after reversal puts the last observed value
        // first for each path, as in the original path maps.
        files.reverse();
        files.sort_by_key(|file| file.path);
        files
    }
}

/// Prepare this unit's plan without taking the writer. A hit has no
/// observation report and refreshes only missing or stale plans.
pub fn prepare_unit_plan(
    job: &Job,
    store: &Store,
    unit: &UnitInputs<'_>,
    recipe: &Digest,
    write: &mut crate::cas::PlanWrite,
    guards: Option<&mut UnitGuards<'_>>,
) {
    let (manifest, report) = (unit.manifest, unit.report);
    // Every compiler in one Cargo invocation inherits the same caller
    // settings. Read the configuration once when recording those plans.
    // Validation still takes a fresh snapshot on each load. Watch starts
    // a new Jato process for every command.
    static SEARCH: std::sync::OnceLock<SearchPaths> = std::sync::OnceLock::new();
    let Some(selection) = &job.record_check_plan else {
        return;
    };
    if job.scope != Scope::Unit
        || job.tool
        || !job.facts.compiles()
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
        crate::command::log("diag-rec", "skip: missing work/target/source");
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

    // Skip build scripts (`build.rs` executables).
    let crate_name = job.facts.name.clone();
    if crate_name == "build_script_build"
        || crate_name.starts_with("build_script_")
        || crate_root_rel.file_name() == Some(OsStr::new("build.rs"))
    {
        return;
    }

    let program = resolve_program_path(&job.request.program, &job.request.cwd, &job.request.env);
    let Some(rustc_stamp) = program_stamp(&program, store.stamps()) else {
        crate::command::log(
            "diag-rec",
            format_args!("skip: program_stamp failed for {}", program.display()),
        );
        return selection.skip(&crate_name, "compiler_stamp");
    };
    let is_clippy = crate::command::is_clippy_program(&program);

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

    // Parse & normalize args: strip flags controlled by `diag`, extract
    // crate_type, extra_filename, `--emit` kind, and `--extern` mappings.
    let mut cleaned_args: Vec<Vec<u8>> = Vec::with_capacity(job.request.args.len());
    let mut externs: Vec<PlanExtern> = Vec::new();
    let mut crate_types: Vec<String> = Vec::new();
    let mut extra_filename = String::new();
    let mut saw_emit = false;
    let mut emits_non_meta = false;
    let mut record_emit = |val: &str| {
        saw_emit = true;
        for item in val.split(',') {
            let kind = item.split_once('=').map_or(item, |(k, _)| k);
            if !matches!(kind, "dep-info" | "metadata") {
                emits_non_meta = true;
            }
        }
    };
    let raw_args = &job.request.args;
    let mut i = 0;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        let s = arg.to_str();
        if s == Some("--emit") {
            if let Some(val) = raw_args.get(i + 1).and_then(|v| v.to_str()) {
                record_emit(val);
            }
            i += 2;
            continue;
        }
        if let Some(val) = s.and_then(|a| a.strip_prefix("--emit=")) {
            record_emit(val);
            i += 1;
            continue;
        }
        if let Some(mode) = crate::overlay::unused_extern_mode(raw_args, i) {
            cleaned_args.push(mode);
        }
        // Strip `--out-dir`, `-o`, `--error-format`, `--json`,
        // `--diagnostic-width`, `--color`, and `-C incremental=...`.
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

    let target_kind = if crate_types.iter().any(|t| t == "proc-macro") {
        "proc-macro"
    } else if job.facts.test_harness {
        "test"
    } else if crate_types.iter().any(|t| t == "bin") {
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

    let stamps = store.stamps();
    let canon_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let (produced_stem, produced_rmeta_name, profile_deps_rel, produced_rmeta_digest) =
        if target_kind == "proc-macro" {
            // A macro is loaded from its shared library. The direct
            // consumer must see those exact bytes even when a newer
            // capture of the same macro finished after its consumer.
            let mut libraries = manifest.outputs.iter().filter(|o| {
                o.root == roots::TARGET
                    && o.path.extension() == Some(OsStr::new("so"))
                    && o.encoding == crate::manifest::Encoding::Raw
            });
            let (Some(output), None) = (libraries.next(), libraries.next()) else {
                return selection.skip(&crate_name, "macro_output");
            };
            let path = &output.path;
            let (Some(stem), Some(file), Some(dir)) = (
                path.file_stem().and_then(OsStr::to_str),
                path.file_name().and_then(OsStr::to_str),
                path.parent(),
            ) else {
                return selection.skip(&crate_name, "macro_path");
            };
            (
                stem.to_owned(),
                file.to_owned(),
                dir.to_owned(),
                Some(output.digest),
            )
        } else {
            // Determine produced `.rmeta` filename and stem from observed outputs (or synthesize).
            let (produced_stem, produced_rmeta_name) = manifest
                .outputs
                .iter()
                .filter(|o| o.root == roots::TARGET)
                .find_map(|o| {
                    let ext = o.path.extension()?.to_str()?;
                    if matches!(ext, "rmeta" | "rlib") {
                        let stem = o.path.file_stem()?.to_str()?.to_owned();
                        let rmeta = format!("{stem}.rmeta");
                        Some((stem, rmeta))
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| {
                    let prefix = if target_kind == "lib" || target_kind == "proc-macro" {
                        "lib"
                    } else {
                        ""
                    };
                    let stem = format!("{prefix}{crate_name}{extra_filename}");
                    let rmeta = format!("{stem}.rmeta");
                    (stem, rmeta)
                });

            let profile_deps_rel = job
                .facts
                .hint
                .as_deref()
                .and_then(|h| {
                    let (r, rel) = job.roots.split(h);
                    (r == roots::TARGET).then(|| rel.to_path_buf())
                })
                .unwrap_or_else(|| PathBuf::from("debug/deps"));

            let produced_rmeta_digest = manifest
                .outputs
                .iter()
                .filter(|o| o.root == roots::TARGET)
                .find_map(|o| {
                    (o.path.extension() == Some(OsStr::new("rmeta"))
                        && o.encoding == crate::manifest::Encoding::Raw)
                        .then_some(o.digest)
                });
            (
                produced_stem,
                produced_rmeta_name,
                profile_deps_rel,
                produced_rmeta_digest,
            )
        };

    // Take both digests from the same observed output set. Another
    // command could already have replaced the archive in the target.
    let produced_rlib_digest = produced_rmeta_digest.and_then(|metadata| {
        let archive = manifest.outputs.iter().find(|o| {
            o.root == roots::TARGET
                && o.encoding == crate::manifest::Encoding::Raw
                && o.path.extension() == Some(OsStr::new("rlib"))
                && o.path.file_stem() == Some(OsStr::new(&produced_stem))
        })?;
        let sibling = archive.path.with_extension("rmeta");
        manifest
            .outputs
            .iter()
            .any(|o| {
                o.root == roots::TARGET
                    && o.path == sibling
                    && o.encoding == crate::manifest::Encoding::Raw
                    && o.digest == metadata
            })
            .then_some(archive.digest)
    });

    let cwd_rel = fs::canonicalize(&job.request.cwd)
        .unwrap_or_else(|_| job.request.cwd.clone())
        .strip_prefix(&canon_work)
        .unwrap_or(Path::new(""))
        .to_path_buf();

    // Collect filtered environment variables with roots marked.
    let watched_env_keys: HashSet<&[u8]> = manifest.env.iter().map(|(k, _)| k.as_slice()).collect();
    let mut env_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let integration = job
        .request
        .env
        .contains_key(OsStr::new("CARGO_TARGET_TMPDIR"));
    let mut inherited_bins = Vec::new();
    let is_metadata_only = saw_emit && !emits_non_meta;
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
                return selection.skip(&crate_name, "external_script_output");
            }
        }
        if integration && kb.starts_with(b"CARGO_BIN_EXE_") {
            // A linked test can be given a real path where check passes
            // a placeholder. Its separate BuildPlan is still useful for
            // tests, but only a check can supply this diagnostic plan.
            if !is_metadata_only {
                return selection.skip(&crate_name, "linked_integration_test");
            }
            // Keep the exact compiler value, including a check-only
            // placeholder. If the caller supplied the same bytes there
            // is no way to distinguish its export from Cargo's. Require
            // it to stay the same before reusing this plan.
            if env::var_os(k).as_deref() == Some(v) {
                inherited_bins.push((kb.to_vec(), Some(v.as_bytes().to_vec())));
                continue;
            }
        } else if !crate::overlay::plan_variable(kb, v, &job.roots, watched_env_keys.contains(kb)) {
            continue;
        }
        env_pairs.push((kb.to_vec(), job.roots.mark(v.as_bytes()).into_owned()));
    }

    // Collect all observed workspace input files (`.rs` sources as well as
    // `include_str!()` / `include_bytes!()` / proc-macro workspace files) so
    // upstream dirty detection never misses non-`.rs` edits.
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

    let Some(reads) = unit.target_files(&canon_target, store) else {
        return selection.skip(&crate_name, "target_moved");
    };
    let mut target_deps: Vec<_> = reads
        .iter()
        .filter(|file| file.stamped)
        .map(|file| TargetDep {
            rel_path: file.path.to_owned(),
            digest: file.digest,
            size: file.size,
            mode: file.mode,
        })
        .collect();
    // Finish all filesystem work before taking an index snapshot.
    // Generated OUT_DIR inputs are required even without a CAS object.
    store.retain_indexed(&mut target_deps, |dep| {
        (artifact_crate_name(&dep.rel_path).is_none()
            && !out_dir_rel
                .as_ref()
                .is_some_and(|out| dep.rel_path.starts_with(out)))
        .then_some(&dep.digest)
    });
    target_deps.dedup_by(|a, b| a.rel_path == b.rel_path);

    // Parse Cargo's build-script `output` file (when this crate has an `OUT_DIR`)
    // so `cargo:rustc-env=` variables aren't confused with shell env vars, and
    // `rerun-if-changed` workspace files are guarded when `build.rs` emits
    // `rustc-cfg`/`rustc-flags` or generates `OUT_DIR` files read by `rustc`.
    let bs_meta = out_dir_rel
        .as_deref()
        .map(|out_rel| parse_build_script_output(&canon_target, out_rel))
        .unwrap_or_default();
    // Build structural guard file list for <1 ms invalidation via `stamps-v3.cache`.
    let mut guard_paths: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        ".cargo/config",
        "rust-toolchain.toml",
        "rust-toolchain",
        "clippy.toml",
        ".clippy.toml",
    ] {
        guard_paths.insert(PathBuf::from(rel));
    }
    for file in crate::settings::taken_in(&canon_work.join(".cargo")) {
        guard_paths.insert(Path::new(".cargo").join(file.name));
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
        let full = canon_work.join(&rel);
        let digest = digest_file_fast(&full, stamps);
        guard_files.push(GuardFile {
            check: GuardCheck::Contents,
            rel_path: rel,
            digest,
        });
    }

    let out = out_dir_rel.as_ref().map(|rel| canon_target.join(rel));
    if !externs.is_empty()
        && guard_local_dependencies(&canon_work, &mut guard_files, stamps).is_none()
    {
        return selection.skip(&crate_name, "local_dependencies");
    }
    // Only a compiler that was given the search path as the caller has it
    // can be given another caller's.
    let search = SEARCH.get_or_init(SearchPaths::here);
    let by_finds = search
        .by_finds
        .filter(|_| job.request.env.get(OsStr::new("PATH")) == search.text.as_ref());
    let script_env = match observed_plan_guards(
        &mut guard_files,
        &canon_work,
        out.as_deref().map(|dir| (dir, package_manifest.as_path())),
        &bs_meta,
        manifest,
        store,
        guards,
        by_finds.map(|_| search.dirs.as_slice()),
    ) {
        Ok(env) => env,
        Err(reason) => return selection.skip(&crate_name, reason),
    };
    let Some(mut watched_env) =
        crate::overlay::watched_env(&job.roots, manifest, &bs_meta.rustc_env_keys, script_env)
    else {
        return selection.skip(&crate_name, "cargo_environment");
    };
    watched_env.extend(inherited_bins);
    if by_finds.is_some()
        && watched_env_keys.contains(b"PATH".as_slice())
        && !watched_env.iter().any(|(k, _)| k == b"PATH")
    {
        // Its source asks for the text.
        let text = search.text.as_deref().map(|v| v.as_bytes().to_vec());
        watched_env.push((b"PATH".to_vec(), text));
    }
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
        return selection.skip(&crate_name, "cargo_environment");
    };

    let captured_inc_mark = if is_metadata_only {
        capture_unit_inc_mark(job, report, &crate_name)
    } else {
        None
    };

    let linked_library =
        (!is_metadata_only && target_kind == "lib").then_some(package_name.as_str());
    let Some(selection) = selection.identity(
        store,
        &canon_work,
        is_clippy,
        job.is_direct_rustc(),
        linked_library,
        &guard_files,
    ) else {
        return selection.skip(&crate_name, "cargo_selection");
    };
    let mut plan = CheckPlan {
        version: plan_version(&env_pairs, &required_overrides, &cleaned_args)
            | script_version(out_dir_rel.as_deref()),
        recorded_at_secs: now_secs(),
        is_clippy,
        package_name,
        package_manifest,
        crate_name,
        target_kind,
        test_harness: job.facts.test_harness,
        crate_root: crate_root_rel,
        extra_filename,
        produced_rmeta_name,
        produced_stem,
        produced_rmeta_digest,
        produced_rlib_digest,
        profile_deps_rel,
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
        cargo_env: by_finds.unwrap_or(search.by_text),
        selection,
        watched_env,
        target_alias: PlanLocation::new(&canon_work, job.roots.target.as_ref())
            .for_unit(out.is_some()),
        captured_target_dir: canon_target.clone(),
        state_recipe: (is_metadata_only && job.state_travels())
            .then(|| crate::command::state_recipe(job, recipe)),
        is_metadata_only,
        captured_inc_mark,
        pinned: !manifest.pins.is_empty(),
        by_finds: by_finds.is_some(),
    };

    // Only hits need to refresh a plan or recover observations omitted
    // from the unit manifest. A compiler report already has those reads.
    if report.is_none() {
        let pkey = plan.plan_key_hash();
        let ws_key = plan_ws_key_v2(&canon_work, plan.is_clippy, &pkey);
        if let Some(existing) = store
            .get_check_plan(&ws_key)
            .and_then(|b| CheckPlan::decode_indexed(&b, &ws_key, &canon_work))
            .map(|existing| {
                if existing.selection == plan.selection {
                    return existing;
                }
                let key = local_selection_key(&ws_key, &plan.selection);
                store
                    .get_check_plan(&key)
                    .and_then(|b| CheckPlan::decode_indexed(&b, &key, &canon_work))
                    .unwrap_or(existing)
            })
        {
            if crate::plans::fresh_enough(existing.recorded_at_secs, plan.recorded_at_secs)
                && existing.target_alias == plan.target_alias
                && existing.marker == plan.marker
                // Even identical crate bytes can come from a newly
                // observed package selection. Save its guard, too.
                && existing.selection == plan.selection
                && existing.supports_primary() == plan.supports_primary()
                && existing.produced_rmeta_digest == plan.produced_rmeta_digest
            && existing.produced_rlib_digest == plan.produced_rlib_digest
                && existing.is_metadata_only == plan.is_metadata_only
                && existing.target_deps.len() >= plan.target_deps.len()
                && plan_guard_failure(&existing, &canon_work, store, false, &mut Default::default()).is_none()
            {
                return;
            }
            enrich_plan_from_existing(&mut plan, &existing, store);
        }
    }

    prepare_check_plan(store, &canon_work, plan, report.is_none(), write);
}

/// Read the exact 8-byte `tracked_options_hash` written into `dep-graph.bin` by
/// a just-completed metadata-only `rustc` compilation.
///
/// The observer ignores paths inside `job.facts.incremental` in `report.paths`
/// and records the depth-1 `<crate>-<base36>` directory names under
/// `report.state` (identically under both `JATO_NOTES=1` and `JATO_NOTES=0`).
pub(crate) fn capture_unit_inc_mark(
    job: &Job,
    report: Option<&Report>,
    crate_name: &str,
) -> Option<[u8; 8]> {
    let inc_dir = job.facts.incremental.as_deref()?;
    let report = report?;
    let canon_inc = fs::canonicalize(inc_dir).unwrap_or_else(|_| inc_dir.to_path_buf());
    let prefix = format!("{crate_name}-");
    let mut crate_dirs: BTreeSet<OsString> = BTreeSet::new();
    for name in &report.state {
        if name.to_string_lossy().starts_with(&prefix) {
            crate_dirs.insert(name.clone());
        }
    }
    if crate_dirs.len() != 1 {
        return None;
    }
    let dir_name = crate_dirs.into_iter().next()?;
    let (_, _, sess) = newest_completed_session(&canon_inc.join(&dir_name))?;
    let mut start = vec![0u8; 7 + 255 + 8];
    let n = File::open(sess.join("dep-graph.bin"))
        .ok()?
        .read(&mut start)
        .ok()?;
    start.truncate(n);
    let (_, mark) = crate::command::state_header(&start)?;
    mark.try_into().ok()
}

/// Fast lock-free BLAKE3 file digest backed by `stamps-v3.cache` (~30 ns on hit).
/// Returns `None` if the file does not exist or is not a regular file.
pub(crate) fn digest_file_fast(path: &Path, stamps: &crate::stamps::StampCache) -> Option<Digest> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    digest_stamped_file(path, Stamp::of(&meta), stamps)
}

/// The digest of metadata whose compiler may still be at work. Having given
/// the file this name, rustc links it into the state it saves, which moves
/// the time of the last change and nothing else.
fn digest_new_metadata(path: &Path, stamps: &crate::stamps::StampCache) -> io::Result<Digest> {
    let (digest, stamp, _) = scan::digest_file(path, &[])?;
    stamps.put(&stamp, digest);
    Ok(digest)
}

pub(crate) fn digest_stamped_file(
    path: &Path,
    stamp: Stamp,
    stamps: &crate::stamps::StampCache,
) -> Option<Digest> {
    try_digest_stamped_file(path, stamp, stamps).ok()
}

// ---- structured output types -----------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct DiagItem {
    file: String,
    line: u32,
    col: u32,
    end_line: u32,
    end_col: u32,
    severity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    message: String,
}

fn severity_rank(name: &str) -> Result<u8> {
    match name.to_ascii_lowercase().as_str() {
        "error" | "err" => Ok(1),
        "warning" | "warn" => Ok(2),
        "info" | "information" => Ok(3),
        "hint" => Ok(4),
        other => bail!("invalid --severity `{other}` (expected error, warning, info, or hint)"),
    }
}

fn severity_name(rank: u8) -> &'static str {
    match rank {
        1 => "error",
        2 => "warning",
        3 => "info",
        _ => "hint",
    }
}

fn parse_timeout(raw: &str) -> Result<u64> {
    raw.parse::<u64>()
        .ok()
        .filter(|&v| (1..=MAX_TIMEOUT_SECS).contains(&v))
        .with_context(|| format!("--timeout expects an integer between 1 and {MAX_TIMEOUT_SECS}"))
}

fn next_flag_value<'a>(args: &'a [OsString], i: &mut usize, flag: &str) -> Result<&'a OsStr> {
    if *i + 1 >= args.len() {
        bail!("missing value for `{flag}`");
    }
    *i += 1;
    Ok(args[*i].as_os_str())
}

fn display_path(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .display()
        .to_string()
}

fn resolve_manifest_path(cwd: &Path, raw: &Path) -> Result<PathBuf> {
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    if !abs.is_file() {
        bail!("manifest path not found: {}", raw.display());
    }
    Ok(fs::canonicalize(&abs).unwrap_or(abs))
}

/// A link (including a directory link) can name a module in a different
/// package from its destination. Resolve the checkout, keeping Cargo's
/// spelling beneath it. Resolve any prefix ending in .. first, since a
/// symlink in that prefix can change the meaning of the parent.
fn source_spelling(path: &Path) -> (PathBuf, bool) {
    let Ok(canon) = fs::canonicalize(path) else {
        return (path.to_owned(), false);
    };
    if canon == path {
        return (canon, false);
    }
    let spelling = path
        .ancestors()
        .find(|p| p.components().next_back() == Some(std::path::Component::ParentDir))
        .and_then(|prefix| {
            Some(
                fs::canonicalize(prefix)
                    .ok()?
                    .join(path.strip_prefix(prefix).ok()?),
            )
        })
        .unwrap_or_else(|| path.to_owned());
    if canon != spelling
        && let Some(root) = roots::workspace_above(&spelling)
        && let Ok(real) = fs::canonicalize(&root)
        && let Ok(suffix) = spelling.strip_prefix(root)
    {
        let name = real.join(suffix);
        let linked = name != canon;
        return (name, linked);
    }
    (canon, false)
}

fn resolve_workspace_root(hint: Option<&Path>) -> Result<PathBuf> {
    let start = match hint {
        Some(p) => {
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                env::current_dir()?.join(p)
            };
            let (canon, _) = source_spelling(&abs);
            if canon.is_file() {
                canon.parent().unwrap_or(&canon).to_path_buf()
            } else {
                canon
            }
        }
        None => {
            let cwd = env::current_dir()?;
            fs::canonicalize(&cwd).unwrap_or(cwd)
        }
    };
    Ok(roots::workspace_above(&start)
        .and_then(|p| fs::canonicalize(&p).ok().or(Some(p)))
        .unwrap_or(start))
}

fn nearest_crate_root(from: &Path) -> PathBuf {
    for dir in from.ancestors() {
        if dir.join("Cargo.toml").is_file() {
            return dir.to_path_buf();
        }
    }
    from.to_path_buf()
}

/// Report source links as we walk so an ordinary directory selection
/// needs no extra stat per file to identify links.
fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>, budget: &DiagBudget) -> Result<bool> {
    let mut links = false;
    // The caller sorts the whole selection. Stream directory entries so
    // even one large directory can be interrupted by the same deadline.
    let entries =
        fs::read_dir(dir).with_context(|| format!("listing Rust files in {}", dir.display()))?;
    for (i, entry) in entries.enumerate() {
        if i % 64 == 0 {
            budget.check_before_step()?;
        }
        let entry = entry?;
        let name = entry.file_name();
        if name.as_bytes().starts_with(b".") {
            continue;
        }
        let path = entry.path();
        let ft = entry
            .file_type()
            .with_context(|| format!("examining {}", path.display()))?;
        if ft.is_dir() {
            if is_cache_directory(&path) {
                continue;
            }
            links |= collect_rs_files(&path, out, budget)?;
        } else if path.extension().is_some_and(|e| e == "rs")
            && (ft.is_file() || ft.is_symlink() && path.is_file())
        {
            links |= ft.is_symlink();
            out.push(path);
        }
    }
    Ok(links)
}

#[derive(Default)]
struct GitSources {
    present: BTreeSet<PathBuf>,
    // A path with no source, or one redirected to a different path,
    // still needs a check of the package where Git saw the change.
    owner_paths: BTreeSet<PathBuf>,
}

/// Depfiles can cover the destination of a symlink instead of its
/// source and have no record of a deletion. Keep the compiler errors
/// from the owner even when another edited file was covered.
#[derive(Clone, Copy)]
struct DiagnosticFiles<'a> {
    present: &'a [PathBuf],
    check_owners: bool,
    /// Whether the person named packages or the workspace. Otherwise
    /// the packages are only those the files belong to.
    named: bool,
}

fn parse_git_porcelain_z(stdout: &[u8], repo_root: &Path, workspace_root: &Path) -> GitSources {
    let mut files = GitSources::default();
    let mut target_dir_cache: HashMap<PathBuf, bool> = HashMap::new();
    let mut entries = stdout.split(|&b| b == 0);
    let mut include = |name: &[u8]| {
        let path = repo_root.join(OsStr::from_bytes(name));
        if path.extension() != Some(OsStr::new("rs"))
            || !path.starts_with(workspace_root)
            || is_inside_cargo_target_dir(&path, workspace_root, &mut target_dir_cache)
        {
            return;
        }
        if let Ok(canon) = fs::canonicalize(&path)
            && canon.starts_with(workspace_root)
            && canon.is_file()
            && (canon == path
                || !is_inside_cargo_target_dir(&canon, workspace_root, &mut target_dir_cache))
        {
            if canon != path {
                files.owner_paths.insert(path);
            }
            files.present.insert(canon);
        } else {
            // Deleted paths, dangling links and links out of this
            // workspace have no local file to check directly.
            files.owner_paths.insert(path);
        }
    };
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = &entry[..2];
        include(&entry[3..]);
        // With -z Git lists the destination first, then the old name.
        if status.iter().any(|s| matches!(s, b'R' | b'C'))
            && let Some(from) = entries.next()
            && status.contains(&b'R')
        {
            include(from);
        }
    }
    files
}

fn git_modified_rs_files(workspace_root: &Path, budget: &DiagBudget) -> Option<GitSources> {
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args);
        if budget.hard_deadline.is_some() {
            let (status, out, _) = capture_command_with_budget(cmd, workspace_root, budget).ok()?;
            Some((status, out))
        } else {
            let out = cmd
                .current_dir(workspace_root)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            Some((out.status, out.stdout))
        }
    };
    let (status, out) = git(&[
        "--no-optional-locks",
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
        "--",
        "*.rs",
    ])?;
    if !status.success() {
        return None;
    }
    let (status, top) = git(&["rev-parse", "--show-toplevel"])?;
    let repo_root = if status.success() {
        let raw = top.strip_suffix(b"\n").unwrap_or(&top);
        let p = PathBuf::from(OsStr::from_bytes(raw));
        fs::canonicalize(&p).unwrap_or(p)
    } else {
        workspace_root.to_path_buf()
    };
    Some(parse_git_porcelain_z(&out, &repo_root, workspace_root))
}

fn files_need_all_targets(
    workspace_root: &Path,
    target_files: &[PathBuf],
    editor_buffers: &BTreeMap<PathBuf, String>,
) -> bool {
    target_files.iter().any(|f| {
        let is_non_src_dir = f.strip_prefix(workspace_root).ok().is_some_and(|rel| {
            rel.components().any(|c| {
                matches!(
                    c.as_os_str().to_str(),
                    Some("tests" | "examples" | "benches")
                )
            })
        });
        is_non_src_dir || file_has_inline_tests(f, editor_buffers)
    })
}

fn file_has_inline_tests(path: &Path, editor_buffers: &BTreeMap<PathBuf, String>) -> bool {
    let owned;
    let text = match editor_buffers.get(path) {
        Some(buf) => buf.as_str(),
        None => match fs::read_to_string(path) {
            Ok(s) => {
                owned = s;
                owned.as_str()
            }
            Err(_) => return true,
        },
    };
    mentions_test_attribute(text)
}

fn mentions_test_attribute(text: &str) -> bool {
    // This only widens the selection. Cargo and rustc still decide what
    // the attribute means. Look for a token so spaces, comments and
    // nested cfg predicates do not hide a test compilation.
    if !text.contains("test") {
        return false;
    }
    let has_test = |code: &[u8]| {
        code.split(|b| !b.is_ascii_alphanumeric() && *b != b'_')
            .any(|word| word == b"test")
    };
    // The text an attribute is given says nothing. The steps of a
    // behaviour test are found by patterns with brackets and quotes.
    let Some(code) = crate::command::rust_code_alone(text.as_bytes()) else {
        return has_test(text.as_bytes());
    };
    let mut rest = code.as_slice();
    while let Some(at) = memchr::memchr(b'#', rest) {
        rest = &rest[at + 1..];
        let head = rest.trim_ascii_start();
        let head = head.strip_prefix(b"!").unwrap_or(head).trim_ascii_start();
        let Some(body) = head.strip_prefix(b"[") else {
            continue;
        };
        let mut depth = 1_usize;
        let end = body.iter().position(|b| {
            match b {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let (attr, after) = body.split_at(end.unwrap_or(body.len()));
        if has_test(attr) {
            return true;
        }
        rest = after;
    }
    false
}

// ---- unsaved editor buffer overlay -----------------------------------------

struct EditorOverlay {
    temp: tempfile::TempDir,
    files: Vec<(PathBuf, PathBuf)>,
    paths: Vec<PathBuf>,
}

impl EditorOverlay {
    fn prepare(workspace: &Path, buffers: &BTreeMap<PathBuf, String>) -> Result<Option<Self>> {
        if buffers.is_empty() {
            return Ok(None);
        }
        let temp = tempfile::Builder::new()
            .prefix("jato-diag-editor-")
            .tempdir()?;
        let mut files = Vec::new();
        let mut paths = Vec::new();
        for (path, text) in buffers {
            if !path.starts_with(workspace)
                || path.extension() != Some(OsStr::new("rs"))
                || !fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
            {
                return Ok(None);
            }
            let copy = temp.path().join(files.len().to_string());
            fs::write(&copy, text)?;
            files.push((copy, path.clone()));
            paths.push(path.clone());
        }
        Ok(Some(Self { temp, files, paths }))
    }

    fn apply_cargo(&self, cmd: &mut Command) -> Result<()> {
        let dir = self.temp.path();
        cmd.env("CARGO_TARGET_DIR", dir.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", dir.join("build"))
            .env("JATO_CACHE_DIR", dir.join("cache"))
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env("JATO_WHOLE_BUILDS", "0");
        crate::mount::attach_files(cmd, &self.files)?;
        Ok(())
    }
}

// ---- isolated per-worktree overlay management ------------------------------

fn overlay_dir_name(workspace: &Path, is_clippy: bool) -> String {
    let mut h = blake3::Hasher::new_derive_key("jato diag overlay v1");
    h.update(&[u8::from(is_clippy)]);
    h.update(workspace.as_os_str().as_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

pub(crate) const OVERLAYS: crate::overlay::Pool = crate::overlay::Pool {
    folder: "diag",
    locks: "diag-overlay",
    domain: "jato diag overlay lock v1",
    max_dirs: DIAG_OVERLAY_MAX_DIRS,
    max_age: Duration::from_secs(DIAG_OVERLAY_MAX_AGE_SECS),
    inc_bytes: DIAG_OVERLAY_INC_MAX_BYTES,
    cache_bytes: DIAG_OVERLAY_CACHE_MAX_BYTES,
    prune_shared: prune_diag_shared,
};

/// Auto-prune `<cache>/diag/shared/` portable upstream `.rmeta` cache by LRU
/// `mtime`, entry count (`DIAG_SHARED_MAX_ENTRIES`), total byte budget
/// (`DIAG_SHARED_MAX_BYTES`), and idle age (`DIAG_OVERLAY_MAX_AGE_SECS`).
fn prune_diag_shared(shared_root: &Path, now: SystemTime, max_age: Duration) {
    let Ok(shards) = fs::read_dir(shared_root) else {
        return;
    };
    let mut items: Vec<(SystemTime, u64, PathBuf, PathBuf)> = Vec::new();
    let mut verdicts: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for shard in shards.flatten() {
        let shard_path = shard.path();
        if !crate::sweep::is_real_dir(&shard_path)
            || !shard
                .file_name()
                .to_str()
                .is_some_and(|s| crate::overlay::hex_name(s, 2))
        {
            continue;
        }
        let Ok(files) = fs::read_dir(&shard_path) else {
            continue;
        };
        for f in files.flatten() {
            let path = f.path();
            let ext = path.extension().and_then(OsStr::to_str);
            if !matches!(ext, Some("rmeta" | "verdict"))
                || !path.file_stem().and_then(OsStr::to_str).is_some_and(|s| {
                    crate::overlay::hex_name(s, 64) && OsStr::new(&s[..2]) == shard.file_name()
                })
            {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(now);
            if ext == Some("verdict") {
                verdicts.push((mtime, meta.len(), path));
            } else {
                let meta_path = path.with_extension("meta");
                // Current readers refresh only the small sidecar. Older
                // readers touched the payload. Respect either timestamp.
                let recent = fs::symlink_metadata(&meta_path)
                    .ok()
                    .filter(|m| m.is_file())
                    .and_then(|m| m.modified().ok())
                    .map_or(mtime, |at| mtime.max(at));
                items.push((recent, meta.len(), path, meta_path));
            }
        }
    }
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut total_bytes: u64 = 0;
    for (idx, (mtime, size, rmeta, meta)) in items.into_iter().enumerate() {
        total_bytes = total_bytes.saturating_add(size);
        let over_entries = idx >= DIAG_SHARED_MAX_ENTRIES;
        let over_bytes = total_bytes > DIAG_SHARED_MAX_BYTES;
        let aged_out = now.duration_since(mtime).unwrap_or_default() >= max_age;
        if over_entries || over_bytes || aged_out {
            let _ = fs::remove_file(&rmeta);
            let _ = fs::remove_file(&meta);
        }
    }
    verdicts.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut verdict_bytes: u64 = 0;
    for (idx, (mtime, size, vpath)) in verdicts.into_iter().enumerate() {
        verdict_bytes = verdict_bytes.saturating_add(size);
        let over_entries = idx >= DIAG_SHARED_MAX_VERDICTS;
        let over_bytes = verdict_bytes > DIAG_SHARED_MAX_VERDICT_BYTES;
        let aged_out = now.duration_since(mtime).unwrap_or_default() >= max_age;
        if over_entries || over_bytes || aged_out {
            let _ = fs::remove_file(&vpath);
        }
    }
}

/// Extract the Cargo profile prefix (e.g. `debug`, `release`,
/// `x86_64-unknown-linux-gnu/debug`) from `profile_deps_rel` (such as
/// `debug/deps`, `debug/examples` or `debug/build/<pkg>/<hash>/out`).
pub(crate) fn profile_dir_of(profile_deps_rel: &Path) -> PathBuf {
    // In the earlier layout the output directory of an example
    // harness is a sibling of deps. Strip only the last component
    // so a prefix with the same name remains intact.
    if profile_deps_rel.ends_with("examples")
        && let Some(profile) = profile_deps_rel.parent()
        && !profile.as_os_str().is_empty()
    {
        return profile.to_owned();
    }
    let mut out = PathBuf::new();
    for comp in profile_deps_rel.components() {
        let s = comp.as_os_str();
        if s == "deps" || s == "build" {
            break;
        }
        out.push(comp);
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("debug")
    } else {
        out
    }
}

pub(crate) fn newest_completed_session(dir: &Path) -> Option<(SystemTime, OsString, PathBuf)> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, OsString, PathBuf)> = None;
    for e in entries.flatten() {
        let sname = e.file_name();
        let Some(sname_str) = sname.to_str() else {
            continue;
        };
        if !sname_str.starts_with("s-") || sname_str.ends_with("-working") {
            continue;
        }
        let p = e.path();
        let dg = p.join("dep-graph.bin");
        if !p.is_dir() || !dg.is_file() {
            continue;
        }
        let mtime = fs::metadata(&dg)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        if best.as_ref().is_none_or(|(bt, _, _)| mtime > *bt) {
            best = Some((mtime, sname, p));
        }
    }
    best
}

/// Only `dep-graph.bin` and `query-cache.bin` are staged into `overlay/inc/`.
/// `work-products.bin` MUST be omitted alongside `.rmeta` / `.o`: if
/// `work-products.bin` lists `metadata.rmeta` or `*.o` that we did not stage,
/// `rustc` logs `could not find file for work product` and discards the entire
/// incremental query cache on the first diag run!
fn is_diag_inc_table(name: &OsStr) -> bool {
    name == OsStr::new("dep-graph.bin") || name == OsStr::new("query-cache.bin")
}

fn session_bin_bytes(sess_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(sess_dir) else {
        return 0;
    };
    let mut total = 0u64;
    for e in entries.flatten() {
        let p = e.path();
        if is_diag_inc_table(&e.file_name())
            && let Ok(m) = fs::symlink_metadata(&p)
            && m.is_file()
        {
            total = total.saturating_add(m.len());
        }
    }
    total
}

/// Minimal warning-free Rust probe source that compiles under strict lints
/// (`-D warnings`, `-D missing_docs`, `-D unreachable_pub`, `-D clippy::all`)
/// for every crate type (`lib`, `rlib`, `proc-macro`, `--test`, and `bin`).
fn diag_probe_source(plan: &CheckPlan) -> &'static str {
    let mut has_test = false;
    let mut has_bin = false;
    let mut has_any_crate_type = false;
    let mut i = 0;
    while i < plan.args.len() {
        let arg = plan.args[i].as_slice();
        if arg == b"--test" {
            has_test = true;
        } else if arg == b"--crate-type" {
            has_any_crate_type = true;
            if let Some(val) = plan.args.get(i + 1)
                && val.split(|&b| b == b',').any(|t| t == b"bin")
            {
                has_bin = true;
            }
            i += 2;
            continue;
        } else if let Some(val) = arg.strip_prefix(b"--crate-type=") {
            has_any_crate_type = true;
            if val.split(|&b| b == b',').any(|t| t == b"bin") {
                has_bin = true;
            }
        }
        i += 1;
    }
    if !has_test && (has_bin || !has_any_crate_type) {
        "//! Probe.\n/// Main.\nfn main() {}\n"
    } else {
        "//! Probe.\n"
    }
}

/// Whether trailing `-- <args>` consist solely of rustc/clippy lint-level
/// flags (`-D`/`-W`/`-A`/`-F`/`--deny`/`--warn`/`--allow`/`--forbid`/`--cap-lints`)
/// that are safe to append directly to selected targets on the direct path.
fn extra_args_are_lint_only(args: &[OsString]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return false;
        };
        if matches!(
            s,
            "-D" | "-W"
                | "-A"
                | "-F"
                | "--deny"
                | "--warn"
                | "--allow"
                | "--forbid"
                | "--cap-lints"
        ) {
            let Some(val) = args.get(i + 1).and_then(|v| v.to_str()) else {
                return false;
            };
            if val.is_empty() || val.starts_with('-') {
                return false;
            }
            i += 2;
            continue;
        }
        let attached = s.len() > 2
            && (s.starts_with("-D")
                || s.starts_with("-W")
                || s.starts_with("-A")
                || s.starts_with("-F"));
        let long_eq = s
            .strip_prefix("--deny=")
            .or_else(|| s.strip_prefix("--warn="))
            .or_else(|| s.strip_prefix("--allow="))
            .or_else(|| s.strip_prefix("--forbid="))
            .or_else(|| s.strip_prefix("--cap-lints="))
            .is_some_and(|v| !v.is_empty());
        if attached || long_eq {
            i += 1;
            continue;
        }
        return false;
    }
    true
}

/// Trailing extra args that are not already present verbatim at the end of
/// `plan.args` (avoiding redundant duplication when the recorded `CheckPlan`
/// came from an invocation with identical trailing flags).
fn effective_extra_args<'a>(plan: &CheckPlan, extra_args: &'a [OsString]) -> &'a [OsString] {
    if extra_args.is_empty() {
        return &[];
    }
    if plan.args.len() >= extra_args.len()
        && plan.args[plan.args.len() - extra_args.len()..]
            .iter()
            .zip(extra_args.iter())
            .all(|(a, b)| a.as_slice() == b.as_os_str().as_bytes())
    {
        return &[];
    }
    extra_args
}

#[allow(clippy::too_many_arguments)]
fn build_diag_probe_args(
    plan: &CheckPlan,
    reloc_roots: &Roots,
    workspace_root: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    has_out_dir_materialized: bool,
    probe_src: &Path,
    extra_args: &[OsString],
) -> Option<Vec<OsString>> {
    let mut remaps = vec![
        (workspace_root, "/proc/self/cwd"),
        (effective_target, "/proc/self/cwd/target"),
    ];
    if has_out_dir_materialized {
        remaps.push((overlay_target, "/proc/self/cwd/target"));
    }
    build_diag_probe_args_with_remaps(
        plan,
        reloc_roots,
        workspace_root,
        &remaps,
        probe_src,
        extra_args,
    )
}

fn build_diag_probe_args_with_remaps(
    plan: &CheckPlan,
    reloc_roots: &Roots,
    workspace_root: &Path,
    remaps: &[(&Path, &str)],
    probe_src: &Path,
    extra_args: &[OsString],
) -> Option<Vec<OsString>> {
    let mut argv: Vec<OsString> = Vec::with_capacity(plan.args.len() + 12);
    let mut a_idx = 0;
    if plan.is_clippy
        && let Some(first) = plan.args.first()
        && !first.starts_with(b"-")
        && Path::new(OsStr::from_bytes(first))
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|n| n.contains("rustc"))
    {
        let unm = reloc_roots
            .unmark(first)
            .map(|c| c.into_owned())
            .unwrap_or_else(|| first.clone());
        argv.push(OsString::from_vec(unm));
        a_idx = 1;
    }

    for &(path, alias) in remaps {
        let mut map = OsString::from("--remap-path-prefix=");
        map.push(path);
        map.push("=");
        map.push(alias);
        argv.push(map);
    }

    let abs_crate_root = workspace_root.join(&plan.crate_root);
    let mut replaced_src = false;
    while a_idx < plan.args.len() {
        let raw_arg = &plan.args[a_idx];
        let s = std::str::from_utf8(raw_arg).ok();
        // `--extern` and `-L` do not affect `rustc`'s incremental directory
        // hash or `dep-graph.bin` option hash, and omitting them lets the
        // 1-line probe run in ~15 ms without touching any dependency files.
        if matches!(s, Some("--extern" | "-L")) {
            a_idx += 2;
            continue;
        }
        if raw_arg.starts_with(b"--extern=") || raw_arg.starts_with(b"-L") {
            a_idx += 1;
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
                    | "-l"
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
            if let Some(val) = plan.args.get(a_idx + 1) {
                let unm_v = reloc_roots
                    .unmark(val)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|| val.clone());
                argv.push(OsString::from_vec(unm_v));
            }
            a_idx += 2;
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
                a_idx += 1;
                continue;
            }
        }
        argv.push(OsString::from_vec(unm));
        a_idx += 1;
    }
    if !replaced_src {
        return None;
    }
    argv.extend(extra_args.iter().cloned());
    argv.push(OsString::from("--emit=dep-info,metadata"));
    argv.push(OsString::from("--error-format=json"));
    Some(argv)
}

fn diag_inc_mark_key_prefixed(
    prefix: &str,
    plan: &CheckPlan,
    probe_argv: &[OsString],
    workspace_root: &Path,
) -> String {
    let mut h = crate::command::observed_hasher("jato diag inc mark v1");
    let feed = |h: &mut blake3::Hasher, b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    feed(&mut h, plan.program.as_os_str().as_bytes());
    h.update(&plan.rustc_stamp);
    h.update(&[u8::from(plan.is_clippy)]);
    feed(&mut h, workspace_root.as_os_str().as_bytes());
    feed(&mut h, plan.cwd.as_os_str().as_bytes());
    h.update(&(probe_argv.len() as u64).to_le_bytes());
    for arg in probe_argv {
        feed(&mut h, arg.as_os_str().as_bytes());
    }
    h.update(&(plan.env.len() as u64).to_le_bytes());
    for (k, v) in &plan.env {
        feed(&mut h, k);
        feed(&mut h, v);
    }
    format!("{prefix}{}", &h.finalize().to_hex().as_str()[..24])
}

fn diag_inc_mark_key(plan: &CheckPlan, probe_argv: &[OsString], workspace_root: &Path) -> String {
    diag_inc_mark_key_prefixed("diag-", plan, probe_argv, workspace_root)
}

#[derive(Clone, Copy)]
enum DiagAltMark<'a> {
    /// Cargo+Jato compilation shown its workspace at `work_mp` and target at
    /// `target_mp` (`HidePlan::ProveWork`, marked by `.jato-shown.<crate>`).
    Shown {
        target_mp: &'a Path,
        work_mp: &'a Path,
    },
    /// Cargo+Jato compilation told its real workspace with target bind-mounted
    /// at `target_mp`.
    MountedTold { target_mp: &'a Path },
}

/// Peek the 8-byte `tracked_options_hash` in `dg_path` if its `RSIC` compiler
/// header matches `expected_header` byte-for-byte.
fn read_dep_graph_mark(dg_path: &Path, expected_header: &[u8]) -> Option<[u8; 8]> {
    use std::os::unix::fs::FileExt;
    let meta = fs::symlink_metadata(dg_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let hlen = expected_header.len();
    let mut start = vec![0u8; hlen + 8];
    let f = File::open(dg_path).ok()?;
    f.read_exact_at(&mut start, 0).ok()?;
    if start[..hlen] != expected_header[..] {
        return None;
    }
    start[hlen..hlen + 8].try_into().ok()
}

/// Learn (and cache in `AUX_KIND_MARK`) the exact 8-byte `tracked_options_hash`
/// rustc writes for this metadata-only `plan` under a hidden-workspace (`Shown`)
/// or mounted-target (`MountedTold`) Cargo+Jato invocation, using two 1-line
/// probes (`same` vs `other`) and requiring an exact `RSIC` header match with
/// `id_header`.
#[allow(clippy::too_many_arguments)]
fn learn_diag_alt_mark(
    store: &Store,
    marks: &mut ProbeMarks,
    budget: &DiagBudget,
    plan: &CheckPlan,
    workspace_root: &Path,
    effective_target: &Path,
    id_header: &[u8],
    alt: DiagAltMark<'_>,
) -> Option<[u8; 8]> {
    let (alt_roots, remaps, key_work, key_prefix, attach_shown) = match alt {
        DiagAltMark::Shown { target_mp, work_mp } => {
            let roots = Roots {
                work: Root::new(work_mp),
                target: Root::target(target_mp),
            };
            if roots.work.is_none() || roots.target.is_none() {
                return None;
            }
            (
                roots,
                vec![
                    (work_mp, "/proc/self/cwd"),
                    (target_mp, "/proc/self/cwd/target"),
                ],
                work_mp,
                "diag-shown-",
                Some((target_mp, work_mp)),
            )
        }
        DiagAltMark::MountedTold { target_mp } => {
            let roots = Roots {
                work: Root::new(workspace_root),
                target: Root::target(target_mp),
            };
            if roots.work.is_none() || roots.target.is_none() {
                return None;
            }
            (
                roots,
                vec![
                    (workspace_root, "/proc/self/cwd"),
                    (effective_target, "/proc/self/cwd/target"),
                    (target_mp, "/proc/self/cwd/target"),
                ],
                workspace_root,
                "diag-mounted-",
                None,
            )
        }
    };
    let dummy_src = Path::new("/jato/diag-probe.rs");
    // Cargo invokes `rustc` with `--json=...,artifacts,future-incompat`, and
    // `rustc` hashes the `artifacts` and `future-incompat` JSON modes into
    // `tracked_options_hash` (while ignoring `diagnostic-rendered-ansi`,
    // `diagnostic-short`, `--diagnostic-width`, and `--color`). Match Cargo's
    // JSON modes so the probed mark equals what Cargo+Jato wrote to disk.
    let cargo_json = [OsString::from("--json=artifacts,future-incompat")];
    let key_argv = build_diag_probe_args_with_remaps(
        plan,
        &alt_roots,
        key_work,
        &remaps,
        dummy_src,
        &cargo_json,
    )?;
    let cache_key = diag_inc_mark_key_prefixed(key_prefix, plan, &key_argv, key_work);
    if let Some((_, bytes)) = store.get_aux(crate::index::AUX_KIND_MARK, cache_key.as_bytes())
        && let Some(cached) = IncIdentity::decode(&bytes)
    {
        return (cached.header.as_slice() == id_header).then_some(cached.mark);
    }

    let scratch_dir = tempfile::Builder::new()
        .prefix("jato-diag-alt-")
        .tempdir()
        .ok()
        .filter(|d| {
            !d.path().starts_with(workspace_root) && !d.path().starts_with(effective_target)
        })
        .or_else(|| {
            tempfile::Builder::new()
                .prefix("jato-diag-alt-")
                .tempdir_in(&store.dir)
                .ok()
        })?;
    let scratch = scratch_dir.path();
    let probe_src = scratch.join("probe.rs");
    fs::write(&probe_src, diag_probe_source(plan)).ok()?;
    let base_argv = build_diag_probe_args_with_remaps(
        plan,
        &alt_roots,
        key_work,
        &remaps,
        &probe_src,
        &cargo_json,
    )?;
    let run_cwd = if plan.cwd.as_os_str().is_empty() {
        workspace_root.to_path_buf()
    } else {
        workspace_root.join(&plan.cwd)
    };

    let (dirs, mut commands) = crate::command::prepare_mark_probes(scratch, |dir, other| {
        let mut cmd = Command::new(&plan.program);
        cmd.env_clear();
        crate::overlay::compiler_env(&mut cmd, &plan.env, &plan.env_defaults, &alt_roots);
        cmd.args(&base_argv).current_dir(&run_cwd);
        if let Some((target_mp, work_mp)) = attach_shown {
            crate::mount::attach_shown(
                &mut cmd,
                effective_target,
                target_mp,
                Some(crate::mount::Shown {
                    real: workspace_root,
                    mp: work_mp,
                    cwd: &run_cwd,
                }),
            )
            .ok()?;
        }
        IncIdentity::prepare_command(dir, other, cmd)
    })?;
    for cmd in &mut commands {
        let Ok(_permit) = budget.take_metadata(&store.dir) else {
            return None;
        };
        let Ok(mut child) = cmd.process_group(0).spawn() else {
            return None;
        };
        let completion = crate::command::child_exit_fd(&child);
        if !wait_for_diagnostic(&mut child, budget, completion).is_ok_and(|s| s.success()) {
            return None;
        }
    }
    let probed = IncIdentity::from_probes(dirs)?;
    if let Some(encoded) = probed.encode() {
        marks.push(store, cache_key, encoded);
    }
    (probed.header.as_slice() == id_header).then_some(probed.mark)
}

/// One compiler pair owns its scratch directory through verification.
/// Failures affect only this identity. No file is staged by these workers.
struct DiagIncProbe {
    idx: usize,
    key: String,
    _scratch: tempfile::TempDir,
    dirs: [PathBuf; 2],
    commands: [(Command, bool); 2],
}

/// Probes need the local identity immediately. Only a later command
/// needs the copy in the shared index. Group those copies across waves
/// without keeping any scratch directories or compiler permits alive.
#[derive(Default)]
struct ProbeMarks {
    records: Vec<(String, Vec<u8>)>,
    bytes: usize,
}

impl ProbeMarks {
    fn push(&mut self, store: &Store, key: String, encoded: Vec<u8>) {
        const MAX_BYTES: usize = 64 * 1024;
        let size = key.len() + encoded.len();
        if self.bytes + size > MAX_BYTES {
            self.flush(store);
        }
        self.bytes += size;
        self.records.push((key, encoded));
        if self.records.len() == crate::cas::COMPILER_MARK_BATCH || self.bytes >= MAX_BYTES {
            self.flush(store);
        }
    }

    fn flush(&mut self, store: &Store) {
        if self.records.is_empty() {
            return;
        }
        let rows: Vec<_> = self
            .records
            .iter()
            .map(|(key, value)| (key.as_bytes(), value.as_slice()))
            .collect();
        let _ = store.put_compiler_marks(&rows);
        self.records.clear();
        self.bytes = 0;
    }
}

fn run_inc_probes(
    store: &Store,
    marks: &mut ProbeMarks,
    probes: &mut Vec<DiagIncProbe>,
    identities: &mut HashMap<usize, IncIdentity>,
    budget: &DiagBudget,
    max_threads: usize,
) -> Result<()> {
    if probes.is_empty() {
        return Ok(());
    }
    // Bound the number of live compiler children even without a machine
    // limit. Take one permit per child and release it before asking for
    // another, so a limit of one still allows both probes to run.
    let started = Instant::now();
    let cache = &store.dir;
    let workers = (2 * probes.len()).min(max_threads).clamp(1, 8);
    let queue = std::sync::Mutex::new(probes.iter_mut().flat_map(|p| &mut p.commands));
    let work = || {
        loop {
            let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
            let Some((cmd, ok)) = next else { break };
            let Ok(_permit) = budget.take_metadata(cache) else {
                break;
            };
            let Ok(mut child) = cmd.process_group(0).spawn() else {
                continue;
            };
            let completion = crate::command::child_exit_fd(&child);
            *ok = wait_for_diagnostic(&mut child, budget, completion).is_ok_and(|s| s.success());
        }
    };
    thread::scope(|scope| {
        let handles = (1..workers)
            .filter_map(|_| thread::Builder::new().spawn_scoped(scope, work).ok())
            .collect();
        work();
        crate::parallel::join_all(handles)
    })
    .context("a diagnostic probe worker failed")?;
    budget.check_before_step()?;
    let size = probes.len();
    let mut verified = 0;
    for probe in probes.drain(..) {
        if probe.commands.iter().all(|(_, ok)| *ok)
            && let Some(id) = IncIdentity::from_probes(probe.dirs)
        {
            if let Some(encoded) = id.encode() {
                marks.push(store, probe.key, encoded);
            }
            identities.insert(probe.idx, id);
            verified += 1;
        }
    }
    crate::command::log(
        "diag",
        format_args!(
            "incremental probes pairs={size} verified={verified} elapsed_ms={}",
            started.elapsed().as_millis()
        ),
    );
    Ok(())
}

/// Learn (and cache in `AUX_KIND_MARK`) the exact `<crate>-<base36>` incremental
/// directory name, `RSIC` compiler header prefix, and 8-byte `tracked_options_hash`
/// for `plan` by running two 1-line `rustc` probes (`same` vs `other` with one
/// extra dummy `--remap-path-prefix`), confirming `header == other_header` and
/// `mark != other_mark` just like `command::options_mark`.
#[allow(clippy::too_many_arguments)]
fn prepare_inc_probe(
    store: &Store,
    idx: usize,
    pending: &mut Vec<DiagIncProbe>,
    plan: &CheckPlan,
    reloc_roots: &Roots,
    workspace_root: &Path,
    effective_target: &Path,
    overlay_target: &Path,
    has_out_dir_materialized: bool,
    extra_args: &[OsString],
) -> Option<IncIdentity> {
    let dummy_src = Path::new("/jato/diag-probe.rs");
    let key_argv = build_diag_probe_args(
        plan,
        reloc_roots,
        workspace_root,
        effective_target,
        overlay_target,
        has_out_dir_materialized,
        dummy_src,
        extra_args,
    )?;
    let cache_key = diag_inc_mark_key(plan, &key_argv, workspace_root);
    if let Some((_, bytes)) = store.get_aux(crate::index::AUX_KIND_MARK, cache_key.as_bytes())
        && let Some(id) = IncIdentity::decode(&bytes)
    {
        return Some(id);
    }

    let scratch_dir = tempfile::Builder::new()
        .prefix("jato-diag-mark-")
        .tempdir()
        .or_else(|_| {
            tempfile::Builder::new()
                .prefix("jato-diag-mark-")
                .tempdir_in(&store.dir)
        })
        .ok()?;
    let scratch = scratch_dir.path();
    let probe_src = scratch.join("probe.rs");
    fs::write(&probe_src, diag_probe_source(plan)).ok()?;
    let base_argv = build_diag_probe_args(
        plan,
        reloc_roots,
        workspace_root,
        effective_target,
        overlay_target,
        has_out_dir_materialized,
        &probe_src,
        extra_args,
    )?;
    let run_cwd = if plan.cwd.as_os_str().is_empty() {
        workspace_root.to_path_buf()
    } else {
        workspace_root.join(&plan.cwd)
    };

    let (dirs, commands) = crate::command::prepare_mark_probes(scratch, |dir, other| {
        let mut cmd = Command::new(&plan.program);
        cmd.env_clear();
        crate::overlay::compiler_env(&mut cmd, &plan.env, &plan.env_defaults, reloc_roots);
        cmd.args(&base_argv).current_dir(&run_cwd);
        IncIdentity::prepare_command(dir, other, cmd)
    })?;
    pending.push(DiagIncProbe {
        idx,
        key: cache_key,
        _scratch: scratch_dir,
        dirs,
        commands: commands.map(|cmd| (cmd, false)),
    });
    None
}

/// Where a compiler that `jato diag` starts itself leaves the report of a
/// crash: a directory of the overlay, unless the person or the recorded
/// command says where such reports go. Reports older than a week are
/// taken away, so that what is kept stays small.
fn crash_report_dir(overlay: &Path, said: impl Fn(&str) -> bool) -> Option<PathBuf> {
    const KEPT_FOR: Duration = Duration::from_secs(7 * 86_400);
    if said("RUSTC_ICE") {
        return None;
    }
    let dir = overlay.join("ice");
    fs::create_dir_all(&dir).ok()?;
    for entry in fs::read_dir(&dir).ok()?.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > KEPT_FOR);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
    Some(dir)
}

/// Content-addressed fingerprint of all compiler options affecting `rustc`'s
/// incremental `dep-graph.bin` EXCEPT `--remap-path-prefix`, `-L`, and
/// `--extern`. Used to authenticate `.jato-inc-v2` sibling diag overlays
/// before adopting their `dep-graph.bin` across checkouts.
///
/// A variable that only the crate's own source asks for is no option. The
/// compiler expands every macro anew, whatever state it starts from, and a
/// digest that a build script puts there is another in every checkout.
fn diag_inc_opts_hash(plan: &CheckPlan, extra_args: &[OsString]) -> Digest {
    let mut h = crate::command::observed_hasher("jato diag inc opts v2");
    feed_inc_opts(&mut h, plan, extra_args);
    // Whether a clippy-driver lints is all it takes from the marker.
    let lints = plan.is_clippy.then(|| plan.lints_in_force()).flatten();
    if let Some(lints) = &lints {
        h.update(&[u8::from(lints.is_some())]);
        for lint in lints.iter().flatten() {
            crate::command::field(&mut h, lint.as_bytes());
        }
    }
    feed_inc_env(&mut h, plan, |name| match name {
        b"CARGO_PRIMARY_PACKAGE" => plan.is_clippy && lints.is_none(),
        b"CLIPPY_ARGS" => lints.is_none(),
        _ => crate::facts::keyed(name) && !crate::command::unit_omitted_env(true, name),
    });
    *h.finalize().as_bytes()
}

/// What a Jato before 0.22.334 knew the same options by.
fn diag_inc_opts_hash_before(plan: &CheckPlan, extra_args: &[OsString]) -> Digest {
    let mut h = crate::command::observed_hasher("jato diag inc opts v1");
    feed_inc_opts(&mut h, plan, extra_args);
    feed_inc_env(&mut h, plan, |_| true);
    *h.finalize().as_bytes()
}

fn feed_inc_env(h: &mut blake3::Hasher, plan: &CheckPlan, counts: impl Fn(&[u8]) -> bool) {
    let mut env_sorted: Vec<(&[u8], &[u8])> = plan
        .env
        .iter()
        .filter(|(k, _)| {
            !matches!(k.as_slice(), b"PATH" | b"HOME" | b"LD_LIBRARY_PATH") && counts(k)
        })
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    env_sorted.sort_unstable();
    h.update(&(env_sorted.len() as u64).to_le_bytes());
    for (k, v) in env_sorted {
        crate::command::field(h, k);
        crate::command::field(h, v);
    }
}

fn feed_inc_opts(h: &mut blake3::Hasher, plan: &CheckPlan, extra_args: &[OsString]) {
    use crate::command::field as feed;
    feed(h, plan.program.as_os_str().as_bytes());
    h.update(&plan.rustc_stamp);
    h.update(&[u8::from(plan.is_clippy), u8::from(plan.test_harness)]);
    feed(h, plan.crate_name.as_bytes());
    feed(h, plan.target_kind.as_bytes());
    feed(h, plan.produced_stem.as_bytes());
    feed(h, plan.cwd.as_os_str().as_bytes());
    let mut i = 0;
    while i < plan.args.len() {
        let arg = plan.args[i].as_slice();
        if matches!(arg, b"--extern" | b"-L" | b"--remap-path-prefix") {
            i += 2;
            continue;
        }
        if arg.starts_with(b"--extern=")
            || arg.starts_with(b"-L")
            || arg.starts_with(b"--remap-path-prefix=")
        {
            i += 1;
            continue;
        }
        feed(h, arg);
        i += 1;
    }
    for arg in extra_args {
        feed(h, arg.as_os_str().as_bytes());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MarkAdoption {
    /// Accept ONLY when `dep-graph.bin`'s existing 8-byte `tracked_options_hash`
    /// already equals `id.mark` (zero rewrite) OR equals `Some(expected)`
    /// (observed when this exact metadata-only `CheckPlan` was recorded).
    /// Rejects `--emit=link` and any option-mismatched incremental sessions.
    ExactOrCaptured(Option<[u8; 8]>),
    /// Rewrite the 8-byte mark after verifying the `RSIC` compiler header.
    /// ONLY sound when the caller has already authenticated identical compiler
    /// options differing at most in `--remap-path-prefix` (CAS `state_recipe`
    /// of a metadata-only plan, or a `.jato-inc-v2` sibling diag overlay whose
    /// `.jato-opts` matches `diag_inc_opts_hash`).
    SameOptionsDifferentRoot,
}

/// Verify `dep-graph.bin`'s `RSIC` header matches `id.header` byte-for-byte and
/// adopt `id.mark` at offset `id.header.len()` ONLY when permitted by `mode`
/// (never mutating a hardlinked file). Returns `false` if the header or mark
/// check fails.
fn adopt_dep_graph_mark(dg_path: &Path, id: &IncIdentity, mode: MarkAdoption) -> bool {
    use std::os::unix::fs::{FileExt, PermissionsExt};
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
    if f.read_exact_at(&mut start, 0).is_err() {
        return false;
    }
    if start[..hlen] != id.header[..] {
        return false;
    }
    let cur_mark = &start[hlen..hlen + 8];
    if cur_mark == id.mark {
        return true;
    }
    match mode {
        MarkAdoption::ExactOrCaptured(Some(expected)) if cur_mark == expected => {}
        MarkAdoption::ExactOrCaptured(_) => return false,
        MarkAdoption::SameOptionsDifferentRoot => {}
    }
    drop(f);
    let _ = fs::set_permissions(dg_path, fs::Permissions::from_mode(0o600));
    let Ok(wf) = fs::OpenOptions::new().read(true).write(true).open(dg_path) else {
        return false;
    };
    wf.write_all_at(&id.mark, hlen as u64).is_ok()
}

pub(crate) fn finalize_staged_inc_session(
    dst_crate_dir: &Path,
    tmp_dir: &Path,
    sname: &OsStr,
) -> bool {
    let Some(sname_str) = sname.to_str() else {
        let _ = fs::remove_dir_all(tmp_dir);
        return false;
    };
    let Some((stem, _)) = sname_str.rsplit_once('-') else {
        let _ = fs::remove_dir_all(tmp_dir);
        return false;
    };
    let dst_sess = dst_crate_dir.join(sname);
    let lock_name = format!("{stem}.lock");
    let lock_path = dst_crate_dir.join(&lock_name);
    if dst_sess.exists() {
        let _ = fs::remove_dir_all(&dst_sess);
    }
    if fs::rename(tmp_dir, &dst_sess).is_err() {
        let _ = fs::remove_dir_all(tmp_dir);
        return false;
    }
    if File::create(&lock_path).is_err() {
        let _ = fs::remove_dir_all(&dst_sess);
        return false;
    }
    // Clean any superseded session dirs / lock files in `dst_crate_dir` so
    // `rustc` deterministically loads the freshly seeded session.
    if let Ok(entries) = fs::read_dir(dst_crate_dir) {
        for e in entries.flatten() {
            let en = e.file_name();
            if en == sname || en == OsStr::new(&lock_name) {
                continue;
            }
            if en.to_str().is_some_and(|n| n.starts_with("s-")) {
                let p = e.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
    true
}

/// Stage ONLY `dep-graph.bin` and `query-cache.bin` (never `work-products.bin`,
/// `.rmeta`, or `.o`) from `src_sess` into `dst_crate_dir`, creating the
/// sibling `.lock` file and verifying/adopting `dep-graph.bin`'s `RSIC` header
/// + 8-byte option mark according to `mode`.
fn stage_inc_session_from_dir(
    src_sess: &Path,
    sname: &OsStr,
    dst_crate_dir: &Path,
    id: &IncIdentity,
    mode: MarkAdoption,
    clones: bool,
) -> bool {
    if !clones && session_bin_bytes(src_sess) > DIAG_INC_COPY_CAP_BYTES {
        return false;
    }
    if fs::create_dir_all(dst_crate_dir).is_err() {
        return false;
    }
    let Ok(tmp) = tempfile::Builder::new()
        .prefix(".jato-inc-seed-")
        .tempdir_in(dst_crate_dir)
    else {
        return false;
    };
    let tmp_path = tmp.keep();
    let mut copied_dg = false;
    let Ok(files) = fs::read_dir(src_sess) else {
        let _ = fs::remove_dir_all(&tmp_path);
        return false;
    };
    for f in files.flatten() {
        let fname = f.file_name();
        let src_file = f.path();
        if !is_diag_inc_table(&fname) {
            continue;
        }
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
    if !copied_dg || !adopt_dep_graph_mark(&tmp_path.join("dep-graph.bin"), id, mode) {
        let _ = fs::remove_dir_all(&tmp_path);
        return false;
    }
    finalize_staged_inc_session(dst_crate_dir, &tmp_path, sname)
}

/// Stage ONLY `dep-graph.bin` and `query-cache.bin` (never `work-products.bin`,
/// `.rmeta`, or `.o`) from preloaded BLAKE3-verified CAS `saved state`
/// manifests (`plan.state_recipe`) when the target directory has no local
/// incremental session yet (e.g. a restored sibling worktree whose original
/// checkout was deleted).
fn stage_inc_session_from_cas_manifests(
    store: &Store,
    lots: &[(Digest, Manifest)],
    dst_crate_dir: &Path,
    id: &IncIdentity,
    clones: bool,
) -> Option<Digest> {
    for (candidate_key, manifest) in lots {
        let mut sname: Option<OsString> = None;
        let mut bin_files: Vec<(&crate::manifest::Output, OsString)> = Vec::new();
        let mut total_bytes: u64 = 0;
        let mut matches_dir = true;
        for file in &manifest.saved {
            let Some(fname) = file.path.file_name() else {
                matches_dir = false;
                break;
            };
            let Some(sess_dir) = file.path.parent() else {
                matches_dir = false;
                break;
            };
            let Some(crate_dir) = sess_dir.parent() else {
                matches_dir = false;
                break;
            };
            if crate_dir.file_name() != Some(OsStr::new(&id.dir_name)) {
                matches_dir = false;
                break;
            }
            let Some(sn) = sess_dir.file_name() else {
                matches_dir = false;
                break;
            };
            if !sn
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
            if is_diag_inc_table(fname) {
                total_bytes = total_bytes.saturating_add(file.size);
                bin_files.push((file, fname.to_os_string()));
            }
        }
        let Some(sname) = sname else {
            continue;
        };
        if !matches_dir || bin_files.is_empty() {
            continue;
        }
        if !clones && total_bytes > DIAG_INC_COPY_CAP_BYTES {
            continue;
        }
        if fs::create_dir_all(dst_crate_dir).is_err() {
            return None;
        }
        let Ok(tmp) = tempfile::Builder::new()
            .prefix(".jato-inc-cas-")
            .tempdir_in(dst_crate_dir)
        else {
            return None;
        };
        let tmp_path = tmp.keep();
        let mut ok = true;
        let mut has_dg = false;
        for (file, fname) in &bin_files {
            if fname == OsStr::new("dep-graph.bin") {
                has_dg = true;
            }
            let dest = tmp_path.join(fname);
            if !store
                .materialize_raw_object(&file.digest, file.size, 0o600, &dest)
                .unwrap_or(false)
            {
                ok = false;
                break;
            }
        }
        if !ok
            || !has_dg
            || !adopt_dep_graph_mark(
                &tmp_path.join("dep-graph.bin"),
                id,
                MarkAdoption::SameOptionsDifferentRoot,
            )
        {
            let _ = fs::remove_dir_all(&tmp_path);
            continue;
        }
        if finalize_staged_inc_session(dst_crate_dir, &tmp_path, &sname) {
            return Some(*candidate_key);
        }
    }
    None
}

/// The sources that saved state was made of, by a digest of the name each,
/// with how the digest of its contents begins. Several checks may have left
/// state for one crate, and the one with the nearest sources leaves the
/// compiler the least to do. Nothing else goes by this.
#[derive(Default)]
struct SeenSources(HashMap<[u8; 8], [u8; 8]>);

impl SeenSources {
    fn start(digest: &Digest) -> [u8; 8] {
        *digest.first_chunk().unwrap()
    }

    fn of<'a>(sources: impl Iterator<Item = (&'a Path, &'a Digest)>) -> Self {
        Self(
            sources
                .map(|(path, digest)| {
                    let name = blake3::hash(path.as_os_str().as_bytes());
                    (Self::start(name.as_bytes()), Self::start(digest))
                })
                .collect(),
        )
    }

    /// What a plan says its compiler read. The state that compiler saved
    /// was made of the same.
    fn recorded(plan: &CheckPlan) -> Self {
        Self::of(plan.sources.iter().map(|s| (&*s.rel_path, &s.digest)))
    }

    fn read(crate_dir: &Path) -> Option<Self> {
        let bytes = fs::read(crate_dir.join(DIAG_INC_SEEN_FILE)).ok()?;
        let (pairs, []) = bytes.as_chunks::<16>() else {
            return None;
        };
        let half = |pair: &[u8; 16], at: usize| *pair[at..].first_chunk().unwrap();
        let seen: HashMap<_, _> = pairs.iter().map(|p| (half(p, 0), half(p, 8))).collect();
        (!seen.is_empty()).then_some(Self(seen))
    }

    fn write(&self, crate_dir: &Path) {
        let mut pairs: Vec<_> = self.0.iter().map(|(a, b)| [*a, *b].concat()).collect();
        pairs.sort_unstable();
        let _ = fs::write(crate_dir.join(DIAG_INC_SEEN_FILE), pairs.concat());
    }

    /// How many of the sources are other ones now.
    fn apart(&self, now: &Self) -> usize {
        now.0
            .iter()
            .filter(|(name, digest)| self.0.get(*name) != Some(*digest))
            .count()
    }
}

struct SeededInc {
    dir_name: String,
    seeded: bool,
    /// Whose state it is, for whoever wonders how long a check took.
    from: String,
    cas_key: Option<Digest>,
    restated_counter: Option<&'static str>,
}

/// Seed `overlay/inc/<inc_dir_name>` with `.bin` incremental query tables
/// (never `work-products.bin`, `.rmeta`, or `.o`) matching `plan`'s exact
/// probed `<crate>-<base36>` directory, `RSIC` compiler header, and metadata-only
/// compiler options:
/// 1. Same worktree's `effective_target/<profile>/incremental/<inc_dir_name>`
///    whenever newer than `overlay/inc/`, ONLY if `dep-graph.bin`'s 8-byte mark
///    already matches `id.mark`, `plan.captured_inc_mark` for a local
///    metadata-only plan, or the compiler-probed mark of this exact plan shown
///    its workspace elsewhere (when `.jato-shown.<crate>` is present) or
///    mounted-told (when `plan` was captured in another target), rejecting
///    `--emit=link` and option-mismatched dirs.
/// 2. When `overlay/inc/<inc_dir_name>` has no valid session yet:
///    - (2a) `plan.captured_target_dir` when `plan.is_metadata_only` and
///      `dep-graph.bin`'s mark matches `plan.captured_inc_mark` (or the probed
///      `shown` mark when `.jato-shown.<crate>` is present there),
///    - (2b) Jato's BLAKE3-verified CAS `saved state` (`plan.state_recipe`) when
///      `plan.is_metadata_only`,
///    - (2c) a `.jato-inc-v2` sibling diag overlay whose `.jato-opts` matches
///      `diag_inc_opts_hash(plan)`.
///
/// Returns the verified directory name, whether a session was seeded, and any
/// CAS key or restatement counter to attribute.
#[allow(clippy::too_many_arguments)]
fn seed_overlay_inc_for_crate(
    store: &Store,
    marks: &mut ProbeMarks,
    budget: &DiagBudget,
    overlay_inc: &Path,
    workspace_root: &Path,
    effective_target: &Path,
    reloc_roots: &Roots,
    plan: &CheckPlan,
    id: IncIdentity,
    clones: bool,
    extra_args: &[OsString],
) -> Option<SeededInc> {
    let opts_hash = diag_inc_opts_hash(plan, extra_args);
    let opts_before = diag_inc_opts_hash_before(plan, extra_args);
    let same_opts = |stored: Option<&[u8]>| {
        stored.is_some_and(|stored| stored == opts_hash || stored == opts_before)
    };
    let dst_crate_dir = overlay_inc.join(&id.dir_name);
    let previous = fs::read(dst_crate_dir.join(DIAG_INC_OPTS_FILE)).ok();
    if previous.as_deref() == Some(REJECTED_SESSION) {
        return Some(SeededInc {
            dir_name: id.dir_name,
            seeded: false,
            from: "none, the compiler refused it here".to_owned(),
            cas_key: None,
            restated_counter: None,
        });
    }
    let existing_mtime = newest_completed_session(&dst_crate_dir).and_then(|(mt, _, _)| {
        if same_opts(previous.as_deref()) {
            Some(mt)
        } else {
            let _ = fs::remove_dir_all(&dst_crate_dir);
            None
        }
    });
    let profile = profile_dir_of(&plan.profile_deps_rel);
    let write_opts = |dir: &Path, seen: Option<&SeenSources>| {
        let _ = write_atomic_bytes(&dir.join(DIAG_INC_OPTS_FILE), &opts_hash);
        match seen {
            Some(seen) => seen.write(dir),
            None => drop(fs::remove_file(dir.join(DIAG_INC_SEEN_FILE))),
        }
    };
    let recorded = SeenSources::recorded(plan);
    let live: Vec<_> = plan
        .sources
        .iter()
        .filter_map(|source| {
            let path = &*source.rel_path;
            let digest = live_file_digest(workspace_root, path, store.stamps(), &BTreeMap::new());
            Some((path, digest?))
        })
        .collect();
    let now = SeenSources::of(live.iter().map(|(path, digest)| (*path, digest)));
    let own = existing_mtime.and_then(|_| SeenSources::read(&dst_crate_dir));
    let described = |whose: &str, seen: Option<&SeenSources>| match seen.map(|s| s.apart(&now)) {
        Some(1) => format!("{whose}, 1 source differs"),
        Some(n) => format!("{whose}, {n} sources differ"),
        None => whose.to_owned(),
    };
    let can_restate_alt = extra_args.is_empty()
        && plan.is_metadata_only
        && crate::command::saved_state_wanted()
        && (plan.state_recipe.is_some() || plan.captured_inc_mark.is_some());
    let mut try_alt_dir = |src_sess: &Path,
                           sname: &OsStr,
                           inc_root: &Path,
                           target_for_mount: &Path,
                           check_mounted_told: bool|
     -> Option<&'static str> {
        if !can_restate_alt {
            return None;
        }
        let cur_mark = read_dep_graph_mark(&src_sess.join("dep-graph.bin"), &id.header)?;
        let target_mp = crate::mount::available(&store.dir)?;
        let shown_marker = crate::command::shown_here(inc_root, &plan.crate_name);
        if fs::symlink_metadata(&shown_marker).is_ok() {
            let work_mp = crate::mount::work_mountpoint(&target_mp);
            if let Some(shown_mark) = learn_diag_alt_mark(
                store,
                marks,
                budget,
                plan,
                workspace_root,
                target_for_mount,
                &id.header,
                DiagAltMark::Shown {
                    target_mp: &target_mp,
                    work_mp: &work_mp,
                },
            ) && cur_mark == shown_mark
                && stage_inc_session_from_dir(
                    src_sess,
                    sname,
                    &dst_crate_dir,
                    &id,
                    MarkAdoption::ExactOrCaptured(Some(shown_mark)),
                    clones,
                )
            {
                crate::command::log(
                    "diag",
                    format_args!(
                        "took up shown incremental state for {} from {}",
                        plan.crate_name,
                        inc_root.display()
                    ),
                );
                return Some("diag_inc_shown_restated");
            }
        }
        if check_mounted_told
            && let Some(mounted_mark) = learn_diag_alt_mark(
                store,
                marks,
                budget,
                plan,
                workspace_root,
                target_for_mount,
                &id.header,
                DiagAltMark::MountedTold {
                    target_mp: &target_mp,
                },
            )
            && cur_mark == mounted_mark
            && stage_inc_session_from_dir(
                src_sess,
                sname,
                &dst_crate_dir,
                &id,
                MarkAdoption::ExactOrCaptured(Some(mounted_mark)),
                clones,
            )
        {
            crate::command::log(
                "diag",
                format_args!(
                    "took up mounted incremental state for {} from {}",
                    plan.crate_name,
                    inc_root.display()
                ),
            );
            return Some("diag_inc_mounted_restated");
        }
        None
    };

    // Priority 1: local checkout's Cargo incremental session for this exact
    // `<crate>-<base36>` dir whenever newer than `overlay/inc/` AND its 8-byte
    // mark proves it came from metadata-only compilation with the same options.
    let local_inc_root = effective_target.join(&profile).join("incremental");
    let local_src_dir = local_inc_root.join(&id.dir_name);
    let local_mode = MarkAdoption::ExactOrCaptured(
        (extra_args.is_empty()
            && plan.is_metadata_only
            && plan.captured_target_dir == effective_target)
            .then_some(plan.captured_inc_mark)
            .flatten(),
    );
    if let Some((src_mt, sname, src_sess)) = newest_completed_session(&local_src_dir)
        && existing_mtime.is_none_or(|em| src_mt > em)
    {
        if stage_inc_session_from_dir(&src_sess, &sname, &dst_crate_dir, &id, local_mode, clones) {
            write_opts(&dst_crate_dir, Some(&recorded));
            return Some(SeededInc {
                dir_name: id.dir_name,
                seeded: true,
                from: described("Cargo's compiler here", Some(&recorded)),
                cas_key: None,
                restated_counter: None,
            });
        }
        if let Some(counter) = try_alt_dir(
            &src_sess,
            &sname,
            &local_inc_root,
            effective_target,
            plan.captured_target_dir != effective_target || plan.captured_inc_mark.is_none(),
        ) {
            write_opts(&dst_crate_dir, Some(&recorded));
            return Some(SeededInc {
                dir_name: id.dir_name,
                seeded: true,
                from: described("Cargo's compiler here", Some(&recorded)),
                cas_key: None,
                restated_counter: Some(counter),
            });
        }
        // Whoever wonders why a first check takes long sees it here.
        let mark = read_dep_graph_mark(&src_sess.join("dep-graph.bin"), &id.header);
        crate::command::log(
            "diag",
            format_args!(
                "the state Cargo's compiler saved for {} in {} is not this compiler's: marked {mark:?}, wanted {:?} or {:?}",
                plan.crate_name,
                src_sess.display(),
                id.mark,
                plan.captured_inc_mark
            ),
        );
    }

    // If `overlay/inc/` already has a session at least as new as this
    // `CheckPlan` (e.g. from recent edits on this lane's branch), keep it
    // untouched. Otherwise (empty overlay OR stale overlay predating a newer
    // restored/merged `CheckPlan`), check authenticated metadata-only sources
    // (`captured_target_dir`, sibling overlays, CAS `state_recipe`) and refresh
    // whenever a strictly newer session exists.
    let existing_secs = existing_mtime
        .and_then(|mt| mt.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    if existing_mtime.is_some() && existing_secs >= plan.recorded_at_secs {
        return Some(SeededInc {
            dir_name: id.dir_name,
            seeded: false,
            from: described("a check here", own.as_ref()),
            cas_key: None,
            restated_counter: None,
        });
    }

    // Since then a command was recorded here. If it came with other sources,
    // as after a merge, state that was made of nearer ones is the better
    // start. Of equally near ones what lies here stays, and so does what
    // lies here without a note: the check it is used for leaves one.
    let own_apart = existing_mtime.map(|_| own.as_ref().map_or(0, |seen| seen.apart(&now)));
    let nearer = |apart: usize| own_apart.is_none_or(|own| apart < own);
    let recorded_apart = recorded.apart(&now);

    // Priority 2a: sibling worktree's `captured_target_dir` if still on disk,
    // strictly gated on metadata-only plan + matching `captured_inc_mark` (or
    // probed `shown` mark when `.jato-shown.<crate>` is present there), and
    // newer than any existing stale session in `overlay/inc/`.
    if extra_args.is_empty()
        && plan.is_metadata_only
        && (plan.captured_inc_mark.is_some() || plan.state_recipe.is_some())
        && plan.captured_target_dir != effective_target
    {
        let cap_inc_root = plan.captured_target_dir.join(&profile).join("incremental");
        let cap_src_dir = cap_inc_root.join(&id.dir_name);
        if let Some((_, sname, src_sess)) = newest_completed_session(&cap_src_dir)
            && nearer(recorded_apart)
        {
            if stage_inc_session_from_dir(
                &src_sess,
                &sname,
                &dst_crate_dir,
                &id,
                MarkAdoption::ExactOrCaptured(plan.captured_inc_mark),
                clones,
            ) {
                write_opts(&dst_crate_dir, Some(&recorded));
                return Some(SeededInc {
                    dir_name: id.dir_name,
                    seeded: true,
                    from: described(
                        "Cargo's compiler in another target directory",
                        Some(&recorded),
                    ),
                    cas_key: None,
                    restated_counter: None,
                });
            }
            if let Some(counter) = try_alt_dir(
                &src_sess,
                &sname,
                &cap_inc_root,
                &plan.captured_target_dir,
                false,
            ) {
                write_opts(&dst_crate_dir, Some(&recorded));
                return Some(SeededInc {
                    dir_name: id.dir_name,
                    seeded: true,
                    from: described(
                        "Cargo's compiler in another target directory",
                        Some(&recorded),
                    ),
                    cas_key: None,
                    restated_counter: Some(counter),
                });
            }
        }
    }

    // Priority 2b/2c: compare a `.jato-inc-v2` sibling diag overlay
    // (matching `.jato-opts` byte-for-byte, zero decompression) with Jato's
    // BLAKE3-verified CAS `saved state` (`plan.state_recipe`, gated on
    // `plan.is_metadata_only`). The one made of the nearest sources comes
    // first, then the fresher, with automatic fallback to the other.
    let diag_root = store.dir.join("diag");
    let mut best_sibling: Option<(usize, SystemTime, OsString, PathBuf)> = None;
    if let Ok(entries) = fs::read_dir(&diag_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == OsStr::new("shared") {
                continue;
            }
            let sib_inc = entry.path().join("inc");
            if sib_inc == overlay_inc || !sib_inc.join(DIAG_INC_VERSION_MARKER).is_file() {
                continue;
            }
            let cand_dir = sib_inc.join(&id.dir_name);
            if !same_opts(fs::read(cand_dir.join(DIAG_INC_OPTS_FILE)).ok().as_deref()) {
                continue;
            }
            let apart = SeenSources::read(&cand_dir).map_or(usize::MAX, |seen| seen.apart(&now));
            if nearer(apart)
                && let Some((mt, sname, sess)) = newest_completed_session(&cand_dir)
                && best_sibling.as_ref().is_none_or(|(best, at, ..)| {
                    (apart, std::cmp::Reverse(mt)) < (*best, std::cmp::Reverse(*at))
                })
            {
                best_sibling = Some((apart, mt, sname, sess));
            }
        }
    }
    let cas_manifests = if extra_args.is_empty() && plan.is_metadata_only {
        plan.state_recipe
            .as_ref()
            .map(|sr| {
                crate::incremental::candidates(store, sr, reloc_roots, None)
                    .records
                    .into_iter()
                    .map(|(c, m)| (c.key, m))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // The compiler this plan is of saved the state that was kept with it.
    let cas_apart = |m: &Manifest| {
        if m.saved_at.abs_diff(plan.recorded_at_secs) <= SAVED_WITH_ITS_PLAN {
            recorded_apart
        } else {
            usize::MAX
        }
    };
    let mut cas_manifests: Vec<_> = cas_manifests
        .into_iter()
        .filter(|(_, m)| nearer(cas_apart(m)))
        .collect();
    cas_manifests.sort_by_key(|(_, m)| (cas_apart(m), std::cmp::Reverse(m.saved_at)));
    let rank = |apart: usize, at: u64| (apart, std::cmp::Reverse(at));
    let sib_rank = best_sibling.as_ref().map(|(apart, mt, ..)| {
        let at = mt.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        rank(*apart, at)
    });
    let cas_rank = cas_manifests
        .first()
        .map(|(_, m)| rank(cas_apart(m), m.saved_at));
    let try_sib = || {
        best_sibling
            .as_ref()
            .is_some_and(|(_, _, sname, src_sess)| {
                stage_inc_session_from_dir(
                    src_sess,
                    sname,
                    &dst_crate_dir,
                    &id,
                    MarkAdoption::SameOptionsDifferentRoot,
                    clones,
                )
            })
    };
    let try_cas =
        || stage_inc_session_from_cas_manifests(store, &cas_manifests, &dst_crate_dir, &id, clones);
    let order = if cas_rank.is_none_or(|cas| sib_rank.is_some_and(|sib| sib <= cas)) {
        [true, false]
    } else {
        [false, true]
    };
    let mut seeded = false;
    let mut cas_key = None;
    for use_sib in order {
        if use_sib {
            if try_sib() {
                seeded = true;
                break;
            }
        } else if let Some(key) = try_cas() {
            seeded = true;
            cas_key = Some(key);
            break;
        }
    }
    if seeded {
        let from_cache = cas_key
            .and_then(|key| cas_manifests.iter().find(|(k, _)| *k == key))
            .map(|(_, m)| cas_apart(m) != usize::MAX);
        let (from, seen) = match (from_cache, &best_sibling) {
            (Some(of_this_plan), _) => ("the cache", of_this_plan.then_some(recorded)),
            (None, Some((_, _, _, session))) => (
                "a check in another checkout",
                session.parent().and_then(SeenSources::read),
            ),
            (None, None) => ("another place", None),
        };
        write_opts(&dst_crate_dir, seen.as_ref());
        return Some(SeededInc {
            dir_name: id.dir_name,
            seeded: true,
            from: described(from, seen.as_ref()),
            cas_key,
            restated_counter: None,
        });
    }

    Some(SeededInc {
        dir_name: id.dir_name,
        seeded: false,
        from: if existing_mtime.is_some() {
            described("a check here", own.as_ref())
        } else {
            "none".to_owned()
        },
        cas_key: None,
        restated_counter: None,
    })
}

#[derive(Serialize, Deserialize)]
struct DiagRmetaMeta {
    // Only skip loading a verdict for dependencies whose successful
    // compile produced no diagnostics, before applying display filters.
    #[serde(default)]
    quiet: bool,
    observed: CompilerInputs,
    version: u32,
    fingerprint: Digest,
    location: Option<Digest>,
    rmeta_digest: Digest,
    rmeta_size: u64,
    /// Workspace-relative files read by `rustc` (from `.d` depfile) that were
    /// not already listed in `plan.sources` (such as newly added modules),
    /// verified against live disk/editor bytes on every reuse hit.
    extra_sources: Vec<(PathBuf, Digest)>,
}

fn live_file_digest(
    workspace_root: &Path,
    rel: &Path,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
) -> Option<Digest> {
    let full = workspace_root.join(rel);
    if let Some(buf) = editor_buffers.get(&full) {
        return Some(*blake3::hash(buf.as_bytes()).as_bytes());
    }
    digest_file_fast(&full, stamps)
}

/// The raw digest and the two observed attributes of one ordinary file.
/// A compiler input, the unit fingerprint and a verdict's coverage list
/// can all refer to the same source. Share an inspection only during the
/// lookup for this plan, before any compiler runs.
struct FingerprintedFile {
    digest: Digest,
    mode: u16,
    links: u64,
}

#[derive(Default)]
pub(crate) struct FingerprintedSources<'a> {
    files: HashMap<&'a OsStr, FingerprintedFile>,
}

impl<'a> FingerprintedSources<'a> {
    pub(crate) fn digest(&self, rel: &Path) -> Option<Digest> {
        self.files.get(rel.as_os_str()).map(|f| f.digest)
    }

    // The two fingerprints feed the same ordered names and file bytes.
    // Only regular files can supply an earlier stamp for this lookup.
    // Hash editor buffers, cold files and links through the full check.
    pub(crate) fn feed(
        &mut self,
        h: &mut blake3::Hasher,
        sources: &'a [SourceEntry],
        work: &Path,
        stamps: &crate::stamps::StampCache,
        editor: &BTreeMap<PathBuf, String>,
    ) -> Option<()> {
        h.update(&(sources.len() as u64).to_le_bytes());
        for chunk in sources.chunks(PLAN_BATCH) {
            let mut reads = read_plan_batch(
                chunk,
                |_| true,
                |src| {
                    let path = work.join(&src.rel_path);
                    if editor.contains_key(&path) {
                        return None;
                    }
                    let meta = fs::symlink_metadata(&path).ok()?;
                    if !meta.is_file() {
                        return None;
                    }
                    let digest = stamps.get(&Stamp::of(&meta))?;
                    Some(FingerprintedFile {
                        digest,
                        mode: crate::observe::file_mode(&meta),
                        links: meta.nlink(),
                    })
                },
            )
            .into_iter()
            .peekable();
            for (i, src) in chunk.iter().enumerate() {
                let name = src.rel_path.as_os_str();
                h.update(&(name.len() as u64).to_le_bytes());
                h.update(name.as_bytes());
                let digest =
                    if let Some(file) = reads.next_if(|(at, _)| *at == i).and_then(|(_, v)| v) {
                        self.remember(name, file)
                    } else {
                        self.inspect(work, &src.rel_path, stamps, editor)?
                    };
                h.update(&digest);
            }
        }
        Some(())
    }

    fn remember(&mut self, name: &'a OsStr, file: FingerprintedFile) -> Digest {
        let digest = file.digest;
        if self.files.len() < SourceDigests::MAX_SOURCES {
            self.files.insert(name, file);
        }
        digest
    }

    fn inspect(
        &mut self,
        work: &Path,
        rel: &'a Path,
        stamps: &crate::stamps::StampCache,
        editor: &BTreeMap<PathBuf, String>,
    ) -> Option<Digest> {
        let path = work.join(rel);
        if let Some(buf) = editor.get(&path) {
            return Some(*blake3::hash(buf.as_bytes()).as_bytes());
        }
        // A link needs separate checks of its text and referent. Even
        // identical bytes on disk cannot stand in for an editor buffer.
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() {
            return meta.is_symlink().then(|| digest_file_fast(&path, stamps))?;
        }
        let digest = digest_stamped_file(&path, Stamp::of(&meta), stamps)?;
        Some(self.remember(
            rel.as_os_str(),
            FingerprintedFile {
                digest,
                mode: crate::observe::file_mode(&meta),
                links: meta.nlink(),
            },
        ))
    }

    fn matches_guard(&self, guard: &GuardFile) -> Option<bool> {
        let file = self.files.get(guard.rel_path.as_os_str())?;
        let digest = match guard.check {
            GuardCheck::ObservedFile => guarded_file(file.digest, file.mode, file.links),
            GuardCheck::Attributes => guarded_file([0; 32], file.mode, file.links),
            _ => return None,
        };
        Some(guard.digest == Some(digest))
    }
}

#[allow(clippy::too_many_arguments)]
fn diag_unit_fingerprint<'a>(
    plan: &'a CheckPlan,
    sources: &mut FingerprintedSources<'a>,
    workspace_root: &Path,
    effective_target: &Path,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
    produced_rmeta_digests: &HashMap<String, Digest>,
    verified_live_ws_deps: &HashMap<PathBuf, Digest>,
    expected_ws_rmeta: &HashMap<PathBuf, (Digest, u64, u32)>,
    materialized_digests: &HashMap<PathBuf, Digest>,
    rebuilt_stems: &HashSet<&str>,
    has_out_dir_materialized: bool,
    extra_args: &[OsString],
) -> Option<Digest> {
    let mut h = blake3::Hasher::new_derive_key("jato diag rmeta v2");
    crate::overlay::hash_compiler_env(&mut h, &plan.env_defaults);
    if let Some(alias) = plan.target_alias {
        h.update(&alias);
    }
    let feed = |h: &mut blake3::Hasher, b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    h.update(&plan.plan_key_hash());
    h.update(&[if has_out_dir_materialized {
        crate::command::REDIRECTED_OUT_DIR_EPOCH
    } else {
        0
    }]);
    feed(&mut h, plan.program.as_os_str().as_bytes());
    h.update(&plan.rustc_stamp);
    h.update(&(plan.args.len() as u64).to_le_bytes());
    for arg in &plan.args {
        feed(&mut h, arg);
    }
    feed(&mut h, plan.cwd.as_os_str().as_bytes());
    h.update(&(plan.env.len() as u64).to_le_bytes());
    for (k, v) in &plan.env {
        feed(&mut h, k);
        feed(&mut h, v);
    }
    h.update(&(plan.guard_files.len() as u64).to_le_bytes());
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
    h.update(&(plan.watched_env.len() as u64).to_le_bytes());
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
    sources.feed(
        &mut h,
        &plan.sources,
        workspace_root,
        stamps,
        editor_buffers,
    )?;
    h.update(&(plan.externs.len() as u64).to_le_bytes());
    let mut extern_rels: HashSet<&Path> = HashSet::new();
    for ext in &plan.externs {
        extern_rels.insert(ext.target_rel.as_path());
        feed(&mut h, ext.name.as_bytes());
        feed(&mut h, ext.stem.as_bytes());
        let d = if rebuilt_stems.contains(ext.stem.as_str()) {
            *produced_rmeta_digests.get(&ext.stem)?
        } else {
            produced_rmeta_digests
                .get(&ext.stem)
                .copied()
                .or_else(|| verified_live_ws_deps.get(&ext.target_rel).copied())
                .or_else(|| expected_ws_rmeta.get(&ext.target_rel).map(|x| x.0))
                .or_else(|| materialized_digests.get(&ext.target_rel).copied())
                .or_else(|| {
                    let p = effective_target.join(&ext.target_rel);
                    digest_file_fast(&p, stamps).or_else(|| {
                        (p.extension() == Some(OsStr::new("rlib")))
                            .then(|| digest_file_fast(&p.with_extension("rmeta"), stamps))
                            .flatten()
                    })
                })?
        };
        h.update(&d);
    }
    // Include all remaining non-extern target deps (OUT_DIR generated files,
    // proc-macro `.so`s, transitive workspace/registry crates), substituting
    // fresh digests for any rebuilt transitive upstream crates.
    let mut non_extern_deps: Vec<&TargetDep> = plan
        .target_deps
        .iter()
        .filter(|dep| !extern_rels.contains(dep.rel_path.as_path()))
        .collect();
    non_extern_deps.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    h.update(&(non_extern_deps.len() as u64).to_le_bytes());
    for dep in non_extern_deps {
        feed(&mut h, dep.rel_path.as_os_str().as_bytes());
        // Only substitute artifacts represented by an edge in the
        // compiler graph. A linked test can observe the old executable
        // with its very own stem. That is a file, not upstream metadata.
        let d = if let Some((st, _)) = artifact_crate_name(&dep.rel_path)
            && rebuilt_stems.contains(st)
        {
            *produced_rmeta_digests.get(st)?
        } else {
            verified_live_ws_deps
                .get(&dep.rel_path)
                .copied()
                .or_else(|| expected_ws_rmeta.get(&dep.rel_path).map(|x| x.0))
                .or_else(|| materialized_digests.get(&dep.rel_path).copied())
                .or_else(|| digest_file_fast(&effective_target.join(&dep.rel_path), stamps))
                .unwrap_or(dep.digest)
        };
        h.update(&d);
    }
    if !extra_args.is_empty() {
        feed(&mut h, b"extra_args");
        h.update(&(extra_args.len() as u64).to_le_bytes());
        for arg in extra_args {
            feed(&mut h, arg.as_os_str().as_bytes());
        }
    }
    Some(*h.finalize().as_bytes())
}

/// A downstream verdict only needs a verified digest. Keep no file
/// descriptor across waves and check the source again when a compiler
/// actually needs a private copy in its search path.
struct CachedRmeta {
    src: PathBuf,
    size: u64,
    digest: Digest,
}

impl CachedRmeta {
    fn stage(&self, store: &Store, dst: &Path) -> Option<Digest> {
        store.restore_diag_metadata(&self.src, dst, self.size, self.digest)?;
        Some(self.digest)
    }
}

#[allow(clippy::too_many_arguments)]
fn try_reuse_cached_rmeta(
    require_quiet: bool,
    meta_path: &Path,
    rmeta_src: &Path,
    expected_fp: Digest,
    roots: (&Path, &Path),
    store: &Store,
    editor_buffers: &BTreeMap<PathBuf, String>,
    sources: &FingerprintedSources<'_>,
) -> Option<CachedRmeta> {
    let (workspace_root, effective_target) = roots;
    let (meta, _, access) = DirectRecord::Metadata.load::<DiagRmetaMeta>(meta_path)?;
    if meta.version != DIAG_RESULT_EPOCH
        || (require_quiet && !meta.quiet)
        || meta.fingerprint != expected_fp
        || meta
            .location
            .is_some_and(|loc| loc != crate::overlay::location(workspace_root, effective_target))
        || !meta.observed.holds_with_sources(
            workspace_root,
            effective_target,
            store.stamps(),
            Some(editor_buffers),
            sources,
        )
    {
        return None;
    }
    for (rel, expected_d) in &meta.extra_sources {
        if live_file_digest(workspace_root, rel, store.stamps(), editor_buffers)
            != Some(*expected_d)
        {
            return None;
        }
    }
    store.verified_overlay_file(rmeta_src, meta.rmeta_size, meta.rmeta_digest, None)?;
    // The sweeper groups the pair. Touching the payload on a hit would
    // invalidate the stamp we just verified and force another full hash.
    access.refresh(OVERLAYS.max_age);
    Some(CachedRmeta {
        src: rmeta_src.to_owned(),
        size: meta.rmeta_size,
        digest: meta.rmeta_digest,
    })
}

pub(crate) fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::Builder::new()
        .prefix(".jato-meta-")
        .tempfile_in(parent)?;
    io::Write::write_all(temp.as_file_mut(), bytes)?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Discovery may ignore an entire target or Git directory. A compiler
/// dependency in the same directory is still an input, including one
/// introduced after Cargo recorded the plan. Keep a single verified list
/// for both cache records. Unrepresented external files prevent reuse.
fn diagnostic_sources(
    plan: &CheckPlan,
    deps: &Depfile,
    workspace: &Path,
    target: &Path,
    overlay: &Path,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
) -> Option<Vec<(PathBuf, Digest)>> {
    let mut sources = Vec::with_capacity(deps.files.len());
    for path in &deps.files {
        if let Ok(rel) = path.strip_prefix(workspace) {
            let digest = live_file_digest(workspace, rel, stamps, editor_buffers)?;
            sources.push((rel.to_owned(), digest));
            continue;
        }
        // Only a generated input actually present in the compiler plan
        // is covered by the target digests in diag_unit_fingerprint.
        let rel = path
            .strip_prefix(target)
            .or_else(|_| path.strip_prefix(overlay))
            .ok()?;
        if !rel.starts_with(plan.out_dir_rel.as_ref()?)
            || !plan.target_deps.iter().any(|dep| dep.rel_path == rel)
        {
            return None;
        }
    }
    sources.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    (!sources.is_empty()).then_some(sources)
}

#[allow(clippy::too_many_arguments)]
fn save_cached_rmeta(
    plan: &CheckPlan,
    quiet: bool,
    fp: Digest,
    rmeta_path: &Path,
    deps: &Depfile,
    overlay_cache_dir: &Path,
    shared_root: &Path,
    workspace_root: &Path,
    effective_target: &Path,
    sources: Option<&[(PathBuf, Digest)]>,
    observed: Option<&CompilerInputs>,
    stamps: &crate::stamps::StampCache,
    allow_shared: bool,
) -> Option<Digest> {
    let roots = [
        workspace_root,
        effective_target,
        overlay_cache_dir.parent().unwrap_or(overlay_cache_dir),
    ];
    let (rmeta_digest, rmeta_stamp, names) =
        scan::digest_file(rmeta_path, &roots.map(|p| p.as_os_str().as_bytes())).ok()?;
    stamps.put(&rmeta_stamp, rmeta_digest);

    let (Some(sources), Some(observed)) = (sources, observed) else {
        return Some(rmeta_digest);
    };
    let known: HashSet<&Path> = plan.sources.iter().map(|s| s.rel_path.as_path()).collect();
    let extra_sources = sources
        .iter()
        .filter(|(rel, _)| !known.contains(rel.as_path()))
        .cloned()
        .collect();
    let rmeta_size = rmeta_stamp.size;
    let portable = allow_shared
        && !deps.location_dependent
        && observed.relocatable()
        && !names.contains(&true);

    let meta = DiagRmetaMeta {
        quiet,
        observed: observed.clone(),
        version: DIAG_RESULT_EPOCH,
        fingerprint: fp,
        location: (!portable).then(|| crate::overlay::location(workspace_root, effective_target)),
        rmeta_digest,
        rmeta_size,
        extra_sources,
    };
    let Some(meta_bytes) = DirectRecord::Metadata.encode(&meta, &[]) else {
        // The compiler still produced useful metadata for this wave.
        return Some(rmeta_digest);
    };

    // 1. Always save into the per-worktree overlay cache for instant reuse on
    //    subsequent `jato diag` calls against downstream crates.
    let local_rmeta = overlay_cache_dir.join(format!("{}.rmeta", plan.produced_stem));
    let local_meta = overlay_cache_dir.join(format!("{}.meta", plan.produced_stem));
    if crate::cas::clone_or_copy_file(rmeta_path, &local_rmeta).is_ok() {
        let _ = write_atomic_bytes(&local_meta, &meta_bytes);
    }

    // 2. When portable (no embedded checkout/target paths and no unsaved editor
    //    buffers), also publish into `<cache>/diag/shared/` so sibling worktrees
    //    at the same upstream content reflink it in <1 ms!
    if portable {
        let hex = blake3::Hash::from(fp).to_hex();
        let shard = shared_root.join(&hex[..2]);
        let shared_rmeta = shard.join(format!("{hex}.rmeta"));
        let shared_meta = shard.join(format!("{hex}.meta"));
        // A compiler run can follow a rejected pair, even when both
        // names exist. Replace the payload first. A concurrent reader
        // can only accept it together with the matching sidecar digest.
        if crate::cas::clone_or_copy_file(rmeta_path, &shared_rmeta).is_ok() {
            let _ = write_atomic_bytes(&shared_meta, &meta_bytes);
        }
    }

    Some(rmeta_digest)
}

#[derive(Serialize, Deserialize)]
struct DiagVerdict {
    observed: CompilerInputs,
    version: u32,
    fingerprint: Digest,
    location: Option<Digest>,
    success: bool,
    /// All workspace-relative files from `rustc`'s `.d` depfile with exact
    /// BLAKE3 digests verified live on every reuse hit and added to
    /// `covered_files` so Step 7 coverage checks stay 100% intact.
    dep_sources: Vec<(PathBuf, Digest)>,
}

// A local verdict can name this checkout or target. It cannot be
// recovered from the shared store when the user undoes a broken edit.
// Keep at most one of each outcome per stem. Both go through the same
// fingerprint, location and observed input checks on every lookup.
fn local_verdict_path(cache: &Path, stem: &str, success: bool) -> PathBuf {
    let suffix = if success { "verdict" } else { "error.verdict" };
    cache.join(format!("{stem}.{suffix}"))
}

#[allow(clippy::too_many_arguments)]
fn try_reuse_cached_verdict(
    verdict_path: &Path,
    expected_fp: Digest,
    workspace_root: &Path,
    effective_target: &Path,
    canon_cwd: &Path,
    filter_set: &HashSet<PathBuf>,
    max_sev: u8,
    source_label: &str,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
    sources: &FingerprintedSources<'_>,
) -> Option<(bool, ParsedRustcDiags, Vec<PathBuf>)> {
    // Parse the original rustc bytes for this caller's paths and severity.
    let (verdict, stderr, access) = DirectRecord::Verdict.load::<DiagVerdict>(verdict_path)?;
    if verdict.version != DIAG_RESULT_EPOCH
        || verdict.fingerprint != expected_fp
        || verdict
            .location
            .is_some_and(|loc| loc != crate::overlay::location(workspace_root, effective_target))
        || verdict.dep_sources.is_empty()
        || !verdict.observed.holds_with_sources(
            workspace_root,
            effective_target,
            stamps,
            Some(editor_buffers),
            sources,
        )
    {
        return None;
    }
    let mut covered = Vec::with_capacity(verdict.dep_sources.len());
    for (rel, expected_d) in &verdict.dep_sources {
        let digest = sources
            .digest(rel)
            .or_else(|| live_file_digest(workspace_root, rel, stamps, editor_buffers));
        if digest != Some(*expected_d) {
            return None;
        }
        covered.push(workspace_root.join(rel));
    }
    let parsed = parse_rustc_json_diagnostics(
        &stderr,
        workspace_root,
        canon_cwd,
        filter_set,
        max_sev,
        source_label,
    );
    if parsed.fallback != RustcFallback::None {
        return None;
    }
    if !verdict.success && !parsed.saw_filtered_error && !parsed.saw_other_error {
        return None;
    }
    access.refresh(OVERLAYS.max_age);
    Some((verdict.success, parsed, covered))
}

#[allow(clippy::too_many_arguments)]
fn save_cached_verdict(
    plan: &CheckPlan,
    fp: Digest,
    success: bool,
    raw_stderr: &[u8],
    deps: &Depfile,
    overlay_cache_dir: &Path,
    shared_root: &Path,
    workspace_root: &Path,
    effective_target: &Path,
    dep_sources: Vec<(PathBuf, Digest)>,
    observed: CompilerInputs,
    allow_shared: bool,
) {
    // The local cache is per workspace. Changing only the target must
    // also miss when rustc named the old one, even in escaped JSON.
    let portable = allow_shared
        && !deps.location_dependent
        && observed.relocatable()
        && !crate::overlay::mentions_output_location(
            raw_stderr,
            &[
                workspace_root,
                effective_target,
                overlay_cache_dir.parent().unwrap_or(overlay_cache_dir),
            ],
        );
    let verdict = DiagVerdict {
        observed,
        version: DIAG_RESULT_EPOCH,
        fingerprint: fp,
        location: (!portable).then(|| crate::overlay::location(workspace_root, effective_target)),
        success,
        dep_sources,
    };
    let Some(encoded) = DirectRecord::Verdict.encode(&verdict, raw_stderr) else {
        return;
    };

    let local_verdict = local_verdict_path(overlay_cache_dir, &plan.produced_stem, success);
    let _ = write_atomic_bytes(&local_verdict, &encoded);

    if portable {
        let hex = blake3::Hash::from(fp).to_hex();
        let shard = shared_root.join(&hex[..2]);
        let shared_verdict = shard.join(format!("{hex}.verdict"));
        // Refresh a damaged record or one whose extra sources changed.
        let _ = write_atomic_bytes(&shared_verdict, &encoded);
    }
}

// ---- direct rustc / clippy-driver engine -----------------------------------

struct DiagRunResult {
    diags: Vec<DiagItem>,
    failed: bool,
    other_failed: bool,
    packages: Vec<String>,
    unchecked_packages: Vec<String>,
    targets_checked: Vec<String>,
    targets_unchecked: Vec<String>,
    targets_skipped: Vec<String>,
    unverified_files: Vec<String>,
    source_tag: &'static str,
    mode_tag: &'static str,
    /// The features are those of an earlier command that compiled
    /// these packages with others.
    recorded_features: bool,
    fallback: Option<DiagFallback>,
}

fn format_cargo_target_label(pkg: &str, kind: &str, name: &str, is_test_profile: bool) -> String {
    let pkg_crate = pkg.replace('-', "_");
    let name_norm = name.replace('-', "_");
    match kind {
        "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro" => {
            if is_test_profile {
                format!("{pkg} (lib tests)")
            } else {
                format!("{pkg} (lib)")
            }
        }
        "bin" => {
            let same = name == pkg || name_norm == pkg_crate;
            if is_test_profile {
                if same {
                    format!("{pkg} (bin tests)")
                } else {
                    format!("{pkg} (bin:{name_norm} tests)")
                }
            } else if same {
                format!("{pkg} (bin)")
            } else {
                format!("{pkg} (bin:{name_norm})")
            }
        }
        "test" => format!("{pkg} (test:{name_norm})"),
        "example" if is_test_profile => format!("{pkg} (example:{name_norm} tests)"),
        "example" => format!("{pkg} (example:{name_norm})"),
        "bench" => format!("{pkg} (bench:{name_norm})"),
        other if is_test_profile => format!("{pkg} ({other}:{name_norm} tests)"),
        other => format!("{pkg} ({other}:{name_norm})"),
    }
}

// The compiler's test harness flag is common to library and binary
// unit tests, integration tests and benchmarks. A custom Cargo target
// can also live outside its conventional directory. Use the identity
// from the same Cargo inventory that supplied the requested scope.
impl WorkspaceMetadata {
    fn target_label(&self, workspace: &Path, plan: &CheckPlan) -> Option<String> {
        let root = workspace.join(&plan.crate_root);
        let role = self.by_source.get(&root)?.as_ref()?;
        if role.name != plan.crate_name
            || self
                .manifest_to_pkg
                .get(&workspace.join(&plan.package_manifest))
                != Some(&plan.package_name)
        {
            return None;
        }
        let label = format_cargo_target_label(
            &plan.package_name,
            &role.kind,
            &role.name,
            plan.test_profile(),
        );
        (self.roots.get(&label)?.as_ref()? == &root).then_some(label)
    }
}

/// Recognize possible local dependencies for the missing-plan check.
/// Cargo alone chooses the active packages. A name can force a fallback,
/// but only a matching artifact and compiler record can prove a hit.
#[derive(Clone, Default, Debug)]
pub(crate) struct LocalCrates {
    local: HashSet<String>,
    // A renamed library has its own compiler fingerprint but its
    // build script uses the package name. These are recheck hints only.
    renamed: BTreeSet<(String, String)>,
    external: HashMap<String, HashSet<PathBuf>>,
    // A dependency outside the recorded graph can refer back into the
    // workspace through an override, or through another path package.
    opaque: HashSet<String>,
    opaque_unknown: bool,
    incomplete: bool,
}

impl LocalCrates {
    /// A fresh path override or a library with a build script can outlive
    /// its plan (including the observation of its script). Ask Cargo to
    /// revisit it during the primary fallback if it belongs to this check.
    /// Names never establish a hit or extend Cargo's package selection.
    fn missing_libraries(&self, plans: &[&CheckPlan], meta: &WorkspaceMetadata) -> Vec<String> {
        let mut names: BTreeSet<_> = self.opaque.intersection(&self.local).cloned().collect();
        names.extend(meta.scripted_libraries.iter().cloned());
        // Cargo's member inventory has no targets for ordinary path
        // dependencies outside the member set. Their scripts may also
        // have run without an observation. Ask for missing local plans
        // now, but leave ordinary members and their renamed libraries
        // alone. A name can only force a recheck, never a cache hit.
        if !self.incomplete && !meta.all_pkgs.is_empty() {
            let mut members: HashSet<_> =
                meta.all_pkgs.iter().map(|p| p.replace('-', "_")).collect();
            let aliases: Vec<_> = self
                .renamed
                .iter()
                .filter(|(_, package)| members.contains(package))
                .map(|(lib, _)| lib.clone())
                .collect();
            members.extend(aliases);
            names.extend(self.local.difference(&members).cloned());
        }
        if names.is_empty() {
            return Vec::new();
        }
        for plan in plans {
            if !plan.test_profile() && matches!(plan.target_kind.as_str(), "lib" | "proc-macro") {
                names.remove(plan.crate_name.as_str());
                names.remove(&plan.package_name.replace('-', "_"));
            }
        }
        names.into_iter().collect()
    }

    pub(crate) fn only_local_edges(&self, name: &str) -> bool {
        !self.incomplete
            && !self.opaque_unknown
            && self.local.contains(name)
            && !self.opaque.contains(name)
    }

    pub(crate) fn external_directory(&self, name: &str) -> Option<&Path> {
        let dirs = self.external.get(name)?;
        if self.incomplete || self.local.contains(name) || dirs.len() != 1 {
            return None;
        }
        dirs.iter().next().map(PathBuf::as_path)
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.incomplete || self.local.contains(name) || self.external.contains_key(name)
    }
}

/// Only the names and relative path declarations from manifests already
/// guarded by the Cargo inventory. The workspace and external locations
/// are resolved afresh on every query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Declarations {
    names: Vec<String>,
    paths: Vec<PathBuf>,
    // Path overrides precede ordinary paths. Older inventories have
    // neither field and must be read again before allowing a probe.
    #[serde(default)]
    overrides: Option<usize>,
    #[serde(default)]
    inherited: bool,
}

fn verified_toml_text(path: &Path, expected: Option<Digest>) -> Option<String> {
    use std::os::unix::fs::OpenOptionsExt;
    const MAX: u64 = 8 << 20;
    // A path override can point at a FIFO. Do not open a special
    // file or wait on a racing replacement.
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let f = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX {
        return None;
    }
    let mut text = String::new();
    f.take(MAX + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > MAX
        || expected.is_some_and(|digest| digest != *blake3::hash(text.as_bytes()).as_bytes())
    {
        return None;
    }
    Some(text)
}

impl Declarations {
    pub(crate) fn read(path: &Path, expected: Option<Digest>) -> Option<Self> {
        let text = verified_toml_text(path, expected)?;
        let manifest = text.parse::<toml::Table>().ok()?;
        let names = ["package", "project", "lib"]
            .into_iter()
            .filter_map(|key| Some(manifest.get(key)?.get("name")?.as_str()?.replace('-', "_")))
            .collect();
        let mut paths = Vec::new();
        let (overrides, inherited) = local_dependency_paths(&manifest, &mut paths);
        Some(Self {
            names,
            paths,
            overrides: Some(overrides),
            inherited,
        })
    }
}

/// Avoid realpath's readlink on every ancestor for every member.
/// One lookup can establish that the absolute spelling already names
/// the canonical file. Always resolve links and parent steps normally.
fn canonical_member(path: &Path) -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        if let Some(rest) = path.as_os_str().as_bytes().strip_prefix(b"/")
            && rest
                .split(|b| *b == b'/')
                .all(|s| !matches!(s, b"" | b"." | b".."))
            && openat2(
                CWD,
                path,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .is_ok()
        {
            return Ok(path.to_owned());
        }
    }
    path.canonicalize()
}

pub(crate) fn discover_local_repo_crates(
    workspace_root: &Path,
    configured: &[PathBuf],
    members: impl Iterator<Item = PathBuf>,
    verified: &BTreeMap<PathBuf, Declarations>,
) -> LocalCrates {
    let mut out = LocalCrates::default();
    if discover_local_crates_inner(
        workspace_root,
        members
            .map(|p| (p, false))
            .chain(configured.iter().map(|p| (p.clone(), true)))
            .collect(),
        verified,
        &mut out,
    )
    .is_none()
    {
        out.incomplete = true;
    }
    out
}

fn discover_local_crates_inner(
    root: &Path,
    mut paths: Vec<(PathBuf, bool)>,
    verified: &BTreeMap<PathBuf, Declarations>,
    out: &mut LocalCrates,
) -> Option<()> {
    let root = root.canonicalize().ok()?;
    paths.push((root.clone(), false));
    let mut known = HashMap::new();
    while let Some((path, via_override)) = paths.pop() {
        let dir = canonical_member(&path).ok()?;
        let opaque = via_override || !dir.starts_with(&root);
        // A package can also be an ordinary member. Walk its children
        // again if a later edge exposes it to a registry dependency.
        if let Some(&visited_opaque) = known.get(&dir)
            && (visited_opaque || !opaque)
        {
            continue;
        }
        known.insert(dir.clone(), opaque);
        // A direct check is an optimization. Leave extremely large or
        // unreadable declarations to Cargo instead of assuming a registry hit.
        if known.len() > 4096 {
            return None;
        }
        let live;
        let declarations = match dir.strip_prefix(&root).ok().and_then(|d| verified.get(d)) {
            Some(cached) if cached.overrides.is_some() => cached,
            _ => {
                live = Declarations::read(&dir.join("Cargo.toml"), None)?;
                &live
            }
        };
        // An inherited path can point at a different workspace root.
        // Do not guess which manifest Cargo used to resolve it.
        out.opaque_unknown |= opaque && declarations.inherited;
        if let [package, .., library] = declarations.names.as_slice()
            && package != library
            && dir.starts_with(&root)
        {
            out.renamed.insert((library.clone(), package.clone()));
        }
        for name in &declarations.names {
            if opaque {
                out.opaque.insert(name.clone());
            }
            if dir.starts_with(&root) {
                out.local.insert(name.clone());
            } else {
                out.external
                    .entry(name.clone())
                    .or_default()
                    .insert(dir.clone());
            }
        }
        let overrides = declarations.overrides?;
        paths.extend(
            declarations
                .paths
                .iter()
                .enumerate()
                .map(|(i, child)| (dir.join(child), opaque || i < overrides)),
        );
    }
    Some(())
}

/// A path dependency outside WORK has its own plan namespace. Check
/// that the observed metadata came from a compiler whose sources and
/// guards still hold there. Never run its compiler in the caller's root.
fn verify_external_plans<'a>(
    store: &Store,
    target: &Path,
    editor_buffers: &BTreeMap<PathBuf, String>,
    declared: &LocalCrates,
    selected: impl Iterator<Item = &'a CheckPlan>,
) -> Result<(), String> {
    if declared.incomplete {
        return Err("local path dependency".to_owned());
    }
    if declared.external.is_empty() {
        return Ok(());
    }
    let mut pending = Vec::new();
    let mut seen = HashSet::new();
    let mut enqueue =
        |plan: &CheckPlan, pending: &mut Vec<(String, PathBuf, Digest)>| -> Result<(), String> {
            for ext in &plan.externs {
                if let Some((_, name)) = artifact_crate_name(&ext.target_rel)
                    && declared.external.contains_key(name)
                    && !plan
                        .target_deps
                        .iter()
                        .any(|d| d.rel_path == ext.target_rel)
                {
                    return Err(name.to_owned());
                }
            }
            for dep in &plan.target_deps {
                if let Some((_, name)) = artifact_crate_name(&dep.rel_path)
                    && declared.external.contains_key(name)
                    && seen.insert((dep.rel_path.clone(), dep.digest))
                {
                    pending.push((name.to_owned(), dep.rel_path.clone(), dep.digest));
                }
            }
            Ok(())
        };
    for plan in selected {
        enqueue(plan, &mut pending)?;
    }
    let mut external = HashMap::new();
    while let Some((name, path, digest)) = pending.pop() {
        let Some(dir) = declared.external_directory(&name) else {
            return Err(name);
        };
        let candidates = external
            .entry(dir)
            .or_insert_with(|| load_workspace_plans(store, dir, target, false, editor_buffers));
        let Some(proof) = candidates.iter().find(|p| {
            !p.relocated
                && p.sources_match
                && p.plan.artifact_path() == path
                && p.plan.produced_rmeta_digest == Some(digest)
                && !p.plan.test_profile()
                && p.plan.crate_name == name
        }) else {
            return Err(name);
        };
        enqueue(&proof.plan, &mut pending)?;
    }
    Ok(())
}

// The package can stay put while its library changes name. Looking
// for the old artifact stem in today's declarations alone could then
// mistake yesterday's local dependency for a registry crate. Keep the
// path as spelled, so a retargeted link checks the new manifest too.
pub(crate) fn guard_local_dependencies(
    work: &Path,
    guards: &mut Vec<GuardFile>,
    stamps: &crate::stamps::StampCache,
) -> Option<()> {
    // Compiler requests share their Cargo invocation's configuration.
    static CONFIGURED: std::sync::OnceLock<Option<Vec<PathBuf>>> = std::sync::OnceLock::new();
    let configured = CONFIGURED
        .get_or_init(|| {
            Some(crate::overlay::cargo_config(&std::env::current_dir().ok()?)?.local_paths)
        })
        .as_ref()?;
    let mut paths: BTreeSet<_> = configured.iter().cloned().collect();
    for guard in guards.iter().filter(|g| {
        g.check == GuardCheck::Contents && g.rel_path.file_name() == Some(OsStr::new("Cargo.toml"))
    }) {
        let manifest = work.join(&guard.rel_path);
        let declared = Declarations::read(&manifest, Some(guard.digest?))?;
        let dir = manifest.parent()?;
        paths.extend(declared.paths.iter().map(|p| dir.join(p)));
        if paths.len() > 4096 {
            return None;
        }
    }
    for path in paths {
        let manifest = path.join("Cargo.toml");
        let digest = digest_file_fast(&manifest, stamps)?;
        guards.push(GuardFile {
            rel_path: manifest.strip_prefix(work).unwrap_or(&manifest).to_owned(),
            check: GuardCheck::Contents,
            digest: Some(digest),
        });
    }
    Some(())
}

fn local_dependency_paths(manifest: &toml::Table, paths: &mut Vec<PathBuf>) -> (usize, bool) {
    crate::overlay::patch_paths(Path::new(""), manifest, paths);
    let mut inherited = false;
    let mut group = |deps: &toml::Value, paths: &mut Vec<PathBuf>| {
        if let Some(deps) = deps.as_table() {
            for dep in deps.values() {
                inherited |= dep.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                if let Some(path) = dep.get("path").and_then(toml::Value::as_str) {
                    paths.push(PathBuf::from(path));
                }
            }
        }
    };
    if let Some(replacements) = manifest.get("replace") {
        group(replacements, paths);
    }
    let overrides = paths.len();
    let mut section = |table: &toml::Table| {
        for name in [
            "dependencies",
            "build-dependencies",
            "dev-dependencies",
            "build_dependencies",
            "dev_dependencies",
        ] {
            if let Some(deps) = table.get(name) {
                group(deps, paths);
            }
        }
    };
    section(manifest);
    if let Some(workspace) = manifest.get("workspace").and_then(toml::Value::as_table) {
        section(workspace);
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        targets
            .values()
            .filter_map(toml::Value::as_table)
            .for_each(section);
    }
    (overrides, inherited)
}

fn summarize_target_list(items: &[String]) -> String {
    if items.len() <= 8 {
        items.join(", ")
    } else {
        format!(
            "{}, and {} more",
            items[..6].join(", "),
            items.len().saturating_sub(6)
        )
    }
}

enum DirectOutcome {
    Complete(Box<DiagRunResult>),
    Fallback(DiagFallback),
}

struct GuardMismatch {
    path: PathBuf,
    package: String,
    crate_name: String,
    kind: String,
}

const PLAN_REQUEST_LIMIT: usize = 16 * 1024;

// Only Cargo knows which units are selected. These names can ask it
// to revisit a fresh check, never establish that a plan is reusable.
enum PlanRecovery {
    Primary {
        missing: Option<BTreeSet<String>>,
        extra: Vec<String>,
    },
    // A dependency need not be in Cargo's primary package selection.
    // Ask about its library fingerprint only when Cargo selects it.
    Libraries {
        names: Vec<String>,
        packages: Vec<String>,
    },
}

impl PlanRecovery {
    fn names<'a>(&'a self, selected: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        match self {
            Self::Primary { missing, extra } => {
                let mut names: Vec<_> = selected
                    .filter(|name| missing.as_ref().is_none_or(|m| m.contains(*name)))
                    .collect();
                if !names.is_empty() && !extra.is_empty() {
                    // Extra hints must never crowd the requested packages
                    // out of the bounded message to the supervisor.
                    let primary = names.len();
                    names.extend(extra.iter().map(String::as_str));
                    if serde_json::to_vec(&names).is_ok_and(|v| v.len() <= PLAN_REQUEST_LIMIT) {
                        names.sort_unstable();
                        names.dedup();
                    } else {
                        names.truncate(primary);
                    }
                }
                names
            }
            Self::Libraries { names, packages } => {
                names.iter().chain(packages).map(String::as_str).collect()
            }
        }
    }
}

struct DiagFallback {
    // Only after a successful check of the default targets proved
    // insufficient to cover one of the requested files.
    widen: bool,
    recovery: Option<PlanRecovery>,
    missing_targets: Option<Box<MissingTargets>>,
    reason: &'static str,
    upstream_crate: Option<String>,
    upstream_reason: Option<&'static str>,
    missing_dependency: Option<PathBuf>,
    guard: Option<Box<GuardMismatch>>,
    compiler: Option<Box<CompilerFailure>>,
    plan_lookup: Option<Box<PlanLookup>>,
}

// Only the inventory can name an uncovered target. Keep whole labels in
// sorted order, with room for the rest of the diagnostic in a why event.
struct MissingTargets {
    count: usize,
    sample: Vec<String>,
}

impl MissingTargets {
    fn new(needed: &BTreeSet<&String>) -> Self {
        let mut sample = Vec::new();
        let mut bytes = 0;
        for &label in needed.iter().take(8) {
            bytes += label.len();
            if bytes > 512 {
                break;
            }
            sample.push(label.clone());
        }
        Self {
            count: needed.len(),
            sample,
        }
    }
}

#[derive(Serialize)]
struct CompilerFailure {
    target: String,
    code: Option<String>,
    message: String,
}

impl std::fmt::Display for CompilerFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Checking {}", self.target)?;
        if let Some(code) = &self.code {
            write!(f, " [{code}]")?;
        }
        write!(f, " {}", self.message)
    }
}

impl DiagFallback {
    fn new(reason: &'static str) -> Self {
        Self {
            reason,
            widen: false,
            recovery: None,
            missing_targets: None,
            upstream_crate: None,
            upstream_reason: None,
            missing_dependency: None,
            guard: None,
            compiler: None,
            plan_lookup: None,
        }
    }

    /// Keep the structural reason and the responsible crate. Never copy
    /// compiler output, environment values or editor buffers to the report.
    fn summary(&self) -> String {
        let mut text = self.reason.to_owned();
        if let Some(missing) = &self.missing_targets {
            text.push_str(&format!(
                " missing_target_count={} missing_targets={}",
                missing.count,
                json!(missing.sample)
            ));
        }
        if let Some(lookup) = &self.plan_lookup {
            text.push_str(&format!(" {lookup}"));
        }
        if let Some(name) = &self.upstream_crate {
            text.push_str(&format!(" upstream_crate={name}"));
        }
        if let Some(reason) = self.upstream_reason {
            text.push_str(&format!(" upstream_reason={reason}"));
        }
        if let Some(PlanRecovery::Libraries { names, .. }) = &self.recovery {
            text.push_str(&format!(" upstream_count={}", names.len()));
        }
        if let Some(guard) = &self.guard {
            text.push_str(&format!(
                " package={} crate={} kind={} file={}",
                guard.package,
                guard.crate_name,
                guard.kind,
                json!(guard.path.to_string_lossy())
            ));
        }
        if let Some(compiler) = &self.compiler {
            text.push_str(&format!(" target={}", compiler.target));
        }
        text
    }

    fn add_to(&self, payload: &mut serde_json::Value) {
        payload["fallback_reason"] = json!(self.reason);
        if let Some(missing) = &self.missing_targets {
            payload["missing_target_count"] = json!(missing.count);
            payload["missing_targets"] = json!(missing.sample);
        }
        if let Some(lookup) = &self.plan_lookup {
            payload["plan_lookup"] = json!(lookup);
        }
        if let Some(name) = &self.upstream_crate {
            payload["upstream_crate"] = json!(name);
        }
        if let Some(reason) = self.upstream_reason {
            payload["upstream_reason"] = json!(reason);
        }
        if let Some(PlanRecovery::Libraries { names, .. }) = &self.recovery {
            payload["upstream_count"] = json!(names.len());
        }
        if let Some(guard) = &self.guard {
            payload["guard_path"] = json!(guard.path.to_string_lossy());
            payload["guard_package"] = json!(guard.package);
            payload["guard_crate"] = json!(guard.crate_name);
            payload["guard_target_kind"] = json!(guard.kind);
        }
        if let Some(path) = &self.missing_dependency {
            payload["missing_dependency"] = json!(path.to_string_lossy());
        }
        if let Some(compiler) = &self.compiler {
            payload["direct_compiler_error"] = json!(compiler);
        }
    }
}

impl DirectOutcome {
    fn fallback(reason: &'static str) -> Self {
        Self::Fallback(DiagFallback::new(reason))
    }

    fn missing_plans(
        reason: &'static str,
        targets: Option<&BTreeSet<&String>>,
        names: impl IntoIterator<Item = String>,
        extra: Vec<String>,
    ) -> Self {
        Self::Fallback(DiagFallback {
            missing_targets: targets.map(|needed| Box::new(MissingTargets::new(needed))),
            recovery: Some(PlanRecovery::Primary {
                missing: Some(names.into_iter().collect()),
                extra,
            }),
            ..DiagFallback::new(reason)
        })
    }

    fn unverified_upstream(name: Option<&str>, reason: &'static str) -> Self {
        Self::Fallback(DiagFallback {
            upstream_crate: name.map(str::to_owned),
            upstream_reason: Some(reason),
            recovery: Some(match name {
                None | Some("local path dependency") => PlanRecovery::Primary {
                    missing: None,
                    extra: Vec::new(),
                },
                Some(lib) => PlanRecovery::Libraries {
                    names: vec![lib.to_owned()],
                    packages: Vec::new(),
                },
            }),
            ..DiagFallback::new("missing upstream workspace CheckPlan")
        })
    }
}

/// Stamps expire independently of the files they describe. A missing
/// stamp can be recovered from the live bytes. Never infer an archive's
/// contents from its size or the checkout where it was compiled.
fn live_dependency_matches(
    path: &Path,
    size: u64,
    digest: Digest,
    stamps: &crate::stamps::StampCache,
    allow_read: bool,
) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != size {
        return false;
    }
    let before = Stamp::of(&meta);
    if let Some(known) = stamps.get(&before) {
        return known == digest;
    }
    if allow_read
        && let Ok((actual, read, _)) = scan::digest_file(path, &[])
        && actual == digest
        && read == before
        && fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && Stamp::of(&m) == read)
    {
        stamps.put(&read, actual);
        return true;
    }
    false
}

/// A file from below that the compilers of a check read, as one of their
/// plans knew it.
struct NeededFile<'a> {
    rel: PathBuf,
    digest: Digest,
    size: u64,
    mode: u32,
    /// What the target directory holds there is another compilation’s.
    replace: bool,
    /// A library of the workspace that no plan of its own vouches for. It
    /// is good where it stands and never copied from what another knew.
    unverified: bool,
    crate_name: &'a str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NeededFailure {
    /// Two compilers want different files under one name.
    Conflict,
    /// Not in its place, and nothing vouches for a copy.
    Unverified,
    Missing,
}

/// What may be done for a library while others wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Placing {
    /// Compare stamps. Nothing is read or written.
    Known,
    /// Read what stands in the target directory.
    Read,
    /// Copy out of the cache.
    Copy,
}

impl Placing {
    /// Reading 140 libraries took 58 ms with one thread, 17 with eight and
    /// 19 with sixteen. Cloning them took 57, 81 and 85, and 44 with two:
    /// on Btrfs whoever changes a directory waits for the others.
    fn threads(self) -> usize {
        match self {
            Placing::Known => 1,
            Placing::Read => 8,
            Placing::Copy => 2,
        }
    }
}

/// Which file was put into the overlay for one name, if one had to be, or
/// the file that nothing can be done for.
type Placed = std::result::Result<Option<usize>, (usize, NeededFailure)>;

/// One name's files, `wanted`, in the order of the plans that want them.
/// `None` where it takes more than `placing` allows to tell.
fn place_needed(
    store: &Store,
    needed: &[NeededFile<'_>],
    wanted: &[usize],
    live: &Path,
    overlay: &Path,
    placing: Placing,
) -> Result<Option<Placed>> {
    let mut copied: Option<usize> = None;
    for &index in wanted {
        let file = &needed[index];
        if let Some(other) = copied {
            if needed[other].digest != file.digest {
                return Ok(Some(Err((index, NeededFailure::Conflict))));
            }
            continue;
        }
        let at = live.join(&file.rel);
        let stands =
            |read| live_dependency_matches(&at, file.size, file.digest, store.stamps(), read);
        if !file.replace && stands(placing != Placing::Known && !file.unverified) {
            continue;
        }
        if file.unverified {
            return Ok(Some(Err((index, NeededFailure::Unverified))));
        }
        // Without its bytes nobody can say that the target's own won't do.
        if placing == Placing::Known && !file.replace && fs::symlink_metadata(&at).is_ok() {
            return Ok(None);
        }
        let dest = overlay.join(&file.rel);
        if placing != Placing::Copy {
            if !store.raw_object_stands(&file.digest, file.size, file.mode, &dest) {
                return Ok(None);
            }
        } else if !store.materialize_raw_object(&file.digest, file.size, file.mode, &dest)? {
            return Ok(Some(Err((index, NeededFailure::Missing))));
        }
        copied = Some(index);
    }
    Ok(Some(Ok(copied)))
}

/// See that every file stands in the target directory as it is wanted, or
/// put it into the overlay. Tells the digests of those put there, or the
/// first file for which neither can be done. A build leaves libraries that
/// nobody has read since, and a new worktree has none: one after the other
/// that took 20 to 39 s on a busy host.
#[allow(clippy::type_complexity)]
fn place_needed_files<'n, 'a>(
    store: &Store,
    needed: &'n [NeededFile<'a>],
    live: &Path,
    overlay: &Path,
) -> Result<std::result::Result<HashMap<PathBuf, Digest>, (&'n NeededFile<'a>, NeededFailure)>> {
    let mut at: HashMap<&Path, usize> = HashMap::new();
    let mut places: Vec<Vec<usize>> = Vec::new();
    for (index, file) in needed.iter().enumerate() {
        let place = *at.entry(&file.rel).or_insert_with(|| {
            places.push(Vec::new());
            places.len() - 1
        });
        let wanted = &mut places[place];
        let same = |&other: &usize| {
            let other = &needed[other];
            (other.digest, other.size, other.mode) == (file.digest, file.size, file.mode)
                && (other.replace, other.unverified) == (file.replace, file.unverified)
        };
        if !wanted.iter().any(same) {
            wanted.push(index);
        }
    }
    let mut placed: Vec<Placed> = Vec::with_capacity(places.len());
    let mut left: Vec<&[usize]> = places.iter().map(Vec::as_slice).collect();
    let mut waited = [Duration::ZERO; 3];
    let mut counts = [0; 3];
    for (step, placing) in [Placing::Known, Placing::Read, Placing::Copy]
        .into_iter()
        .enumerate()
    {
        let started = Instant::now();
        counts[step] = left.len();
        let next = AtomicUsize::new(0);
        // Nothing a thread that panicked made is believed.
        let place = std::panic::AssertUnwindSafe(|wanted: &[usize]| {
            place_needed(store, needed, wanted, live, overlay, placing)
        });
        let threads = placing.threads().min(left.len());
        let lanes = crate::parallel::share(threads, || {
            let mut done = Vec::new();
            while let Some(&wanted) = left.get(next.fetch_add(1, Ordering::Relaxed)) {
                done.push((wanted, place(wanted)));
            }
            done
        })
        .context("a thread that puts libraries in place gave up")?;
        let mut more = Vec::new();
        for (wanted, outcome) in lanes.into_iter().flatten() {
            match outcome? {
                Some(outcome) => placed.push(outcome),
                None => more.push(wanted),
            }
        }
        left = more;
        waited[step] = started.elapsed();
    }
    anyhow::ensure!(left.is_empty(), "a library was neither found nor missing");
    crate::command::log(
        "diag",
        format_args!(
            "libraries={} read={} read_ms={} copied={} copied_ms={}",
            counts[0],
            counts[1].saturating_sub(counts[2]),
            waited[1].as_millis(),
            counts[2],
            waited[2].as_millis()
        ),
    );
    let mut copied = HashMap::new();
    let mut failed: Option<(usize, NeededFailure)> = None;
    for placed in placed {
        match placed {
            Ok(None) => (),
            Ok(Some(index)) => {
                copied.insert(needed[index].rel.clone(), needed[index].digest);
            }
            Err(failure) if failed.is_none_or(|(first, _)| failure.0 < first) => {
                failed = Some(failure);
            }
            Err(_) => (),
        }
    }
    Ok(match failed {
        Some((index, failure)) => Err((&needed[index], failure)),
        None => Ok(copied),
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GuardFailure {
    // The name still identifies a workspace artifact. Never let a plan
    // that skipped its guards supply an answer.
    OutsideSelection,
    Compiler,
    CargoEnvironment,
    Input(usize),
    Environment,
}

struct LoadedPlan {
    plan: CheckPlan,
    relocated: bool,
    guard_failure: Option<GuardFailure>,
    live_rmeta_matches: bool,
    sources_match: bool,
    /// Other selections this very compilation was recorded under. Its
    /// name says which features it and everything below it have.
    also: Vec<Digest>,
}

impl LoadedPlan {
    fn selections(&self) -> impl Iterator<Item = &Digest> {
        std::iter::once(&self.plan.selection).chain(&self.also)
    }

    fn recorded_under(&self, selection: Option<Digest>) -> bool {
        selection.is_some_and(|wanted| self.selections().any(|known| *known == wanted))
    }

    /// One compilation, recorded for two commands.
    fn join(&mut self, other: &Self) {
        const MAX: usize = 32;
        if self.guard_failure.is_some() || other.guard_failure.is_some() {
            return;
        }
        for known in other.selections() {
            if self.also.len() < MAX && !self.selections().any(|mine| mine == known) {
                self.also.push(*known);
            }
        }
    }
}

/// A live metadata file can outlast its repository variants. Remember
/// which ones have no matching record, including variants that lose the
/// ranking. Preserve first-seen order for ties on the rescue path.
#[derive(Default)]
struct LiveMetadata {
    files: HashMap<PathBuf, (Option<Digest>, bool)>,
    present: Vec<PathBuf>,
}

impl LiveMetadata {
    fn matches(
        &mut self,
        path: PathBuf,
        expected: Option<Digest>,
        target: &Path,
        stamps: &crate::stamps::StampCache,
    ) -> bool {
        let (live, matched) = self.files.entry(path).or_insert_with_key(|path| {
            let digest = digest_file_fast(&target.join(path), stamps);
            if digest.is_some() {
                self.present.push(path.clone());
            }
            (digest, false)
        });
        let same = live.is_some() && *live == expected;
        *matched |= same;
        same
    }

    fn take_unmatched(&mut self) -> Vec<(PathBuf, Digest)> {
        std::mem::take(&mut self.present)
            .into_iter()
            .filter_map(|path| match self.files.get(&path) {
                Some((Some(digest), false)) => Some((path, *digest)),
                _ => None,
            })
            .collect()
    }
}

// Keep the evidence from this lookup. A second scan after Cargo runs
// would see the new plans and could no longer explain the fallback.
#[derive(Default, Serialize)]
struct PlanLookup {
    local: usize,
    repo: usize,
    repo_scope: &'static str,
    rejected: usize,
    expired: usize,
    absent: usize,
    read_errors: usize,
    /// Until the rows were there, and until all of them had been checked.
    #[serde(skip)]
    read: Duration,
    #[serde(skip)]
    checked: Duration,
}

impl std::fmt::Display for PlanLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "local={} repo={} repo_scope={} rejected={} expired={} absent={} read_errors={}",
            self.local,
            self.repo,
            self.repo_scope,
            self.rejected,
            self.expired,
            self.absent,
            self.read_errors
        )
    }
}

const PARALLEL_PLAN_MIN: usize = 96;
/// How many rows one thread decodes at a time, some two megabytes of them.
const PLAN_GROUP: usize = 16;
const PLAN_READERS: usize = 8;

impl PlanLookup {
    // Keep a slot for every record for the fallback report. Compare the
    // entire encoded plan before copying. A shared stem or artifact digest
    // alone cannot distinguish changes to sources or guard files.
    fn entries(
        &mut self,
        store: &Store,
        prefix: &[u8],
        loaded: &HashSet<blake3::Hash>,
    ) -> Vec<Option<crate::cas::PlanEntry>> {
        let started = Instant::now();
        let rows = store.copy_plan_records(prefix, |key, blob| {
            (loaded.is_empty() || !loaded.contains(&blake3::hash(blob)))
                .then(|| (key.to_vec(), blob.to_vec()))
        });
        self.read += started.elapsed();
        rows.unwrap_or_else(|err| {
            self.read_errors += 1;
            crate::command::log("diag", format_args!("reading CheckPlans failed: {err:#}"));
            Vec::new()
        })
    }

    // A large repository has several hundred megabytes of plans. Several
    // threads decode a few groups of rows ahead of the live artifacts and
    // guards, which are checked here in index order, with duplicates and
    // with records rejected by the decoder. The budget counts what was
    // decoded up to each row, whoever did it.
    fn visit(
        &mut self,
        entries: Vec<Option<crate::cas::PlanEntry>>,
        root: &Path,
        now: u64,
        interest: PlanInterest<'_>,
        remaining: &mut usize,
        mut accept: impl FnMut(&mut Self, CheckPlan, &[u8], usize),
    ) {
        let started = Instant::now();
        let threads = thread::available_parallelism().map_or(1, |n| n.get());
        if entries.len() < PARALLEL_PLAN_MIN || threads < 4 {
            for (key, blob) in entries.iter().flatten() {
                if let Some(plan) = self.decode(blob, key, root, now, interest, remaining) {
                    accept(self, plan, blob, *remaining);
                }
            }
            self.checked += started.elapsed();
            return;
        }
        let groups: Vec<_> = entries.chunks(PLAN_GROUP).collect();
        let threads = threads.min(PLAN_READERS);
        crate::parallel::in_order(
            groups.len(),
            threads,
            2 * threads,
            |at| {
                let mut lookup = Self::default();
                let mut left = usize::MAX;
                let mut plans = Vec::with_capacity(PLAN_GROUP);
                for (key, blob) in groups[at].iter().flatten() {
                    if let Some(plan) = lookup.decode(blob, key, root, now, interest, &mut left) {
                        plans.push((plan, blob, usize::MAX - left));
                    }
                }
                (lookup, plans, usize::MAX - left)
            },
            |(lookup, plans, decoded)| {
                self.rejected += lookup.rejected;
                self.expired += lookup.expired;
                let start = *remaining;
                for (plan, blob, before) in plans {
                    accept(self, plan, blob, start.saturating_sub(before));
                }
                *remaining = start.saturating_sub(decoded);
            },
        );
        self.checked += started.elapsed();
    }

    fn decode(
        &mut self,
        blob: &[u8],
        key: &[u8],
        root: &Path,
        now: u64,
        interest: PlanInterest<'_>,
        remaining: &mut usize,
    ) -> Option<CheckPlan> {
        let Some(plan) = crate::wire::decompress_record(blob, 16 << 20)
            .ok()
            .and_then(|raw| {
                *remaining = remaining.saturating_sub(raw.len());
                CheckPlan::decode_indexed_raw(&raw, key, root, interest)
            })
        else {
            self.rejected += 1;
            return None;
        };
        if now.saturating_sub(plan.recorded_at_secs) > PLAN_MAX_AGE_SECS {
            self.expired += 1;
            return None;
        }
        Some(plan)
    }
}

fn load_workspace_plans(
    store: &Store,
    workspace_root: &Path,
    effective_target: &Path,
    want_clippy: bool,
    editor_buffers: &BTreeMap<PathBuf, String>,
) -> Vec<LoadedPlan> {
    lookup_workspace_plans(
        store,
        workspace_root,
        effective_target,
        want_clippy,
        editor_buffers,
    )
    .0
}

fn lookup_workspace_plans(
    store: &Store,
    workspace_root: &Path,
    effective_target: &Path,
    want_clippy: bool,
    editor_buffers: &BTreeMap<PathBuf, String>,
) -> (Vec<LoadedPlan>, PlanLookup) {
    lookup_candidates(
        store,
        workspace_root,
        effective_target,
        want_clippy,
        editor_buffers,
        LookupScope::All,
        &|| (None, None),
    )
}

// Use every candidate to find possible edges before checking any
// source list. A changed or relocated variant can win a tie, so include
// the dependencies of *all* variants of each reachable stem. The final
// selection still uses Cargo's inventory and the normal guard checks.
fn relevant_plans(
    candidates: &[(CheckPlan, bool, bool)],
    selection: Option<&Selection>,
) -> Vec<bool> {
    let Some(selection) = selection.filter(|s| !s.all && !s.packages.is_empty()) else {
        return vec![true; candidates.len()];
    };
    let mut producers: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut stack = Vec::new();
    for (idx, (plan, ..)) in candidates.iter().enumerate() {
        producers.entry(&plan.produced_stem).or_default().push(idx);
        if selection.packages.contains(&plan.package_name) {
            stack.push(idx);
        }
    }
    let mut relevant = vec![false; candidates.len()];
    while let Some(idx) = stack.pop() {
        if std::mem::replace(&mut relevant[idx], true) {
            continue;
        }
        let plan = &candidates[idx].0;
        for stem in plan.externs.iter().map(|dep| dep.stem.as_str()).chain(
            plan.target_deps
                .iter()
                .filter_map(|dep| artifact_crate_name(&dep.rel_path).map(|(stem, _)| stem)),
        ) {
            if let Some(indices) = producers.remove(stem) {
                stack.extend(indices);
            }
        }
    }
    relevant
}

enum LookupScope<'a> {
    All,
    Selected,
    Upstream(&'a HashSet<String>),
}

fn lookup_candidates<'s>(
    store: &Store,
    workspace_root: &Path,
    effective_target: &Path,
    want_clippy: bool,
    editor_buffers: &BTreeMap<PathBuf, String>,
    scope: LookupScope<'_>,
    requested: &dyn Fn() -> (Option<Digest>, Option<&'s Selection>),
) -> (Vec<LoadedPlan>, PlanLookup) {
    let now = now_secs();
    let stamps = store.stamps();
    let git_dir = crate::ra::git_common_dir(workspace_root);
    ensure_plans_migrated(store, workspace_root, git_dir.as_deref());
    let lock_hash = git_dir
        .as_ref()
        .and_then(|_| workspace_lock_hash(workspace_root, stamps));
    let mut lookup = PlanLookup {
        repo_scope: match (&git_dir, &lock_hash) {
            (None, _) => "none",
            (_, Some(_)) => "matching_lock",
            _ => "all_locks",
        },
        ..PlanLookup::default()
    };
    let mut local_records = HashSet::new();
    let mut has_obj_cache: HashMap<Digest, bool> = HashMap::new();
    let mut best: HashMap<([u8; 16], Option<Digest>), LoadedPlan> = HashMap::new();
    // Taking thousands of large plans apart costs as much as their guards.
    // Without the thread each goes where it lost.
    let (lost, plans) = std::sync::mpsc::channel::<LoadedPlan>();
    let _ = thread::Builder::new().spawn(move || plans.into_iter().for_each(drop));
    let mut shared = SharedGuards {
        // Editor buffers take precedence over every file on disk.
        editor: Some(editor_buffers),
        cache_source_stamps: editor_buffers.is_empty(),
        ..SharedGuards::default()
    };
    let mut metadata = LiveMetadata::default();
    let location = PlanLocation::new(workspace_root, Root::target(effective_target).as_ref());
    let mut consider = |mut plan: CheckPlan, relocated: bool, matched: bool, relevant: bool| {
        if relevant {
            shared
                .search()
                .follow(&mut plan, workspace_root, effective_target, matched);
        }
        let guard_failure = if !relevant {
            Some(GuardFailure::OutsideSelection)
        } else if plan.target_alias == location.for_unit(plan.out_dir_rel.is_some()) {
            plan_guard_failure(&plan, workspace_root, store, relocated, &mut shared)
        } else {
            Some(GuardFailure::CargoEnvironment)
        };
        let guards_valid = guard_failure.is_none();
        let live_rmeta_matches = guards_valid && matched;
        let sources_match = guards_valid
            && !plan_sources_changed_cached(
                &plan,
                workspace_root,
                stamps,
                editor_buffers,
                &mut shared.sources,
            );
        let keep_digest_slot = guards_valid
            && sources_match
            && plan.upstream_library()
            && plan.produced_rmeta_digest.is_some_and(|d| {
                *has_obj_cache
                    .entry(d)
                    .or_insert_with(|| store.has_object(&d))
            });
        let dedup_key = (
            plan.plan_key_hash(),
            if keep_digest_slot {
                plan.produced_rmeta_digest
            } else {
                None
            },
        );
        let has_transitive_deps = plan.target_deps.len() > plan.externs.len();
        // A narrow check and a workspace check can produce the
        // very same stem and bytes. Do not let a newer local plan
        // hide a verified repository plan for the requested selection.
        // Wait for the concurrent inventory only on such a collision.
        let previous = best.get(&dedup_key);
        let selection = if guards_valid
            && previous
                .is_some_and(|p| p.guard_failure.is_none() && p.plan.selection != plan.selection)
            && plan.verifies()
        {
            requested().0
        } else {
            None
        };
        let rank = (
            guards_valid,
            selection == Some(plan.selection),
            live_rmeta_matches,
            sources_match,
            !relocated,
            plan.produced_rmeta_digest.is_some(),
            plan.is_metadata_only,
            has_transitive_deps,
            plan.target_deps.len(),
            plan.recorded_at_secs,
        );
        let mut candidate = LoadedPlan {
            plan,
            relocated,
            guard_failure,
            live_rmeta_matches,
            sources_match,
            also: Vec::new(),
        };
        match best.get_mut(&dedup_key) {
            Some(prev)
                if (
                    prev.guard_failure.is_none(),
                    selection == Some(prev.plan.selection),
                    prev.live_rmeta_matches,
                    prev.sources_match,
                    !prev.relocated,
                    prev.plan.produced_rmeta_digest.is_some(),
                    prev.plan.is_metadata_only,
                    prev.plan.target_deps.len() > prev.plan.externs.len(),
                    prev.plan.target_deps.len(),
                    prev.plan.recorded_at_secs,
                ) >= rank =>
            {
                prev.join(&candidate);
                let _ = lost.send(candidate);
            }
            Some(prev) => {
                candidate.join(prev);
                let _ = lost.send(std::mem::replace(prev, candidate));
            }
            None => {
                best.insert(dedup_key, candidate);
            }
        }
    };
    // Hold at most one bounded batch while discovering upstream edges.
    // Larger workspaces stream and rank all their plans as before.
    let mut pending = Vec::new();
    let (interest, mut remaining) = match scope {
        LookupScope::All => (PlanInterest::All, 0),
        LookupScope::Upstream(stems) => (PlanInterest::Upstream(stems), 0),
        LookupScope::Selected => (PlanInterest::All, 16 << 20),
    };
    let mut submit =
        |plan: CheckPlan, relocated: bool, metadata: &mut LiveMetadata, remaining: usize| {
            // Even an unrelated plan can rescue a live artifact that outlasted
            // a variant. Do that probe in encounter order, before filtering.
            let matched = (git_dir.is_some() || plan.produced_rmeta_digest.is_some())
                && metadata.matches(
                    plan.artifact_path(),
                    plan.produced_rmeta_digest,
                    effective_target,
                    stamps,
                );
            if remaining != 0 {
                pending.push((plan, relocated, matched));
            } else {
                for (plan, relocated, matched) in pending.drain(..) {
                    consider(plan, relocated, matched, true);
                }
                consider(plan, relocated, matched, true);
            }
        };
    let local = lookup.entries(
        store,
        &plan_ws_prefix_v2(workspace_root, want_clippy),
        &local_records,
    );
    lookup.local = local.len();
    lookup.visit(
        local,
        workspace_root,
        now,
        interest,
        &mut remaining,
        |_, plan, blob, left| {
            // A compiler writes one encoded record under both keys. A
            // local copy wins every tie, except that a relocated copy
            // may pass the guard for a missing gitignored Cargo.lock.
            if lock_hash.is_some() {
                local_records.insert(blake3::hash(blob));
            }
            submit(plan, false, &mut metadata, left);
        },
    );
    if let Some(ref git_dir) = git_dir {
        let blobs = if let Some(lock_hash) = lock_hash {
            lookup.entries(
                store,
                &plan_repo_epoch_prefix_v2(git_dir, want_clippy, &lock_hash),
                &local_records,
            )
        } else {
            // In library repos where `Cargo.lock` is gitignored, a fresh sibling
            // worktree lacks `Cargo.lock` on disk; scan all binary `SCOPE_REPO_V2`
            // epochs for this `want_clippy` mode so `plan_guards_valid` can inherit
            // matching plans without a Cargo fallback.
            lookup.entries(
                store,
                &plan_repo_mode_prefix_v2(git_dir, want_clippy),
                &local_records,
            )
        };
        lookup.repo = blobs.len();
        lookup.visit(
            blobs,
            git_dir,
            now,
            interest,
            &mut remaining,
            |lookup, plan, _, left| {
                if workspace_root.join(&plan.crate_root).is_file()
                    && workspace_root.join(&plan.package_manifest).is_file()
                {
                    submit(plan, true, &mut metadata, left);
                } else {
                    lookup.absent += 1;
                }
            },
        );
    }
    // A live artifact can outlast its ordinary repository variant.
    if let Some(ref git_dir) = git_dir {
        for (rel, live_d) in metadata.take_unmatched() {
            if let Some(blob) =
                store.get_check_plan(&artifact_key(git_dir, want_clippy, &live_d, &rel))
                && let Some(plan) =
                    artifact_plan(&blob, workspace_root, want_clippy, &rel, live_d, now)
            {
                // A recovered variant can introduce new dependency paths.
                // Resume the streaming lookup before using its edges.
                remaining = 0;
                submit(plan, true, &mut metadata, remaining);
            }
        }
    }
    if !pending.is_empty() {
        let relevant = relevant_plans(&pending, requested().1);
        for ((plan, relocated, matched), needed) in pending.into_iter().zip(relevant) {
            consider(plan, relocated, matched, needed);
        }
    }
    note(&format!(
        "plans={} read_ms={} checked_ms={}",
        lookup.local + lookup.repo,
        lookup.read.as_millis(),
        lookup.checked.as_millis()
    ));
    (best.into_values().collect(), lookup)
}

// The repository's artifact index can outlive a guard variant. The key
// includes the path only for empty metadata. Always check the record itself.
fn artifact_plan(
    blob: &[u8],
    work: &Path,
    clippy: bool,
    rel: &Path,
    digest: Digest,
    now: u64,
) -> Option<CheckPlan> {
    let plan = CheckPlan::decode_for_rmeta(blob, clippy, digest)?;
    (plan.artifact_path() == rel
        && now.saturating_sub(plan.recorded_at_secs) <= PLAN_MAX_AGE_SECS
        && work.join(&plan.crate_root).is_file()
        && work.join(&plan.package_manifest).is_file())
    .then_some(plan)
}

// A Clippy consumer can be the only record visible for a chain of
// ordinary rustc dependencies. Process each newly reached batch once.
// Stop searching at the limits and let the normal closure reject any
// remaining holes. Never add these producers to the primary selection.
fn extend_upstream_plans<'a>(
    store: &Store,
    work: &Path,
    target: &Path,
    clippy: bool,
    editor: &BTreeMap<PathBuf, String>,
    declared: impl Fn() -> &'a LocalCrates,
    loaded: &mut Vec<LoadedPlan>,
) {
    const MAX_BATCHES: usize = 8;
    const MAX_LOOKUPS: usize = 256;
    let now = now_secs();
    let git = std::sync::OnceLock::new();
    let location = PlanLocation::new(work, Root::target(target).as_ref());
    let mut checked = HashSet::new();
    let mut probes = HashSet::new();
    let mut shared = SharedGuards {
        editor: Some(editor),
        ..Default::default()
    };
    // Reserve at most one focused batch of supplementary metadata.
    // Unbounded or concatenated frames can still use the ordinary lookup.
    let mut remaining = 16_u64 << 20;
    let mut recover = |driver, rel: &Path, name: &str, digest: Digest| {
        let git = git
            .get_or_init(|| crate::ra::git_common_dir(work))
            .as_ref()?;
        let blob = store.get_check_plan(&artifact_key(git, driver, &digest, rel))?;
        let size = zstd::zstd_safe::get_frame_content_size(&blob).ok()??;
        if zstd::zstd_safe::find_frame_compressed_size(&blob) != Ok(blob.len()) {
            return None;
        }
        remaining = remaining.checked_sub(size)?;
        let mut plan = artifact_plan(&blob, work, driver, rel, digest, now)?;
        let live = digest_file_fast(&target.join(rel), store.stamps());
        shared
            .search()
            .follow(&mut plan, work, target, live == Some(digest));
        if plan.target_kind != "lib"
            || plan.test_profile()
            || plan.crate_name != name
            || plan.pinned
            || plan.target_alias != location.for_unit(plan.out_dir_rel.is_some())
            || plan_guard_failure(&plan, work, store, true, &mut shared).is_some()
            || plan_sources_changed_cached(&plan, work, store.stamps(), editor, &mut shared.sources)
        {
            return None;
        }
        if live.is_some_and(|d| d != digest) || (live.is_none() && !store.has_object(&digest)) {
            return None;
        }
        Some(LoadedPlan {
            plan,
            relocated: true,
            guard_failure: None,
            live_rmeta_matches: live.is_some(),
            sources_match: true,
            also: Vec::new(),
        })
    };
    let mut start = 0;
    for _ in 0..MAX_BATCHES {
        let mut producers: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, item) in loaded.iter().enumerate() {
            if item.plan.upstream_library() {
                producers
                    .entry(&item.plan.produced_stem)
                    .or_default()
                    .push(i);
            }
        }
        let mut wanted = HashSet::new();
        let mut outside = HashSet::new();
        let mut recovered = Vec::new();
        for item in &loaded[start..] {
            if item.guard_failure == Some(GuardFailure::OutsideSelection) {
                continue;
            }
            let plan = &item.plan;
            for (rel, observed) in plan
                .target_deps
                .iter()
                .map(|d| (&d.rel_path, Some(d.digest)))
                .chain(plan.externs.iter().map(|e| (&e.target_rel, None)))
            {
                let Some((stem, name)) = artifact_crate_name(rel) else {
                    continue;
                };
                let variants = producers.get(stem);
                if let Some(indices) = variants {
                    // A stem reached only through a new producer might have
                    // skipped validation in the focused first pass. Reopen
                    // all its variants with the normal ranking and guards.
                    if indices
                        .iter()
                        .all(|&i| loaded[i].guard_failure == Some(GuardFailure::OutsideSelection))
                    {
                        if checked.len() < MAX_LOOKUPS && checked.insert(stem.to_owned()) {
                            outside.insert(stem.to_owned());
                        }
                        continue;
                    }
                    if observed.is_none()
                        || indices.iter().any(|&i| {
                            let p = &loaded[i];
                            p.live_rmeta_matches
                                || (p.plan.produced_rmeta_digest == observed
                                    && rel.parent() == Some(&p.plan.profile_deps_rel)
                                    && rel.file_name()
                                        == Some(OsStr::new(&p.plan.produced_rmeta_name)))
                        })
                    {
                        continue;
                    }
                }
                if (!clippy && observed.is_none()) || !declared().local.contains(name) {
                    continue;
                }
                if clippy
                    && variants.is_none()
                    && checked.len() < MAX_LOOKUPS
                    && checked.insert(stem.to_owned())
                {
                    wanted.insert(stem.to_owned());
                }
                let Some(digest) = observed else { continue };
                if rel.extension() != Some(OsStr::new("rmeta"))
                    || empty_metadata(&digest)
                    || probes.len() >= MAX_LOOKUPS
                    || !probes.insert((rel.clone(), digest))
                {
                    continue;
                }
                // Clippy can leave a plan with the same stem as a
                // dependency built by rustc under --no-deps. Look for
                // the exact observed metadata in both modes.
                let mode = variants.map_or(clippy, |v| loaded[v[0]].plan.is_clippy);
                if let Some(up) = recover(mode, rel, name, digest).or_else(|| {
                    if clippy && mode {
                        recover(false, rel, name, digest)
                    } else {
                        None
                    }
                }) {
                    crate::command::log(
                        "diag",
                        format_args!("recovered upstream {stem} from observed metadata"),
                    );
                    wanted.remove(stem);
                    recovered.push(up);
                }
            }
        }
        start = loaded.len();
        loaded.extend(recovered);
        for (driver, stems) in [(clippy, outside), (false, wanted)] {
            if stems.is_empty() {
                continue;
            }
            let (upstream, _) = lookup_candidates(
                store,
                work,
                target,
                driver,
                editor,
                LookupScope::Upstream(&stems),
                &|| (None, None),
            );
            loaded.extend(
                upstream
                    .into_iter()
                    .filter(|p| p.plan.upstream_library() && stems.contains(&p.plan.produced_stem)),
            );
        }
        if loaded.len() == start {
            break;
        }
    }
}

pub(crate) fn watched_env_valid(watched: &WatchedEnv, compiler_env: &[(Vec<u8>, Vec<u8>)]) -> bool {
    // A newly edited file can start using env!("CARGO_INCREMENTAL") even
    // when the original compilation never used it. Older plans omitted it.
    // A different compiler-side override needs Cargo to resolve it again.
    let incremental = compiler_env.iter().find(|(k, _)| k == b"CARGO_INCREMENTAL");
    if incremental.map(|(_, v)| v.as_slice())
        != env::var_os("CARGO_INCREMENTAL")
            .as_deref()
            .map(OsStrExt::as_bytes)
    {
        return false;
    }
    watched.iter().all(|(name, value)| {
        env::var_os(OsStr::from_bytes(name))
            .as_deref()
            .map(OsStrExt::as_bytes)
            == value.as_deref()
    })
}

/// A single load can rank hundreds of local and sibling plans for one
/// workspace. Share current observations, never the verdict for a plan.
/// A build script can read the same files or list the same directory
/// across all of them. Keep each kind separate within this root.
#[derive(Default)]
pub(crate) struct SharedGuards<'a> {
    editor: Option<&'a BTreeMap<PathBuf, String>>,
    script_depth: u8,
    pub(crate) script_libraries: Option<crate::direct_test::ScriptLibraries>,
    cache_source_stamps: bool,
    sources: SourceDigests,
    search: Option<SearchPaths>,
    compiler: Option<(OsString, Option<Digest>)>,
    contents: HashMap<OsString, Option<Digest>>,
    observed: HashMap<OsString, Option<Digest>>,
    observed_files: HashMap<OsString, Option<Digest>>,
    programs: HashMap<OsString, Option<Digest>>,
    updates: HashMap<OsString, Option<Digest>>,
    attributes: HashMap<OsString, Option<Digest>>,
    probed: HashMap<OsString, Option<Digest>>,
    link_probed: HashMap<OsString, Option<Digest>>,
    found: HashMap<OsString, Option<Digest>>,
    scripts: HashMap<(PathBuf, Digest, bool), bool>,
    directories: HashMap<OsString, Option<Digest>>,
    links: HashMap<OsString, Option<Digest>>,
    returns_to_root: HashMap<OsString, bool>,
    name_bytes: usize,
}

// Plans can have many thousands of source files. Keep one bounded
// batch in flight. The caller can repeat the serial check if readers
// are unavailable. A missing slice never counts as a successful read.
const PLAN_BATCH: usize = 4096;
const MIN_BATCH: usize = 512;

fn read_plan_batch<T: Sync, R: Send>(
    items: &[T],
    needed: impl Fn(&T) -> bool,
    inspect: impl Fn(&T) -> R + Sync,
) -> Vec<(usize, R)> {
    if items.len() < MIN_BATCH {
        return Vec::new();
    }
    let pending: Vec<_> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| needed(item))
        .collect();
    if pending.len() < MIN_BATCH {
        return Vec::new();
    }
    let readers = thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(6)
        .min(pending.len() / 256);
    if readers < 2 {
        return Vec::new();
    }
    let read = |chunk: &[(usize, &T)]| {
        chunk
            .iter()
            .map(|&(i, item)| (i, inspect(item)))
            .collect::<Vec<_>>()
    };
    thread::scope(|scope| {
        let mut chunks = pending.chunks(pending.len().div_ceil(readers));
        let last = chunks.next_back()?;
        let handles = chunks
            .filter_map(|chunk| {
                thread::Builder::new()
                    .spawn_scoped(scope, move || read(chunk))
                    .ok()
            })
            .collect();
        let tail = read(last);
        let mut values = crate::parallel::join_chunks(handles)?;
        values.extend(tail);
        (values.len() == pending.len()).then_some(values)
    })
    .unwrap_or_default()
}

struct AttributeRead {
    value: io::Result<Option<Digest>>,
    source: Option<Digest>,
}

/// The search path of this process beside those that plans were recorded
/// under.
struct SearchPaths {
    text: Option<OsString>,
    dirs: Vec<PathBuf>,
    /// The environment Cargo plans in here, by the path's text and by the
    /// programs it finds.
    by_text: Digest,
    by_finds: Option<Digest>,
    /// Paths that a Jato before 0.22.334 took by their text: what it took
    /// this environment with such a path for, and the directories, where
    /// they find the toolchain that this one finds.
    recorded: HashMap<Vec<u8>, Option<(Digest, Vec<PathBuf>)>>,
}

impl SearchPaths {
    fn here() -> Self {
        let text = env::var_os("PATH");
        Self {
            dirs: text
                .as_deref()
                .and_then(crate::command::search_dirs)
                .unwrap_or_default(),
            by_text: cargo_build_env(),
            by_finds: cargo_build_env_by_finds(text.as_deref()),
            recorded: HashMap::new(),
            text,
        }
    }

    fn admits(&self, plan: &CheckPlan) -> bool {
        if plan.by_finds {
            self.by_finds == Some(plan.cargo_env)
        } else {
            self.by_text == plan.cargo_env
        }
    }

    /// Give a compilation that was recorded under another search path the
    /// one here, where that finds the same programs. `live` says that what
    /// it made is in the target directory.
    fn follow(&mut self, plan: &mut CheckPlan, work: &Path, target: &Path, live: bool) {
        let Some(here) = self.by_finds else {
            return;
        };
        let Some(at) = plan.env.iter().position(|(k, _)| k == b"PATH") else {
            return;
        };
        if !plan.by_finds {
            if plan.cargo_env == self.by_text {
                return;
            }
            let recorded = &plan.env[at].1;
            let Some((environment, dirs)) = self
                .recorded
                .entry(recorded.clone())
                .or_insert_with(|| {
                    // A marked path names the workspace it was recorded in.
                    let text = (!recorded.contains(&0)).then_some(OsStr::from_bytes(recorded));
                    (cargo_build_env_by_finds(text) == Some(here))
                        .then(|| {
                            let dirs = crate::command::search_dirs(text?)?;
                            Some((cargo_build_env_along(text), dirs))
                        })
                        .flatten()
                })
                .as_ref()
            else {
                return;
            };
            // Nothing in such a record says whether the source asked for
            // the text of the path. The compiler did, beside a library.
            if plan.cargo_env != *environment
                || (plan.upstream_library() && !(live && ignores_search_path(plan, target)))
                || !go_by_finds(
                    &mut plan.guard_files,
                    BTreeSet::new(),
                    dirs,
                    &self.dirs,
                    work,
                )
            {
                return;
            }
            plan.by_finds = true;
            plan.cargo_env = here;
        }
        if plan.cargo_env == here
            && let Some(text) = &self.text
        {
            plan.env[at].1 = text.as_bytes().to_vec();
        }
    }
}

/// Whether the source of a library in the target directory doesn't ask for
/// the search path, by the list of what it asked for that its compiler
/// wrote.
fn ignores_search_path(plan: &CheckPlan, target: &Path) -> bool {
    let name = format!("{}{}.d", plan.crate_name, plan.extra_filename);
    fs::read(target.join(&plan.profile_deps_rel).join(name)).is_ok_and(|text| {
        !text.split(|b| *b == b'\n').any(|line| {
            line.strip_prefix(b"# env-dep:PATH")
                .is_some_and(|rest| matches!(rest.first(), None | Some(b'=')))
        })
    })
}

impl SharedGuards<'_> {
    fn search(&mut self) -> &mut SearchPaths {
        self.search.get_or_insert_with(SearchPaths::here)
    }

    // The plans of a repository with forty crates name 16,000 files, each
    // in many plans. What is not remembered is asked for with every plan.
    const MAX_NAMES: usize = 1 << 16;
    const MAX_NAME_BYTES: usize = 16 << 20;

    fn on_disk() -> Self {
        Self {
            cache_source_stamps: true,
            ..Self::default()
        }
    }

    pub(crate) fn compiler_stamp(
        &mut self,
        path: &Path,
        stamps: &crate::stamps::StampCache,
    ) -> Option<Digest> {
        if let Some((name, stamp)) = &self.compiler
            && name == path.as_os_str()
        {
            return *stamp;
        }
        let stamp = program_stamp(path, stamps);
        self.compiler = Some((path.as_os_str().to_owned(), stamp));
        stamp
    }

    // Jato records paths from each script's working directory. Many
    // scripts reach the same files as crates/pkg/../../inputs/FILE.
    // Only share the suffix after checking that the walk out and back
    // actually works and crosses no links. Keep the original path for IO.
    fn key<'a>(&mut self, root: &Path, name: &'a OsStr) -> &'a OsStr {
        let raw = name.as_bytes();
        let Some(at) = memchr::memmem::find(raw, b"/../") else {
            return name;
        };
        if raw.starts_with(b"/")
            || root.as_os_str().len() + 1 + raw.len() >= libc::PATH_MAX as usize
        {
            return name;
        }
        let down = &raw[..at];
        let depth = 1 + memchr::memchr_iter(b'/', down).count();
        // A miss here is cheap. Bound the extra probes on deep trees.
        if depth > 16 {
            return name;
        }
        let mut rest = &raw[at + 1..];
        for _ in 0..depth {
            let Some(next) = rest.strip_prefix(b"../") else {
                return name;
            };
            rest = next;
        }
        if rest.is_empty() || rest.starts_with(b"/") {
            return name;
        }
        let prefix = OsStr::from_bytes(&raw[..raw.len() - rest.len()]);
        let verified = if let Some(&ok) = self.returns_to_root.get(prefix) {
            ok
        } else {
            if self.returns_to_root.len() >= 256
                || prefix.len() > Self::MAX_NAME_BYTES - self.name_bytes
            {
                return name;
            }
            let mut path = root.to_owned();
            let ok = down.split(|&b| b == b'/').all(|part| {
                if matches!(part, b"" | b"." | b"..") {
                    return false;
                }
                path.push(OsStr::from_bytes(part));
                path.symlink_metadata().is_ok_and(|m| m.is_dir())
            }) && root.join(prefix).is_dir();
            self.returns_to_root.insert(prefix.to_owned(), ok);
            self.name_bytes += prefix.len();
            ok
        };
        if verified {
            OsStr::from_bytes(rest)
        } else {
            name
        }
    }

    pub(crate) fn script_sources_changed(
        &mut self,
        sources: &[SourceEntry],
        work: &Path,
        store: &Store,
    ) -> bool {
        sources_changed(
            sources,
            work,
            store.stamps(),
            self.editor.unwrap_or(&BTreeMap::new()),
            Some(&mut self.sources),
        )
    }

    fn script_holds(
        &mut self,
        work: &Path,
        store: &Store,
        package: &Path,
        digest: Digest,
        relocated: bool,
    ) -> bool {
        let key = (package.to_owned(), digest, relocated);
        if let Some(&known) = self.scripts.get(&key) {
            return known;
        }
        // A compiler of a build dependency can have a script of its
        // own. A cycle or missing observation gives the build to Cargo.
        // Keep refusals at the bounds too, even if a shorter path to
        // the same script would fit. This bounds work across callers.
        if self.scripts.len() >= 4096 || self.script_depth >= 16 {
            return false;
        }
        self.scripts.insert(key.clone(), false);
        self.script_depth += 1;
        let valid = crate::direct_test::script_holds(store, work, package, digest, relocated, self)
            .is_some();
        self.script_depth -= 1;
        self.scripts.insert(key, valid);
        valid
    }

    // Use lookahead only for metadata. Reads of directories, contents
    // and executable paths still wait for all preceding checks. Consume
    // results in plan order, including the very first failing input.
    pub(crate) fn first_changed(
        &mut self,
        guards: &[GuardFile],
        root: &Path,
        store: &Store,
        relocated: bool,
    ) -> Option<usize> {
        let stamps = store.stamps();
        for (batch, chunk) in guards.chunks(PLAN_BATCH).enumerate() {
            let mut reads = read_plan_batch(
                chunk,
                |g| {
                    let name = g.rel_path.as_os_str();
                    g.check == GuardCheck::Attributes
                        && !self.attributes.contains_key(name)
                        && memchr::memmem::find(name.as_bytes(), b"/../").is_none()
                },
                |guard| {
                    let mut source = None;
                    let value = guard.current_and_source(
                        &root.join(&guard.rel_path),
                        stamps,
                        self.cache_source_stamps.then_some(&mut source),
                    );
                    AttributeRead { value, source }
                },
            )
            .into_iter()
            .peekable();
            for (i, guard) in chunk.iter().enumerate() {
                if guard.check == GuardCheck::Script {
                    if guard.digest.is_some_and(|digest| {
                        self.script_holds(root, store, &guard.rel_path, digest, relocated)
                    }) {
                        continue;
                    }
                    return Some(batch * PLAN_BATCH + i);
                }
                let actual = if let Some((_, read)) = reads.next_if(|(at, _)| *at == i) {
                    self.current_named(guard, root, stamps, guard.rel_path.as_os_str(), Some(read))
                } else {
                    self.current(guard, root, stamps)
                };
                if !guard.matches_live(actual, relocated) {
                    return Some(batch * PLAN_BATCH + i);
                }
            }
        }
        None
    }

    pub(crate) fn current(
        &mut self,
        guard: &GuardFile,
        root: &Path,
        stamps: &crate::stamps::StampCache,
    ) -> io::Result<Option<Digest>> {
        // Access is checked on the spelling used for the lookup, including
        // any directory traversals. Never reuse a shorter permission probe.
        let path = guard.rel_path.as_os_str();
        let name = match guard.check {
            GuardCheck::Program | GuardCheck::Update => path,
            _ => self.key(root, path),
        };
        self.current_named(guard, root, stamps, name, None)
    }

    fn current_named(
        &mut self,
        guard: &GuardFile,
        root: &Path,
        stamps: &crate::stamps::StampCache,
        name: &OsStr,
        read: Option<AttributeRead>,
    ) -> io::Result<Option<Digest>> {
        let count = self.contents.len()
            + self.observed_files.len()
            + self.programs.len()
            + self.updates.len()
            + self.attributes.len()
            + self.probed.len()
            + self.link_probed.len()
            + self.found.len()
            + self.observed.len()
            + self.directories.len()
            + self.links.len();
        let values = match guard.check {
            GuardCheck::Contents => &mut self.contents,
            GuardCheck::Observed => &mut self.observed,
            GuardCheck::ObservedFile => &mut self.observed_files,
            GuardCheck::Attributes => &mut self.attributes,
            GuardCheck::Probed => &mut self.probed,
            GuardCheck::LinkProbed => &mut self.link_probed,
            GuardCheck::Found => &mut self.found,
            GuardCheck::Script => return Err(io::Error::other("script needs its compiler plan")),
            // Permission checks differ even on the same regular file.
            // Only share a successful observation of the same kind.
            GuardCheck::Program => &mut self.programs,
            GuardCheck::Update => &mut self.updates,
            GuardCheck::Directory => &mut self.directories,
            GuardCheck::Link => &mut self.links,
        };
        if let Some(&actual) = values.get(name) {
            return Ok(actual);
        }
        let copy_source = self.cache_source_stamps
            && guard.check == GuardCheck::Attributes
            && name == guard.rel_path.as_os_str()
            && self.sources.has_room(name);

        let mut source = None;
        let actual = if let Some(read) = read {
            source = read.source;
            read.value?
        } else {
            guard.current_and_source(
                &root.join(&guard.rel_path),
                stamps,
                copy_source.then_some(&mut source),
            )?
        };
        if copy_source && source.is_some() {
            self.sources.remember(name, source);
        }
        // Bound both the table and the path storage. Oversize loads still
        // check each uncached guard, and retain hits up to the bound.
        if count < Self::MAX_NAMES && name.len() <= Self::MAX_NAME_BYTES - self.name_bytes {
            values.insert(name.to_owned(), actual);
            self.name_bytes += name.len();
        }
        Ok(actual)
    }
}

// Without a target mount, rustc can also examine the canonical
// --extern name. When the original target is gone, a new compiler
// still runs against the relocated dependencies and checks the saved
// queries itself. Never reuse a verdict or an output for this case.
// Keep a fresh session for a replaced target or a loaded macro, which
// can read the old name outside rustc's dependency tracking.
fn can_seed_without_original_target(plan: &CheckPlan, target: &Path) -> bool {
    let library = |path: &Path| {
        matches!(
            path.extension().and_then(OsStr::to_str),
            Some("rmeta" | "rlib")
        )
    };
    plan.captured_target_dir != target
        && plan.is_metadata_only
        && plan.target_deps.iter().all(|dep| library(&dep.rel_path))
        && plan.externs.iter().all(|dep| library(&dep.target_rel))
        && fs::symlink_metadata(&plan.captured_target_dir)
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

// A compiler can canonicalize --extern to an absolute name. After
// another Cargo selection replaces that metadata or archive, the old observation
// no longer proves anything. A direct compiler can take a new one,
// but only for its own reads, never those of a build script.
fn recheck_extern_guard(item: &mut LoadedPlan, work: &Path, store: &Store) -> bool {
    let stamps = store.stamps();
    let Some(GuardFailure::Input(index)) = item.guard_failure else {
        return false;
    };
    let plan = &item.plan;
    let compiler_extern = |guard: &GuardFile| {
        matches!(
            guard.check,
            GuardCheck::ObservedFile | GuardCheck::Probed | GuardCheck::LinkProbed
        ) && guard.rel_path.is_absolute()
            && matches!(
                guard.rel_path.extension().and_then(OsStr::to_str),
                Some("rmeta" | "rlib")
            )
            && guard
                .rel_path
                .strip_prefix(&plan.captured_target_dir)
                .is_ok_and(|rel| plan.externs.iter().any(|ext| ext.target_rel == rel))
    };
    if plan.out_dir_rel.is_some() || !compiler_extern(&plan.guard_files[index]) {
        return false;
    }
    // Keep the original plan intact. Even the temporary copy must still
    // pass all its other guards, including any subsequent changed input.
    let mut fresh = plan.clone();
    let mut changed = false;
    for guard in &mut fresh.guard_files {
        if !compiler_extern(guard) {
            continue;
        }
        let Ok(now) = guard.current(&guard.rel_path, stamps) else {
            return false;
        };
        if now != guard.digest {
            guard.digest = now;
            changed = true;
        }
    }
    if !changed
        || plan_guard_failure(&fresh, work, store, item.relocated, &mut Default::default())
            .is_some()
    {
        return false;
    }
    item.guard_failure = None;
    item.sources_match = false;
    item.live_rmeta_matches = false;
    true
}

// Keep the first failure from the same validation used to rank the plan.
// Rechecking after selection could report a different input after an edit.
fn plan_guard_failure(
    plan: &CheckPlan,
    workspace_root: &Path,
    store: &Store,
    relocated: bool,
    shared: &mut SharedGuards,
) -> Option<GuardFailure> {
    if shared.compiler_stamp(&plan.program, store.stamps()) != Some(plan.rustc_stamp) {
        return Some(GuardFailure::Compiler);
    }
    if !shared.search().admits(plan) {
        return Some(GuardFailure::CargoEnvironment);
    }
    let changed = shared.first_changed(&plan.guard_files, workspace_root, store, relocated);
    if let Some(index) = changed {
        return Some(GuardFailure::Input(index));
    }
    (!crate::overlay::has_overrides(&plan.required_overrides)
        || !watched_env_valid(&plan.watched_env, &plan.env))
    .then_some(GuardFailure::Environment)
}

/// Cargo can replan a test after an unrelated package changed without
/// invoking any compilers. Only refresh local plans for retained units
/// of that same selection, using the exact old and new observed locks.
pub(crate) fn refresh_replanned_tests(
    job: &Job,
    store: &Store,
    before: &Manifest,
    after: &Manifest,
    retained: impl Iterator<Item = u32>,
) {
    let (Some(work), Some(target)) = (job.roots.path(roots::WORK), job.roots.path(roots::TARGET))
    else {
        return;
    };
    let lock = Path::new("Cargo.lock");
    let observed = |m: &Manifest| {
        m.cargos.iter().find_map(|&i| {
            let input = &m.inputs[i as usize];
            if input.root == roots::WORK
                && input.path == lock
                && input.link.is_none()
                && m.read.binary_search(&i).is_ok()
                && let State::File(d, _, _) = input.state
            {
                Some(d)
            } else {
                None
            }
        })
    };
    let (Some(old), Some(new)) = (observed(before), observed(after)) else {
        return;
    };
    if old == new {
        return;
    }
    let metadata: HashMap<_, _> = retained
        .map(|i| &before.outputs[i as usize])
        .filter(|o| {
            o.root == roots::TARGET
                && o.encoding == crate::manifest::Encoding::Raw
                && o.path.extension() == Some(OsStr::new("rmeta"))
        })
        .map(|o| (o.path.as_path(), o.digest))
        .collect();
    if metadata.is_empty() {
        return;
    }
    let stamps = store.stamps();
    let mut shared = SharedGuards::on_disk();
    let buffers = BTreeMap::new();
    let mut writes = Vec::new();
    let now = now_secs();
    for (key, blob) in store.list_check_plan_entries(&plan_ws_prefix_v2(work, false)) {
        let Some(mut plan) = CheckPlan::decode_indexed(&blob, &key, work) else {
            continue;
        };
        if plan.is_clippy
            || plan.target_alias
                != PlanLocation::new(work, job.roots.target.as_ref())
                    .for_unit(plan.out_dir_rel.is_some())
            || plan.captured_target_dir != target
            || now.saturating_sub(plan.recorded_at_secs) > PLAN_MAX_AGE_SECS
        {
            continue;
        }
        let rel = plan.profile_deps_rel.join(&plan.produced_rmeta_name);
        let Some(&digest) = metadata.get(rel.as_path()) else {
            continue;
        };
        if plan.produced_rmeta_digest != Some(digest) {
            continue;
        }
        let Some(guard) = plan.guard_files.iter_mut().find(|g| {
            g.rel_path == lock && g.check == GuardCheck::Contents && g.digest == Some(old)
        }) else {
            continue;
        };
        guard.digest = Some(new);
        // Validate even the replacement guard against disk. Keep all
        // source, compiler, environment and build script checks intact.
        if plan_guard_failure(&plan, work, store, false, &mut shared).is_some()
            || plan_sources_changed_cached(&plan, work, stamps, &buffers, &mut shared.sources)
            || digest_file_fast(&target.join(&rel), stamps) != Some(digest)
        {
            continue;
        }
        plan.recorded_at_secs = now;
        if let Ok(encoded) = plan.encode() {
            // Retain the selection suffix of a local variant. Updating
            // a lockfile guard cannot change its target or selection.
            writes.push((key, encoded));
        }
    }
    let refs: Vec<_> = writes
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    store.put_check_plans(&refs);
}

struct FreshArtifact {
    manifest: PathBuf,
    path: PathBuf,
}

/// After a successful Cargo fallback (`jato check` / `jato clippy`), Cargo emits
/// `"compiler-artifact"` JSON with `"fresh": true` for clean upstream workspace
/// crates it verified fresh without invoking `rustc`. Refresh those plans'
/// `guard_files` (such as a merged `Cargo.lock` touching unrelated crates) ONLY
/// when compiler stamp, watched env, sources, and live `.rmeta` BLAKE3 digest on
/// disk all still match verbatim — eliminating repeat `diag_fb_guard` fallbacks.
fn refresh_fresh_plans(
    store: &Store,
    workspace_root: &Path,
    effective_target: &Path,
    want_clippy: bool,
    fresh_artifacts: &[FreshArtifact],
) {
    if fresh_artifacts.is_empty() {
        return;
    }
    let empty_bufs = BTreeMap::new();
    let location = PlanLocation::new(workspace_root, Root::target(effective_target).as_ref());
    let loaded = load_workspace_plans(
        store,
        workspace_root,
        effective_target,
        want_clippy,
        &empty_bufs,
    );
    // A new checkout can have no local plans and a different lockfile
    // from every sibling. Cargo still knows the exact fresh metadata
    // path, so it can identify an observed plan by digest alone.
    let git_dir = crate::ra::git_common_dir(workspace_root);
    if loaded.is_empty()
        && !git_dir.as_ref().is_some_and(|gd| {
            let key = plan_rmeta_key(gd, want_clippy, &[0; 32]);
            store.has_check_plan_prefix(&key[..34])
        })
    {
        return;
    }
    let mut best_by_stem: HashMap<String, usize> = HashMap::new();
    for (idx, item) in loaded.iter().enumerate() {
        let rank = (
            item.guard_failure.is_none(),
            item.live_rmeta_matches,
            item.sources_match,
            !item.relocated,
            item.plan.produced_rmeta_digest.is_some(),
            item.plan.recorded_at_secs,
        );
        match best_by_stem.get(&item.plan.produced_stem).copied() {
            Some(prev)
                if (
                    loaded[prev].guard_failure.is_none(),
                    loaded[prev].live_rmeta_matches,
                    loaded[prev].sources_match,
                    !loaded[prev].relocated,
                    loaded[prev].plan.produced_rmeta_digest.is_some(),
                    loaded[prev].plan.recorded_at_secs,
                ) >= rank => {}
            _ => {
                best_by_stem.insert(item.plan.produced_stem.clone(), idx);
            }
        }
    }
    let stamps = store.stamps();
    let mut shared = SharedGuards::on_disk();
    let mut pending = Vec::<crate::cas::PlanWrite>::new();
    let mut pending_rmetas = HashSet::new();
    let mut seen_stems: HashSet<&str> = HashSet::new();
    for FreshArtifact {
        manifest,
        path: artifact_path,
    } in fresh_artifacts
    {
        let Some(stem) = artifact_path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        if !seen_stems.insert(stem) {
            continue;
        }
        let candidate = best_by_stem.get(stem).map(|&idx| &loaded[idx]);
        if candidate.is_some_and(|item| !item.relocated && item.guard_failure.is_none())
            || (candidate.is_none() && git_dir.is_none())
        {
            continue;
        }
        let rmeta_path = if artifact_path.extension() == Some(OsStr::new("rmeta")) {
            artifact_path.clone()
        } else {
            artifact_path.with_extension("rmeta")
        };
        let Ok(rel) = rmeta_path.strip_prefix(effective_target) else {
            continue;
        };
        let live_digest = digest_file_fast(&rmeta_path, stamps);
        let rescued_plan: Option<CheckPlan>;
        // Each stem identifies a distinct workspace and repository key.
        // The rmeta index can alias across stems. Publish its predecessor
        // before attempting rescue, comparing ranks or inheriting inputs.
        if live_digest.is_some_and(|d| pending_rmetas.contains(&d)) {
            store.flush_fresh_plans(&mut pending);
            pending_rmetas.clear();
        }
        let plan: &CheckPlan = if let Some(item) = candidate {
            &item.plan
        } else if let (Some(gd), Some(ld)) = (git_dir.as_deref(), live_digest) {
            rescued_plan = store
                .get_check_plan(&artifact_key(gd, want_clippy, &ld, rel))
                .and_then(|b| CheckPlan::decode_for_rmeta(&b, want_clippy, ld))
                .filter(|p| {
                    p.produced_stem == stem
                        && !p.pinned
                        && now_secs().saturating_sub(p.recorded_at_secs) <= PLAN_MAX_AGE_SECS
                        && workspace_root.join(&p.crate_root).is_file()
                        && workspace_root.join(&p.package_manifest).is_file()
                });
            let Some(ref p) = rescued_plan else {
                continue;
            };
            p
        } else {
            continue;
        };
        let Some(expected_digest) = plan.produced_rmeta_digest else {
            continue;
        };
        // Cargo found the crate fresh along the search path here, which it
        // would not have if the source asked for another one's text.
        let mut updated = plan.clone();
        shared
            .search()
            .follow(&mut updated, workspace_root, effective_target, true);
        if plan.target_alias != location.for_unit(plan.out_dir_rel.is_some())
            || live_digest != Some(expected_digest)
            || &plan.package_manifest != manifest
            || plan.artifact_path() != rel
            || shared.compiler_stamp(&plan.program, stamps) != Some(plan.rustc_stamp)
            || !shared.search().admits(&updated)
            || !crate::overlay::has_overrides(&plan.required_overrides)
            || !watched_env_valid(&plan.watched_env, &plan.env)
        {
            continue;
        }
        // Cargo freshness can refresh manifest/lockfile bookkeeping. It
        // cannot establish that a macro observed newly added inputs.
        let mut valid = true;
        for g in &mut updated.guard_files {
            let Ok(digest) = shared.current(g, workspace_root, stamps) else {
                valid = false;
                break;
            };
            if digest != g.digest
                && (g.check != GuardCheck::Contents
                    // A digest alone can bridge a different workspace
                    // lockfile, never a different package manifest.
                    || (candidate.is_none() && g.rel_path != Path::new("Cargo.lock"))
                    || !matches!(
                        g.rel_path.file_name().and_then(OsStr::to_str),
                        Some("Cargo.toml" | "Cargo.lock")
                    ))
            {
                valid = false;
                break;
            }
            g.digest = digest;
        }
        if !valid
            || plan_sources_changed_cached(
                plan,
                workspace_root,
                stamps,
                &empty_bufs,
                &mut shared.sources,
            )
        {
            continue;
        }
        updated.recorded_at_secs = now_secs();
        if updated.captured_target_dir != effective_target {
            updated.captured_inc_mark = None;
        }
        updated.captured_target_dir = effective_target.to_path_buf();
        let mut write = crate::cas::PlanWrite::default();
        prepare_check_plan(store, workspace_root, updated, false, &mut write);
        if write.keys.is_empty() {
            continue;
        }
        if !write.fits_after(&pending) {
            store.flush_fresh_plans(&mut pending);
            pending_rmetas.clear();
        }
        // Empty artifacts from distinct stems never share an index key.
        if !empty_metadata(&expected_digest) {
            pending_rmetas.insert(expected_digest);
        }
        pending.push(write);
    }
    store.flush_fresh_plans(&mut pending);
}

/// Keep the source lookup independent of directory and manifest probes.
/// A tree with many modules also looks for a missing mod.rs beside each
/// source. Filling the guard cache must not cost a second stat of every
/// remaining source. Once either bound is reached, just read as usual.
#[derive(Default)]
pub(crate) struct SourceDigests {
    values: HashMap<OsString, Option<Digest>>,
    bytes: usize,
}

impl SourceDigests {
    const MAX_SOURCES: usize = 1 << 16;

    fn has_room(&self, name: &OsStr) -> bool {
        self.values.len() < Self::MAX_SOURCES
            && name.len() <= SharedGuards::MAX_NAME_BYTES - self.bytes
    }

    fn remember(&mut self, name: &OsStr, digest: Option<Digest>) {
        if self.has_room(name) && self.values.insert(name.to_owned(), digest).is_none() {
            self.bytes += name.len();
        }
    }
}

fn plan_sources_changed_cached(
    plan: &CheckPlan,
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
    cache: &mut SourceDigests,
) -> bool {
    sources_changed(
        &plan.sources,
        workspace_root,
        stamps,
        editor_buffers,
        Some(cache),
    )
}

fn plan_sources_changed(
    plan: &CheckPlan,
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
) -> bool {
    sources_changed(&plan.sources, workspace_root, stamps, editor_buffers, None)
}

// A fresh selection must still check its own sources even if the same
// plan just competed for a slot. Share only within the caller's pass.
// Batch metadata reads and stamp hits. Leave cold file reads and edits
// in order and stop at the first difference.
pub(crate) fn sources_changed(
    sources: &[SourceEntry],
    workspace_root: &Path,
    stamps: &crate::stamps::StampCache,
    editor_buffers: &BTreeMap<PathBuf, String>,
    mut cache: Option<&mut SourceDigests>,
) -> bool {
    for chunk in sources.chunks(PLAN_BATCH) {
        let mut reads = read_plan_batch(
            chunk,
            |src| {
                !cache
                    .as_ref()
                    .is_some_and(|c| c.values.contains_key(src.rel_path.as_os_str()))
            },
            |src| {
                let path = workspace_root.join(&src.rel_path);
                if editor_buffers.contains_key(&path) {
                    return None;
                }
                let meta = fs::metadata(path).ok()?;
                if !meta.is_file() {
                    return None;
                }
                stamps.get(&Stamp::of(&meta))
            },
        )
        .into_iter()
        .peekable();
        for (i, src) in chunk.iter().enumerate() {
            let name = src.rel_path.as_os_str();
            let prefetched = reads.next_if(|(at, _)| *at == i).and_then(|(_, d)| d);
            let cur = if let Some(&d) = cache.as_ref().and_then(|c| c.values.get(name)) {
                d
            } else {
                let d = prefetched.or_else(|| {
                    live_file_digest(workspace_root, &src.rel_path, stamps, editor_buffers)
                });
                if let Some(c) = cache.as_mut() {
                    c.remember(name, d);
                }
                d
            };
            if cur != Some(src.digest) {
                return true;
            }
        }
    }
    false
}

/// Cargo exposes the configured spelling through OUT_DIR. The compiler
/// can read it as plain data, independently of opening any files there.
pub(crate) fn resolve_target_dir(
    workspace: &Path,
    cwd: &Path,
    explicit: Option<&Path>,
) -> Option<PathBuf> {
    let path = explicit
        .map(PathBuf::from)
        .or_else(|| env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .or_else(|| env::var_os("CARGO_BUILD_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| workspace.join("target"));
    (!path.as_os_str().is_empty()).then(|| cwd.join(path).components().collect())
}

fn diagnostic_target(
    workspace: &Path,
    cwd: &Path,
    config: &crate::overlay::CargoConfig,
    manifest: Option<&Path>,
    budget: &DiagBudget,
) -> Option<PathBuf> {
    if !config.target_dir || env::var_os("CARGO_TARGET_DIR").is_some() {
        return resolve_target_dir(workspace, cwd, None);
    }
    // Only Cargo can resolve target-dir relative to the file defining it.
    // Use the caller's directory for member-specific configuration.
    #[derive(Deserialize)]
    struct Location {
        target_directory: PathBuf,
    }
    let (status, out, _) =
        capture_command_with_budget(inventory_command(manifest).ok()?, cwd, budget).ok()?;
    if !status.success() {
        return None;
    }
    let path = serde_json::from_slice::<Location>(&out)
        .ok()?
        .target_directory;
    path.is_absolute().then_some(path)
}

#[derive(Debug, PartialEq, Eq)]
enum RustcFallback {
    None,
    Extern {
        code: Option<String>,
        message: String,
    },
    Incremental,
}

struct ParsedRustcDiags {
    quiet: bool,
    diags: Vec<DiagItem>,
    other_errors: Vec<DiagItem>,
    saw_filtered_error: bool,
    saw_other_error: bool,
    fallback: RustcFallback,
}

const INCREMENTAL_ICE: &str = "encountered incremental compilation error with ";

/// Some diagnostics put the ICE label in the message itself. Accept this
/// form only for a compiler-wide diagnostic. A source-level compile_error!
/// with the exact same wording has a span.
fn is_incremental_ice(msg: &Value) -> bool {
    let Some(text) = msg["message"].as_str() else {
        return false;
    };
    let labeled = text.strip_prefix("internal compiler error: ");
    match msg["level"].as_str() {
        Some("error: internal compiler error") => {
            labeled.unwrap_or(text).starts_with(INCREMENTAL_ICE)
        }
        Some("error") => {
            labeled.is_some_and(|s| s.starts_with(INCREMENTAL_ICE))
                && msg["code"].is_null()
                && msg["spans"].as_array().is_some_and(Vec::is_empty)
        }
        _ => false,
    }
}

fn incremental_ice(output: &[u8], cargo: bool) -> bool {
    output.split(|&b| b == b'\n').any(|line| {
        if memchr::memmem::find(line, INCREMENTAL_ICE.as_bytes()).is_none() {
            return false;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        let msg = if cargo {
            if value["reason"] != "compiler-message" || is_custom_build_target(&value) {
                return false;
            }
            &value["message"]
        } else {
            &value
        };
        is_incremental_ice(msg)
    })
}

fn parse_rustc_json_diagnostics(
    stderr_bytes: &[u8],
    workspace_root: &Path,
    base: &Path,
    filter_set: &HashSet<PathBuf>,
    max_sev: u8,
    source_label: &str,
) -> ParsedRustcDiags {
    let mut diags = Vec::new();
    let mut other_errors = Vec::new();
    let mut saw_filtered_error = false;
    let mut saw_other_error = false;
    let mut fallback = RustcFallback::None;
    let mut quiet = true;

    for line in stderr_bytes.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        // Direct `rustc --error-format=json` emits diagnostic JSON objects directly
        // (with `"$message_type": "diagnostic"` or `"level"`).
        let level = msg.get("level").and_then(Value::as_str).unwrap_or("");
        let sev_num: u8 = match level {
            "error" | "error: internal compiler error" => 1,
            "warning" => 2,
            "note" => 3,
            "help" => 4,
            _ => continue,
        };
        quiet = false;
        let text = msg
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let code = msg
            .pointer("/code/code")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if sev_num == 1 {
            if text.contains("missing optimized MIR") || is_incremental_ice(&msg) {
                fallback = RustcFallback::Incremental;
            } else if fallback == RustcFallback::None
                && (matches!(
                    code.as_deref(),
                    Some("E0463" | "E0514" | "E0460" | "E0464" | "E0786")
                ) || (text.contains("couldn't read")
                    || text.starts_with("couldn't find file") && text.contains("/build/"))
                    && text.contains("/out/")
                    || text.starts_with("extern location for ") && text.contains("does not exist")
                    || crate::command::crate_id_collision(text)
                    || text.contains("can't find crate"))
            {
                // Keep only the first relevant compiler message, without
                // rendered source, spans or arbitrary lines of stderr.
                fallback = RustcFallback::Extern {
                    code: code.clone(),
                    message: text
                        .chars()
                        .take(1024)
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect(),
                };
            }
        }
        let spans = msg
            .get("spans")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let primary = spans
            .iter()
            .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
            .or_else(|| spans.first());
        let Some(primary_span) = primary else {
            if text.starts_with("aborting due to")
                || text.contains("warning emitted")
                || text.contains("warnings emitted")
            {
                continue;
            }
            // An ICE is a failure of the compiler itself. Keep it visible
            // even alongside a source error in a selected file.
            let selected = filter_set.is_empty()
                || level == "error: internal compiler error"
                || is_incremental_ice(&msg);
            if sev_num == 1 {
                if selected {
                    saw_filtered_error = true;
                } else {
                    saw_other_error = true;
                    other_errors.push(DiagItem {
                        file: String::new(),
                        line: 0,
                        col: 0,
                        end_line: 0,
                        end_col: 0,
                        severity: severity_name(sev_num).to_owned(),
                        code: code.clone(),
                        source: Some(source_label.to_owned()),
                        message: text.to_owned(),
                    });
                }
            }
            if selected && sev_num <= max_sev {
                diags.push(DiagItem {
                    file: String::new(),
                    line: 0,
                    col: 0,
                    end_line: 0,
                    end_col: 0,
                    severity: severity_name(sev_num).to_owned(),
                    code,
                    source: Some(source_label.to_owned()),
                    message: text.to_owned(),
                });
            }
            continue;
        };
        let Some(fname) = primary_span.get("file_name").and_then(Value::as_str) else {
            continue;
        };
        let mut full_path = resolve_rustc_path(Path::new(fname), workspace_root);
        // A const assertion can have its primary span in core's panic
        // macro. A file filter also selects calls that expanded into that
        // span. Keep rustc's label but use the selected call's coordinates.
        let mut span = primary_span;
        if !filter_set.is_empty() && !filter_set.contains(&full_path) {
            let mut current = primary_span;
            while let Some(call) = current.pointer("/expansion/span") {
                current = call;
                if let Some(name) = call.get("file_name").and_then(Value::as_str) {
                    let path = resolve_rustc_path(Path::new(name), workspace_root);
                    if filter_set.contains(&path) {
                        full_path = path;
                        span = call;
                        break;
                    }
                }
            }
        }
        let outside_filter = !filter_set.is_empty() && !filter_set.contains(&full_path);
        if outside_filter && sev_num != 1 {
            continue;
        }
        if !outside_filter {
            if sev_num == 1 {
                saw_filtered_error = true;
            }
            if sev_num > max_sev {
                continue;
            }
        }
        let line_start = span.get("line_start").and_then(Value::as_u64).unwrap_or(1) as u32;
        let col_start = span
            .get("column_start")
            .and_then(Value::as_u64)
            .unwrap_or(1) as u32;
        let line_end = span
            .get("line_end")
            .and_then(Value::as_u64)
            .unwrap_or(line_start as u64) as u32;
        let col_end = span
            .get("column_end")
            .and_then(Value::as_u64)
            .unwrap_or(col_start as u64) as u32;
        let label = primary_span
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|l| !l.is_empty());
        let full_msg = match label {
            Some(l) if !text.contains(l) => format!("{text}: {l}"),
            _ => text.to_owned(),
        };
        let item = DiagItem {
            file: display_path(&full_path, base),
            line: line_start,
            col: col_start,
            end_line: line_end,
            end_col: col_end,
            severity: severity_name(sev_num).to_owned(),
            code,
            source: Some(source_label.to_owned()),
            message: full_msg,
        };
        if outside_filter {
            saw_other_error = true;
            other_errors.push(item);
        } else {
            diags.push(item);
        }
    }
    ParsedRustcDiags {
        quiet,
        diags,
        other_errors,
        saw_filtered_error,
        saw_other_error,
        fallback,
    }
}

#[derive(Default)]
pub(crate) struct Depfile {
    pub(crate) files: HashSet<PathBuf>,
    pub(crate) location_dependent: bool,
    // Coverage uses canonical paths. Before storing an answer, guard
    // each noncanonical spelling that led to one of them as well.
    pub(crate) routes: Vec<(PathBuf, PathBuf)>,
    /// The variables the source asked for.
    asked: BTreeSet<Vec<u8>>,
    unresolved: bool,
}

const MAX_SOURCE_ROUTES: usize = 4096;
const MAX_SOURCE_ROUTE_BYTES: usize = 1 << 20;

impl CompilerInputs {
    /// A module such as #[path = "../common.rs"] depends on the directory
    /// that ".." leaves. Preserve every step as a normal directory or
    /// file guard. Refuse symlinks, missing names and excursions outside
    /// the workspace even when the final file is back inside it.
    pub(crate) fn guard_sources(&mut self, deps: &Depfile, work: &Path) -> Option<()> {
        use std::os::unix::fs::MetadataExt;
        use std::path::Component;
        if deps.unresolved || deps.files.is_empty() {
            return None;
        }
        self.asked = deps
            .asked
            .iter()
            .map(|name| (name.clone(), crate::overlay::asked_env(name)))
            .collect();
        let mut guarded = HashMap::new();
        let mut budget = MAX_SOURCE_ROUTE_BYTES;
        for (via, resolved) in &deps.routes {
            let mut rel = PathBuf::new();
            let mut parts = via.strip_prefix(work).ok()?.components().peekable();
            while let Some(part) = parts.next() {
                match part {
                    Component::Normal(name) => rel.push(name),
                    Component::ParentDir if rel.pop() => continue,
                    _ => return None,
                }
                let directory = parts.peek().is_some();
                if let Some(previous) = guarded.get(&rel) {
                    if *previous != directory {
                        return None;
                    }
                    continue;
                }
                budget = budget.checked_sub(rel.as_os_str().len())?;
                if guarded.len() >= MAX_SOURCE_ROUTES {
                    return None;
                }
                let meta = fs::symlink_metadata(work.join(&rel)).ok()?;
                let mode = crate::observe::file_mode(&meta);
                let (check, digest) = if directory && meta.is_dir() {
                    GuardFile::directory(None, mode)
                } else if !directory && meta.is_file() {
                    (
                        GuardCheck::Attributes,
                        Some(guarded_file([0; 32], mode, meta.nlink())),
                    )
                } else {
                    return None;
                };
                self.files
                    .push(GuardFile::observation(&rel, check, digest, None));
                guarded.insert(rel.clone(), directory);
            }
            if work.join(rel) != *resolved {
                return None;
            }
        }
        Some(())
    }
}

fn depfile_path(raw: &[u8], workspace_root: &Path) -> PathBuf {
    // Unescape `\ ` in Make depfiles.
    let mut unescaped = Vec::with_capacity(raw.len());
    let mut idx = 0;
    while idx < raw.len() {
        if raw[idx] == b'\\' && idx + 1 < raw.len() && raw[idx + 1] == b' ' {
            unescaped.push(b' ');
            idx += 2;
        } else {
            unescaped.push(raw[idx]);
            idx += 1;
        }
    }
    let p = Path::new(OsStr::from_bytes(&unescaped));
    join_rustc_path(p, workspace_root)
}

pub(crate) fn parse_depfile_sources(depfile: &Path, workspace_root: &Path) -> io::Result<Depfile> {
    read_depfile(BufReader::new(File::open(depfile)?), workspace_root)
}

pub(crate) fn read_depfile(reader: impl BufRead, workspace_root: &Path) -> io::Result<Depfile> {
    let mut deps = Depfile::default();
    let mut remaining = MAX_SOURCE_ROUTE_BYTES;
    for line in reader.split(b'\n') {
        let line = line?;
        if let Some(env) = line.strip_prefix(b"# env-dep:") {
            // An edit can introduce a checkout dependency after the
            // original Cargo plan was captured. A successful check can
            // have no diagnostics and an empty metadata file.
            // Include caller-defined variables, path lists and generated
            // paths outside the workspace. A slash is enough to decline
            // sharing, even when a compiler escaped the path in this file.
            deps.location_dependent |= env.contains(&b'/');
            let name = env.split(|b| *b == b'=').next().unwrap_or(env);
            // rustc writes some bytes otherwise than they are.
            deps.unresolved |= name.contains(&b'\\');
            deps.asked.insert(name.to_vec());
            continue;
        }
        let Some(raw) = line.strip_suffix(b":") else {
            continue;
        };
        let named = depfile_path(raw, workspace_root);
        match fs::canonicalize(&named) {
            Ok(resolved) => {
                // Keep collecting coverage even after declining to cache.
                // Bound spelling storage as well as the later path walk.
                if resolved != named && !deps.unresolved {
                    let size = named.as_os_str().len() + resolved.as_os_str().len();
                    if deps.routes.len() == MAX_SOURCE_ROUTES || size > remaining {
                        deps.unresolved = true;
                        deps.routes.clear();
                    } else {
                        remaining -= size;
                        deps.routes.push((named, resolved.clone()));
                    }
                }
                deps.files.insert(resolved);
            }
            Err(_) => {
                deps.unresolved = true;
                deps.files.insert(named);
            }
        }
    }
    Ok(deps)
}

/// Wait policy for `jato diag` compiler subprocesses.
///
/// By default (when `--timeout` is not passed), `DIAG_SLOW_GOAL_SECS` (600 s)
/// is a soft reporting goal: if compiler verification is still active past it,
/// Jato prints one notice to stderr with live host load and lets the running
/// compiler finish instead of killing and discarding in-progress work.
/// Explicit `--timeout SECS` enforces a hard wall-clock deadline that kills
/// the compiler process group on expiry.
struct DiagBudget {
    started: Instant,
    hard_deadline: Option<(Instant, u64)>,
    slow_goal: Duration,
    tool_label: &'static str,
    slow_reported: AtomicBool,
    incremental_retries: AtomicUsize,
}

impl DiagBudget {
    fn new(
        started: Instant,
        timeout_secs: Option<u64>,
        slow_goal: Duration,
        tool_label: &'static str,
    ) -> Self {
        let hard_deadline = timeout_secs.map(|raw| {
            let secs = raw.min(MAX_TIMEOUT_SECS);
            let deadline = started
                .checked_add(Duration::from_secs(secs))
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(secs));
            (deadline, secs)
        });
        Self {
            started,
            hard_deadline,
            slow_goal,
            tool_label,
            slow_reported: AtomicBool::new(false),
            incremental_retries: AtomicUsize::new(0),
        }
    }

    fn from_cli(started: Instant, timeout_secs: Option<u64>, want_clippy: bool) -> Self {
        let slow_goal = env::var("JATO_TEST_DIAG_GOAL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(DIAG_SLOW_GOAL_SECS));
        let tool_label = if want_clippy { "clippy" } else { "rustc" };
        Self::new(started, timeout_secs, slow_goal, tool_label)
    }

    fn timeout_error(&self, secs: u64) -> anyhow::Error {
        anyhow::anyhow!(
            "timed out after {secs} s checking with {}. Compiler verification is incomplete.",
            self.tool_label
        )
    }

    fn check_before_step(&self) -> Result<()> {
        if let Some((deadline, timeout_secs)) = self.hard_deadline {
            if Instant::now() >= deadline {
                return Err(self.timeout_error(timeout_secs));
            }
        } else {
            self.maybe_report_slow();
        }
        Ok(())
    }

    fn take_metadata(&self, cache: &Path) -> Result<crate::jobs::Place> {
        self.check_before_step()?;
        let permit = crate::jobs::take_metadata(cache, self.hard_deadline.map(|(end, _)| end));
        // Report the same diagnostic on a timeout in the queue as in
        // the compiler. A late permit must never start another child.
        self.check_before_step()?;
        permit.context("waiting for a diagnostic compiler slot")
    }

    fn maybe_report_slow(&self) {
        if self.hard_deadline.is_none()
            && self.started.elapsed() >= self.slow_goal
            && !self.slow_reported.swap(true, Ordering::AcqRel)
        {
            let elapsed_secs = self.started.elapsed().as_secs();
            let pressure = crate::jobs::sample_host_pressure();
            let cpus = thread::available_parallelism().map_or(0, |n| n.get());
            eprintln!(
                "{}",
                format_slow_notice(self.tool_label, elapsed_secs, pressure.load1, cpus)
            );
        }
    }

    fn was_slow_reported(&self) -> bool {
        self.slow_reported.load(Ordering::Acquire)
    }
}

fn format_slow_notice(tool_label: &str, elapsed_secs: u64, load1: f64, cpus: usize) -> String {
    if load1 > 0.0 && cpus > 0 {
        format!(
            "jato: diag still checking with {tool_label} after {elapsed_secs} s (host load {load1:.1} on {cpus} CPUs); letting it finish (pass --timeout SECS for a hard limit)"
        )
    } else {
        format!(
            "jato: diag still checking with {tool_label} after {elapsed_secs} s; letting it finish (pass --timeout SECS for a hard limit)"
        )
    }
}

/// What somebody else wants of a compiler while it runs.
struct Watch<'a> {
    /// Set where its answer is no longer wanted.
    stopped: &'a AtomicBool,
    /// Where the metadata will be, which wasn't there before. rustc gives the
    /// file this name when all of it is written, and another crate can be
    /// compiled against it then. The compiler goes on to save its state,
    /// which takes a tenth of its time and more.
    metadata: &'a Path,
    /// Called once when it is there.
    metadata_written: &'a dyn Fn(),
}

fn wait_for_diagnostic(
    child: &mut std::process::Child,
    budget: &DiagBudget,
    completion: Option<std::os::fd::OwnedFd>,
) -> Result<ExitStatus> {
    wait_watching(child, budget, completion, None)
}

fn wait_watching(
    child: &mut std::process::Child,
    budget: &DiagBudget,
    mut completion: Option<std::os::fd::OwnedFd>,
    watch: Option<&Watch<'_>>,
) -> Result<ExitStatus> {
    use std::os::fd::AsRawFd;
    let mut awaited = watch;
    loop {
        // Always collect an already-exited child before applying the deadline.
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let given_up = match budget.hard_deadline {
            Some((end, secs)) if Instant::now() >= end => Some(budget.timeout_error(secs)),
            _ if watch.is_some_and(|w| w.stopped.load(Ordering::Acquire)) => {
                Some(anyhow!(NOT_WANTED))
            }
            _ => None,
        };
        if let Some(why) = given_up {
            // Each diagnostic child starts a dedicated process group.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(why);
        }
        budget.maybe_report_slow();
        let goal = || budget.started.checked_add(budget.slow_goal);
        let mut deadline = match budget.hard_deadline {
            Some((end, _)) => Some(end),
            None if budget.was_slow_reported() => None,
            None => goal(),
        };
        if let Some(watch) = awaited
            && watch.metadata.exists()
        {
            (watch.metadata_written)();
            awaited = None;
        }
        if watch.is_some() {
            let tick = Duration::from_millis(if awaited.is_some() { 20 } else { 100 });
            let next = Instant::now() + tick;
            deadline = Some(deadline.map_or(next, |at| at.min(next)));
        } else if deadline.is_none() {
            return Ok(child.wait()?);
        }
        if let Some(fd) = &completion {
            let mut pfd = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            if crate::command::poll_until(std::slice::from_mut(&mut pfd), deadline).is_ok()
                && pfd.revents & (libc::POLLNVAL | libc::POLLERR) == 0
            {
                continue;
            }
            // A failed poll must never abandon the child or spin on a bad fd.
            completion = None;
        }
        let interval = Duration::from_millis(15);
        thread::sleep(deadline.map_or(interval, |at| {
            at.saturating_duration_since(Instant::now()).min(interval)
        }));
    }
}

/// Why a compiler was stopped whose answer nobody waits for any more.
const NOT_WANTED: &str = "stopped because a crate below failed";

/// Why Cargo is asked where a compiler that had written its metadata failed
/// all the same, or wrote other metadata the second time.
const BUILT_UPON_NOTHING: &str = "a compiler failed after its metadata was used";

fn capture_command_with_budget(
    cmd: Command,
    cwd: &Path,
    budget: &DiagBudget,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    capture_observed(cmd, cwd, budget, None, None)
}

fn capture_observed(
    mut cmd: Command,
    cwd: &Path,
    budget: &DiagBudget,
    compiler: Option<&mut crate::overlay::CompilerReads<'_>>,
    watch: Option<&Watch<'_>>,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    budget.check_before_step()?;
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .process_group(0)
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    let mut child = match compiler {
        Some(c) => c.spawn(&mut cmd),
        None => cmd.spawn(),
    }
    .context(crate::overlay::CompilerStart(
        "starting compiler for diagnostics",
    ))?;
    let completion = crate::command::child_exit_fd(&child);
    let status = wait_watching(&mut child, budget, completion, watch)?;
    stdout.rewind()?;
    stderr.rewind()?;
    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    stdout.read_to_end(&mut out_bytes)?;
    stderr.read_to_end(&mut err_bytes)?;
    Ok((status, out_bytes, err_bytes))
}

/// The compilers of a direct check, each with a thread that waits for it.
struct Compilers<'scope, 'env, T> {
    scope: &'scope thread::Scope<'scope, 'env>,
    tell: mpsc::Sender<(usize, Word<T>)>,
    said: mpsc::Receiver<(usize, Word<T>)>,
    has_metadata: HashSet<usize>,
    answers: HashMap<usize, T>,
    stopped: Arc<AtomicBool>,
    workers: Vec<thread::ScopedJoinHandle<'scope, ()>>,
}

/// What a thread says of the compiler it waits for.
enum Word<T> {
    /// Its metadata is written, and it goes on.
    Metadata,
    /// It has ended. Nothing where the thread panicked.
    Answer(Option<T>),
}

impl<'scope, 'env, T: Send + 'scope> Compilers<'scope, 'env, T> {
    fn new(scope: &'scope thread::Scope<'scope, 'env>) -> Self {
        let (tell, said) = mpsc::channel();
        Self {
            scope,
            tell,
            said,
            has_metadata: HashSet::new(),
            answers: HashMap::new(),
            stopped: Arc::new(AtomicBool::new(false)),
            workers: Vec::new(),
        }
    }

    /// Compile some crates that use nothing of one another. `run` stops its
    /// compiler when the flag is set, and calls the function once when the
    /// metadata is written.
    fn start<I: Send + 'scope>(
        &mut self,
        items: Vec<(usize, I)>,
        max_threads: usize,
        run: impl Fn(&I, &AtomicBool, &dyn Fn()) -> T + Send + Sync + 'scope,
    ) {
        let threads = items.len().min(max_threads);
        let shared = Arc::new((std::sync::Mutex::new(items.into_iter()), run));
        self.workers.extend((0..threads).map(|_| {
            let (tell, stopped, shared) = (self.tell.clone(), self.stopped.clone(), shared.clone());
            self.scope.spawn(move || {
                let (items, run) = &*shared;
                loop {
                    let next = items.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some((unit, item)) = next else { break };
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let say = |word| {
                        let _ = tell.send((unit, word));
                    };
                    let answer = catch_unwind(AssertUnwindSafe(|| {
                        run(&item, &stopped, &|| say(Word::Metadata))
                    }));
                    say(Word::Answer(answer.ok()));
                }
            })
        }));
    }

    /// Wait for one more word from any of them.
    fn listen(&mut self) -> Result<()> {
        match self.said.recv()? {
            (unit, Word::Metadata) => {
                self.has_metadata.insert(unit);
            }
            (unit, Word::Answer(answer)) => {
                let answer = answer.context("a diagnostic worker failed")?;
                self.answers.insert(unit, answer);
            }
        }
        Ok(())
    }
}

impl<T> Drop for Compilers<'_, '_, T> {
    fn drop(&mut self) {
        // Nobody asks for the answers of those that are still at work.
        self.stopped.store(true, Ordering::Release);
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Crates that were given to compilers together, and what was known of them
/// then for whoever takes the answers in.
struct Level {
    units: Vec<usize>,
    fingerprints: HashMap<usize, Digest>,
    state_dirs: HashMap<String, String>,
    /// Crates above may be compiled against what these made.
    built_upon: bool,
}

/// Record each completed phase, including the one where a direct check
/// returned early. Workers in the compiler phase may overlap.
struct DirectTrace {
    phase: &'static str,
    since: Instant,
}

impl DirectTrace {
    fn start(phase: &'static str) -> Self {
        Self {
            phase,
            since: Instant::now(),
        }
    }
    fn next(&mut self, phase: &'static str) {
        self.report();
        self.phase = phase;
        self.since = Instant::now();
    }

    fn report(&self) {
        let line = format!(
            "phase={} elapsed_ms={}",
            self.phase,
            self.since.elapsed().as_millis()
        );
        note(&line);
    }
}

/// A line for whoever asks what a check did, now or afterwards.
fn note(line: &str) {
    crate::command::log("diag", line);
    crate::why::event("diag", line);
}

impl Drop for DirectTrace {
    fn drop(&mut self) {
        self.report();
    }
}

/// Disk presence only separates competing plans for a logical target.
/// Keep the first plan on ties and visit the winners in their original order.
fn primary_targets<R: Ord>(
    targets: impl Iterator<Item = [u8; 16]>,
    mut rank: impl FnMut(usize) -> R,
) -> Vec<usize> {
    let mut best = HashMap::new();
    for (index, target) in targets.enumerate() {
        let (winner, score) = best.entry(target).or_insert((index, None));
        if *winner == index {
            continue;
        }
        let previous = score.get_or_insert_with(|| rank(*winner));
        let candidate = rank(index);
        if candidate > *previous {
            *winner = index;
            *previous = candidate;
        }
    }
    let mut indices: Vec<_> = best.into_values().map(|(index, _)| index).collect();
    indices.sort_unstable();
    indices
}

#[allow(clippy::too_many_arguments)]
fn try_direct_diag(
    store: &mut Store,
    workspace_root: &Path,
    canon_cwd: &Path,
    manifest_path: Option<&Path>,
    files: DiagnosticFiles<'_>,
    packages: &[OsString],
    workspace_all: bool,
    all_targets: bool,
    want_clippy: bool,
    want_no_deps: bool,
    own_lints: Option<&[OsString]>,
    recorded_lints: &mut Option<Vec<OsString>>,
    max_sev: u8,
    budget: &DiagBudget,
    editor_buffers: &BTreeMap<PathBuf, String>,
    editor_overlay: Option<&EditorOverlay>,
) -> Result<DirectOutcome> {
    // A direct plan from an ordinary target cannot establish which
    // commands Cargo would choose in a clean generation.
    if crate::managed::active() {
        return Ok(DirectOutcome::fallback("managed diagnostics require Cargo"));
    }
    let target_files = files.present;
    let extra_args = own_lints.unwrap_or_default();
    if !extra_args.is_empty() && !extra_args_are_lint_only(extra_args) {
        return Ok(DirectOutcome::fallback(
            "extra compiler flags require Cargo",
        ));
    }
    let mut trace = DirectTrace::start("plans");
    let config = crate::overlay::check_config(canon_cwd, want_clippy);
    let Some(cfg) = &config else {
        return Ok(DirectOutcome::fallback(
            "Cargo must resolve the configured package environment",
        ));
    };
    let Some(effective_target) =
        diagnostic_target(workspace_root, canon_cwd, cfg, manifest_path, budget)
    else {
        return Ok(DirectOutcome::fallback(
            "Cargo must resolve the target directory",
        ));
    };
    let reloc_roots = Roots {
        work: Root::new(workspace_root),
        target: Root::target(&effective_target),
    };
    if reloc_roots.work.is_none() || reloc_roots.target.is_none() {
        return Ok(DirectOutcome::fallback(
            "workspace or target path needs escaping",
        ));
    }
    let inventory = || {
        // Cargo metadata runs from the workspace root. A member may have
        // its own configuration, which applies to the diagnostic caller.
        let root_config = (canon_cwd != workspace_root)
            .then(|| crate::overlay::check_config(workspace_root, want_clippy));
        let cfg = root_config.as_ref().unwrap_or(&config).as_ref();
        verified_inventory(
            store,
            workspace_root,
            manifest_path,
            want_clippy,
            cfg,
            budget,
            InventoryUse::Diagnostic,
        )
        .and_then(|inventory| {
            let (query, exact_targets) = Selection::query(
                &inventory,
                workspace_root,
                target_files,
                packages,
                workspace_all,
                all_targets,
                editor_buffers,
            )
            .context("could not resolve file selection")?;
            let ids = query.identities(&inventory, workspace_root, canon_cwd, store, None);
            let mut before = Selection::recorded_before(&inventory, workspace_root, store);
            before.extend(ids.map(|(now, before)| (before, now)));
            Ok((
                inventory_metadata(inventory)?,
                ids.map(|(now, _)| now),
                query,
                exact_targets,
                before,
            ))
        })
    };
    // Ask Cargo for the live targets while validating a warm workspace.
    // A cold lookup may find nothing, so keep that query lazy.
    let inventory_result = std::sync::OnceLock::new();
    let requested = || match inventory_result.get_or_init(inventory) {
        Ok((_, digest, query, ..)) => (*digest, Some(query)),
        Err(_) => (None, None),
    };
    let load = || {
        lookup_candidates(
            store,
            workspace_root,
            &effective_target,
            want_clippy,
            editor_buffers,
            if workspace_all {
                LookupScope::All
            } else {
                LookupScope::Selected
            },
            &requested,
        )
    };
    let (mut loaded, lookup) =
        if store.has_check_plan_prefix(&plan_ws_prefix_v2(workspace_root, want_clippy)) {
            std::thread::scope(|scope| {
                // If no thread is available the first caller does the work.
                let _ = std::thread::Builder::new().spawn_scoped(scope, requested);
                load()
            })
        } else {
            load()
        };
    trace.next("selection");
    if loaded.is_empty() {
        return Ok(DirectOutcome::Fallback(DiagFallback {
            plan_lookup: Some(Box::new(lookup)),
            recovery: Some(PlanRecovery::Primary {
                missing: None,
                extra: if crate::command::target_dir_is_empty(&effective_target) {
                    Vec::new()
                } else {
                    // Cold stores may still have a populated target.
                    // Reuse the in-flight inventory if lookup needed it.
                    let meta = inventory_result
                        .into_inner()
                        .unwrap_or_else(inventory)
                        .map(|(m, ..)| m)
                        .unwrap_or_default();
                    discover_local_repo_crates(
                        workspace_root,
                        &cfg.local_paths,
                        meta.manifest_to_pkg
                            .keys()
                            .filter_map(|m| m.parent().map(Path::to_owned)),
                        &meta.declarations,
                    )
                    .missing_libraries(&[], &meta)
                },
            }),
            ..DiagFallback::new("no recorded CheckPlan")
        }));
    }
    // Existing plans witness individual compilations. Even a
    // complete set of matching inputs for one target cannot say
    // whether Cargo would have selected a sibling or a new member.
    let Ok((meta, selection, query, exact_targets, before)) =
        inventory_result.into_inner().unwrap_or_else(inventory)
    else {
        return Ok(DirectOutcome::fallback("could not verify Cargo targets"));
    };
    for item in &mut loaded {
        for known in std::iter::once(&mut item.plan.selection).chain(&mut item.also) {
            if let Some(now) = before.get(known) {
                *known = *now;
            }
        }
    }
    // Clippy runs rustc for non-member dependencies. Their plans can
    // supply an exact upstream stem but must never satisfy a lint request.
    let primaries = loaded.len();
    let local_crates = std::sync::OnceLock::new();
    let declared = || {
        local_crates.get_or_init(|| {
            discover_local_repo_crates(
                workspace_root,
                &cfg.local_paths,
                meta.manifest_to_pkg
                    .keys()
                    .filter_map(|manifest| manifest.parent().map(Path::to_owned)),
                &meta.declarations,
            )
        })
    };
    extend_upstream_plans(
        store,
        workspace_root,
        &effective_target,
        want_clippy,
        editor_buffers,
        declared,
        &mut loaded,
    );
    // The ranked candidates already own all arguments, dependencies and sources.
    let mut reobserve = BTreeSet::new();
    let mut fresh_incremental = BTreeSet::new();
    for (idx, item) in loaded.iter_mut().enumerate() {
        if recheck_extern_guard(item, workspace_root, store) {
            reobserve.insert(idx);
            if !can_seed_without_original_target(&item.plan, &effective_target) {
                fresh_incremental.insert(idx);
            }
        }
    }
    let plans: Vec<&CheckPlan> = loaded.iter().map(|l| &l.plan).collect();

    // For target selection (`--workspace`, `-p`, `FILE...`), pick the single
    // best plan per logical target so stale old-metadata stems never shadow a
    // fresh valid plan. For upstream `--extern` DAG resolution, keep ALL
    // distinct feature-unified stems indexed in `by_stem` (plus clean CAS-backed
    // `(stem, digest)` variants in `by_stem_digest`) so both live-disk and
    // cold-worktree plans resolve their exact matching upstream metadata.
    let mut by_stem: HashMap<String, usize> = HashMap::new();
    let mut by_stem_digest: HashMap<(String, Digest), usize> = HashMap::new();
    for (idx, item) in loaded.iter().enumerate() {
        let plan = &item.plan;
        if !plan.test_profile() {
            let is_lib = matches!(plan.target_kind.as_str(), "lib" | "proc-macro");
            let stem_rank = (
                item.guard_failure.is_none(),
                is_lib,
                item.live_rmeta_matches,
                item.sources_match,
                !item.relocated,
                plan.produced_rmeta_digest.is_some(),
                plan.is_metadata_only,
                plan.target_deps.len() > plan.externs.len(),
                plan.target_deps.len(),
                plan.recorded_at_secs,
            );
            match by_stem.get(&plan.produced_stem).copied() {
                Some(prev_idx)
                    if (
                        loaded[prev_idx].guard_failure.is_none(),
                        matches!(
                            loaded[prev_idx].plan.target_kind.as_str(),
                            "lib" | "proc-macro"
                        ),
                        loaded[prev_idx].live_rmeta_matches,
                        loaded[prev_idx].sources_match,
                        !loaded[prev_idx].relocated,
                        loaded[prev_idx].plan.produced_rmeta_digest.is_some(),
                        loaded[prev_idx].plan.is_metadata_only,
                        loaded[prev_idx].plan.target_deps.len()
                            > loaded[prev_idx].plan.externs.len(),
                        loaded[prev_idx].plan.target_deps.len(),
                        loaded[prev_idx].plan.recorded_at_secs,
                    ) >= stem_rank => {}
                _ => {
                    by_stem.insert(plan.produced_stem.clone(), idx);
                }
            }
            if is_lib
                && item.guard_failure.is_none()
                && item.sources_match
                && let Some(digest) = plan.produced_rmeta_digest
                && store.has_object(&digest)
            {
                let dkey = (plan.produced_stem.clone(), digest);
                let d_rank = (
                    item.live_rmeta_matches,
                    !item.relocated,
                    plan.is_metadata_only,
                    plan.target_deps.len() > plan.externs.len(),
                    plan.target_deps.len(),
                    plan.recorded_at_secs,
                );
                match by_stem_digest.get(&dkey).copied() {
                    Some(prev_idx)
                        if (
                            loaded[prev_idx].live_rmeta_matches,
                            !loaded[prev_idx].relocated,
                            loaded[prev_idx].plan.is_metadata_only,
                            loaded[prev_idx].plan.target_deps.len()
                                > loaded[prev_idx].plan.externs.len(),
                            loaded[prev_idx].plan.target_deps.len(),
                            loaded[prev_idx].plan.recorded_at_secs,
                        ) >= d_rank => {}
                    _ => {
                        by_stem_digest.insert(dkey, idx);
                    }
                }
            }
        }
    }

    // 1. Select initially requested plans. `-p PKG` and `--workspace` match
    //    `jato check` (lib + bin targets only) unless `--all-targets` is set.
    let mut skipped_targets: BTreeSet<String> = BTreeSet::new();
    // A successful plan is evidence for one compilation. A sibling
    // may have failed on the same source, named it through another
    // relative path, or started reading it since its last success.
    // Require the same package targets Cargo would select before
    // filtering diagnostics to a requested file. Keep explicit
    // integration tests, examples and benches narrow.
    let wanted: BTreeSet<_> = if query.all {
        meta.all_pkgs.iter().map(String::as_str).collect()
    } else {
        query.packages.iter().map(String::as_str).collect()
    };
    if wanted.is_empty() || wanted.iter().any(|pkg| !meta.all_pkgs.contains(*pkg)) {
        return Ok(DirectOutcome::fallback(
            "missing CheckPlan for requested package",
        ));
    }
    // Files say nothing of lint options either. Without any of its own a
    // check lints them as they were last linted here: that is what their
    // command will say of them, and what its compilers saved holds for no
    // other options. Cargo is told the same if it has to take over.
    let last_linted = |plans: &mut dyn Iterator<Item = &CheckPlan>| {
        plans
            .filter(|plan| plan.is_clippy && plan.verifies())
            .max_by_key(|plan| plan.recorded_at_secs)
            .and_then(CheckPlan::clippy_arguments)
            .map(|(_, lints)| lints)
            .filter(|lints| !lints.is_empty())
    };
    let by_recorded_lints = want_clippy && !files.named && own_lints.is_none();
    if by_recorded_lints {
        *recorded_lints = last_linted(
            &mut plans[..primaries]
                .iter()
                .copied()
                .filter(|plan| wanted.contains(plan.package_name.as_str())),
        );
    }
    let mut needed: BTreeSet<&String> = BTreeSet::new();
    if exact_targets {
        let Some(package) = wanted.first().filter(|_| wanted.len() == 1) else {
            return Ok(DirectOutcome::fallback("could not verify Cargo targets"));
        };
        // Cargo would check just the named --test, --example or --bench. A successful
        // compile of a different target including this path doesn't count.
        for path in target_files {
            let Some(role) = meta.by_source.get(path).and_then(Option::as_ref) else {
                return Ok(DirectOutcome::fallback("could not verify Cargo targets"));
            };
            let label = format_cargo_target_label(package, &role.kind, &role.name, false);
            let Some((name, Some(root))) = meta.roots.get_key_value(&label) else {
                return Ok(DirectOutcome::fallback(
                    "Cargo must resolve feature-gated or ambiguous targets",
                ));
            };
            if path != root {
                return Ok(DirectOutcome::fallback("could not verify Cargo targets"));
            }
            needed.insert(name);
        }
    } else {
        for &pkg in &wanted {
            needed.extend(&meta.pkg_default_targets[pkg]);
            if query.dev {
                needed.extend(&meta.pkg_non_default_targets[pkg]);
            } else {
                skipped_targets.extend(meta.pkg_non_default_targets[pkg].iter().cloned());
            }
        }
    }
    if needed
        .iter()
        .any(|label| !matches!(meta.roots.get(*label), Some(Some(_))))
    {
        return Ok(DirectOutcome::fallback(
            "Cargo must resolve feature-gated or ambiguous targets",
        ));
    }

    // Rank logical target plans preferring live on-disk `.rmeta` match, complete
    // extern backing, and local target / source affinity before `recorded_at_secs`,
    // so stale pre-merge `SCOPE_WORKSPACE` plans never shadow freshly restored
    // artifacts and sibling feature stems never hijack an active worktree.
    let overlay_cache_probe = store
        .dir
        .join("diag")
        .join(overlay_dir_name(workspace_root, want_clippy))
        .join("cache");
    let mut target_exists_cache: HashMap<PathBuf, bool> = HashMap::new();
    let mut target_file_present = |rel: &Path| -> bool {
        if let Some(&hit) = target_exists_cache.get(rel) {
            return hit;
        }
        let full = effective_target.join(rel);
        let ok = full.is_file()
            || (full.extension() == Some(OsStr::new("rlib"))
                && full.with_extension("rmeta").is_file());
        target_exists_cache.insert(rel.to_path_buf(), ok);
        ok
    };
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    struct PrimaryPlanRank {
        selection_matches: bool,
        guards_valid: bool,
        verifies: bool,
        live_rmeta_matches: bool,
        all_externs_backed: bool,
        self_present: bool,
        sources_match: bool,
        local: bool,
        has_rmeta_digest: bool,
        is_metadata_only: bool,
        has_transitive_deps: bool,
        target_present: u32,
        overlay_cached: bool,
        recorded_at_secs: u64,
    }
    let mut rank_plan = |idx: usize, selection: Option<Digest>| {
        let item = &loaded[idx];
        let plan = &item.plan;
        let dep_rels: HashSet<&Path> = plan
            .target_deps
            .iter()
            .map(|d| d.rel_path.as_path())
            .collect();
        let mut all_externs_backed = true;
        let mut target_present = 0u32;
        for ext in &plan.externs {
            let on_disk = target_file_present(&ext.target_rel);
            if on_disk {
                target_present = target_present.saturating_add(1);
                continue;
            }
            if by_stem.contains_key(&ext.stem)
                || dep_rels.contains(ext.target_rel.as_path())
                || (ext.target_rel.extension() == Some(OsStr::new("rlib"))
                    && dep_rels.contains(ext.target_rel.with_extension("rmeta").as_path()))
            {
                continue;
            }
            all_externs_backed = false;
        }
        let self_rel = plan.profile_deps_rel.join(&plan.produced_rmeta_name);
        let self_present = target_file_present(&self_rel);
        let overlay_cached = overlay_cache_probe
            .join(format!("{}.meta", plan.produced_stem))
            .is_file();
        PrimaryPlanRank {
            selection_matches: item.recorded_under(selection),
            guards_valid: item.guard_failure.is_none(),
            verifies: plan.verifies(),
            live_rmeta_matches: item.live_rmeta_matches,
            all_externs_backed,
            self_present,
            sources_match: item.sources_match,
            local: !item.relocated,
            has_rmeta_digest: plan.produced_rmeta_digest.is_some(),
            is_metadata_only: plan.is_metadata_only,
            has_transitive_deps: plan.target_deps.len() > plan.externs.len(),
            target_present,
            overlay_cached,
            recorded_at_secs: plan.recorded_at_secs,
        }
    };
    // Which features a package gets depends on what else a command asks
    // for. Files name packages but no command. So they are checked as they
    // were compiled for a command recorded under these manifests, the one
    // that leaves the least to compile. A package somebody names is
    // checked as Cargo checks it for that request.
    let asked = selection;
    let mut selection = selection;
    if !files.named
        && let Some(asked) = asked
    {
        let left = |roots: Vec<usize>| {
            let (mut missing, mut stale) = (0_usize, 0_usize);
            let mut seen = HashSet::new();
            let mut stack = roots;
            while let Some(idx) = stack.pop() {
                if !seen.insert(idx) {
                    continue;
                }
                let item = &loaded[idx];
                stale += usize::from(
                    item.guard_failure.is_some() || !item.sources_match || !item.live_rmeta_matches,
                );
                for ext in &item.plan.externs {
                    if let Some(&up) = by_stem.get(&ext.stem) {
                        stack.push(up);
                    } else if artifact_crate_name(&ext.target_rel)
                        .is_some_and(|(_, name)| meta.non_proc_macro_libs.contains(name))
                    {
                        missing += 1;
                    }
                }
            }
            (missing, stale)
        };
        let mut found: HashMap<Digest, HashMap<&str, (PrimaryPlanRank, usize)>> = HashMap::new();
        for (idx, item) in loaded[..primaries].iter().enumerate() {
            let plan = &item.plan;
            if !wanted.contains(plan.package_name.as_str()) || !plan.verifies() {
                continue;
            }
            let Some(label) = meta
                .target_label(workspace_root, plan)
                .and_then(|label| needed.get(&label).copied())
            else {
                continue;
            };
            let rank = rank_plan(idx, None);
            for known in item.selections() {
                if !under_same_manifests(known, &asked) {
                    continue;
                }
                found
                    .entry(*known)
                    .or_default()
                    .entry(label)
                    .and_modify(|best| *best = (*best).max((rank, idx)))
                    .or_insert((rank, idx));
            }
        }
        selection = found
            .into_iter()
            .filter(|(_, targets)| targets.len() == needed.len())
            .min_by_key(|(known, targets)| {
                let ranks = || targets.values().map(|(rank, _)| rank);
                (
                    // With such a one Cargo has to be asked. What it stumbled
                    // over is then the reason that is given.
                    ranks().filter(|rank| !rank.guards_valid).count(),
                    left(targets.values().map(|(_, idx)| *idx).collect()),
                    ranks().filter(|rank| !rank.all_externs_backed).count(),
                    *known != asked,
                    std::cmp::Reverse(ranks().map(|r| r.recorded_at_secs).max()),
                    *known,
                )
            })
            .map_or(Some(asked), |(known, _)| Some(known));
    }
    let recorded_features = selection != asked;
    if recorded_features {
        crate::command::log(
            "diag",
            format_args!("checking the files with the features of an earlier command"),
        );
    }
    let primary_indices = primary_targets(
        plans[..primaries].iter().map(|p| p.target_id_hash()),
        |idx| rank_plan(idx, selection),
    );

    let mut selected: BTreeSet<usize> = BTreeSet::new();
    for &idx in &primary_indices {
        let plan = plans[idx];
        if !wanted.contains(plan.package_name.as_str()) {
            continue;
        }
        if let Some(label) = meta.target_label(workspace_root, plan)
            && needed.remove(&label)
        {
            selected.insert(idx);
        }
    }
    if !needed.is_empty() {
        let mut reason = "missing test-harness CheckPlan";
        let mut missing = BTreeSet::new();
        for pkg in wanted {
            if meta.pkg_default_targets[pkg]
                .iter()
                .any(|label| needed.contains(label))
            {
                reason = "missing CheckPlan for requested package";
                missing.insert(pkg.to_owned());
            } else if meta.pkg_non_default_targets[pkg]
                .iter()
                .any(|label| needed.contains(label))
            {
                missing.insert(pkg.to_owned());
            }
        }
        return Ok(DirectOutcome::missing_plans(
            reason,
            Some(&needed),
            missing,
            declared().missing_libraries(&plans, &meta),
        ));
    }
    if selected.is_empty() {
        return Ok(DirectOutcome::fallback("no plans matched"));
    }
    if selected
        .iter()
        .any(|&idx| !loaded[idx].recorded_under(selection))
    {
        let reason = if selected
            .iter()
            .any(|&idx| plans[idx].selection == host_library_proof())
        {
            "Cargo must verify the target library profile"
        } else {
            "Cargo feature selection changed"
        };
        return Ok(DirectOutcome::missing_plans(
            reason,
            None,
            selected
                .iter()
                .filter(|&&idx| !loaded[idx].recorded_under(selection))
                .map(|&idx| plans[idx].package_name.clone()),
            declared().missing_libraries(&plans, &meta),
        ));
    }

    // Dependencies can be outside the inventory. They are never used
    // to justify a requested target solely by this display label.
    let plan_target_label = |plan: &CheckPlan| {
        meta.target_label(workspace_root, plan).unwrap_or_else(|| {
            format_cargo_target_label(
                &plan.package_name,
                &plan.target_kind,
                &plan.crate_name,
                plan.test_profile(),
            )
        })
    };

    if selected.iter().any(|&idx| !plans[idx].verifies()) {
        return Ok(DirectOutcome::missing_plans(
            "missing primary package Clippy plan",
            None,
            selected
                .iter()
                .map(|&idx| plans[idx])
                .filter(|p| !p.verifies())
                .map(|p| p.package_name.clone()),
            declared().missing_libraries(&plans, &meta),
        ));
    }

    // Refine cold upstream stems in `by_stem` (where the default stem plan's
    // `.rmeta` is not already live on disk) to prefer a clean, CAS-backed
    // `SCOPE_REPO` variant whose `produced_rmeta_digest` matches the exact
    // `target_deps` digest recorded by reachable downstream plans.
    if !by_stem_digest.is_empty() {
        let mut preferred_stem_votes: HashMap<String, HashMap<usize, usize>> = HashMap::new();
        let mut pref_seen: HashSet<usize> = HashSet::new();
        let mut pref_stack: Vec<usize> = selected.iter().copied().collect();
        while let Some(idx) = pref_stack.pop() {
            if !pref_seen.insert(idx) {
                continue;
            }
            let mut dep_digests: HashMap<&str, Digest> = HashMap::new();
            for dep in &plans[idx].target_deps {
                if let Some((stem, _)) = artifact_crate_name(&dep.rel_path) {
                    dep_digests.insert(stem, dep.digest);
                }
            }
            let mut next_stems: HashSet<&str> = HashSet::new();
            for ext in &plans[idx].externs {
                next_stems.insert(ext.stem.as_str());
            }
            for &stem in dep_digests.keys() {
                next_stems.insert(stem);
            }
            for stem in next_stems {
                let Some(&default_idx) = by_stem.get(stem) else {
                    continue;
                };
                if default_idx == idx {
                    continue;
                }
                let chosen = if !loaded[default_idx].live_rmeta_matches
                    && let Some(&wanted_d) = dep_digests.get(stem)
                    && let Some(&alt_idx) = by_stem_digest.get(&(stem.to_owned(), wanted_d))
                {
                    *preferred_stem_votes
                        .entry(stem.to_owned())
                        .or_default()
                        .entry(alt_idx)
                        .or_insert(0) += 1;
                    alt_idx
                } else {
                    default_idx
                };
                pref_stack.push(chosen);
            }
        }
        for (stem, votes) in preferred_stem_votes {
            if let Some((&best_alt, _)) = votes.iter().max_by_key(|&(&alt_idx, &count)| {
                (
                    count,
                    plans[alt_idx].is_metadata_only,
                    plans[alt_idx].target_deps.len() > plans[alt_idx].externs.len(),
                    plans[alt_idx].target_deps.len(),
                    plans[alt_idx].recorded_at_secs,
                )
            }) {
                by_stem.insert(stem, best_alt);
            }
        }
    }

    // A selected library supplies its own consumers in this invocation.
    // Compiling both saved roles would race in the same overlay directory.
    for &idx in &selected {
        let plan = plans[idx];
        if plan.upstream_library()
            && let Some(up) = by_stem.get_mut(&plan.produced_stem)
            && *up != idx
        {
            if plans[*up].target_id_hash() != plan.target_id_hash() {
                return Ok(DirectOutcome::fallback(
                    "conflicting workspace library plans",
                ));
            }
            *up = idx;
        }
    }

    // 2. Discover the FULL transitive workspace dependency closure of `selected`
    //    across BOTH `--extern` args and transitive `target_deps` (`.rmeta`/
    //    `.rlib`/`.so`), rejecting any unresolved workspace crate stem so direct
    //    diag NEVER compiles against stale metadata on disk or in CAS.
    let stamps = store.stamps();
    let mut workspace_crates = None;
    let mut is_workspace_crate = |name: &str, plans: &[&CheckPlan]| -> bool {
        // Exact stems above need no name lookup. Check the live roots
        // only if an unresolved dependency needs classification.
        let known = workspace_crates.get_or_insert_with(|| {
            let mut names = HashSet::new();
            for plan in plans {
                if workspace_root.join(&plan.crate_root).is_file()
                    && workspace_root.join(&plan.package_manifest).is_file()
                {
                    names.insert(plan.crate_name.clone());
                    names.insert(plan.package_name.replace('-', "_"));
                }
            }
            names
        });
        if known.contains(name) {
            return true;
        }
        declared().local.contains(name)
    };
    let mut closure: BTreeSet<usize> = selected.clone();
    let mut rev_deps: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut walk: Vec<usize> = selected.iter().copied().collect();
    // One Cargo selection can recover many absent dependency plans.
    // Report a stable first cause, preferring a direct edge for each
    // library when both direct and transitive edges are present.
    let mut missing = BTreeMap::new();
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
            } else if is_workspace_crate(&ext.name, &plans)
                || artifact_crate_name(&ext.target_rel)
                    .is_some_and(|(_, name)| is_workspace_crate(name, &plans))
            {
                // An extern alias can differ from both the package and
                // the library name Cargo used in its freshness marker.
                let lib = artifact_crate_name(&ext.target_rel)
                    .map_or(ext.name.as_str(), |(_, name)| name);
                missing.insert(lib, "direct_artifact");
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
                } else if is_probed_proc_macro_rmeta(
                    plans[idx],
                    &dep.rel_path,
                    &plans,
                    &by_stem,
                    &meta.non_proc_macro_libs,
                ) {
                    continue;
                } else if is_workspace_crate(cname, &plans) {
                    // A different feature set or a namesake cannot
                    // verify this library's inputs.
                    missing.entry(cname).or_insert("transitive_artifact");
                }
            }
        }
    }

    if let Some((&name, &reason)) = missing.first_key_value() {
        // We now refuse these artifacts before materialization. Count
        // the fallback once, even if Cargo must recover several plans.
        if missing.values().any(|&why| why == "transitive_artifact") {
            store.count("unverified_ws_dep_fallback", 1);
        }
        return Ok(DirectOutcome::Fallback(DiagFallback {
            upstream_crate: Some(name.to_owned()),
            upstream_reason: Some(reason),
            recovery: Some(PlanRecovery::Libraries {
                packages: declared()
                    .renamed
                    .iter()
                    .filter(|(library, _)| missing.contains_key(library.as_str()))
                    .map(|(_, package)| package.clone())
                    .collect(),
                names: missing.into_keys().map(str::to_owned).collect(),
            }),
            ..DiagFallback::new("missing upstream workspace CheckPlan")
        }));
    }

    if let Some(declared) = local_crates.get()
        && let Err(name) = verify_external_plans(
            store,
            &effective_target,
            editor_buffers,
            declared,
            closure.iter().map(|&i| plans[i]),
        )
    {
        return Ok(DirectOutcome::unverified_upstream(
            Some(&name),
            "external_path",
        ));
    }

    // Validate structural guards across the entire workspace closure (including
    // clean upstream crates whose `Cargo.toml`/`build.rs` may have changed).
    for &idx in &closure {
        if let Some(failure) = loaded[idx].guard_failure {
            return Ok(match failure {
                GuardFailure::OutsideSelection => {
                    DirectOutcome::fallback("additional upstream plan required")
                }
                GuardFailure::Compiler => DirectOutcome::fallback("compiler stamp changed"),
                GuardFailure::CargoEnvironment => {
                    DirectOutcome::fallback("Cargo build environment changed")
                }
                GuardFailure::Environment => DirectOutcome::fallback("watched environment changed"),
                GuardFailure::Input(index)
                    if plans[idx].guard_files[index].check == GuardCheck::Script =>
                {
                    DirectOutcome::fallback("could not verify build script compilation")
                }
                GuardFailure::Input(index) => {
                    let path = &plans[idx].guard_files[index].rel_path;
                    crate::command::log(
                        "diag",
                        format_args!(
                            "guard mismatch for {} at {}",
                            plans[idx].crate_name,
                            path.display()
                        ),
                    );
                    DirectOutcome::Fallback(DiagFallback {
                        guard: Some(Box::new(GuardMismatch {
                            path: path.clone(),
                            package: plans[idx].package_name.clone(),
                            crate_name: plans[idx].crate_name.clone(),
                            kind: plans[idx].target_kind.clone(),
                        })),
                        ..DiagFallback::new("structural guard file changed")
                    })
                }
            });
        }
    }

    // Mark every node dirty if it is selected, its workspace sources changed,
    // or the artifact that a dependent would read does not match the upstream
    // plan's verified `produced_rmeta_digest`. Record clean live-disk workspace
    // artifacts in `verified_live_ws_deps` so Step 4 NEVER lets a relocated
    // downstream plan's older `target_deps` digest shadow fresh live disk output!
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
    let mut dirty = selected.clone();
    // Why a crate nobody asked about is compiled again.
    let mut because: HashMap<usize, &str> = HashMap::new();
    for &idx in closure.intersection(&reobserve) {
        if dirty.insert(idx) {
            because.insert(idx, "its files have to be observed again");
        }
    }
    let primary_packages: HashSet<_> = selected
        .iter()
        .map(|&i| plans[i].package_manifest.clone())
        .collect();
    // Apply this invocation's options to the whole selected graph. A
    // fresh workspace dependency may never have been linted, or may
    // have been checked under a different warning level. Keep stored
    // records unchanged and hash the new context before verdict lookup.
    // Files name no packages. What they use stays as the command they
    // are checked by compiled it, with its lints and its marker, unless
    // the caller sets the marker for every package. What has to be
    // compiled again in any case is compiled as this command says.
    let as_recorded =
        !files.named && env::var_os("CARGO_PRIMARY_PACKAGE").is_none() && selection.is_some();
    if by_recorded_lints {
        *recorded_lints = last_linted(&mut selected.iter().map(|&idx| plans[idx]));
    }
    let extra_args = recorded_lints.as_deref().unwrap_or(extra_args);
    let lints = want_clippy.then_some((want_no_deps, extra_args));
    for &idx in &closure {
        let plan = &mut loaded[idx].plan;
        let primary = primary_packages.contains(&plan.package_manifest);
        if as_recorded && !primary {
            continue;
        }
        let Some(why) = plan.restate(primary, lints) else {
            return Ok(DirectOutcome::fallback("Clippy arguments require Cargo"));
        };
        if let Some(why) = why
            && dirty.insert(idx)
        {
            because.insert(idx, why);
        }
    }
    let extra_args = if want_clippy { &[][..] } else { extra_args };
    let plans: Vec<_> = loaded.iter().map(|l| &l.plan).collect();
    let mut expected_ws_rmeta: HashMap<PathBuf, (Digest, u64, u32)> = HashMap::new();
    let mut verified_live_ws_deps: HashMap<PathBuf, Digest> = HashMap::new();
    let mut stale_downstreams: Vec<usize> = Vec::new();
    let mut references = HashMap::new();
    for &idx in &closure {
        if dirty.contains(&idx) {
            continue;
        }
        let up = plans[idx];
        if plan_sources_changed(up, workspace_root, stamps, editor_buffers) {
            dirty.insert(idx);
            because.insert(idx, "its sources changed");
            continue;
        }
        if up.pinned && (loaded[idx].relocated || effective_target != up.captured_target_dir) {
            dirty.insert(idx);
            because.insert(idx, "its result is tied to another place");
            continue;
        }
        let mut needs_rebuild = false;
        let mut live_refs = HashMap::new();
        if let Some(deps) = rev_deps.get(&idx) {
            for &dep_idx in deps {
                let reads = references.entry(dep_idx).or_insert_with(|| {
                    let plan = plans[dep_idx];
                    dependency_reads(&plan.externs, &plan.target_deps)
                });
                let Some(group) = reads.get(up.produced_stem.as_str()) else {
                    continue;
                };
                for file in group {
                    let rel = file.path;
                    match up.produced_rmeta_digest {
                        Some(expected_digest) => {
                            let live_verified = *live_refs.entry(rel).or_insert_with(|| {
                                live_dependency(
                                    &effective_target,
                                    rel,
                                    expected_digest,
                                    up.produced_rlib_digest,
                                    stamps,
                                )
                            });
                            if let Some(live_d) = live_verified {
                                // If an intermediate clean downstream `dep_idx` was itself
                                // compiled against a different digest of this upstream crate
                                // (e.g. `A` rebuilt via `jato check -p A` while `B` still has
                                // an older `.rmeta` built against `A_old`), rebuild `dep_idx`
                                // against `live_d` to prevent `E0460` and stale re-exports.
                                if !dirty.contains(&dep_idx)
                                    && file.recorded.is_some_and(|d| d.digest != live_d)
                                {
                                    stale_downstreams.push(dep_idx);
                                }
                            } else {
                                if let Some(d) =
                                    file.recorded.filter(|d| d.digest == expected_digest)
                                    && store.has_object(&expected_digest)
                                {
                                    expected_ws_rmeta
                                        .insert(rel.to_path_buf(), (d.digest, d.size, d.mode));
                                } else {
                                    needs_rebuild = true;
                                }
                            }
                        }
                        // File age cannot establish which compilation wrote it.
                        None => needs_rebuild = true,
                    }
                }
            }
        }
        if needs_rebuild {
            dirty.insert(idx);
            because.insert(idx, "its files here are not those on record");
        } else {
            for (rel, digest) in live_refs {
                if let Some(d) = digest {
                    verified_live_ws_deps.insert(rel.to_path_buf(), d);
                    if rel.extension() == Some(OsStr::new("rlib"))
                        && let Some(rmeta_d) = up.produced_rmeta_digest
                    {
                        verified_live_ws_deps
                            .entry(rel.with_extension("rmeta"))
                            .or_insert(rmeta_d);
                    }
                }
            }
        }
    }
    for d in stale_downstreams {
        if dirty.insert(d) {
            because.insert(d, "it read another version of a library");
        }
    }
    let mut prop: Vec<usize> = dirty.iter().copied().collect();
    while let Some(u) = prop.pop() {
        if let Some(downstreams) = rev_deps.get(&u) {
            for &d in downstreams {
                if dirty.insert(d) {
                    because.insert(d, "a library it uses is compiled again");
                    prop.push(d);
                }
            }
        }
    }
    for (idx, why) in &because {
        note(&format!(
            "compiling {} again: {why}",
            plans[*idx].produced_stem
        ));
    }
    if as_recorded {
        for &idx in &dirty {
            let plan = &mut loaded[idx].plan;
            if !primary_packages.contains(&plan.package_manifest)
                && plan.restate(false, lints).is_none()
            {
                return Ok(DirectOutcome::fallback("Clippy arguments require Cargo"));
            }
        }
    }
    let plans: Vec<_> = loaded.iter().map(|l| &l.plan).collect();
    // Older plans did not distinguish a script-supplied marker from
    // Cargo's own. Do not guess when recompiling one of those packages.
    if dirty.iter().any(|&idx| {
        plans[idx].marker == crate::overlay::PackageMarker::Legacy
            && plans[idx].out_dir_rel.is_some()
    }) {
        return Ok(DirectOutcome::fallback(
            "missing build script package marker plan",
        ));
    }
    let to_run = dirty;

    // 3. Reject proc-macro crates that must be rebuilt (clean proc-macros stay
    //    outside `to_run` and keep using their existing compiled `.so`).
    for &idx in &to_run {
        if plans[idx].target_kind == "proc-macro" {
            return Ok(DirectOutcome::fallback("proc-macro crate requires Cargo"));
        }
    }

    if let Some(name) = pre_wave_unverified_upstream(
        has_opaque_dependency,
        &to_run,
        &closure,
        &plans,
        &by_stem,
        &expected_ws_rmeta,
        &effective_target,
        || declared(),
    ) {
        store.count("unverified_ws_dep_fallback", 1);
        return Ok(DirectOutcome::unverified_upstream(
            Some(name),
            "compiler_read",
        ));
    }

    trace.next("dependencies");
    // 4. Prepare isolated per-worktree overlay and materialize any missing
    //    upstream target dependencies (`.rmeta`/`.rlib`/`.so`/`OUT_DIR`) from CAS.
    let overlay = OVERLAYS.acquire(&store.dir, &overlay_dir_name(workspace_root, want_clippy))?;
    let overlay_deps = overlay.dir.join("deps");
    let overlay_inc = overlay.dir.join("inc");
    let crash_reports = crash_report_dir(&overlay.dir, |name| {
        std::env::var_os(name).is_some()
            || plans
                .iter()
                .any(|p| p.env.iter().any(|(k, _)| k == name.as_bytes()))
    });
    let overlay_target = overlay.dir.join("target");
    let overlay_cache = overlay.dir.join("cache");
    let shared_rmeta_root = store.dir.join("diag/shared");
    // Self-clean any pre-0.22.9 `overlay/inc/` directories that may still carry
    // `--emit=link` dep-graph edges (which cause `missing optimized MIR`), then
    // stamp `.jato-inc-v2` so clean sessions persist across subsequent calls.
    let inc_v2_marker = overlay_inc.join(DIAG_INC_VERSION_MARKER);
    if !fs::symlink_metadata(&inc_v2_marker).is_ok_and(|m| m.is_file()) {
        crate::overlay::reset_dir(&overlay_inc)?;
        fs::write(&inc_v2_marker, b"v2\n")?;
    }

    let rebuilt_stems: HashSet<&str> = to_run
        .iter()
        .map(|&idx| plans[idx].produced_stem.as_str())
        .collect();

    let mut needed: Vec<NeededFile<'_>> = Vec::new();
    for &idx in &to_run {
        let plan = plans[idx];
        for dep in &plan.target_deps {
            if is_probed_proc_macro_rmeta(
                plan,
                &dep.rel_path,
                &plans,
                &by_stem,
                &meta.non_proc_macro_libs,
            ) {
                continue;
            }
            // Skip deps that will be freshly produced by an upstream crate in `to_run`.
            if let Some((stem, _)) = artifact_crate_name(&dep.rel_path)
                && rebuilt_stems.contains(stem)
            {
                continue;
            }
            // Skip clean upstream workspace deps already verified live on
            // `effective_target`: NEVER let a relocated downstream `CheckPlan`'s
            // older `dep.digest` materialize a stale `.rmeta`/`.rlib` over disk!
            if verified_live_ws_deps.contains_key(&dep.rel_path)
                || (dep.rel_path.extension() == Some(OsStr::new("rlib"))
                    && verified_live_ws_deps.contains_key(&dep.rel_path.with_extension("rmeta")))
            {
                continue;
            }
            let from_its_plan = expected_ws_rmeta
                .get(&dep.rel_path)
                .map(|&v| (dep.rel_path.clone(), v))
                .or_else(|| {
                    let alt = (dep.rel_path.extension() == Some(OsStr::new("rlib")))
                        .then(|| dep.rel_path.with_extension("rmeta"))?;
                    let &v = expected_ws_rmeta.get(&alt)?;
                    Some((alt, v))
                });
            needed.push(if let Some((rel, (digest, size, mode))) = from_its_plan {
                NeededFile {
                    rel,
                    digest,
                    size,
                    mode,
                    replace: true,
                    unverified: false,
                    crate_name: &plan.crate_name,
                }
            } else {
                let library = artifact_crate_name(&dep.rel_path);
                if library.is_some_and(|(stem, _)| by_stem.contains_key(stem)) {
                    // Ironclad soundness invariant: a tracked workspace crate
                    // stem NOT in `rebuilt_stems`, `verified_live_ws_deps`, or
                    // `expected_ws_rmeta` must NEVER be materialized from a
                    // downstream plan's `dep.digest`.
                    store.count("unverified_ws_dep_fallback", 1);
                    return Ok(DirectOutcome::unverified_upstream(
                        library.map(|(_, name)| name),
                        "unverified_artifact",
                    ));
                }
                NeededFile {
                    rel: dep.rel_path.clone(),
                    digest: dep.digest,
                    size: dep.size,
                    mode: dep.mode,
                    replace: false,
                    unverified: library.is_some_and(|(_, name)| is_workspace_crate(name, &plans)),
                    crate_name: &plan.crate_name,
                }
            });
        }
    }
    let mut materialized_digests =
        match place_needed_files(store, &needed, &effective_target, &overlay_target)? {
            Ok(copied) => copied,
            Err((file, NeededFailure::Missing)) => {
                crate::command::log(
                    "diag",
                    format_args!(
                        "missing dependency for {}: {}",
                        file.crate_name,
                        file.rel.display()
                    ),
                );
                return Ok(DirectOutcome::Fallback(DiagFallback {
                    missing_dependency: Some(file.rel.clone()),
                    ..DiagFallback::new("missing dependency object in CAS")
                }));
            }
            Err((file, failure)) => {
                store.count("unverified_ws_dep_fallback", 1);
                return Ok(DirectOutcome::unverified_upstream(
                    artifact_crate_name(&file.rel).map(|(_, name)| name),
                    match failure {
                        NeededFailure::Conflict => "conflicting_digests",
                        _ => "missing_live_artifact",
                    },
                ));
            }
        };
    let materialized_rel: HashSet<PathBuf> = materialized_digests.keys().cloned().collect();
    let materialized_dirs: BTreeSet<PathBuf> = materialized_rel
        .iter()
        .filter_map(|rel| rel.parent().map(Path::to_owned))
        .collect();

    let mut generated = HashMap::<&Path, Vec<usize>>::new();
    for &idx in &to_run {
        let plan = plans[idx];
        let Some(out) = plan.out_dir_rel.as_deref() else {
            continue;
        };
        let inputs = plan
            .target_deps
            .iter()
            .map(|d| crate::overlay::GeneratedFile {
                rel: &d.rel_path,
                digest: d.digest,
                rlib_digest: None,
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
                return Ok(DirectOutcome::Fallback(DiagFallback {
                    missing_dependency: Some(path),
                    ..DiagFallback::new("could not verify a generated file in OUT_DIR")
                }));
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
        Err(reason) => return Ok(DirectOutcome::fallback(reason)),
    };

    trace.next("waves");
    // 5. Partition `to_run` into topological waves (honoring both `--extern`
    //    edges and transitive workspace `target_deps` edges) and record
    //    per-plan upstream sets so each crate only receives `-L dependency=`
    //    for its own transitive upstream stems (never unrelated feature stems).
    let mut in_degree: HashMap<usize, usize> = HashMap::new();
    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut direct_up: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in &to_run {
        let mut deg = 0usize;
        let mut seen_up = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(&ext.stem)
                && up_idx != idx
                && to_run.contains(&up_idx)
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
                && to_run.contains(&up_idx)
                && seen_up.insert(up_idx)
            {
                deg += 1;
                dependents.entry(up_idx).or_default().push(idx);
                direct_up.entry(idx).or_default().push(up_idx);
            }
        }
        in_degree.insert(idx, deg);
    }
    let mut plan_up_stems: HashMap<usize, BTreeSet<String>> = HashMap::new();
    let mut plan_mat_dirs: HashMap<usize, BTreeSet<PathBuf>> = HashMap::new();
    let mut isolated = HashSet::new();
    for &idx in &to_run {
        let mut visited: HashSet<usize> = HashSet::new();
        let mut stack = vec![idx];
        let mut stems: BTreeSet<String> = BTreeSet::new();
        let mut mdirs: BTreeSet<PathBuf> = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            if cur != idx {
                stems.insert(plans[cur].produced_stem.clone());
            }
            for dep in &plans[cur].target_deps {
                if materialized_rel.contains(&dep.rel_path)
                    && let Some(parent) = dep.rel_path.parent()
                {
                    mdirs.insert(parent.to_path_buf());
                }
            }
            // Also include any `-L` search directory explicitly requested by
            // `plans[cur].args` that Step 4 materialized into `overlay_target`
            // (for example, transitive per-crate `debug/build/<crate>/<hash>/out`
            // dirs materialized for a downstream target when an older upstream
            // plan recorded only direct `--extern`s).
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
        // An all-local chain built entirely in this overlay needs only
        // the verified per-stem lookup directories above. Older compilers
        // eagerly enumerate every -L directory, even for a leaf with no
        // dependencies. Searching the original directory as well would
        // make unrelated builds inputs and break reuse in an empty target.
        if visited.iter().all(|&cur| {
            let p = plans[cur];
            p.externs.iter().all(|e| stems.contains(&e.stem))
                && p.target_deps.iter().all(|dep| {
                    artifact_crate_name(&dep.rel_path).is_some_and(|(stem, _)| stems.contains(stem))
                })
                && p.args
                    .iter()
                    .filter(|a| a.as_slice() == b"--extern" || a.starts_with(b"--extern="))
                    .count()
                    == p.externs.len()
        }) {
            isolated.insert(idx);
        }
        plan_up_stems.insert(idx, stems);
        plan_mat_dirs.insert(idx, mdirs);
    }
    let mut waves: Vec<Vec<usize>> = Vec::new();
    let mut remaining = in_degree.len();
    while remaining > 0 {
        let mut wave: Vec<usize> = in_degree
            .iter()
            .filter_map(|(&idx, &deg)| (deg == 0).then_some(idx))
            .collect();
        if wave.is_empty() {
            return Ok(DirectOutcome::fallback("cycle in CheckPlan graph"));
        }
        wave.sort_unstable();
        for &idx in &wave {
            in_degree.remove(&idx);
            remaining -= 1;
            if let Some(deps) = dependents.get(&idx) {
                for &dep_idx in deps {
                    if let Some(d) = in_degree.get_mut(&dep_idx) {
                        *d = d.saturating_sub(1);
                    }
                }
            }
        }
        waves.push(wave);
    }

    // 6. Execute waves in parallel! Each rustc acquires a global scheduler permit.
    let filter_set: HashSet<PathBuf> = target_files
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let source_label = if want_clippy { "clippy" } else { "rustc" };
    let mut all_diags: Vec<DiagItem> = Vec::new();
    let mut failed_other_errors: Vec<DiagItem> = Vec::new();
    let mut any_failed = false;
    let mut any_other_failed = false;
    let mut covered_files: HashSet<PathBuf> = HashSet::new();
    let mut executed: BTreeSet<usize> = BTreeSet::new();
    let mut pending_rmeta = Vec::new();
    let mut produced_rmeta: HashMap<String, PathBuf> = HashMap::new();
    let mut produced_rmeta_digests: HashMap<String, Digest> = HashMap::new();
    let mut total_rmeta_hits: u64 = 0;
    let mut total_verdict_hits: u64 = 0;
    let mut total_inc_seeded: u64 = 0;
    let mut total_inc_shown_restated: u64 = 0;
    let mut total_inc_mounted_restated: u64 = 0;
    let verdict_cache_enabled = env::var_os("JATO_DIAG_VERDICT_CACHE").is_none_or(|v| v != "0");

    let cache_dir_ref = &store.dir;
    let store_clones = store.supports_clones();
    let max_threads = thread::available_parallelism().map_or(8, |n| n.get());

    struct WaveItemResult {
        /// A crate above may have been given metadata that this compiler
        /// announced and then lost to a second run.
        took_back_metadata: bool,
        quiet: bool,
        observed: Option<CompilerInputs>,
        unverified: Option<String>,
        idx: usize,
        success: bool,
        raw_stderr: Vec<u8>,
        retry: Option<tempfile::TempDir>,
        diags: Vec<DiagItem>,
        other_errors: Vec<DiagItem>,
        saw_filtered_error: bool,
        saw_other_error: bool,
        fallback: RustcFallback,
        depfile: PathBuf,
        rmeta_path: PathBuf,
    }

    struct WaveItem {
        idx: usize,
        started_from: Option<String>,
    }

    // `made` is the metadata that was made or put back here so far.
    let compile = |item: &WaveItem,
                   made: &HashMap<String, PathBuf>,
                   retry: Option<tempfile::TempDir>,
                   stopped: &AtomicBool,
                   metadata_written: &dyn Fn()|
     -> Result<WaveItemResult> {
        let idx = item.idx;
        let incremental = retry.as_ref().map_or(overlay_inc.as_path(), |d| d.path());
        let plan = plans[idx];
        let requested = Instant::now();
        let permit = budget.take_metadata(cache_dir_ref)?;
        let permit_ms = requested.elapsed().as_millis();

        let mut cmd = Command::new(&plan.program);
        cmd.env_clear();
        let has_out_dir_materialized = redirected.contains_key(&idx);
        crate::overlay::compiler_env(&mut cmd, &plan.env, &plan.env_defaults, &reloc_roots);
        // A compiler started here that crashes is dealt with here. Its
        // report goes beside the overlay and not into the directory it
        // runs in, which is the person's checkout.
        if let Some(dir) = &crash_reports {
            cmd.env("RUSTC_ICE", dir);
        }

        // For `clippy-driver` (`RUSTC_WORKSPACE_WRAPPER`), `plan.args[0]` is
        // the wrapped `rustc` binary path and MUST stay at argv[1] ahead of
        // any `-L` flags we prepend!
        let mut a_idx = 0;
        if plan.is_clippy
            && let Some(first) = plan.args.first()
            && !first.starts_with(b"-")
            && Path::new(OsStr::from_bytes(first))
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|n| n.contains("rustc"))
        {
            let unm = reloc_roots
                .unmark(first)
                .map(|c| c.into_owned())
                .unwrap_or_else(|| first.clone());
            cmd.arg(OsString::from_vec(unm));
            a_idx = 1;
        }

        // Prepend per-stem `-L dependency=<overlay>/deps/<stem>` ONLY for
        // this plan's transitive rebuilt upstream stems (and materialized
        // overlay target dirs for this plan) BEFORE Cargo's `-L` flags so
        // freshly emitted `.rmeta`s shadow `target/` without exposing
        // unrelated feature-unification stems to `rustc`.
        if let Some(up_stems) = plan_up_stems.get(&idx) {
            for stem in up_stems {
                if made.contains_key(stem) {
                    let d = overlay_deps.join(stem);
                    if d.is_dir() {
                        cmd.arg("-L").arg(format!("dependency={}", d.display()));
                    }
                }
            }
        }
        let mat_dirs_for_plan = plan_mat_dirs.get(&idx).unwrap_or(&materialized_dirs);
        for dir_rel in mat_dirs_for_plan {
            let d = overlay_target.join(dir_rel);
            if d.is_dir() {
                cmd.arg("-L").arg(format!("dependency={}", d.display()));
            }
        }
        // Remap checkout and target prefixes identically to `command.rs`
        // (before user args so any user `--remap-path-prefix` still wins).
        // Only add `overlay_target` when `OUT_DIR` was materialized there;
        // omitting an unused 3rd remap keeps `dep-graph.bin`'s option hash
        // identical to Cargo's `jato check` incremental sessions!
        for (path, alias) in [
            (workspace_root, "/proc/self/cwd"),
            (effective_target.as_path(), "/proc/self/cwd/target"),
        ] {
            let mut map = OsString::from("--remap-path-prefix=");
            map.push(path);
            map.push("=");
            map.push(alias);
            cmd.arg(map);
        }
        if has_out_dir_materialized {
            let mut map = OsString::from("--remap-path-prefix=");
            map.push(&overlay_target);
            map.push("=/proc/self/cwd/target");
            cmd.arg(map);
        }

        let mut omit_profile = isolated.contains(&idx)
            && plan.profile_deps_rel.ends_with("deps")
            && plan_up_stems[&idx].iter().all(|s| made.contains_key(s));
        while a_idx < plan.args.len() {
            let raw_arg = &plan.args[a_idx];
            // Drop only Cargo's own profile search. Keep native,
            // user-supplied and cross-target paths unchanged.
            if omit_profile
                && raw_arg == b"-L"
                && let Some(value) = plan.args.get(a_idx + 1)
                && value.starts_with(b"dependency=")
                && extract_target_rel_from_search_arg(value, &reloc_roots, &effective_target)
                    .as_ref()
                    == Some(&plan.profile_deps_rel)
            {
                omit_profile = false;
                a_idx += 2;
                continue;
            }
            // Handle `--extern <name>=<path>` rewriting for rebuilt or materialized crates.
            if raw_arg == b"--extern"
                && let Some(val_bytes) = plan.args.get(a_idx + 1)
            {
                let rewritten = rewrite_extern_arg(
                    val_bytes,
                    &reloc_roots,
                    made,
                    &materialized_rel,
                    &overlay_target,
                    &effective_target,
                );
                cmd.arg("--extern").arg(OsString::from_vec(rewritten));
                a_idx += 2;
                continue;
            }
            if let Some(rest) = raw_arg.strip_prefix(b"--extern=") {
                let rewritten = rewrite_extern_arg(
                    rest,
                    &reloc_roots,
                    made,
                    &materialized_rel,
                    &overlay_target,
                    &effective_target,
                );
                let mut full = b"--extern=".to_vec();
                full.extend_from_slice(&rewritten);
                cmd.arg(OsString::from_vec(full));
                a_idx += 1;
                continue;
            }
            let unm = reloc_roots
                .unmark(raw_arg)
                .map(|c| c.into_owned())
                .unwrap_or_else(|| raw_arg.clone());
            cmd.arg(OsString::from_vec(unm));
            a_idx += 1;
        }

        let plan_extra: &[OsString] = if selected.contains(&idx) {
            effective_extra_args(plan, extra_args)
        } else {
            &[]
        };
        if !plan_extra.is_empty() {
            cmd.args(plan_extra);
        }
        let stem_out_dir = overlay_deps.join(&plan.produced_stem);
        fs::create_dir_all(&stem_out_dir)?;
        cmd.arg("--emit=dep-info,metadata")
            .arg("--out-dir")
            .arg(&stem_out_dir)
            .arg("-C")
            .arg(format!("incremental={}", incremental.display()))
            .arg("--error-format=json");

        // Enter a single namespace, including for an unsaved edit
        // in a crate that uses restored build-script output.
        let files = editor_overlay.map_or(&[][..], |ed| ed.files.as_slice());
        match redirected.get(&idx) {
            Some(binding) if files.is_empty() => {
                crate::mount::attach_files(&mut cmd, std::slice::from_ref(binding))?;
            }
            Some(binding) => {
                let mut combined = files.to_vec();
                combined.push(binding.clone());
                crate::mount::attach_files(&mut cmd, &combined)?;
            }
            None if !files.is_empty() => crate::mount::attach_files(&mut cmd, files)?,
            None => {}
        }

        let run_cwd = if plan.cwd.as_os_str().is_empty() {
            workspace_root.to_path_buf()
        } else {
            workspace_root.join(&plan.cwd)
        };
        let compiling = Instant::now();
        let metadata_ms = std::cell::Cell::new(None);
        let rmeta_path = stem_out_dir.join(&plan.produced_rmeta_name);
        let was_there = rmeta_path.exists();
        let watch = Watch {
            stopped,
            metadata: &rmeta_path,
            metadata_written: &|| {
                if !was_there {
                    metadata_ms.set(Some(compiling.elapsed().as_millis()));
                    metadata_written();
                }
            },
        };
        let mut compiler = crate::overlay::CompilerReads::new(cache_dir_ref);
        let profile_search = (isolated.contains(&idx)
            && cmd
                .get_envs()
                .find_map(|(key, value)| {
                    (key == "LD_LIBRARY_PATH").then(|| env::split_paths(value?).next())?
                })
                .is_some_and(|first| first == effective_target.join(&plan.profile_deps_rel)))
        .then_some(plan.profile_deps_rel.as_path());
        if stopped.load(Ordering::Acquire) {
            bail!(NOT_WANTED);
        }
        let captured = capture_observed(cmd, &run_cwd, budget, Some(&mut compiler), Some(&watch));
        let report = compiler.finish();
        drop(permit);
        note(&format!(
            "package={} crate={} kind={} permit_ms={} metadata_ms={} compiler_ms={} state: {}",
            plan.package_name,
            plan.crate_name,
            plan.target_kind,
            permit_ms,
            metadata_ms.get().map_or("none".into(), |ms| ms.to_string()),
            compiling.elapsed().as_millis(),
            item.started_from.as_deref().unwrap_or("none")
        ));
        let (status, _stdout, stderr) = captured?;
        let parsed = parse_rustc_json_diagnostics(
            &stderr,
            workspace_root,
            canon_cwd,
            &filter_set,
            max_sev,
            source_label,
        );
        let mut fallback = parsed.fallback;
        if !status.success() && fallback == RustcFallback::None {
            let raw = String::from_utf8_lossy(&stderr);
            if raw.lines().any(|line| {
                line.starts_with("error: internal compiler error: ")
                    && (line.contains("missing optimized MIR")
                        || line.contains("incremental compilation error"))
            }) {
                fallback = RustcFallback::Incremental;
            }
        }
        let dep_stem = format!("{}{}", plan.crate_name, plan.extra_filename);
        let depfile = stem_out_dir.join(format!("{dep_stem}.d"));
        let mat_dirs_for_plan = plan_mat_dirs.get(&idx).unwrap_or(&materialized_dirs);
        let unverified = unverified_local_read(
            has_opaque_dependency,
            report.as_ref(),
            &effective_target,
            |rel, stem, name| {
                if verified_live_ws_deps.contains_key(rel) && !rebuilt_stems.contains(stem) {
                    return true;
                }
                if is_probed_proc_macro_rmeta(
                    plan,
                    rel,
                    &plans,
                    &by_stem,
                    &meta.non_proc_macro_libs,
                ) {
                    return true;
                }
                if by_stem.contains_key(stem) {
                    let shadowed_clean = !rebuilt_stems.contains(stem)
                        && expected_ws_rmeta.contains_key(rel)
                        && materialized_rel.contains(rel)
                        && rel.parent().is_some_and(|d| mat_dirs_for_plan.contains(d));
                    return (rebuilt_stems.contains(stem) || shadowed_clean)
                        && declared().only_local_edges(name);
                }
                let paths = declared();
                !paths.contains(name)
                    || (paths.external_directory(name).is_some()
                        && plan.target_deps.iter().any(|d| d.rel_path == rel))
            },
        );
        let observed = report.and_then(|r| {
            CompilerInputs::collect(
                r,
                profile_search,
                &plan.guard_files,
                workspace_root,
                &effective_target,
                stamps,
            )
        });
        Ok(WaveItemResult {
            took_back_metadata: false,
            quiet: parsed.quiet,
            unverified,
            observed,
            idx,
            success: status.success(),
            raw_stderr: stderr,
            retry,
            diags: parsed.diags,
            other_errors: parsed.other_errors,
            saw_filtered_error: parsed.saw_filtered_error,
            saw_other_error: parsed.saw_other_error,
            fallback,
            depfile,
            rmeta_path,
        })
    };

    let run_one = |item: &WaveItem,
                   made: &HashMap<String, PathBuf>,
                   stopped: &AtomicBool,
                   metadata_written: &dyn Fn()|
     -> Result<WaveItemResult> {
        let idx = item.idx;
        let announced = std::cell::Cell::new(false);
        let written = &|| {
            announced.set(true);
            metadata_written();
        };
        if fresh_incremental.contains(&idx) {
            let fresh = tempfile::tempdir_in(&overlay_deps)?;
            return compile(item, made, Some(fresh), stopped, written);
        }
        let first = compile(item, made, None, stopped, written)?;
        if first.success || !incremental_ice(&first.raw_stderr, false) {
            return Ok(first);
        }
        budget.check_before_step()?;
        // Same filesystem as inc/. Interrupted retries are reclaimed
        // with the rest of this overlay's private compiler outputs.
        let fresh = tempfile::tempdir_in(&overlay_deps)?;
        for file in [&first.depfile, &first.rmeta_path] {
            if let Err(e) = fs::remove_file(file)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
        }
        crate::command::log(
            "diag",
            format_args!(
                "{} hit an incremental compiler error, retrying with fresh state",
                plan_target_label(plans[idx])
            ),
        );
        budget.incremental_retries.fetch_add(1, Ordering::Relaxed);
        let took_back_metadata = announced.get();
        Ok(WaveItemResult {
            took_back_metadata,
            ..compile(item, made, Some(fresh), stopped, written)?
        })
    };

    let mut probe_marks = ProbeMarks::default();
    // A terminal binary is checked by its verdict alone. Its empty metadata
    // is neither an upstream library nor an answer to a later diagnostic
    // request.
    let terminal_bin = |idx: usize| {
        plans[idx].target_kind == "bin"
            && selected.contains(&idx)
            && dependents.get(&idx).is_none_or(Vec::is_empty)
    };
    let mut waves = waves.into_iter();
    let mut unverified = false;
    let early = thread::scope(|scope| -> Result<Option<DirectOutcome>> {
        let mut compilers = Compilers::new(scope);
        let mut levels: VecDeque<Level> = VecDeque::new();
        loop {
            // A level starts when all of the one below have written their
            // metadata. Those go on to save their state meanwhile.
            if !any_failed
                && levels.back().is_none_or(|below| below.built_upon)
                && let Some(wave) = waves.next()
            {
                budget.check_before_step()?;

                // Compute content-addressed fingerprints for this wave and reuse:
                // 1. Previously rebuilt upstream `.rmeta`s (from `overlay/cache/` or
                //    `<cache>/diag/shared/` across sibling worktrees) without re-running
                //    `rustc`.
                // 2. Strictly-verified cached diagnostic verdicts (`DiagVerdict`) when
                //    every source, `.d` depfile input, upstream `.rmeta`, guard file,
                //    compiler stamp, flags, and watched env match bit-for-bit.
                let mut wave_fps: HashMap<usize, Digest> = HashMap::new();
                let mut to_compile: Vec<usize> = Vec::with_capacity(wave.len());
                let mut rmeta_hits = 0u64;
                let mut verdict_hits = 0u64;
                for idx in wave {
                    if reobserve.contains(&idx) {
                        // No fingerprint for this invocation. Neither consume
                        // nor publish cached metadata or a verdict for this plan.
                        to_compile.push(idx);
                        continue;
                    }
                    let plan = plans[idx];
                    let has_out_dir_mat = redirected.contains_key(&idx);
                    let plan_extra: &[OsString] = if selected.contains(&idx) {
                        effective_extra_args(plan, extra_args)
                    } else {
                        &[]
                    };
                    let mut sources = FingerprintedSources::default();
                    let fp = diag_unit_fingerprint(
                        plan,
                        &mut sources,
                        workspace_root,
                        &effective_target,
                        stamps,
                        editor_buffers,
                        &produced_rmeta_digests,
                        &verified_live_ws_deps,
                        &expected_ws_rmeta,
                        &materialized_digests,
                        &rebuilt_stems,
                        has_out_dir_mat,
                        plan_extra,
                    );
                    if let Some(fp) = fp {
                        wave_fps.insert(idx, fp);
                        let is_selected = selected.contains(&idx);
                        let has_downstreams = dependents.get(&idx).is_some_and(|d| !d.is_empty());
                        let mut restore = |quiet| {
                            if plan.test_profile() {
                                return false;
                            }
                            let local_meta =
                                overlay_cache.join(format!("{}.meta", plan.produced_stem));
                            let local_rmeta =
                                overlay_cache.join(format!("{}.rmeta", plan.produced_stem));
                            let reused = try_reuse_cached_rmeta(
                                quiet,
                                &local_meta,
                                &local_rmeta,
                                fp,
                                (workspace_root, &effective_target),
                                store,
                                editor_buffers,
                                &sources,
                            )
                            .or_else(|| {
                                if editor_overlay.is_some() {
                                    return None;
                                }
                                let hex = blake3::Hash::from(fp).to_hex();
                                let shard = shared_rmeta_root.join(&hex[..2]);
                                try_reuse_cached_rmeta(
                                    quiet,
                                    &shard.join(format!("{hex}.meta")),
                                    &shard.join(format!("{hex}.rmeta")),
                                    fp,
                                    (workspace_root, &effective_target),
                                    store,
                                    editor_buffers,
                                    &sources,
                                )
                            });
                            let Some(cached) = reused else {
                                return false;
                            };
                            produced_rmeta_digests
                                .insert(plan.produced_stem.clone(), cached.digest);
                            pending_rmeta.push((idx, cached));
                            rmeta_hits += 1;
                            true
                        };
                        // A metadata hit alone cannot replay a warning. For
                        // those dependencies use the same verified verdict and
                        // live display filters as a selected crate.
                        if !is_selected && restore(true) {
                            executed.insert(idx);
                            continue;
                        }
                        if verdict_cache_enabled {
                            let lookup = |path: &Path| {
                                try_reuse_cached_verdict(
                                    path,
                                    fp,
                                    workspace_root,
                                    &effective_target,
                                    canon_cwd,
                                    &filter_set,
                                    max_sev,
                                    source_label,
                                    stamps,
                                    editor_buffers,
                                    &sources,
                                )
                            };
                            let cached_verdict = [true, false]
                                .into_iter()
                                .find_map(|success| {
                                    lookup(&local_verdict_path(
                                        &overlay_cache,
                                        &plan.produced_stem,
                                        success,
                                    ))
                                })
                                .or_else(|| {
                                    if editor_overlay.is_some() {
                                        return None;
                                    }
                                    let hex = blake3::Hash::from(fp).to_hex();
                                    let shard = shared_rmeta_root.join(&hex[..2]);
                                    lookup(&shard.join(format!("{hex}.verdict")))
                                });
                            if let Some((success, parsed, covered)) = cached_verdict
                                && (!success || (is_selected && !has_downstreams) || restore(false))
                            {
                                executed.insert(idx);
                                if success {
                                    covered_files.extend(covered);
                                } else {
                                    any_failed = true;
                                    any_other_failed |= parsed.saw_other_error;
                                    failed_other_errors.extend(parsed.other_errors);
                                }
                                all_diags.extend(parsed.diags);
                                verdict_hits += 1;
                                continue;
                            }
                        }
                    }
                    to_compile.push(idx);
                }
                if rmeta_hits > 0 {
                    total_rmeta_hits += rmeta_hits;
                }
                if verdict_hits > 0 {
                    total_verdict_hits += verdict_hits;
                }
                if to_compile.is_empty() {
                    continue;
                }
                // Materialize the same per-stem search paths as an eager restore
                // before allowing any compiler in this wave to start. A shared
                // entry may have changed or been evicted since the earlier check.
                for (idx, cached) in pending_rmeta.drain(..) {
                    let plan = plans[idx];
                    let dest = overlay_deps
                        .join(&plan.produced_stem)
                        .join(&plan.produced_rmeta_name);
                    if cached.stage(store, &dest).is_none() {
                        return Ok(Some(DirectOutcome::fallback(
                            "cached diagnostic metadata unavailable before compilation",
                        )));
                    }
                    produced_rmeta.insert(plan.produced_stem.clone(), dest);
                }
                // Seed `overlay/inc/<inc_dir_name>` for crates in `to_compile` via
                // `.bin`-only copy-on-write reflinks from authenticated metadata-only
                // sources (exact/captured `options_mark`, metadata-only CAS `saved
                // state`, or `.jato-inc-v2` sibling overlays with matching `.jato-opts`)
                // so the first `jato diag` after a merge or restore runs warm while
                // never importing `--emit=link` dep-graphs.
                let mut seeded_stems: HashSet<&str> = HashSet::new();
                let mut started_from: HashMap<usize, String> = HashMap::new();
                let mut inc_dir_by_stem: HashMap<String, String> = HashMap::new();
                let mut identities = HashMap::new();
                let mut pending = Vec::new();
                let inc_args = |idx: usize| {
                    if selected.contains(&idx) {
                        effective_extra_args(plans[idx], extra_args)
                    } else {
                        &[]
                    }
                };
                for &idx in &to_compile {
                    if fresh_incremental.contains(&idx)
                        || !seeded_stems.insert(plans[idx].produced_stem.as_str())
                    {
                        continue;
                    }
                    if let Some(id) = prepare_inc_probe(
                        store,
                        idx,
                        &mut pending,
                        plans[idx],
                        &reloc_roots,
                        workspace_root,
                        &effective_target,
                        &overlay_target,
                        redirected.contains_key(&idx),
                        inc_args(idx),
                    ) {
                        identities.insert(idx, id);
                    }
                    if pending.len() == 16 {
                        run_inc_probes(
                            store,
                            &mut probe_marks,
                            &mut pending,
                            &mut identities,
                            budget,
                            max_threads,
                        )?;
                    }
                }
                run_inc_probes(
                    store,
                    &mut probe_marks,
                    &mut pending,
                    &mut identities,
                    budget,
                    max_threads,
                )?;
                // Preserve the wave's original order when touching the live overlay.
                let mut cas_state_used = Vec::new();
                for &idx in &to_compile {
                    if let Some(id) = identities.remove(&idx)
                        && let Some(seeded_inc) = seed_overlay_inc_for_crate(
                            store,
                            &mut probe_marks,
                            budget,
                            &overlay_inc,
                            workspace_root,
                            &effective_target,
                            &reloc_roots,
                            plans[idx],
                            id,
                            store_clones,
                            inc_args(idx),
                        )
                    {
                        inc_dir_by_stem
                            .insert(plans[idx].produced_stem.clone(), seeded_inc.dir_name);
                        started_from.insert(idx, seeded_inc.from);
                        if seeded_inc.seeded {
                            total_inc_seeded += 1;
                        }
                        match seeded_inc.restated_counter {
                            Some("diag_inc_shown_restated") => total_inc_shown_restated += 1,
                            Some("diag_inc_mounted_restated") => total_inc_mounted_restated += 1,
                            _ => {}
                        }
                        if let Some(key) = seeded_inc.cas_key {
                            cas_state_used.push(key);
                        }
                    }
                }
                store.touch_if_free(&cas_state_used);

                let level = Level {
                    units: to_compile,
                    fingerprints: wave_fps,
                    state_dirs: inc_dir_by_stem,
                    built_upon: false,
                };
                let mut items = Vec::with_capacity(level.units.len());
                for &idx in &level.units {
                    let started_from = started_from.remove(&idx);
                    items.push((idx, WaveItem { idx, started_from }));
                }
                let made = produced_rmeta.clone();
                let run_one = &run_one;
                compilers.start(
                    items,
                    max_threads,
                    move |item: &WaveItem, stopped: &AtomicBool, written: &dyn Fn()| {
                        run_one(item, &made, stopped, written)
                    },
                );
                levels.push_back(level);
                continue;
            }
            if waves.len() > 0
                && !any_failed
                && let Some(level) = levels.back_mut()
                && !level.built_upon
                && level.units.iter().all(|unit| {
                    // One that ended soon after may never have been seen.
                    let answer = compilers.answers.get(unit);
                    compilers.has_metadata.contains(unit)
                        || answer.is_some_and(|a| a.as_ref().is_ok_and(|item| item.success))
                })
            {
                let libraries = level.units.iter().filter(|&&idx| !terminal_bin(idx));
                let made = libraries.map(|&idx| {
                    let plan = plans[idx];
                    let dir = overlay_deps.join(&plan.produced_stem);
                    let rmeta = dir.join(&plan.produced_rmeta_name);
                    let digest = digest_new_metadata(&rmeta, stamps).ok()?;
                    Some((plan.produced_stem.clone(), rmeta, digest))
                });
                if let Some(made) = made.collect::<Option<Vec<_>>>() {
                    for (stem, rmeta, digest) in made {
                        produced_rmeta_digests.insert(stem.clone(), digest);
                        produced_rmeta.insert(stem, rmeta);
                    }
                    level.built_upon = true;
                    continue;
                }
            }
            // What they found is taken in level by level, as they were started.
            let Some(oldest) = levels.front() else {
                return Ok(None);
            };
            let mut units = oldest.units.iter();
            if !units.all(|unit| compilers.answers.contains_key(unit)) {
                compilers.listen()?;
                continue;
            }
            let Some(Level {
                units,
                fingerprints: wave_fps,
                state_dirs: mut inc_dir_by_stem,
                built_upon,
            }) = levels.pop_front()
            else {
                return Ok(None);
            };
            let mut failed = false;
            for idx in units {
                let Some(res) = compilers.answers.remove(&idx) else {
                    continue;
                };
                let item = match res {
                    Err(err)
                        if redirected.contains_key(&idx)
                            && err.is::<crate::overlay::CompilerStart>() =>
                    {
                        crate::command::log(
                            "diag",
                            format_args!("compiler overlay failed: {err:#}"),
                        );
                        return Ok(Some(DirectOutcome::fallback(
                            crate::overlay::OUT_DIR_UNAVAILABLE,
                        )));
                    }
                    other => other?,
                };
                if built_upon && (item.took_back_metadata || !item.success) {
                    return Ok(Some(DirectOutcome::fallback(BUILT_UPON_NOTHING)));
                }
                if let Some(name) = item.unverified {
                    unverified = true;
                    return Ok(Some(DirectOutcome::unverified_upstream(
                        Some(&name),
                        "compiler_read",
                    )));
                }
                executed.insert(item.idx);
                let stem = &plans[item.idx].produced_stem;
                if (item.retry.is_some() || item.fallback == RustcFallback::Incremental)
                    && let Some(dir_name) = inc_dir_by_stem.get(stem)
                {
                    // Replace only this direct compiler's directory, never a
                    // Cargo session. Keep the successful retry for the next edit
                    // with its normal options digest and rustc's own checks.
                    let dest = overlay_inc.join(dir_name);
                    let _ = fs::remove_dir_all(&dest);
                    let replaced = item.success
                        && item.retry.as_ref().is_some_and(|fresh| {
                            let src = fresh.path().join(dir_name);
                            newest_completed_session(&src).is_some()
                                && fs::rename(src, &dest).is_ok()
                        });
                    if !replaced {
                        inc_dir_by_stem.remove(stem);
                        let _ =
                            write_atomic_bytes(&dest.join(DIAG_INC_OPTS_FILE), REJECTED_SESSION);
                    }
                }
                match item.fallback {
                    RustcFallback::Incremental => {
                        return Ok(Some(DirectOutcome::fallback(
                            "direct rustc reported incremental/MIR cache mismatch",
                        )));
                    }
                    RustcFallback::Extern { code, message } => {
                        let reason = if crate::command::crate_id_collision(&message) {
                            "direct rustc reported colliding crate identities"
                        } else {
                            "direct rustc reported missing extern/metadata"
                        };
                        let compiler = CompilerFailure {
                            target: plan_target_label(plans[item.idx]),
                            code,
                            message,
                        };
                        crate::command::log("diag", &compiler);
                        return Ok(Some(DirectOutcome::Fallback(DiagFallback {
                            compiler: Some(Box::new(compiler)),
                            ..DiagFallback::new(reason)
                        })));
                    }
                    RustcFallback::None => {}
                }
                if !item.success && !item.saw_filtered_error && !item.saw_other_error {
                    // Unexpected failure with no parsed compiler error (e.g. missing
                    // tool/flag or linker/plugin issue): fall back cleanly to Cargo.
                    return Ok(Some(DirectOutcome::fallback(
                        "direct rustc failed without diagnostic JSON",
                    )));
                }
                // Share the complete read between metadata, verdict and file
                // coverage. A partial depfile cannot validate a cached answer.
                let deps = parse_depfile_sources(&item.depfile, workspace_root).unwrap_or_default();
                let plan = plans[item.idx];
                let fp = wave_fps.get(&item.idx).copied();
                let mut observed = item.observed;
                let sources = fp.and_then(|_| {
                    observed.as_mut()?.guard_sources(&deps, workspace_root)?;
                    diagnostic_sources(
                        plan,
                        &deps,
                        workspace_root,
                        &effective_target,
                        &overlay_target,
                        stamps,
                        editor_buffers,
                    )
                });
                if item.success {
                    let plan_extra: &[OsString] = if selected.contains(&item.idx) {
                        effective_extra_args(plan, extra_args)
                    } else {
                        &[]
                    };
                    if let Some(dir_name) = inc_dir_by_stem.get(&plan.produced_stem) {
                        let crate_inc = overlay_inc.join(dir_name);
                        if crate_inc.is_dir() {
                            let path = crate_inc.join(DIAG_INC_OPTS_FILE);
                            let opts = diag_inc_opts_hash(plan, plan_extra);
                            if !fs::symlink_metadata(&path)
                                .is_ok_and(|m| m.is_file() && m.len() == opts.len() as u64)
                                || fs::read(&path).ok().as_deref() != Some(opts.as_slice())
                            {
                                let _ = write_atomic_bytes(&path, &opts);
                            }
                            // The compiler has saved its state anew.
                            if let Some(sources) = &sources {
                                SeenSources::of(sources.iter().map(|(p, d)| (&**p, d)))
                                    .write(&crate_inc);
                            }
                        }
                    }
                    if !terminal_bin(item.idx) && item.rmeta_path.is_file() {
                        produced_rmeta.insert(plan.produced_stem.clone(), item.rmeta_path.clone());
                        let rmeta_digest = if !plan.test_profile()
                            && let Some(fp) = fp
                        {
                            save_cached_rmeta(
                                plan,
                                item.quiet,
                                fp,
                                &item.rmeta_path,
                                &deps,
                                &overlay_cache,
                                &shared_rmeta_root,
                                workspace_root,
                                &effective_target,
                                sources.as_deref(),
                                observed.as_ref(),
                                stamps,
                                editor_overlay.is_none(),
                            )
                        } else {
                            digest_file_fast(&item.rmeta_path, stamps)
                        };
                        if let Some(d) = rmeta_digest {
                            let stem = plan.produced_stem.clone();
                            let used = produced_rmeta_digests.insert(stem, d);
                            if built_upon && used.is_some_and(|used| used != d) {
                                return Ok(Some(DirectOutcome::fallback(BUILT_UPON_NOTHING)));
                            }
                        }
                    }
                }
                if verdict_cache_enabled
                    && let (Some(fp), Some(sources), Some(observed)) = (fp, sources, observed)
                {
                    save_cached_verdict(
                        plan,
                        fp,
                        item.success,
                        &item.raw_stderr,
                        &deps,
                        &overlay_cache,
                        &shared_rmeta_root,
                        workspace_root,
                        &effective_target,
                        sources,
                        observed,
                        editor_overlay.is_none(),
                    );
                }
                if item.success {
                    covered_files.extend(deps.files);
                } else {
                    failed = true;
                    any_other_failed |= item.saw_other_error;
                    failed_other_errors.extend(item.other_errors);
                }
                all_diags.extend(item.diags);
            }
            any_failed |= failed;
            if failed {
                // Stop before compiling downstream waves against missing failed `.rmeta`s.
                return Ok(None);
            }
        }
    })?;
    if unverified {
        store.count("unverified_ws_dep_fallback", 1);
    }
    if let Some(outcome) = early {
        return Ok(outcome);
    }

    probe_marks.flush(store);
    let mut checked_pkgs: BTreeSet<String> = BTreeSet::new();
    let mut unchecked_pkgs: BTreeSet<String> = BTreeSet::new();
    let mut label_counts: HashMap<String, usize> = HashMap::new();
    for &idx in &to_run {
        *label_counts
            .entry(plan_target_label(plans[idx]))
            .or_insert(0) += 1;
    }
    let format_run_target = |plan: &CheckPlan| -> String {
        let base = plan_target_label(plan);
        if label_counts.get(&base).copied().unwrap_or(0) > 1 {
            let suffix = plan
                .produced_stem
                .rsplit_once('-')
                .map(|(_, h)| &h[..h.len().min(8)])
                .unwrap_or(&plan.produced_stem);
            format!("{base} [{suffix}]")
        } else {
            base
        }
    };
    let mut checked_targets: BTreeSet<String> = BTreeSet::new();
    let mut unchecked_targets: BTreeSet<String> = BTreeSet::new();
    for &idx in &to_run {
        let plan = plans[idx];
        let lbl = format_run_target(plan);
        if executed.contains(&idx) {
            checked_pkgs.insert(plan.package_name.clone());
            checked_targets.insert(lbl);
        } else {
            unchecked_pkgs.insert(plan.package_name.clone());
            unchecked_targets.insert(lbl);
        }
    }
    let halted_before_selected = selected.iter().any(|idx| !executed.contains(idx));
    if any_failed && (files.check_owners || !unchecked_pkgs.is_empty() || halted_before_selected) {
        all_diags.extend(failed_other_errors);
    }

    all_diags.sort();
    all_diags.dedup();

    drop(trace);
    // 7. Soundness coverage check: every explicitly requested file must either
    //    appear in an emitted `.d` depfile or have a reported error; otherwise
    //    fall back to Cargo `--all-targets` so we never declare an uncompiled
    //    file clean (e.g., new bin/test target or unreferenced `.rs` file).
    let errors_here: HashSet<PathBuf> = all_diags
        .iter()
        .filter(|d| d.severity == "error")
        .map(|d| {
            let p = canon_cwd.join(&d.file);
            fs::canonicalize(&p).unwrap_or(p)
        })
        .collect();
    if !any_failed {
        for f in &filter_set {
            if !covered_files.contains(f) && !errors_here.contains(f) {
                return Ok(DirectOutcome::Fallback(DiagFallback {
                    widen: !query.dev
                        && !workspace_all
                        && packages.is_empty()
                        && all_diags.is_empty(),
                    ..DiagFallback::new("requested file not covered by CheckPlan depfile")
                }));
            }
        }
    }

    let mut unverified_files: Vec<String> = Vec::new();
    if any_failed
        && !filter_set.is_empty()
        && (!unchecked_pkgs.is_empty() || halted_before_selected)
    {
        for f in target_files {
            let canon = fs::canonicalize(f).unwrap_or_else(|_| f.clone());
            if !covered_files.contains(&canon) && !errors_here.contains(&canon) {
                unverified_files.push(display_path(&canon, canon_cwd));
            }
        }
    }
    if total_rmeta_hits > 0 {
        store.count("diag_rmeta_hit", total_rmeta_hits);
    }
    if total_verdict_hits > 0 {
        store.count("diag_verdict_hit", total_verdict_hits);
    }
    if total_inc_seeded > 0 {
        store.count("diag_inc_seeded", total_inc_seeded);
    }
    if total_inc_shown_restated > 0 {
        store.count("diag_inc_shown_restated", total_inc_shown_restated);
    }
    if total_inc_mounted_restated > 0 {
        store.count("diag_inc_mounted_restated", total_inc_mounted_restated);
    }
    store.count("diag_direct", 1);
    Ok(DirectOutcome::Complete(Box::new(DiagRunResult {
        recorded_features,
        diags: all_diags,
        failed: any_failed,
        other_failed: any_other_failed,
        packages: checked_pkgs.into_iter().collect(),
        unchecked_packages: unchecked_pkgs.into_iter().collect(),
        targets_checked: checked_targets.into_iter().collect(),
        targets_unchecked: unchecked_targets.into_iter().collect(),
        targets_skipped: skipped_targets.into_iter().collect(),
        unverified_files,
        source_tag: if want_clippy {
            "clippy-direct"
        } else {
            "rustc-direct"
        },
        mode_tag: if want_clippy {
            "clippy-direct"
        } else {
            "rustc-direct"
        },
        fallback: None,
    })))
}

pub(crate) fn extract_target_rel_from_search_arg(
    val_bytes: &[u8],
    reloc_roots: &Roots,
    effective_target: &Path,
) -> Option<PathBuf> {
    let unm = reloc_roots
        .unmark(val_bytes)
        .map(|c| c.into_owned())
        .unwrap_or_else(|| val_bytes.to_vec());
    let s = std::str::from_utf8(&unm).ok()?;
    let path_str = match s.split_once('=') {
        Some(("dependency" | "crate" | "native" | "framework" | "all", rest)) => rest,
        _ => s,
    };
    Path::new(path_str)
        .strip_prefix(effective_target)
        .ok()
        .map(Path::to_path_buf)
}

/// Decide before acquiring the overlay or running any compiler wave whether
/// a rebuilt (or CAS-shadowed) upstream library whose edges are not proven
/// workspace-local (`!only_local_edges`) will force `unverified_local_read`
/// (`compiler_read`) or fail behind an opaque dependency once downstream
/// waves execute.
#[allow(clippy::too_many_arguments)]
fn pre_wave_unverified_upstream<'a>(
    has_opaque_dependency: bool,
    to_run: &BTreeSet<usize>,
    closure: &BTreeSet<usize>,
    plans: &[&'a CheckPlan],
    by_stem: &HashMap<String, usize>,
    expected_ws_rmeta: &HashMap<PathBuf, (Digest, u64, u32)>,
    effective_target: &Path,
    declared: impl FnOnce() -> &'a LocalCrates,
) -> Option<&'a str> {
    if !has_opaque_dependency || to_run.is_empty() {
        return None;
    }
    let mut dirty_up: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut has_dirty_edge = false;
    for &idx in to_run {
        let mut seen = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(ext.stem.as_str())
                && up_idx != idx
                && to_run.contains(&up_idx)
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
                && to_run.contains(&up_idx)
                && seen.insert(up_idx)
            {
                dirty_up.entry(idx).or_default().push(up_idx);
                has_dirty_edge = true;
            }
        }
    }
    if !has_dirty_edge && expected_ws_rmeta.is_empty() {
        return None;
    }
    let paths = declared();
    let rebuilt_stems: HashSet<&str> = to_run
        .iter()
        .map(|&i| plans[i].produced_stem.as_str())
        .collect();
    let mut local_extern_up: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in closure {
        let mut seen = HashSet::new();
        for ext in &plans[idx].externs {
            if let Some(&up_idx) = by_stem.get(ext.stem.as_str())
                && up_idx != idx
                && closure.contains(&up_idx)
                && seen.insert(up_idx)
            {
                local_extern_up.entry(idx).or_default().push(up_idx);
            }
        }
    }
    let artifact_present_in_target = |up: &CheckPlan, dep: &CheckPlan| -> bool {
        let primary = effective_target.join(up.artifact_path());
        if primary.exists() {
            return true;
        }
        if primary.extension() == Some(OsStr::new("rmeta"))
            && primary.with_extension("rlib").exists()
        {
            return true;
        }
        dep.target_deps.iter().any(|d| {
            artifact_crate_name(&d.rel_path).is_some_and(|(s, _)| s == up.produced_stem)
                && effective_target.join(&d.rel_path).exists()
        })
    };
    for &dep_idx in to_run {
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
        let dep_is_isolated = visited.iter().all(|&cur| {
            let p = plans[cur];
            p.externs.iter().all(|e| {
                cur != dep_idx || ancestors.iter().any(|&a| plans[a].produced_stem == e.stem)
            }) && p
                .externs
                .iter()
                .all(|e| rebuilt_stems.contains(e.stem.as_str()))
                && p.target_deps.iter().all(|dep| {
                    artifact_crate_name(&dep.rel_path)
                        .is_some_and(|(stem, _)| rebuilt_stems.contains(stem))
                })
                && p.args
                    .iter()
                    .filter(|a| a.as_slice() == b"--extern" || a.starts_with(b"--extern="))
                    .count()
                    == p.externs.len()
        });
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
                let up = plans[up_idx];
                if paths.only_local_edges(&up.crate_name)
                    || direct_extern_stems.contains(up.produced_stem.as_str())
                {
                    continue;
                }
                if !local_reachable.contains(&up_idx)
                    || (!dep_is_isolated && artifact_present_in_target(up, plans[dep_idx]))
                {
                    return Some(up.crate_name.as_str());
                }
            }
        }
        if !dep_is_isolated && !expected_ws_rmeta.is_empty() {
            for d in &plans[dep_idx].target_deps {
                if expected_ws_rmeta.contains_key(&d.rel_path)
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

fn rewrite_extern_arg(
    val_bytes: &[u8],
    reloc_roots: &Roots,
    produced_rmeta: &HashMap<String, PathBuf>,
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
    if let Some(stem) = p.file_stem().and_then(OsStr::to_str)
        && let Some(fresh_rmeta) = produced_rmeta.get(stem)
    {
        return format!("{name}={}", fresh_rmeta.display()).into_bytes();
    }
    if let Ok(rel) = p.strip_prefix(effective_target) {
        if materialized_rel.contains(rel) {
            let mat = overlay_target.join(rel);
            return format!("{name}={}", mat.display()).into_bytes();
        }
        // If `--extern` pointed to `.rlib` (captured from `cargo build`) and
        // only `.rmeta` exists on disk or in overlay, prefer `.rmeta`.
        if !p.is_file() && p.extension() == Some(OsStr::new("rlib")) {
            let alt = p.with_extension("rmeta");
            if alt.is_file() {
                return format!("{name}={}", alt.display()).into_bytes();
            }
            let alt_rel = rel.with_extension("rmeta");
            if materialized_rel.contains(&alt_rel) {
                let mat = overlay_target.join(alt_rel);
                return format!("{name}={}", mat.display()).into_bytes();
            }
        }
    }
    unm
}

// ---- Cargo fallback runner (`jato check` / `jato clippy`) ------------------

#[derive(Default)]
struct CargoCheckScope {
    packages: BTreeSet<OsString>,
    manifest_to_pkg: HashMap<PathBuf, String>,
    by_manifest: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    pkg_dir_by_file: BTreeMap<PathBuf, PathBuf>,
    exact_target_by_file: BTreeMap<PathBuf, (OsString, &'static str, OsString)>,
    // An example with two roles, or a file shared by more than one
    // target, cannot be covered by just the first target's flag.
    require_all: bool,
    covered: BTreeSet<PathBuf>,
}

#[derive(Default)]
struct WorkspaceMetadata {
    // Package and crate names for recovering missing observations.
    scripted_libraries: BTreeSet<String>,
    non_proc_macro_libs: BTreeSet<String>,
    declarations: BTreeMap<PathBuf, Declarations>,
    manifest_to_pkg: HashMap<PathBuf, String>,
    all_pkgs: BTreeSet<String>,
    pkg_default_targets: HashMap<String, BTreeSet<String>>,
    pkg_non_default_targets: HashMap<String, BTreeSet<String>>,
    // None when one display label maps to multiple targets or the list
    // alone cannot prove that Cargo would enable this target.
    roots: HashMap<String, Option<PathBuf>>,
    // A source reused by several target declarations needs Cargo to
    // distinguish them, even if just one compiler plan is available.
    by_source: HashMap<PathBuf, Option<TargetRole>>,
}

struct TargetRole {
    name: String,
    kind: String,
}

/// Cargo resolves features for the selected packages together. The
/// compiler arguments of one package alone don't say which other
/// members contributed features, or whether dev-dependencies participated.
#[derive(Default)]
struct Selection {
    all: bool,
    packages: BTreeSet<String>,
    dev: bool,
}

impl Selection {
    // Either flags generated by query or a command already checked by
    // can_record_plans, including the manifest's equivalence to WORK.
    fn from_args(args: &[OsString]) -> Option<Self> {
        let mut result = Self::default();
        let mut args = args.iter().take_while(|arg| *arg != "--");
        while let Some(arg) = args.next() {
            let word = arg.to_str()?;
            let (flag, inline) = word
                .split_once('=')
                .map_or((word, None), |(f, v)| (f, Some(v)));
            match flag {
                "--all-targets" | "--tests" | "--examples" | "--benches" => result.dev = true,
                "--workspace" | "--all" => result.all = true,
                "--exclude" => return None,
                "-p" | "--package" => {
                    result
                        .packages
                        .insert(inline.or_else(|| args.next()?.to_str())?.to_owned());
                }
                "--test" | "--example" | "--bench" | "--bin" | "-j" | "--jobs" | "--target-dir"
                | "--manifest-path" | "--message-format" | "--color" => {
                    result.dev |= matches!(flag, "--test" | "--bench" | "--example");
                    if inline.is_none() {
                        args.next()?;
                    }
                }
                _ if word.starts_with("-p") => {
                    result.packages.insert(word[2..].to_owned());
                }
                _ => (),
            }
        }
        Some(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn query(
        inventory: &CargoInventory,
        work: &Path,
        files: &[PathBuf],
        packages: &[OsString],
        workspace: bool,
        all_targets: bool,
        editor: &BTreeMap<PathBuf, String>,
    ) -> Option<(Self, bool)> {
        let scope = CargoCheckScope::from_inventory(inventory, files);
        if workspace || !packages.is_empty() || files.is_empty() {
            return Some((
                Self {
                    all: packages.is_empty(),
                    packages: packages
                        .iter()
                        .map(|s| Some(s.to_str()?.to_owned()))
                        .collect::<Option<_>>()?,
                    dev: all_targets
                        || scope.needs_dev_targets()
                        || files_need_all_targets(work, files, editor),
                },
                false,
            ));
        }
        let pkg_args: Vec<_> = scope
            .packages
            .iter()
            .flat_map(|p| [OsString::from("-p"), p.clone()])
            .collect();
        let (selection, dev) = scope.initial_check_args(files, &pkg_args, editor);
        let mut result = Self::from_args(&selection)?;
        result.dev |= dev || all_targets;
        // Only the single-package, exact root case adds target flags.
        // --all-targets overrides that narrowing in the Cargo path.
        Some((result, !all_targets && selection != pkg_args))
    }

    fn identity(
        &self,
        inventory: &CargoInventory,
        work: &Path,
        cwd: &Path,
        store: &Store,
        linked_targets: Option<&mut LinkedTargets>,
    ) -> Option<Digest> {
        self.identities(inventory, work, cwd, store, linked_targets)
            .map(|(now, _)| now)
    }

    /// The usual selections, the workspace and each package by itself, by
    /// the digest a Jato before 0.22.334 gave them.
    fn recorded_before(
        inventory: &CargoInventory,
        work: &Path,
        store: &Store,
    ) -> HashMap<Digest, Digest> {
        let names = inventory.packages.iter().map(|pkg| Some(&pkg.name));
        std::iter::once(None)
            .chain(names)
            .flat_map(|name| [(name, false), (name, true)])
            .filter_map(|(name, dev)| {
                let selection = Self {
                    all: name.is_none(),
                    packages: name.into_iter().cloned().collect(),
                    dev,
                };
                selection.identities(inventory, work, work, store, None)
            })
            .map(|(now, before)| (before, now))
            .collect()
    }

    /// What tells this selection from others, and what a Jato before
    /// 0.22.334 told it by.
    fn identities(
        &self,
        inventory: &CargoInventory,
        work: &Path,
        cwd: &Path,
        store: &Store,
        linked_targets: Option<&mut LinkedTargets>,
    ) -> Option<(Digest, Digest)> {
        let mut members = BTreeMap::new();
        for pkg in &inventory.packages {
            if members.insert(pkg.name.as_str(), pkg).is_some() {
                return None;
            }
        }
        let mut chosen = BTreeSet::new();
        if self.all {
            chosen.extend(members.keys().copied());
        } else if !self.packages.is_empty() {
            for name in &self.packages {
                chosen.insert(*members.get_key_value(name.as_str())?.0);
            }
        } else if work == cwd {
            for id in inventory.workspace_default_members.as_ref()? {
                chosen.insert(
                    inventory
                        .packages
                        .iter()
                        .find(|pkg| pkg.id.as_ref() == Some(id))?
                        .name
                        .as_str(),
                );
            }
        } else {
            let manifest = cwd
                .ancestors()
                .map(|p| p.join("Cargo.toml"))
                .find(|p| p.is_file())?;
            chosen.insert(
                inventory
                    .packages
                    .iter()
                    .find(|pkg| pkg.manifest_path == manifest)?
                    .name
                    .as_str(),
            );
        }
        if chosen.is_empty() {
            return None;
        }
        if let Some(targets) = linked_targets {
            targets.observe(&members, &chosen, self.dev);
        }
        // A graph made up entirely of workspace crates with no features
        // cannot acquire an extra feature from another selection.
        let plain = members.values().all(|pkg| {
            pkg.features.as_ref().is_some_and(BTreeMap::is_empty)
                && pkg
                    .dependencies
                    .as_ref()
                    .is_some_and(|deps| deps.iter().all(|dep| dep.member(&members).is_some()))
        });
        if plain {
            return Some(([0; 32], [0; 32]));
        }

        let mut active = chosen.clone();
        let mut queue: Vec<_> = active.iter().copied().collect();
        let mut dev = BTreeSet::new();
        // Selecting a mandatory normal dependency too cannot enable
        // any more defaults if the edge already enables them or the
        // member has no feature named default. Keep dev requests separate.
        while let Some(name) = queue.pop() {
            for dep in members[name].dependencies.as_ref()? {
                if dep.kind.as_deref() == Some("dev") && self.dev && chosen.contains(name) {
                    dev.insert(name);
                }
                if dep.kind.is_none()
                    && !dep.optional
                    && dep.target.is_none()
                    && let Some(child) = dep.member(&members)
                    && (dep.uses_default_features
                        || !members[child].features.as_ref()?.contains_key("default"))
                    && active.insert(child)
                {
                    queue.push(child);
                }
            }
        }
        let mut manifests = blake3::Hasher::new_derive_key(crate::command::DIAG_SELECTION_EPOCH);
        let mut before = blake3::Hasher::new_derive_key("jato diagnostic selection v2");
        let mut flags = Vec::with_capacity(members.len() * 2);
        for (name, pkg) in &members {
            let path = &pkg.manifest_path;
            let digest = digest_file_fast(path, store.stamps())?;
            let path = path.strip_prefix(work).ok()?.as_os_str().as_bytes();
            for known in [&mut manifests, &mut before] {
                crate::command::field(known, path);
                known.update(&digest);
            }
            // A featureless package with no dependencies cannot add
            // requests to any other package in the selection.
            let isolated =
                pkg.features.as_ref()?.is_empty() && pkg.dependencies.as_ref()?.is_empty();
            let asked = [
                u8::from(active.contains(name) && !isolated),
                u8::from(dev.contains(name)),
            ];
            before.update(&asked);
            flags.extend(asked);
        }
        // The first half says which manifests there were, the whole
        // what a command asked for under them.
        let mut identity = *manifests.finalize().as_bytes();
        let asked = blake3::keyed_hash(&identity, &flags);
        identity[16..].copy_from_slice(&asked.as_bytes()[..16]);
        Some((identity, *before.finalize().as_bytes()))
    }
}

/// Whether both selections were made under the same manifests, whatever
/// each of them asked for.
fn under_same_manifests(a: &Digest, b: &Digest) -> bool {
    a[..16] == b[..16]
}

#[derive(Serialize, Deserialize)]
struct MetadataDependency {
    name: String,
    path: Option<PathBuf>,
    kind: Option<String>,
    target: Option<String>,
    optional: bool,
    uses_default_features: bool,
}

impl MetadataDependency {
    fn member<'a>(&self, members: &BTreeMap<&'a str, &MetadataPackage>) -> Option<&'a str> {
        let (name, pkg) = members.get_key_value(self.name.as_str())?;
        (pkg.manifest_path.parent()? == self.path.as_deref()?).then_some(*name)
    }
}

// Even a library built without --test can be compiled under profile.test.
// It may be used for an ordinary diagnostic only when test inherits dev.
// Cargo can also compile two otherwise identical libraries with different
// panic strategies in one --all-targets check. A linked test's BuildPlan
// has its own verification and remains usable in either case.
fn compatible_profiles(work: &Path, cwd: &Path, test: bool) -> Option<()> {
    // Setting the debug level explicitly on both profiles to the
    // same value leaves test's inherited level unchanged. Require both
    // settings, even for zero. The dev default can come from a manifest
    // or configuration, and a different setting may affect build scripts.
    // Both variables also participate in the diagnostic selection.
    if std::env::vars_os().any(|(key, value)| {
        if test && key == "CARGO_PROFILE_TEST_DEBUG" {
            return std::env::var_os("CARGO_PROFILE_DEV_DEBUG").as_ref() != Some(&value);
        }
        (test && key.as_bytes().starts_with(b"CARGO_PROFILE_TEST_"))
            || key == "CARGO_PROFILE_DEV_PANIC"
    }) {
        return None;
    }
    let overrides = |table: &toml::Table| {
        table.get("profile").is_some_and(|profiles| {
            (test && profiles.get("test").is_some())
                || profiles
                    .get("dev")
                    .is_some_and(|dev| dev.get("panic").is_some())
        })
    };
    let root = fs::read_to_string(work.join("Cargo.toml"))
        .ok()?
        .parse::<toml::Table>()
        .ok()?;
    if overrides(&root) {
        return None;
    }
    for dir in crate::cargo_config_dirs(cwd) {
        if let Some((_, text)) = crate::read_cargo_config(&dir).ok()? {
            let config = text.parse::<toml::Table>().ok()?;
            if config.contains_key("include") || overrides(&config) {
                return None;
            }
        }
    }
    Some(())
}

/// Cargo can mark two copies of a library as primary, one for the
/// target and one for a build script or procedural macro on the host.
/// A linked host copy can have different panic settings and features.
#[derive(Default)]
struct LinkedTargets {
    sole: Option<String>,
    possible_hosts: BTreeSet<String>,
    complete: bool,
    target_only: std::sync::OnceLock<Option<(Digest, BTreeSet<String>)>>,
}

impl LinkedTargets {
    fn observe(
        &mut self,
        members: &BTreeMap<&str, &MetadataPackage>,
        chosen: &BTreeSet<&str>,
        dev: bool,
    ) {
        // A sole root without dev dependencies cannot be its own build dependency.
        if !dev && let Some(&name) = chosen.first().filter(|_| chosen.len() == 1) {
            self.sole = Some(name.to_owned());
        }
        for pkg in members.values() {
            let Some(deps) = &pkg.dependencies else {
                return;
            };
            let proc_macro = pkg
                .targets
                .iter()
                .any(|t| t.kind.iter().any(|k| k == "proc-macro"));
            for dep in deps {
                if !dev && dep.kind.as_deref() == Some("dev") {
                    continue;
                }
                // --no-deps omits the edges of nonmembers. Any of them
                // could use a workspace package on the host.
                if proc_macro
                    || dep.kind.as_deref() == Some("build")
                    || dep.member(members).is_none()
                {
                    self.possible_hosts.insert(dep.name.clone());
                }
            }
        }
        self.complete = true;
    }

    fn admits(&self, name: &str, work: &Path, guards: &[GuardFile]) -> bool {
        if self.sole.as_deref() == Some(name) {
            return true;
        }
        if !self.complete || self.possible_hosts.contains(name) {
            return false;
        }
        if self.possible_hosts.is_empty() {
            return true;
        }
        let Some(digest) = guards
            .iter()
            .find(|g| g.rel_path == Path::new("Cargo.lock"))
            .and_then(|g| g.digest)
        else {
            return false;
        };
        self.target_only
            .get_or_init(|| {
                let text = verified_toml_text(&work.join("Cargo.lock"), Some(digest))?;
                Some((digest, self.target_only(&text)?))
            })
            .as_ref()
            .is_some_and(|(guard, eligible)| *guard == digest && eligible.contains(name))
    }

    /// Use Cargo's guarded lockfile only to rule out host paths. Merge
    /// versions and sources by package name, keeping all possible edges.
    fn target_only(&self, text: &str) -> Option<BTreeSet<String>> {
        #[derive(Deserialize)]
        struct Lock {
            version: u32,
            package: Vec<Package>,
        }
        #[derive(Deserialize)]
        struct Package {
            name: String,
            #[serde(default)]
            dependencies: Vec<String>,
        }
        let lock: Lock = toml::from_str(text).ok()?;
        if !matches!(lock.version, 3 | 4) {
            return None;
        }
        let mut edges: HashMap<&str, Vec<&str>> = HashMap::new();
        for pkg in &lock.package {
            let children = edges.entry(&pkg.name).or_default();
            for dep in &pkg.dependencies {
                children.push(dep.split_whitespace().next()?);
            }
        }
        let mut seen = self.possible_hosts.clone();
        let mut queue: Vec<_> = self.possible_hosts.iter().map(String::as_str).collect();
        while let Some(parent) = queue.pop() {
            for &child in edges.get(parent)? {
                if !seen.contains(child) {
                    seen.insert(child.to_owned());
                    queue.push(child);
                }
            }
        }
        Some(
            edges
                .into_keys()
                .filter(|n| !seen.contains(*n))
                .map(str::to_owned)
                .collect(),
        )
    }
}

struct PlanContext {
    selection: Digest,
    linked_targets: LinkedTargets,
    // Cargo starts a program that Jato doesn't know in front of the
    // compiler, for the crates of the workspace.
    wrapped: bool,
}

// As for external path dependencies, keep the exact artifact as upstream
// evidence. No diagnostic selection has this identity.
fn host_library_proof() -> Digest {
    blake3::derive_key("jato possible host library proof v1", &[])
}

pub(crate) struct PlanSelection {
    selection: Selection,
    work: PathBuf,
    observed: std::sync::OnceLock<Option<PlanContext>>,
    // One bounded example per reason. Units may finish in any order.
    skipped: std::sync::Mutex<BTreeMap<&'static str, (usize, String)>>,
}

impl PlanSelection {
    fn skip(&self, name: &str, reason: &'static str) {
        let name = if !name.is_empty() && name.chars().all(|c| c == '_' || c.is_alphanumeric()) {
            crate::why::bounded(name, 96)
        } else {
            "unknown"
        };
        crate::command::log(
            "diag-rec",
            format_args!("skipped diagnostic plan crate={name} reason={reason}"),
        );
        let mut skipped = self.skipped.lock().unwrap_or_else(|e| e.into_inner());
        let (count, sample) = skipped.entry(reason).or_default();
        *count += 1;
        if sample.is_empty() || name < sample.as_str() {
            name.clone_into(sample);
        }
    }

    pub(crate) fn report(&self, name: &str) {
        let skipped = self.skipped.lock().unwrap_or_else(|e| e.into_inner());
        for (reason, (count, example)) in skipped.iter() {
            crate::why::build_event(
                name,
                &format!(
                    "skipped diagnostic plans reason={reason} units={count} example={example}"
                ),
            );
        }
    }

    pub(crate) fn for_command(args: &[OsString], roots: &Roots) -> Option<std::sync::Arc<Self>> {
        let work = roots.path(roots::WORK)?.canonicalize().ok()?;
        if !can_record_plans(args, &work) {
            return None;
        }
        let mut selection = Selection::from_args(args)?;
        let test = matches!(crate::subcommand(args), Some((_, "test" | "t")));
        selection.dev |= test;
        if selection.dev {
            compatible_profiles(&work, &std::env::current_dir().ok()?, test)?;
        }
        Some(std::sync::Arc::new(Self {
            work,
            selection,
            observed: Default::default(),
            skipped: Default::default(),
        }))
    }

    fn identity(
        &self,
        store: &Store,
        work: &Path,
        clippy: bool,
        // The compiler or Clippy's driver itself, with nothing in front.
        plain: bool,
        linked_library: Option<&str>,
        guards: &[GuardFile],
    ) -> Option<Digest> {
        // Keep proofs for path dependencies outside WORK. They verify
        // an exact artifact in verify_external_plans, but must never
        // supply a primary plan or the calling workspace's member list.
        if work != self.work {
            return Some(blake3::derive_key(
                "jato external path dependency proof v1",
                &[],
            ));
        }
        // The first crate that gets here asks for all of them. It need not
        // be one of the workspace: which compiler it had says nothing of
        // the others'.
        let context = self
            .observed
            .get_or_init(|| {
                let cfg = crate::overlay::cargo_config(work)?;
                let clippy = clippy || cfg.workspace_wrapper == WorkspaceWrapper::Clippy;
                let budget = DiagBudget::new(
                    Instant::now(),
                    Some(15),
                    Duration::from_secs(30),
                    "cargo metadata",
                );
                let inventory = verified_inventory(
                    store,
                    work,
                    None,
                    clippy,
                    Some(&cfg),
                    &budget,
                    InventoryUse::Plan,
                )
                .ok()?;
                let cwd = std::env::current_dir().ok()?;
                let mut linked_targets = LinkedTargets::default();
                let selection = self.selection.identity(
                    &inventory,
                    work,
                    &cwd,
                    store,
                    Some(&mut linked_targets),
                )?;
                Some(PlanContext {
                    selection,
                    linked_targets,
                    wrapped: cfg.workspace_wrapper == WorkspaceWrapper::Other,
                })
            })
            .as_ref()?;
        if context.wrapped && !plain {
            return None;
        }
        if linked_library.is_some_and(|name| !context.linked_targets.admits(name, work, guards)) {
            return Some(host_library_proof());
        }
        Some(context.selection)
    }
}

// Keep the target identities and the parts of dependency declarations
// needed to tell feature contexts apart.
#[derive(Serialize, Deserialize)]
struct CargoInventory {
    #[serde(skip)]
    declarations: BTreeMap<PathBuf, Declarations>,
    packages: Vec<MetadataPackage>,
    workspace_default_members: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct MetadataPackage {
    name: String,
    id: Option<String>,
    dependencies: Option<Vec<MetadataDependency>>,
    features: Option<BTreeMap<String, Vec<String>>>,
    manifest_path: PathBuf,
    targets: Vec<MetadataTarget>,
}

#[derive(Serialize, Deserialize)]
struct MetadataTarget {
    name: String,
    src_path: PathBuf,
    kind: Vec<String>,
    // Initially Cargo metadata's test switch. Expand to all test-profile
    // units before using or saving the inventory.
    test: bool,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

impl CargoInventory {
    // Cargo metadata reports "test" but omits "bench". With --all-targets
    // either switch requests the test profile. Read the benchmark setting
    // only for targets whose test switch does not already settle the issue.
    // The inventory observation guards the manifests Cargo read.
    fn include_benchmarks(mut self) -> Result<Self> {
        for pkg in &mut self.packages {
            let mut manifest = None;
            for target in &mut pkg.targets {
                if target.test {
                    continue;
                }
                let (section, default) = match target.kind.first().map(String::as_str) {
                    Some("custom-build") => continue,
                    Some("example") => ("example", false),
                    Some("test") => ("test", false),
                    Some("bench") => ("bench", true),
                    Some("bin") => ("bin", true),
                    Some(_) => ("lib", true),
                    None => bail!("missing Cargo target kind"),
                };
                let manifest = match &manifest {
                    Some(table) => table,
                    None => manifest
                        .insert(fs::read_to_string(&pkg.manifest_path)?.parse::<toml::Table>()?),
                };
                let declaration = if section == "lib" {
                    manifest.get(section)
                } else {
                    manifest
                        .get(section)
                        .and_then(toml::Value::as_array)
                        .and_then(|entries| {
                            entries.iter().find(|entry| {
                                entry.get("name").and_then(toml::Value::as_str)
                                    == Some(&target.name)
                            })
                        })
                };
                target.test = declaration
                    .and_then(|target| target.get("bench"))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(default);
            }
        }
        Ok(self)
    }
}

fn collect_pkg_metadata_targets(
    pkg: &MetadataPackage,
    default_out: &mut BTreeSet<String>,
    non_default_out: &mut BTreeSet<String>,
    roots: &mut HashMap<String, Option<PathBuf>>,
) -> Result<()> {
    for t in &pkg.targets {
        let kind = t
            .kind
            .first()
            .context("missing Cargo target kind")?
            .as_str();
        if kind == "custom-build" {
            continue;
        }
        let mut add = |targets: &mut BTreeSet<String>, harness| {
            let label = format_cargo_target_label(&pkg.name, kind, &t.name, harness);
            let root = t.required_features.is_empty().then(|| t.src_path.clone());
            roots
                .entry(label.clone())
                .and_modify(|entry| *entry = None)
                .or_insert(root);
            targets.insert(label);
        };
        match kind {
            "lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro" | "bin" => {
                add(default_out, false);
                if t.test {
                    add(non_default_out, true);
                }
            }
            "example" => {
                add(non_default_out, false);
                if t.test {
                    add(non_default_out, true);
                }
            }
            "test" | "bench" => {
                if t.test {
                    add(non_default_out, false);
                }
            }
            _ => bail!("unknown Cargo target kind {kind}"),
        }
    }
    Ok(())
}

// File diagnostics also need a live Cargo workspace. Without this check a
// saved compiler plan can pass after Cargo would reject a sibling package.
// Keep one verified inventory per overlay, off the shared index writer.
#[derive(Serialize, Deserialize)]
struct ObservedInventory {
    discovery: WorkspaceDiscovery,
    inventory: CargoInventory,
}

impl ObservedInventory {
    const LIMIT: usize = 4 << 20;

    fn load(
        path: &Path,
        identity: Digest,
        workspace: &Path,
        store: &Store,
    ) -> Option<CargoInventory> {
        let file = File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.len() > Self::LIMIT as u64
            || meta.modified().ok()?.elapsed().ok()? > Duration::from_secs(PLAN_MAX_AGE_SECS)
        {
            return None;
        }
        let mut data = Vec::new();
        file.take(Self::LIMIT as u64 + 1)
            .read_to_end(&mut data)
            .ok()?;
        let (digest, body) = data.split_at_checked(32)?;
        if digest != blake3::hash(body).as_bytes() {
            return None;
        }
        let saved: Self = serde_json::from_slice(body).ok()?;
        if saved.discovery.identity != identity || !saved.discovery.holds(workspace, store) {
            return None;
        }
        Some(saved.verified())
    }

    fn verified(self) -> CargoInventory {
        CargoInventory {
            declarations: self.discovery.declarations,
            ..self.inventory
        }
    }

    fn save(&self, path: &Path) {
        let mut data = vec![0; 32];
        if serde_json::to_writer(&mut data, self).is_ok() && data.len() <= Self::LIMIT {
            let (digest, body) = data.split_at_mut(32);
            digest.copy_from_slice(blake3::hash(body).as_bytes());
            // Often the first file of this checkout's overlay.
            if let Some(dir) = path.parent() {
                let _ = dir.parent().map(fs::create_dir_all);
                let _ = crate::overlay::ensure_tree(dir);
            }
            let _ = write_atomic_bytes(path, &data);
        }
    }
}

#[derive(Clone, Copy)]
enum InventoryUse {
    Diagnostic,
    Plan,
}

fn verified_inventory(
    store: &Store,
    workspace: &Path,
    manifest_path: Option<&Path>,
    want_clippy: bool,
    config: Option<&crate::overlay::CargoConfig>,
    budget: &DiagBudget,
    usage: InventoryUse,
) -> Result<CargoInventory> {
    let live = || cargo_inventory(workspace, manifest_path, budget);
    if manifest_path.is_some() {
        return live();
    }
    let Some(command) =
        config.and_then(|cfg| WorkspaceDiscovery::identity(workspace, workspace, None, cfg, store))
    else {
        return live();
    };
    // Metadata contains absolute paths. Bind them to the full root even
    // when the shortened overlay directory names happen to collide.
    let mut hash = blake3::Hasher::new_derive_key(crate::command::DIAG_INVENTORY_EPOCH);
    hash.update(&command);
    hash.update(workspace.as_os_str().as_bytes());
    let identity = *hash.finalize().as_bytes();
    let path = store
        .dir
        .join("diag")
        .join(overlay_dir_name(workspace, want_clippy))
        .join(crate::overlay::INVENTORY);
    if let Some(meta) = ObservedInventory::load(&path, identity, workspace, store) {
        match usage {
            InventoryUse::Diagnostic => {
                crate::command::log("diag", format_args!("reused verified Cargo target list"))
            }
            InventoryUse::Plan => crate::command::log(
                "diag-rec",
                format_args!("reused package list for feature selection"),
            ),
        }
        return Ok(meta);
    }
    budget.check_before_step()?;
    match usage {
        InventoryUse::Diagnostic => {
            crate::command::log("diag", format_args!("observing Cargo target list"))
        }
        InventoryUse::Plan => crate::command::log(
            "diag-rec",
            format_args!("observing package list for feature selection"),
        ),
    }
    let mut cmd = inventory_command(None)?;
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    cmd.current_dir(workspace)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    let config = WorkspaceDiscovery::config(workspace, store);
    let Ok((mut child, observer)) = crate::observe::spawn(&mut cmd, config) else {
        return live();
    };
    let completion = crate::command::child_exit_fd(&child);
    let result = wait_for_diagnostic(&mut child, budget, completion);
    let report = observer.finish();
    if !result?.success() {
        stderr.rewind()?;
        let mut bytes = Vec::new();
        stderr.take(64 << 10).read_to_end(&mut bytes)?;
        bail!(
            "could not identify Cargo packages for diagnostics: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
    stdout.rewind()?;
    let inventory = serde_json::from_reader::<_, CargoInventory>(BufReader::new(stdout))?
        .include_benchmarks()?;
    let Some(discovery) = WorkspaceDiscovery::from_report(workspace, store, identity, report)
    else {
        return Ok(inventory);
    };
    let verified = ObservedInventory {
        discovery,
        inventory,
    };
    verified.save(&path);
    Ok(verified.verified())
}

fn inventory_command(manifest_path: Option<&Path>) -> Result<Command> {
    let mut cmd = crate::cargo_command(&[], crate::CargoOptions::default())?;
    cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
    if let Some(mp) = manifest_path {
        cmd.arg("--manifest-path").arg(mp);
    }
    Ok(cmd)
}

fn cargo_inventory(
    workspace: &Path,
    manifest_path: Option<&Path>,
    budget: &DiagBudget,
) -> Result<CargoInventory> {
    let cmd = inventory_command(manifest_path)?;
    let (status, out, err) = capture_command_with_budget(cmd, workspace, budget)?;
    if !status.success() {
        bail!(
            "could not identify Cargo packages for diagnostics: {}",
            String::from_utf8_lossy(&err)
        );
    }
    serde_json::from_slice::<CargoInventory>(&out)?.include_benchmarks()
}

fn workspace_metadata(
    workspace: &Path,
    manifest_path: Option<&Path>,
    budget: &DiagBudget,
) -> Result<WorkspaceMetadata> {
    inventory_metadata(cargo_inventory(workspace, manifest_path, budget)?)
}

fn inventory_metadata(inventory: CargoInventory) -> Result<WorkspaceMetadata> {
    let members = inventory.packages;
    let mut ws = WorkspaceMetadata {
        declarations: inventory.declarations,
        ..WorkspaceMetadata::default()
    };
    for pkg in members {
        let mut def = BTreeSet::new();
        let mut non_def = BTreeSet::new();
        collect_pkg_metadata_targets(&pkg, &mut def, &mut non_def, &mut ws.roots)?;
        let has_script = pkg
            .targets
            .iter()
            .any(|t| t.kind.iter().any(|k| k == "custom-build"));
        for t in pkg.targets {
            if t.kind.iter().any(|k| {
                matches!(
                    k.as_str(),
                    "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"
                )
            }) {
                ws.non_proc_macro_libs.insert(t.name.replace('-', "_"));
                ws.non_proc_macro_libs.insert(pkg.name.replace('-', "_"));
            }
            if has_script
                && t.kind
                    .iter()
                    .any(|k| matches!(k.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"))
            {
                ws.scripted_libraries.insert(pkg.name.replace('-', "_"));
                ws.scripted_libraries.insert(t.name.replace('-', "_"));
            }
            let kind = t
                .kind
                .into_iter()
                .next()
                .context("missing Cargo target kind")?;
            if kind != "custom-build" {
                ws.by_source
                    .entry(t.src_path)
                    .and_modify(|record| *record = None)
                    .or_insert_with(|| {
                        Some(TargetRole {
                            name: t.name.replace('-', "_"),
                            kind,
                        })
                    });
            }
        }
        let canon = canonical_member(&pkg.manifest_path).unwrap_or(pkg.manifest_path);
        ws.manifest_to_pkg.insert(canon, pkg.name.clone());
        ws.all_pkgs.insert(pkg.name.clone());
        ws.pkg_default_targets.insert(pkg.name.clone(), def);
        ws.pkg_non_default_targets.insert(pkg.name, non_def);
    }
    Ok(ws)
}

fn parse_cargo_package_id(pkg_id: &str) -> Option<String> {
    if let Some((before, after)) = pkg_id.rsplit_once('#') {
        if let Some((name, _ver)) = after.split_once('@')
            && !name.is_empty()
        {
            return Some(name.to_owned());
        }
        let dir_name = before.rsplit('/').next()?;
        return (!dir_name.is_empty()).then(|| dir_name.to_owned());
    }
    let name = pkg_id.split_whitespace().next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

fn is_custom_build_target(val: &Value) -> bool {
    val.pointer("/target/kind")
        .and_then(Value::as_array)
        .is_some_and(|kinds| {
            !kinds.is_empty() && kinds.iter().all(|k| k.as_str() == Some("custom-build"))
        })
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CargoTargetEvent {
    manifest: Option<PathBuf>,
    pkg_id: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    is_test: bool,
}

fn cargo_event_identity(val: &Value) -> CargoTargetEvent {
    let manifest = val.get("manifest_path").and_then(Value::as_str).map(|s| {
        let p = Path::new(s);
        fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    });
    let pkg_id = val
        .get("package_id")
        .and_then(Value::as_str)
        .and_then(parse_cargo_package_id);
    let kind = val
        .pointer("/target/kind/0")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let name = val
        .pointer("/target/name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let is_test = val
        .pointer("/profile/test")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    CargoTargetEvent {
        manifest,
        pkg_id,
        kind,
        name,
        is_test,
    }
}

fn resolve_cargo_event_packages(
    events: &BTreeSet<CargoTargetEvent>,
    manifest_to_pkg: &HashMap<PathBuf, String>,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for ev in events {
        if let Some(ref m) = ev.manifest
            && let Some(name) = manifest_to_pkg.get(m)
        {
            out.insert(name.clone());
            continue;
        }
        if let Some(ref name) = ev.pkg_id {
            out.insert(name.clone());
        }
    }
    out
}

fn resolve_cargo_event_targets(
    events: &BTreeSet<CargoTargetEvent>,
    manifest_to_pkg: &HashMap<PathBuf, String>,
    workspace_only: bool,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for ev in events {
        let pkg = ev
            .manifest
            .as_ref()
            .and_then(|m| manifest_to_pkg.get(m))
            .cloned()
            .or_else(|| (!workspace_only).then(|| ev.pkg_id.clone()).flatten());
        let Some(pkg) = pkg else {
            continue;
        };
        if let (Some(kind), Some(name)) = (ev.kind.as_deref(), ev.name.as_deref()) {
            out.insert(format_cargo_target_label(&pkg, kind, name, ev.is_test));
        }
    }
    out
}

impl CargoCheckScope {
    fn from_inventory(inventory: &CargoInventory, files: &[PathBuf]) -> Self {
        let members = &inventory.packages;
        let mut scope = Self::default();
        // Keep the index proportional to the request, even for workspaces
        // with thousands of targets.
        let mut roots: HashMap<_, _> = files.iter().map(|p| (p.as_path(), Vec::new())).collect();
        for pkg in members {
            let p = &pkg.manifest_path;
            let canon = canonical_member(p).unwrap_or_else(|_| p.clone());
            scope.manifest_to_pkg.insert(canon, pkg.name.clone());
            if !files.is_empty() {
                for target in &pkg.targets {
                    // Explicit file arguments retain module symlinks.
                    // Match Cargo's spelling as well, without changing
                    // the path that rustc must use to resolve modules.
                    let path = &target.src_path;
                    if let Some(hits) = roots.get_mut(path.as_path()) {
                        hits.push((pkg, target));
                    } else if let Ok(real) = canonical_member(path)
                        && let Some(hits) = roots.get_mut(real.as_path())
                    {
                        hits.push((pkg, target));
                    }
                }
            }
        }
        for file in files {
            if let Some(targets) = roots.get(file.as_path()).filter(|v| !v.is_empty()) {
                for (pkg, _) in targets {
                    scope.add_file(pkg, file);
                }
                let [(pkg, t)] = targets.as_slice() else {
                    scope.require_all = true;
                    continue;
                };
                let flag = match t.kind.first().map(String::as_str) {
                    Some("test") => "--test",
                    Some("bench") => "--bench",
                    Some("example") if !t.test => "--example",
                    Some("example") => {
                        scope.require_all = true;
                        continue;
                    }
                    _ => continue,
                };
                scope.exact_target_by_file.insert(
                    file.clone(),
                    (OsString::from(&pkg.name), flag, OsString::from(&t.name)),
                );
            } else if let Some((_, pkg)) = members
                .iter()
                .filter_map(|pkg| {
                    let dir = pkg.manifest_path.parent()?;
                    file.starts_with(dir)
                        .then_some((dir.components().count(), pkg))
                })
                .max_by_key(|(depth, _)| *depth)
            {
                scope.add_file(pkg, file);
            }
        }
        scope
    }

    fn add_file(&mut self, pkg: &MetadataPackage, file: &Path) {
        self.packages.insert(OsString::from(&pkg.name));
        self.by_manifest
            .entry(pkg.manifest_path.clone())
            .or_default()
            .insert(file.to_owned());
        if let Some(dir) = pkg.manifest_path.parent() {
            self.pkg_dir_by_file.insert(file.to_owned(), dir.to_owned());
        }
    }

    fn needs_dev_targets(&self) -> bool {
        self.require_all || !self.exact_target_by_file.is_empty()
    }

    fn initial_check_args(
        &self,
        files: &[PathBuf],
        pkg_selection: &[OsString],
        editor_buffers: &BTreeMap<PathBuf, String>,
    ) -> (Vec<OsString>, bool) {
        if self.require_all {
            return (pkg_selection.to_vec(), true);
        }
        if self.packages.len() == 1
            && !files.is_empty()
            && files
                .iter()
                .all(|f| self.exact_target_by_file.contains_key(f))
        {
            let mut args = vec![
                OsString::from("-p"),
                self.packages.iter().next().unwrap().clone(),
            ];
            let mut seen = BTreeSet::new();
            for f in files {
                if let Some((_, flag, name)) = self.exact_target_by_file.get(f)
                    && seen.insert((*flag, name.clone()))
                {
                    args.push(OsString::from(*flag));
                    args.push(name.clone());
                }
            }
            return (args, false);
        }
        // A target named in Cargo.toml can be outside tests/, examples/
        // or benches/. Do not lose it in a mixed selection.
        let need_all = self.needs_dev_targets()
            || files.iter().any(|f| {
                if let Some(pkg_dir) = self.pkg_dir_by_file.get(f)
                    && let Ok(rel) = f.strip_prefix(pkg_dir)
                    && let Some(first) = rel.components().next()
                    && matches!(
                        first.as_os_str().to_str(),
                        Some("tests" | "examples" | "benches")
                    )
                {
                    return true;
                }
                file_has_inline_tests(f, editor_buffers)
            });
        (pkg_selection.to_vec(), need_all)
    }

    fn record_artifact(&mut self, artifact: &Value, workspace: &Path) {
        let Some(manifest) = artifact["manifest_path"].as_str().map(Path::new) else {
            return;
        };
        let Some(files) = self.by_manifest.get(manifest) else {
            return;
        };
        let root = artifact
            .pointer("/target/src_path")
            .and_then(Value::as_str)
            .map(Path::new);
        if let Some(root) = root {
            if files.contains(root) {
                self.covered.insert(root.to_owned());
            } else if let Ok(real) = canonical_member(root)
                && files.contains(&real)
            {
                self.covered.insert(real);
            }
        }
        if files.iter().all(|p| self.covered.contains(p)) {
            return;
        }
        let Some(outputs) = artifact["filenames"].as_array() else {
            return;
        };
        let mut needles = BTreeMap::new();
        for file in files {
            if self.covered.contains(file) {
                continue;
            }
            for path in [Some(file.as_path()), file.strip_prefix(workspace).ok()]
                .into_iter()
                .flatten()
            {
                let bytes = path.as_os_str().as_bytes();
                if !bytes.contains(&b' ') {
                    needles.insert(bytes.to_vec(), file);
                } else {
                    let mut escaped = Vec::with_capacity(bytes.len());
                    for &b in bytes {
                        if b == b' ' {
                            escaped.push(b'\\');
                        }
                        escaped.push(b);
                    }
                    needles.insert(escaped, file);
                }
            }
        }
        for output in outputs.iter().filter_map(Value::as_str).map(Path::new) {
            if output.extension() != Some(OsStr::new("rmeta")) {
                continue;
            }
            let Some(stem) = output.file_stem().and_then(OsStr::to_str) else {
                continue;
            };
            for name in [Some(stem), stem.strip_prefix("lib")].into_iter().flatten() {
                let Ok(dep) = File::open(output.with_file_name(name).with_extension("d")) else {
                    continue;
                };
                for line in BufReader::new(dep).split(b'\n').map_while(Result::ok) {
                    let Some(source) = line.strip_suffix(b":") else {
                        continue;
                    };
                    if let Some(file) = needles.get(source) {
                        self.covered.insert((*file).clone());
                    } else if !source.starts_with(b"# env-dep:")
                        && (source.starts_with(b"/proc/self/cwd/")
                            || source
                                .split(|&c| c == b'/')
                                .any(|part| matches!(part, b"." | b"..")))
                        && let Ok(resolved) = fs::canonicalize(depfile_path(source, workspace))
                        && files.contains(&resolved)
                    {
                        // A module loaded through #[path] can retain ../
                        // in the depfile. Resolve it on disk, since simply
                        // dropping the previous component can cross a link.
                        self.covered.insert(resolved);
                    }
                }
            }
        }
    }
}

struct CargoOnceResult {
    diags: Vec<DiagItem>,
    other_errors: Vec<DiagItem>,
    failed: bool,
    other_failed: bool,
    seen_events: BTreeSet<CargoTargetEvent>,
    error_events: BTreeSet<CargoTargetEvent>,
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_once(
    store: &Store,
    workspace_root: &Path,
    canon_cwd: &Path,
    want_clippy: bool,
    want_no_deps: bool,
    extra_args: &[OsString],
    selection: &[OsString],
    missing_plans: &[&str],
    all_targets: bool,
    manifest_path: Option<&Path>,
    filter_files: &[PathBuf],
    max_sev: u8,
    budget: &DiagBudget,
    mut scope: Option<&mut CargoCheckScope>,
    editor_overlay: Option<&EditorOverlay>,
) -> Result<CargoOnceResult> {
    let exe = crate::install_lock::executable().context("locating current jato binary")?;
    let run = |scratch: Option<&Path>| {
        budget.check_before_step()?;
        let mut cmd = Command::new(&exe);
        // Request extra observations only on the first pass. This is
        // private to the supervisor and never reaches Cargo or rustc.
        if !missing_plans.is_empty()
            && scratch.is_none()
            && editor_overlay.is_none()
            && let Ok(names) = serde_json::to_string(missing_plans)
            && names.len() <= PLAN_REQUEST_LIMIT
        {
            cmd.arg("__diag-learn").arg(names);
        }
        crate::why::pass_diagnostic(&mut cmd);
        if let Some(parent) = scratch {
            cmd.arg("__diag-retry").arg(parent);
        }
        cmd.arg(if want_clippy { "clippy" } else { "check" });
        if want_clippy && want_no_deps {
            cmd.arg("--no-deps");
        }
        cmd.args(selection);
        if let Some(mp) = manifest_path {
            cmd.arg("--manifest-path").arg(mp);
        }
        if all_targets {
            cmd.arg("--all-targets");
        }
        cmd.arg("--message-format=json");
        if !extra_args.is_empty() {
            cmd.arg("--").args(extra_args);
        }
        if let Some(ed) = editor_overlay {
            ed.apply_cargo(&mut cmd)?;
        }
        capture_command_with_budget(cmd, workspace_root, budget)
    };
    let cargo = if want_clippy { "clippy" } else { "check" };
    crate::why::event("diag", &format!("Cargo {cargo} all_targets={all_targets}"));
    let mut captured = run(None)?;
    if !crate::managed::active() && !captured.0.success() && incremental_ice(&captured.1, true) {
        crate::command::log(
            "diag",
            "Cargo reported an incremental compiler error, retrying with fresh state",
        );
        budget.incremental_retries.fetch_add(1, Ordering::Relaxed);
        // The deadline can kill the entire Cargo process group. Keep
        // ownership of the scratch tree in this surviving parent.
        let scratch = tempfile::tempdir()?;
        let retry = run(Some(scratch.path()))?;
        // Do not discard real compiler diagnostics if the supervisor could
        // not start the isolated retry.
        if retry.0.success()
            || retry.1.split(|&b| b == b'\n').rev().any(|line| {
                memchr::memmem::find(line, b"build-finished").is_some()
                    && serde_json::from_slice::<Value>(line)
                        .is_ok_and(|event| event["reason"] == "build-finished")
            })
        {
            captured = retry;
        }
    }
    let (status, stdout, stderr) = captured;

    let filter_set: HashSet<PathBuf> = filter_files
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let source_label = if want_clippy { "clippy" } else { "rustc" };

    let mut diags = Vec::new();
    let mut other_errors = Vec::new();
    let mut finished = false;
    let mut saw_filtered_error = false;
    let mut saw_other_error = false;
    let mut fresh_artifacts = Vec::new();
    let mut seen_events: BTreeSet<CargoTargetEvent> = BTreeSet::new();
    let mut error_events: BTreeSet<CargoTargetEvent> = BTreeSet::new();

    for line in stdout.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if val["reason"] == "build-finished" && val["success"] == true {
            finished = true;
        }
        if val["reason"] == "compiler-artifact" {
            let mut local_manifest = None;
            if !is_custom_build_target(&val) {
                let id = cargo_event_identity(&val);
                local_manifest = id
                    .manifest
                    .as_ref()
                    .and_then(|path| path.strip_prefix(workspace_root).ok().map(Path::to_owned));
                if id.manifest.is_some() || id.pkg_id.is_some() {
                    seen_events.insert(id);
                }
            }
            if let Some(scope) = scope.as_deref_mut() {
                scope.record_artifact(&val, workspace_root);
            }
            if editor_overlay.is_none()
                && let Some(manifest) = local_manifest
                && val["fresh"] == true
                && let Some(outputs) = val["filenames"].as_array()
            {
                for output in outputs.iter().filter_map(Value::as_str).map(Path::new) {
                    if matches!(
                        output.extension().and_then(OsStr::to_str),
                        Some("rmeta" | "rlib")
                    ) {
                        fresh_artifacts.push(FreshArtifact {
                            manifest: manifest.clone(),
                            path: output.to_path_buf(),
                        });
                    }
                }
            }
        }
        if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = val.get("message") else {
            continue;
        };
        if let Ok(raw) = serde_json::to_vec(msg) {
            let parsed = parse_rustc_json_diagnostics(
                &raw,
                workspace_root,
                canon_cwd,
                &filter_set,
                max_sev,
                source_label,
            );
            let is_error = parsed.saw_filtered_error || parsed.saw_other_error;
            if !is_custom_build_target(&val) || is_error {
                let id = cargo_event_identity(&val);
                if id.manifest.is_some() || id.pkg_id.is_some() {
                    seen_events.insert(id.clone());
                    if is_error {
                        error_events.insert(id);
                    }
                }
            }
            saw_filtered_error |= parsed.saw_filtered_error;
            saw_other_error |= parsed.saw_other_error;
            diags.extend(parsed.diags);
            other_errors.extend(parsed.other_errors);
        }
    }

    if status.success() && !finished {
        bail!(
            "Cargo exited without a successful build-finished message; compiler verification is incomplete."
        );
    }
    if !fresh_artifacts.is_empty()
        && editor_overlay.is_none()
        && let Some(config) = crate::overlay::check_config(canon_cwd, want_clippy)
        && let Some(effective_target) =
            diagnostic_target(workspace_root, canon_cwd, &config, manifest_path, budget)
    {
        refresh_fresh_plans(
            store,
            workspace_root,
            &effective_target,
            want_clippy,
            &fresh_artifacts,
        );
    }
    diags.sort();
    diags.dedup();
    other_errors.sort();
    other_errors.dedup();
    if !status.success() && !saw_filtered_error && !saw_other_error {
        let stderr_str = String::from_utf8_lossy(&stderr).trim().to_owned();
        let sub = if want_clippy { "clippy" } else { "check" };
        if stderr_str.is_empty() {
            bail!("`jato {sub}` failed with {status}");
        }
        bail!("`jato {sub}` failed: {stderr_str}");
    }
    Ok(CargoOnceResult {
        diags,
        other_errors,
        failed: !status.success(),
        other_failed: saw_other_error,
        seen_events,
        error_events,
    })
}

fn fallback_counter(reason: &str) -> &'static str {
    match reason {
        "no recorded CheckPlan" | "no plans matched" | "file outside workspace" => {
            "diag_fb_no_plan"
        }
        "missing CheckPlan for requested package" | "missing primary package Clippy plan" => {
            "diag_fb_missing_pkg"
        }
        "unmapped file or new target" => "diag_fb_unmapped",
        "missing test-harness CheckPlan" => "diag_fb_test_harness",
        "Cargo feature selection changed" | "Cargo must verify the target library profile" => {
            "diag_fb_selection"
        }
        "missing upstream workspace CheckPlan" => "diag_fb_upstream_plan",
        "proc-macro crate requires Cargo" => "diag_fb_proc_macro",
        "Clippy arguments require Cargo"
        | "extra compiler flags require Cargo"
        | "Cargo must resolve the configured package environment"
        | "could not verify build script compilation"
        | "structural guard file changed"
        | "Cargo build environment changed"
        | "compiler stamp changed"
        | "watched environment changed" => "diag_fb_guard",
        "missing dependency object in CAS" | "could not verify a generated file in OUT_DIR" => {
            "diag_fb_missing_cas"
        }
        "direct rustc reported missing extern/metadata"
        | "direct rustc reported colliding crate identities" => "diag_fb_rustc_extern",
        "direct rustc reported incremental/MIR cache mismatch" => "diag_fb_rustc_inc",
        "requested file not covered by CheckPlan depfile" => "diag_fb_uncovered",
        "could not verify Cargo targets"
        | "Cargo must resolve feature-gated or ambiguous targets"
        | "Cargo must resolve the target directory"
        | "workspace or target path needs escaping" => "diag_fb_targets",
        "missing build script package marker plan"
        | crate::overlay::OUT_DIR_UNAVAILABLE
        | "private OUT_DIR would hide an existing entry" => "diag_fb_build_script",
        "cycle in CheckPlan graph" | "conflicting workspace library plans" => "diag_fb_plan_graph",
        "direct rustc failed without diagnostic JSON" => "diag_fb_rustc_failed",
        // A new reason need not have launched a compiler.
        _ => "diag_fb_other",
    }
}

#[allow(clippy::too_many_arguments)]
fn run_cargo_diag(
    store: &mut Store,
    workspace_root: &Path,
    canon_cwd: &Path,
    files: DiagnosticFiles<'_>,
    explicit_packages: &[OsString],
    manifest_path: Option<&Path>,
    full_scope: bool,
    want_all_targets: bool,
    recovery: Option<&PlanRecovery>,
    want_clippy: bool,
    want_no_deps: bool,
    extra_args: &[OsString],
    max_sev: u8,
    budget: &DiagBudget,
    editor_buffers: &BTreeMap<PathBuf, String>,
    editor_overlay: Option<&EditorOverlay>,
) -> Result<DiagRunResult> {
    let target_files = files.present;
    let mut unverified_files = Vec::new();
    let mut checked_packages: Vec<String> = Vec::new();
    let mut unchecked_packages: Vec<String> = Vec::new();
    let mut targets_checked: Vec<String> = Vec::new();
    let mut targets_unchecked: Vec<String> = Vec::new();
    let mut targets_skipped: Vec<String> = Vec::new();
    // A stored workspace list is useful even on the first direct check
    // after a Cargo fallback. Revalidate the observation before using
    // it for file ownership, including after a failed direct attempt.
    let file_inventory = || {
        let config = crate::overlay::check_config(workspace_root, want_clippy);
        verified_inventory(
            store,
            workspace_root,
            manifest_path,
            want_clippy,
            config.as_ref(),
            budget,
            InventoryUse::Diagnostic,
        )
    };
    let (diags, failed, other_failed) = if full_scope
        || !explicit_packages.is_empty()
        || target_files.is_empty()
    {
        let mut selection = Vec::new();
        let mut requested_pkgs: BTreeSet<String> = BTreeSet::new();
        if explicit_packages.is_empty() {
            selection.push(OsString::from("--workspace"));
        } else {
            for pkg in explicit_packages {
                selection.extend([OsString::from("--package"), pkg.clone()]);
                let name = pkg.to_string_lossy().into_owned();
                requested_pkgs.insert(name.clone());
                checked_packages.push(name);
            }
        }
        // The package selection controls what Cargo checks. When a caller
        // also names files, check coverage against the artifacts Cargo
        // actually emits, just as for an implicit package selection.
        let inventory =
            if target_files.is_empty() && !(recovery.is_some() && explicit_packages.is_empty()) {
                None
            } else {
                file_inventory().ok()
            };
        let mut scope = inventory
            .as_ref()
            .map(|inv| CargoCheckScope::from_inventory(inv, target_files));
        let files_need_all = files_need_all_targets(workspace_root, target_files, editor_buffers);
        let use_all_targets = want_all_targets
            || files_need_all
            || scope
                .as_ref()
                .is_some_and(CargoCheckScope::needs_dev_targets);
        let missing = recovery.map_or_else(Vec::new, |recovery| {
            if explicit_packages.is_empty() {
                recovery.names(
                    inventory
                        .iter()
                        .flat_map(|inv| inv.packages.iter().map(|pkg| pkg.name.as_str())),
                )
            } else {
                recovery.names(requested_pkgs.iter().map(String::as_str))
            }
        });
        let mut res = run_cargo_once(
            store,
            workspace_root,
            canon_cwd,
            want_clippy,
            want_no_deps,
            extra_args,
            &selection,
            &missing,
            use_all_targets,
            manifest_path,
            target_files,
            max_sev,
            budget,
            scope.as_mut(),
            editor_overlay,
        )?;
        let ws_meta = match inventory {
            Some(inv) => inventory_metadata(inv),
            None => workspace_metadata(workspace_root, manifest_path, budget),
        }
        .unwrap_or_default();
        if requested_pkgs.is_empty() {
            requested_pkgs = ws_meta.all_pkgs.clone();
        }
        let mut seen_targets =
            resolve_cargo_event_targets(&res.seen_events, &ws_meta.manifest_to_pkg, true);
        let error_targets =
            resolve_cargo_event_targets(&res.error_events, &ws_meta.manifest_to_pkg, false);
        seen_targets.extend(error_targets);
        targets_checked = seen_targets.iter().cloned().collect();
        if !use_all_targets && target_files.is_empty() {
            let mut skipped_set = BTreeSet::new();
            for pkg in &requested_pkgs {
                if let Some(non_def) = ws_meta.pkg_non_default_targets.get(pkg) {
                    skipped_set.extend(non_def.iter().cloned());
                }
            }
            targets_skipped = skipped_set.into_iter().collect();
        }
        if res.failed {
            let seen_pkgs =
                resolve_cargo_event_packages(&res.seen_events, &ws_meta.manifest_to_pkg);
            let error_pkgs =
                resolve_cargo_event_packages(&res.error_events, &ws_meta.manifest_to_pkg);
            if !requested_pkgs.is_empty() {
                let mut checked_set: BTreeSet<String> = BTreeSet::new();
                let mut unchecked_set: BTreeSet<String> = BTreeSet::new();
                let mut unchecked_tset: BTreeSet<String> = BTreeSet::new();
                for pkg in &requested_pkgs {
                    if seen_pkgs.contains(pkg) {
                        checked_set.insert(pkg.clone());
                    } else {
                        unchecked_set.insert(pkg.clone());
                    }
                    if let Some(def) = ws_meta.pkg_default_targets.get(pkg) {
                        for t in def {
                            if !seen_targets.contains(t) {
                                unchecked_tset.insert(t.clone());
                                unchecked_set.insert(pkg.clone());
                            }
                        }
                    }
                    if use_all_targets
                        && let Some(non_def) = ws_meta.pkg_non_default_targets.get(pkg)
                    {
                        for t in non_def {
                            if !seen_targets.contains(t) {
                                unchecked_tset.insert(t.clone());
                                unchecked_set.insert(pkg.clone());
                            }
                        }
                    }
                }
                checked_set.extend(error_pkgs);
                checked_packages = checked_set.into_iter().collect();
                unchecked_packages = unchecked_set.into_iter().collect();
                targets_unchecked = unchecked_tset.into_iter().collect();
            }
        }
        if !target_files.is_empty() {
            let errors_here: HashSet<PathBuf> = res
                .diags
                .iter()
                .filter(|d| d.severity == "error")
                .map(|d| {
                    let p = canon_cwd.join(&d.file);
                    fs::canonicalize(&p).unwrap_or(p)
                })
                .collect();
            unverified_files = target_files
                .iter()
                .filter(|p| {
                    !errors_here.contains(*p)
                        && !scope.as_ref().is_some_and(|s| s.covered.contains(*p))
                })
                .map(|p| display_path(p, canon_cwd))
                .collect();
        }
        if res.failed
            && (files.check_owners
                || !unchecked_packages.is_empty()
                || !unverified_files.is_empty())
        {
            res.diags.extend(res.other_errors);
            res.diags.sort();
            res.diags.dedup();
        }
        (res.diags, res.failed, res.other_failed)
    } else {
        let mut scope = CargoCheckScope::from_inventory(&file_inventory()?, target_files);
        let requested_pkgs: BTreeSet<String> = scope
            .packages
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        checked_packages = requested_pkgs.iter().cloned().collect();
        if scope.packages.is_empty() {
            unverified_files = target_files
                .iter()
                .map(|p| display_path(p, canon_cwd))
                .collect();
            (Vec::new(), false, false)
        } else {
            let pkg_selection: Vec<OsString> = scope
                .packages
                .iter()
                .flat_map(|p| [OsString::from("-p"), p.clone()])
                .collect();
            let (first_sel, first_all) = if want_all_targets {
                (pkg_selection.clone(), true)
            } else {
                scope.initial_check_args(target_files, &pkg_selection, editor_buffers)
            };
            let missing = recovery.map_or_else(Vec::new, |recovery| {
                recovery.names(requested_pkgs.iter().map(String::as_str))
            });
            let first_res = run_cargo_once(
                store,
                workspace_root,
                canon_cwd,
                want_clippy,
                want_no_deps,
                extra_args,
                &first_sel,
                &missing,
                first_all,
                manifest_path,
                target_files,
                max_sev,
                budget,
                Some(&mut scope),
                editor_overlay,
            )?;
            let mut items = first_res.diags;
            let mut other_errors = first_res.other_errors;
            let mut failed = first_res.failed;
            let mut other = first_res.other_failed;
            let mut seen_events = first_res.seen_events;
            let mut error_events = first_res.error_events;
            if !first_all && !failed {
                let errors_so_far: HashSet<PathBuf> = items
                    .iter()
                    .filter(|d| d.severity == "error")
                    .map(|d| {
                        let p = canon_cwd.join(&d.file);
                        fs::canonicalize(&p).unwrap_or(p)
                    })
                    .collect();
                let uncovered = target_files
                    .iter()
                    .any(|p| !scope.covered.contains(p) && !errors_so_far.contains(p));
                if uncovered {
                    let more_res = run_cargo_once(
                        store,
                        workspace_root,
                        canon_cwd,
                        want_clippy,
                        want_no_deps,
                        extra_args,
                        &pkg_selection,
                        &missing,
                        true,
                        manifest_path,
                        target_files,
                        max_sev,
                        budget,
                        Some(&mut scope),
                        editor_overlay,
                    )?;
                    items.extend(more_res.diags);
                    items.sort();
                    items.dedup();
                    other_errors.extend(more_res.other_errors);
                    failed |= more_res.failed;
                    other |= more_res.other_failed;
                    seen_events.extend(more_res.seen_events);
                    error_events.extend(more_res.error_events);
                }
            }
            let mut seen_targets =
                resolve_cargo_event_targets(&seen_events, &scope.manifest_to_pkg, true);
            seen_targets.extend(resolve_cargo_event_targets(
                &error_events,
                &scope.manifest_to_pkg,
                false,
            ));
            targets_checked = seen_targets.into_iter().collect();
            let errors_here: HashSet<PathBuf> = items
                .iter()
                .filter(|d| d.severity == "error")
                .map(|d| {
                    let p = canon_cwd.join(&d.file);
                    fs::canonicalize(&p).unwrap_or(p)
                })
                .collect();
            unverified_files = target_files
                .iter()
                .filter(|p| !scope.covered.contains(*p) && !errors_here.contains(*p))
                .map(|p| display_path(p, canon_cwd))
                .collect();
            if failed {
                let seen_pkgs = resolve_cargo_event_packages(&seen_events, &scope.manifest_to_pkg);
                let error_pkgs =
                    resolve_cargo_event_packages(&error_events, &scope.manifest_to_pkg);
                let mut checked_set: BTreeSet<String> = BTreeSet::new();
                let mut unchecked_set: BTreeSet<String> = BTreeSet::new();
                for pkg in &requested_pkgs {
                    if seen_pkgs.contains(pkg) {
                        checked_set.insert(pkg.clone());
                    } else {
                        unchecked_set.insert(pkg.clone());
                    }
                }
                checked_set.extend(error_pkgs);
                checked_packages = checked_set.into_iter().collect();
                unchecked_packages = unchecked_set.into_iter().collect();
                if !unchecked_packages.is_empty() || !unverified_files.is_empty() {
                    items.extend(other_errors);
                    items.sort();
                    items.dedup();
                }
            }
            (items, failed, other)
        }
    };

    store.count("diag_cargo", 1);
    Ok(DiagRunResult {
        recorded_features: false,
        diags,
        failed,
        other_failed,
        packages: checked_packages,
        unchecked_packages,
        targets_checked,
        targets_unchecked,
        targets_skipped,
        unverified_files,
        source_tag: if want_clippy {
            "cargo-clippy"
        } else {
            "cargo-check"
        },
        mode_tag: if want_clippy { "clippy" } else { "check" },
        fallback: None,
    })
}

// ---- `jato diag` CLI entry point -------------------------------------------

pub fn cli_diag(args: &[OsString]) -> Result<i32> {
    let started = Instant::now();
    let mut workspace_all = false;
    let mut all_targets = false;
    let mut force_check = false;
    let mut no_fallback = false;
    let mut want_clippy = false;
    let mut want_no_deps = false;
    // A `--` with nothing behind it asks for Clippy's own levels.
    let mut own_lints: Option<Vec<OsString>> = None;
    let mut recorded_lints: Option<Vec<OsString>> = None;
    let mut packages: Vec<OsString> = Vec::new();
    let mut max_sev: u8 = 2; // error + warning
    let mut json_out = false;
    let mut timeout_secs: Option<u64> = None;
    let mut raw_manifest: Option<PathBuf> = None;
    let mut files_arg: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_str().context("non-UTF-8 argument")?;
        match s {
            "-h" | "--help" => {
                print!("{DIAG_HELP}");
                return Ok(0);
            }
            "--workspace" | "--all" => workspace_all = true,
            "--all-targets" => all_targets = true,
            "--check" | "--rustc" => force_check = true,
            "--no-fallback" => no_fallback = true,
            "--clippy" => want_clippy = true,
            "--no-deps" => want_no_deps = true,
            "--" => {
                own_lints = Some(args[i + 1..].to_vec());
                break;
            }
            "-p" | "--package" => packages.push(next_flag_value(args, &mut i, s)?.to_owned()),
            s if s.starts_with("--package=") => {
                packages.push(OsString::from(&s["--package=".len()..]))
            }
            "--errors-only" => max_sev = 1,
            "--json" => json_out = true,
            "--severity" => {
                let v = next_flag_value(args, &mut i, "--severity")?
                    .to_str()
                    .context("non-UTF-8 --severity")?;
                max_sev = severity_rank(v)?;
            }
            s if s.starts_with("--severity=") => {
                max_sev = severity_rank(&s["--severity=".len()..])?;
            }
            "--manifest-path" => {
                raw_manifest = Some(PathBuf::from(next_flag_value(
                    args,
                    &mut i,
                    "--manifest-path",
                )?));
            }
            s if s.starts_with("--manifest-path=") => {
                raw_manifest = Some(PathBuf::from(&s["--manifest-path=".len()..]));
            }
            "--timeout" => {
                let v = next_flag_value(args, &mut i, "--timeout")?
                    .to_str()
                    .context("non-UTF-8 --timeout")?;
                timeout_secs = Some(parse_timeout(v)?);
            }
            s if s.starts_with("--timeout=") => {
                timeout_secs = Some(parse_timeout(&s["--timeout=".len()..])?);
            }
            s if s.starts_with('-') => {
                bail!("unknown option `{s}` for `jato diag` (run `jato diag --help`)")
            }
            _ => files_arg.push(PathBuf::from(&args[i])),
        }
        i += 1;
    }

    if force_check && no_fallback {
        bail!("--no-fallback conflicts with --check and --rustc, which require Cargo");
    }
    if !packages.is_empty() && workspace_all {
        bail!("choose either --workspace or --package for diagnostics");
    }
    if own_lints.as_ref().is_some_and(|lints| !lints.is_empty()) && !want_clippy {
        bail!("trailing compiler arguments after `--` are only supported with `--clippy`");
    }
    if want_no_deps && !want_clippy {
        bail!("`--no-deps` is only supported with `--clippy`");
    }

    crate::why::begin("diag");
    let cwd = env::current_dir()?;
    let canon_cwd = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    want_clippy = want_clippy || crate::overlay::always_lints(&canon_cwd);
    let budget = DiagBudget::from_cli(started, timeout_secs, want_clippy);
    let manifest_path = raw_manifest
        .as_deref()
        .map(|mp| resolve_manifest_path(&cwd, mp))
        .transpose()?;
    let first_hint = manifest_path
        .as_deref()
        .or_else(|| files_arg.first().map(PathBuf::as_path));
    let workspace_root = resolve_workspace_root(first_hint)?;

    let incomplete = |mode: &str, target_files: &[PathBuf]| {
        let retries = budget.incremental_retries.load(Ordering::Relaxed);
        let mut payload = json!({
            "workspace": workspace_root,
            "mode": mode,
            "compiler_check": "incomplete",
            "files_checked": 0,
            "unverified_files": target_files.iter().map(|p| display_path(p, &canon_cwd)).collect::<Vec<_>>(),
            "diagnostics": [],
            "elapsed_ms": started.elapsed().as_millis() as u64,
        });
        if retries != 0 {
            payload["incremental_retries"] = json!(retries);
        }
        payload
    };
    let mut owner_paths = BTreeSet::new();
    let mut linked_sources = false;
    let mut target_files: Vec<PathBuf> = Vec::new();
    let discovery = (|| -> Result<()> {
        for f in &files_arg {
            budget.check_before_step()?;
            let abs = if f.is_absolute() {
                f.clone()
            } else {
                cwd.join(f)
            };
            if !abs.exists() {
                bail!("file not found: {}", f.display());
            }
            let (name, linked) = source_spelling(&abs);
            linked_sources |= linked;
            if name.is_dir() {
                let before = target_files.len();
                linked_sources |= collect_rs_files(&name, &mut target_files, &budget)?;
                if target_files.len() == before {
                    bail!("no Rust files found in {}", f.display());
                }
            } else {
                target_files.push(name);
            }
        }

        // Auto-select modified `.rs` files from git (or current crate when clean)
        // when no explicit FILE, -p, --workspace, or --check was given.
        if target_files.is_empty() && !workspace_all && packages.is_empty() && !force_check {
            let modified = git_modified_rs_files(&workspace_root, &budget);
            budget.check_before_step()?;
            if let Some(modified) = modified
                && !(modified.present.is_empty() && modified.owner_paths.is_empty())
            {
                target_files.extend(modified.present);
                owner_paths = modified.owner_paths;
            } else {
                let fallback_dir = manifest_path
                    .as_deref()
                    .and_then(Path::parent)
                    .unwrap_or(&canon_cwd);
                let crate_root = nearest_crate_root(fallback_dir);
                linked_sources |= collect_rs_files(&crate_root, &mut target_files, &budget)?;
            }
        }
        target_files.sort();
        target_files.dedup();
        budget.check_before_step()
    })();
    let print_error = |error: &anyhow::Error, fallback: Option<&DiagFallback>| -> Result<()> {
        if json_out {
            let mut payload = incomplete("diagnostic-error", &target_files);
            payload["error"] = json!(format!("{error:#}"));
            if let Some(fallback) = fallback {
                fallback.add_to(&mut payload);
            }
            println!("{}", serde_json::to_string_pretty(&payload)?);
        }
        Ok(())
    };
    if let Err(error) = &discovery {
        print_error(error, None)?;
    }
    discovery?;

    let cache = cache_dir()?;
    let mut store = Store::open_at(cache.clone())?;

    // Check any running `jato rust-analyzer` daemon for unsaved editor buffers
    // (~0.1 ms no-op when no daemon is running; never starts RA).
    let editor_buffers = if force_check {
        BTreeMap::new()
    } else {
        crate::ra::dirty_editor_buffers(&cache, &workspace_root)
    };
    let editor_overlay = EditorOverlay::prepare(&workspace_root, &editor_buffers)?;
    let used_editor_buffers: Vec<String> = editor_overlay
        .as_ref()
        .map(|ed| {
            ed.paths
                .iter()
                .map(|p| display_path(p, &canon_cwd))
                .collect()
        })
        .unwrap_or_default();

    // Snapshot disk stamps of selected files so concurrent edits mid-run are detected.
    let before_stamps: Vec<(PathBuf, Stamp)> = target_files
        .iter()
        .filter(|p| !editor_buffers.contains_key(*p))
        .filter_map(|p| fs::metadata(p).ok().map(|m| (p.clone(), Stamp::of(&m))))
        .collect();

    // What a deleted or moved file adds to the packages is nobody's request.
    let named = !packages.is_empty() || workspace_all;
    let mut pending_fallback = None;
    let run_res: Result<DirectOutcome> = (|| {
        budget.check_before_step()?;
        let files = DiagnosticFiles {
            present: &target_files,
            check_owners: !owner_paths.is_empty() || linked_sources,
            named,
        };
        if !owner_paths.is_empty() {
            // Ask Cargo about ownership, including the other modified
            // files. A missing module can belong to a test-only target.
            let config = crate::overlay::check_config(&workspace_root, want_clippy);
            let inventory = verified_inventory(
                &store,
                &workspace_root,
                manifest_path.as_deref(),
                want_clippy,
                config.as_ref(),
                &budget,
                InventoryUse::Diagnostic,
            )?;
            let changed: Vec<_> = owner_paths
                .into_iter()
                .chain(target_files.iter().cloned())
                .collect();
            let scope = CargoCheckScope::from_inventory(&inventory, &changed);
            if scope.pkg_dir_by_file.len() == changed.len() {
                packages.extend(scope.packages);
            } else {
                workspace_all = true;
            }
            all_targets = true;
            budget.check_before_step()?;
        }
        let fallback = if force_check {
            store.count("diag_fb_forced", 1);
            None
        } else {
            let mut check = |all_targets| {
                recorded_lints = None;
                try_direct_diag(
                    &mut store,
                    &workspace_root,
                    &canon_cwd,
                    manifest_path.as_deref(),
                    files,
                    &packages,
                    workspace_all,
                    all_targets,
                    want_clippy,
                    want_no_deps,
                    own_lints.as_deref(),
                    &mut recorded_lints,
                    max_sev,
                    &budget,
                    &editor_buffers,
                    editor_overlay.as_ref(),
                )
            };
            let mut result = check(all_targets)?;
            if let DirectOutcome::Fallback(fallback) = &result
                && fallback.widen
            {
                // Match Cargo's file coverage retry. A module can be
                // included behind cfg(test) in its parent without any
                // test attribute in the requested file itself.
                crate::command::log("diag", "checking other targets for uncovered files");
                result = check(true)?;
            }
            // Optional lookups may give up when their subprocess
            // times out. Never report that as a missing plan.
            budget.check_before_step()?;
            match result {
                complete @ DirectOutcome::Complete(_) => return Ok(complete),
                skipped @ DirectOutcome::Fallback(_) if no_fallback => return Ok(skipped),
                DirectOutcome::Fallback(fallback) => {
                    store.count(fallback_counter(fallback.reason), 1);
                    if let Some(reason) = fallback.upstream_reason
                        && let Some((_, key)) = crate::stamps::UPSTREAM_COUNTERS
                            .iter()
                            .find(|&&(label, _)| label == reason)
                    {
                        store.count(key, 1);
                    }
                    crate::command::log(
                        "diag",
                        format_args!("Cargo fallback: {}", fallback.summary()),
                    );
                    Some(fallback)
                }
            }
        };
        let decision = match &fallback {
            Some(f) => format!("Cargo fallback: {}", f.summary()),
            None => "Cargo requested by --check".to_owned(),
        };
        crate::why::diagnostic_decision(&format!(
            "{decision} before_cargo_ms={}",
            started.elapsed().as_millis()
        ));
        // Learning a missing plan does not change which targets were
        // requested. Use the same initial choice as a cold check and
        // widen it only if Cargo didn't cover the requested files.
        pending_fallback = fallback;
        let mut res = run_cargo_diag(
            &mut store,
            &workspace_root,
            &canon_cwd,
            files,
            &packages,
            manifest_path.as_deref(),
            force_check || workspace_all,
            all_targets,
            pending_fallback.as_ref().and_then(|f| f.recovery.as_ref()),
            want_clippy,
            want_no_deps,
            own_lints
                .as_deref()
                .or(recorded_lints.as_deref())
                .unwrap_or_default(),
            max_sev,
            &budget,
            &editor_buffers,
            editor_overlay.as_ref(),
        )?;
        res.fallback = pending_fallback.take();
        Ok(DirectOutcome::Complete(Box::new(res)))
    })();
    if budget.was_slow_reported() {
        store.count("diag_slow_goal", 1);
    }
    let retries = budget.incremental_retries.load(Ordering::Relaxed);
    if retries != 0 && !json_out {
        eprintln!("Jato retried with fresh incremental state after a compiler crash.");
    }
    if let Err(error) = &run_res {
        print_error(error, pending_fallback.as_ref())?;
    }
    let run = match run_res? {
        DirectOutcome::Complete(run) => run,
        DirectOutcome::Fallback(fallback) => {
            crate::why::event(
                "diag",
                &format!(
                    "incomplete: {} elapsed_ms={}",
                    fallback.summary(),
                    started.elapsed().as_millis()
                ),
            );
            if json_out {
                let mut payload = incomplete("direct-unavailable", &target_files);
                fallback.add_to(&mut payload);
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                let reason = fallback.reason;
                eprintln!(
                    "Diagnostics incomplete: {reason}. Cargo fallback disabled by --no-fallback."
                );
                if let Some(guard) = &fallback.guard {
                    eprintln!(
                        "Could not verify the recorded input at {} for package {} ({} {}).",
                        guard.path.display(),
                        guard.package,
                        guard.kind,
                        guard.crate_name
                    );
                }
                if let Some(path) = &fallback.missing_dependency {
                    if reason == "could not verify a generated file in OUT_DIR" {
                        eprintln!("Could not verify {}.", path.display());
                    } else {
                        eprintln!(
                            "Missing dependency in the target and cache: {}",
                            path.display()
                        );
                    }
                }
                if let Some(compiler) = &fallback.compiler {
                    eprintln!("{compiler}");
                }
                if let Some(name) = &fallback.upstream_crate {
                    eprintln!(
                        "No verified plan for upstream crate {name:?}. When Cargo may run, retry without --no-fallback."
                    );
                }
            }
            return Ok(2);
        }
    };

    // Confirm no selected saved file changed on disk mid-run, and no dirty
    // editor buffer changed mid-run.
    for (path, before) in &before_stamps {
        if !fs::metadata(path).is_ok_and(|m| Stamp::of(&m) == *before) {
            bail!(
                "{} changed on disk during diagnostics. Run `jato diag` again.",
                path.display()
            );
        }
    }
    if !editor_buffers.is_empty() {
        let after_editors = crate::ra::dirty_editor_buffers(&cache, &workspace_root);
        if after_editors != editor_buffers {
            bail!("an editor buffer changed during diagnostics. Run `jato diag` again.");
        }
    }

    let errors = run.diags.iter().filter(|d| d.severity == "error").count();
    let warnings = run.diags.iter().filter(|d| d.severity == "warning").count();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    crate::why::event(
        "diag",
        &format!(
            "mode={} elapsed_ms={elapsed_ms} errors={errors} warnings={warnings} incremental_retries={retries}",
            run.mode_tag
        ),
    );

    let (status, code) = if run.failed || errors > 0 {
        ("failed", 1)
    } else if !run.unverified_files.is_empty() {
        ("incomplete", 2)
    } else {
        ("passed", 0)
    };
    if json_out {
        let mut payload = json!({
            "workspace": workspace_root,
            "mode": run.mode_tag,
            "source": run.source_tag,
            "packages": run.packages,
            "unverified_files": run.unverified_files,
            "compiler_check": status,
            "files_checked": if (force_check || workspace_all) && target_files.is_empty() {
                Value::Null
            } else {
                json!(target_files.len().saturating_sub(run.unverified_files.len()))
            },
            "errors": errors,
            "warnings": warnings,
            "other_files_failed": run.other_failed,
            "elapsed_ms": elapsed_ms,
            "diagnostics": run.diags,
        });
        if !used_editor_buffers.is_empty() {
            payload["editor_buffers"] = json!(used_editor_buffers);
        }
        if !run.unchecked_packages.is_empty() {
            payload["unchecked_packages"] = json!(run.unchecked_packages);
        }
        if !run.targets_checked.is_empty() {
            payload["targets_checked"] = json!(run.targets_checked);
        }
        if !run.targets_unchecked.is_empty() {
            payload["targets_unchecked"] = json!(run.targets_unchecked);
        }
        if !run.targets_skipped.is_empty() {
            payload["targets_skipped"] = json!(run.targets_skipped);
        }
        if run.recorded_features {
            payload["features"] = json!("recorded");
        }
        if let Some(lints) = &recorded_lints {
            payload["recorded_lints"] = json!(
                lints
                    .iter()
                    .map(|lint| lint.to_string_lossy())
                    .collect::<Vec<_>>()
            );
        }
        if let Some(fallback) = &run.fallback {
            fallback.add_to(&mut payload);
        }
        if retries != 0 {
            payload["incremental_retries"] = json!(retries);
        }
        if budget.was_slow_reported() {
            payload["slow_goal_exceeded"] = json!(true);
        }
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        for file in &used_editor_buffers {
            eprintln!(
                "note: {file} has unsaved editor changes. Diagnostics for this file reflect the editor buffer."
            );
        }
        for d in &run.diags {
            let loc = if d.file.is_empty() {
                String::new()
            } else {
                format!("{}:{}:{}: ", d.file, d.line, d.col)
            };
            let code = d
                .code
                .as_deref()
                .map(|c| format!("[{c}]"))
                .unwrap_or_default();
            println!("{loc}{}{code}: {}", d.severity, d.message);
        }
        if errors > 0 || run.failed {
            if !run.unverified_files.is_empty() {
                eprintln!(
                    "note: {} other selected {} could not be verified because compilation failed",
                    run.unverified_files.len(),
                    if run.unverified_files.len() == 1 {
                        "file"
                    } else {
                        "files"
                    }
                );
            }
        } else {
            for file in &run.unverified_files {
                eprintln!(
                    "Diagnostics incomplete for {file}: rustc did not compile this file in any target."
                );
            }
        }
        if !run.unchecked_packages.is_empty() {
            println!(
                "note: stopped after an upstream crate failed; not checked: {}",
                run.unchecked_packages.join(", ")
            );
            if !run.targets_unchecked.is_empty() {
                println!(
                    "note: unchecked targets: {}",
                    summarize_target_list(&run.targets_unchecked)
                );
            }
        }
        if !run.targets_skipped.is_empty() {
            let checked = if run.targets_checked.is_empty() {
                "none".to_owned()
            } else {
                summarize_target_list(&run.targets_checked)
            };
            println!(
                "note: checked targets: {checked}; skipped (pass --all-targets to include): {}",
                summarize_target_list(&run.targets_skipped)
            );
        } else if (!packages.is_empty() || workspace_all) && !run.targets_checked.is_empty() {
            println!(
                "note: checked targets: {}",
                summarize_target_list(&run.targets_checked)
            );
        }
        if let Some(lints) = &recorded_lints
            && errors > 0
        {
            println!(
                "note: linted with `{}` as before; end the command with `--` for Clippy's own levels",
                lints
                    .iter()
                    .map(|lint| lint.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        if run.recorded_features && errors > 0 {
            println!(
                "note: checked with the features an earlier command compiled these files with; -p PACKAGE checks a package by itself"
            );
        }
        if run.failed && errors == 0 {
            println!("Workspace compiler check failed ({elapsed_ms} ms).");
        } else if !run.diags.is_empty() || run.unverified_files.is_empty() {
            let tool = if want_clippy { "clippy" } else { "rustc" };
            println!(
                "{tool}: {errors} {}, {warnings} {} ({elapsed_ms} ms)",
                if errors == 1 { "error" } else { "errors" },
                if warnings == 1 { "warning" } else { "warnings" }
            );
        }
        if run.other_failed && errors == 0 {
            eprintln!("note: workspace check failed due to compiler errors in other files");
        }
    }

    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_output_directories_keep_their_cargo_profile() {
        for (dir, expected) in [
            ("debug/examples", "debug"),
            (
                "x86_64-unknown-linux-gnu/release/examples",
                "x86_64-unknown-linux-gnu/release",
            ),
            ("debug/build/examples/ab12/out", "debug"),
            ("examples/deps", "examples"),
            ("examples/examples", "examples"),
        ] {
            assert_eq!(profile_dir_of(Path::new(dir)), Path::new(expected), "{dir}");
        }
    }

    #[test]
    fn dependency_reads_keep_companions_aliases_and_unobserved_externs() {
        let dep = |path: &str, byte| TargetDep {
            rel_path: path.into(),
            digest: [byte; 32],
            size: 1,
            mode: 0o644,
        };
        let ext = |path: &str, stem: &str| PlanExtern {
            target_rel: path.into(),
            stem: stem.into(),
            name: "foo".into(),
        };
        let deps = [
            dep("deps/libfoo.rmeta", 1),
            dep("deps/libfoo.rmeta", 2),
            dep("deps/libfoo.rlib", 3),
            dep("other/libfoo.a", 4),
            dep("deps/libbar.so", 5),
        ];
        let externs = [
            ext("deps/libfoo.rmeta", "libfoo"),
            ext("deps/libfoo.rmeta", "libfoo"),
            ext("deps/libbar.so", "alias"),
            ext("other/libfoo.rmeta", "libfoo"),
        ];
        let reads = dependency_reads(&externs, &deps);
        let values: Vec<_> = reads["libfoo"]
            .iter()
            .map(|r| (r.path, r.recorded.map(|d| d.digest[0])))
            .collect();
        assert_eq!(
            values,
            [
                (Path::new("deps/libfoo.rmeta"), Some(1)),
                (Path::new("deps/libfoo.rlib"), Some(3)),
                (Path::new("other/libfoo.a"), Some(4)),
                (Path::new("other/libfoo.rmeta"), None),
            ]
        );
        assert_eq!(reads["alias"][0].recorded.unwrap().digest, [5; 32]);
        assert_eq!(reads["libbar"][0].path, Path::new("deps/libbar.so"));
    }

    #[test]
    fn a_planning_fallback_is_not_a_compiler_failure() {
        for (message, name) in [
            ("could not verify Cargo targets", "targets"),
            ("Cargo feature selection changed", "selection"),
            (
                "Cargo must resolve the configured package environment",
                "guard",
            ),
            ("conflicting workspace library plans", "plan_graph"),
            (crate::overlay::OUT_DIR_UNAVAILABLE, "build_script"),
            (
                "direct rustc failed without diagnostic JSON",
                "rustc_failed",
            ),
            ("an unclassified fallback", "other"),
        ] {
            let counter = fallback_counter(message);
            assert_eq!(counter, format!("diag_fb_{name}"));
            assert!(crate::stamps::counter_slot(counter).is_some());
        }
    }

    #[test]
    fn depfile_guards_keep_the_route_inside_the_workspace() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let work = tmp.path().canonicalize()?.join("root");
        fs::create_dir_all(work.join("src/bin/sub"))?;
        fs::write(work.join("src/common.rs"), "")?;
        let depfile = work.join("unit.d");
        let guards = |text: &str| -> Result<_> {
            fs::write(&depfile, text)?;
            let deps = parse_depfile_sources(&depfile, &work)?;
            let mut observed = CompilerInputs::default();
            Ok(observed.guard_sources(&deps, &work).map(|_| observed.files))
        };
        let files = guards("src/bin/../common.rs:\nsrc/bin/sub/../../common.rs:\n")?.unwrap();
        assert_eq!(files.len(), 4);
        assert!(files.iter().any(|f| f.rel_path == Path::new("src/bin/sub")));
        assert!(guards("../root/src/common.rs:\n")?.is_none());
        assert!(guards("src/missing/../common.rs:\n")?.is_none());
        let too_many = "src/bin/../common.rs:\n".repeat(MAX_SOURCE_ROUTES + 1);
        assert!(guards(&too_many)?.is_none());
        let deps = parse_depfile_sources(&depfile, &work)?;
        assert!(deps.routes.is_empty());
        assert!(deps.files.contains(&work.join("src/common.rs")));
        std::os::unix::fs::symlink("bin", work.join("src/link"))?;
        assert!(guards("src/link/../common.rs:\n")?.is_none());
        Ok(())
    }

    #[test]
    fn metadata_hits_refresh_the_pair_without_invalidating_the_content_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = Store::open_at(root.join("store")).unwrap();
        let shared = root.join("shared");
        let fp = [42; 32];
        let hex = blake3::Hash::from(fp).to_hex();
        let file = shared.join(&hex[..2]).join(format!("{hex}.rmeta"));
        let sidecar = file.with_extension("meta");
        let dest = root.join("restored/lib.rmeta");
        let digest = *blake3::hash(b"first").as_bytes();
        let meta = DiagRmetaMeta {
            quiet: true,
            observed: CompilerInputs::default(),
            version: DIAG_RESULT_EPOCH,
            fingerprint: fp,
            location: None,
            rmeta_digest: digest,
            rmeta_size: 5,
            extra_sources: Vec::new(),
        };
        write_atomic_bytes(&file, b"first").unwrap();
        write_atomic_bytes(
            &sidecar,
            &DirectRecord::Metadata.encode(&meta, &[]).unwrap(),
        )
        .unwrap();
        let age = Duration::from_secs(3600);
        let past = SystemTime::now() - age * 2;
        for path in [&sidecar, &file] {
            File::open(path).unwrap().set_modified(past).unwrap();
        }
        crate::stamps::wait_for_stable_stamp(&file);
        let saved = Stamp::of(&fs::metadata(&file).unwrap());
        let hit = || {
            try_reuse_cached_rmeta(
                true,
                &sidecar,
                &file,
                fp,
                (root, root),
                &store,
                &BTreeMap::new(),
                &FingerprintedSources::default(),
            )
        };
        for _ in 0..2 {
            let cached = hit().unwrap();
            assert_eq!(cached.digest, digest);
            assert_eq!(cached.stage(&store, &dest), Some(digest));
            assert_eq!(fs::read(&dest).unwrap(), b"first");
            assert_eq!(Stamp::of(&fs::metadata(&file).unwrap()), saved);
            assert_eq!(store.stamps().get(&saved), Some(digest));
        }
        // Both shared and local pruning use the newer member of the pair.
        prune_diag_shared(&shared, SystemTime::now(), age);
        assert!(file.is_file() && sidecar.is_file());

        // A same-size replacement with the old mtime must fail verification
        // without publishing the bad bytes over the previous destination.
        let checked = hit().unwrap();
        write_atomic_bytes(&file, b"other").unwrap();
        File::open(&file).unwrap().set_modified(past).unwrap();
        assert!(checked.stage(&store, &dest).is_none());
        assert!(hit().is_none());
        assert_eq!(fs::read(&dest).unwrap(), b"first");
        File::open(&sidecar).unwrap().set_modified(past).unwrap();
        prune_diag_shared(&shared, SystemTime::now(), age);
        assert!(!file.exists() && !sidecar.exists());
    }

    #[test]
    fn metadata_rescue_preserves_order_and_accounts_for_all_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_at(tmp.path().join("cache")).unwrap();
        let target = tmp.path().join("target");
        fs::create_dir(&target).unwrap();
        let mut metadata = LiveMetadata::default();
        for name in ["b.rmeta", "c.rmeta", "a.rmeta"] {
            fs::write(target.join(name), name).unwrap();
        }
        let digest = |name: &str| digest_file_fast(&target.join(name), store.stamps()).unwrap();
        let mut check =
            |name: &str, expected| metadata.matches(name.into(), expected, &target, store.stamps());
        assert!(!check("missing.rmeta", None));
        assert!(!check("b.rmeta", None));
        assert!(!check("c.rmeta", Some([0; 32])));
        assert!(!check("a.rmeta", Some([0; 32])));
        assert!(!check("b.rmeta", Some([0; 32])));
        assert!(check("c.rmeta", Some(digest("c.rmeta"))));
        assert!(!check("c.rmeta", None));
        assert_eq!(
            metadata.take_unmatched(),
            vec![
                ("b.rmeta".into(), digest("b.rmeta")),
                ("a.rmeta".into(), digest("a.rmeta"))
            ]
        );
        assert!(metadata.take_unmatched().is_empty());
    }

    #[test]
    fn repository_lookup_counts_exact_duplicates_without_copying_them() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_at(tmp.path().join("cache")).unwrap();
        let prefix = plan_repo_mode_prefix_v2(tmp.path(), false);
        let key = |end: u8| [prefix.as_slice(), &[end]].concat();
        let blob = vec![42; 64 << 10];
        let mut other = blob.clone();
        *other.last_mut().unwrap() ^= 1;
        store.put_check_plans(&[(&key(1), &blob), (&key(2), &other)]);
        let mut lookup = PlanLookup::default();
        let all = lookup.entries(&store, &prefix, &HashSet::new());
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(Option::is_some));
        let local = HashSet::from([blake3::hash(&blob)]);
        let unseen = lookup.entries(&store, &prefix, &local);
        assert_eq!(unseen, vec![None, Some((key(2), other))]);
        assert_eq!(lookup.read_errors, 0);
    }

    #[test]
    fn only_competing_plans_probe_target_files_and_keep_the_first_tie() {
        let mut calls = [0; 7];
        let targets = [1, 2, 3, 2, 1, 2, 4];
        let ranks = [5, 2, 8, 4, 5, 3, 7];
        let chosen = primary_targets(targets.into_iter().map(|id| [id; 16]), |i| {
            calls[i] += 1;
            ranks[i]
        });
        assert_eq!(chosen, [0, 2, 3, 6]);
        assert_eq!(calls, [1, 1, 0, 1, 1, 1, 0]);
    }

    #[test]
    fn plans_decoded_ahead_preserve_order_budget_and_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let now = now_secs();
        let entries: Vec<_> = (0..200u8)
            .map(|i| {
                if i % 37 == 0 {
                    return None;
                }
                let mut item = example_plan(ws);
                item.selection = [i; 32];
                item.recorded_at_secs = if i % 29 == 0 { 1 } else { now };
                let mut key = plan_ws_key_v2(ws, false, &item.plan_key_hash());
                if i % 23 == 0 {
                    key[0] = 0xff;
                }
                Some((key.to_vec(), item.encode().unwrap()))
            })
            .collect();
        let mut serial = PlanLookup::default();
        let mut left = 16 << 20;
        let in_turn: Vec<_> = entries
            .iter()
            .flatten()
            .filter_map(|(key, blob)| {
                let plan = serial.decode(blob, key, ws, now, PlanInterest::All, &mut left)?;
                Some((plan.selection[0], left))
            })
            .collect();
        assert!(in_turn.len() > 160 && serial.rejected > 0 && serial.expired > 0);
        let decoded = (16 << 20) - left;
        // With room for all of them, for the first half, and for none.
        for budget in [16 << 20, decoded / 2, 0] {
            let mut lookup = PlanLookup::default();
            let mut remaining = budget;
            let mut seen = Vec::new();
            lookup.visit(
                entries.clone(),
                ws,
                now,
                PlanInterest::All,
                &mut remaining,
                |_, plan, blob, left| {
                    let row = entries[usize::from(plan.selection[0])].as_ref();
                    assert_eq!(row.unwrap().1, blob);
                    seen.push((plan.selection[0], left));
                },
            );
            let expected: Vec<_> = in_turn
                .iter()
                .map(|&(at, left)| (at, budget.saturating_sub((16 << 20) - left)))
                .collect();
            assert_eq!(seen, expected);
            assert_eq!(
                (lookup.rejected, lookup.expired, remaining),
                (
                    serial.rejected,
                    serial.expired,
                    budget.saturating_sub(decoded)
                )
            );
        }
    }

    fn example_plan(ws: &Path) -> CheckPlan {
        CheckPlan {
            version: CHECK_PLAN_VERSION,
            cargo_env: cargo_build_env(),
            by_finds: false,
            selection: [0; 32],
            recorded_at_secs: now_secs(),
            is_clippy: false,
            package_name: "demo".into(),
            package_manifest: PathBuf::from("Cargo.toml"),
            crate_name: "demo".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("src/lib.rs"),
            extra_filename: "-abc123".into(),
            produced_rmeta_name: "libdemo-abc123.rmeta".into(),
            produced_stem: "libdemo-abc123".into(),
            produced_rmeta_digest: None,
            produced_rlib_digest: None,
            profile_deps_rel: PathBuf::from("debug/deps"),
            program: PathBuf::from("/usr/bin/rustc"),
            rustc_stamp: [1; 32],
            args: vec![b"--crate-name".to_vec(), b"demo".to_vec()],
            cwd: PathBuf::new(),
            env: vec![(b"CARGO_PKG_NAME".to_vec(), b"demo".to_vec())],
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: vec![SourceEntry {
                rel_path: PathBuf::from("src/lib.rs"),
                digest: [7u8; 32],
            }],
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: ws.join("target"),
            state_recipe: None,
            is_metadata_only: true,
            captured_inc_mark: Some(*b"12345678"),
            pinned: false,
            marker: Default::default(),
        }
    }

    #[test]
    fn direct_plans_notice_a_compiler_replaced_in_place() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let compiler = tmp.path().join("rustc");
        let install = |text: &str| {
            fs::write(&compiler, text).unwrap();
            let file = File::open(&compiler).unwrap();
            file.set_modified(UNIX_EPOCH).unwrap();
            let meta = file.metadata().unwrap();
            (meta.ino(), meta.len(), meta.modified().unwrap())
        };
        let stamps = crate::stamps::StampCache::open(tmp.path()).unwrap();
        crate::stamps::COARSE_TEST.set(true);
        let before = install("first");
        let first = program_stamp(&compiler, &stamps).unwrap();
        crate::stamps::wait_for_stable_stamp(&compiler);
        assert_eq!(program_stamp(&compiler, &stamps), Some(first));
        assert_eq!(install("other"), before);
        let other = program_stamp(&compiler, &stamps).unwrap();
        assert_ne!(first, other);
        assert_eq!(install("third"), before);
        let third = program_stamp(&compiler, &stamps).unwrap();
        assert_ne!(other, third);
        fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
        assert_ne!(program_stamp(&compiler, &stamps), Some(third));
        crate::stamps::COARSE_TEST.set(false);
    }

    #[test]
    fn earlier_plans_are_not_migrated_into_a_new_observation_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let work = tmp.path().join("work");
        let git = work.join(".git");
        let plan = example_plan(&work);
        let payload = plan.encode().unwrap();
        let id = plan.plan_key_hash();
        let mut old = Vec::new();
        for (root, context, scope) in [
            (&work, "jato check_plan ws v1", SCOPE_WORKSPACE),
            (&git, "jato check_plan repo v1", SCOPE_REPO),
        ] {
            let mut key = plan_db_key(scope, root, &id);
            key[1..33].copy_from_slice(&blake3::derive_key(context, root.as_os_str().as_bytes()));
            store.put_check_plans(&[(&key, &payload)]);
            old.push(key);
        }
        ensure_plans_migrated(&store, &work, Some(&git));
        assert!(!store.has_check_plan_prefix(&plan_ws_prefix_v2(&work, false)));
        assert!(!store.has_check_plan_prefix(&plan_repo_mode_prefix_v2(&git, false)));
        for key in old {
            assert_eq!(store.get_check_plan(&key).as_ref(), Some(&payload));
        }
    }

    #[test]
    fn saved_state_is_known_by_the_options_that_reach_the_compiler() {
        let ws = Path::new("/ws");
        let hash = |change: &dyn Fn(&mut CheckPlan)| {
            let mut plan = example_plan(ws);
            change(&mut plan);
            diag_inc_opts_hash(&plan, &[])
        };
        let set = |name: &str, value: &str| {
            let (name, value) = (name.as_bytes().to_vec(), value.as_bytes().to_vec());
            move |plan: &mut CheckPlan| plan.env.push((name.clone(), value.clone()))
        };
        let plain = hash(&|_| ());
        // What a build script says to the source, how the compiler was
        // started and whether Cargo calls the package primary.
        for (name, value) in [
            ("RULES", "4f1c"),
            ("PATH", "/bin"),
            ("RUST_RECURSION_COUNT", "2"),
            ("RUSTUP_TOOLCHAIN_SOURCE", "env"),
            ("CARGO_PRIMARY_PACKAGE", "1"),
        ] {
            assert_eq!(hash(&set(name, value)), plain, "{name}");
        }
        for (name, value) in [
            ("RUSTC_BOOTSTRAP", "1"),
            ("OUT_DIR", "/ws/target/out"),
            ("CLIPPY_CONF_DIR", "/ws"),
        ] {
            assert_ne!(hash(&set(name, value)), plain, "{name}");
        }
        assert_ne!(hash(&|plan| plan.args.push(b"--cfg=other".to_vec())), plain);
        // A clippy-driver goes by its lints and by whether it lints at all.
        let lints = |flags: &'static str, primary: bool| {
            hash(&|plan| {
                plan.is_clippy = true;
                set("CLIPPY_ARGS", flags)(plan);
                if primary {
                    set("CARGO_PRIMARY_PACKAGE", "1")(plan);
                }
            })
        };
        let deny = "-D__CLIPPY_HACKERY__warnings__CLIPPY_HACKERY__";
        let own = "--no-deps__CLIPPY_HACKERY__-D__CLIPPY_HACKERY__warnings__CLIPPY_HACKERY__";
        assert_eq!(lints(deny, true), lints(deny, false));
        assert_eq!(lints(deny, true), lints(own, true));
        assert_ne!(lints(own, true), lints(own, false));
        assert_ne!(lints(deny, true), lints("", true));
        assert_ne!(lints("", true), plain);
        // Options that aren’t lints count as they are written, and then
        // so does the marker.
        let other = "--cfg__CLIPPY_HACKERY__a__CLIPPY_HACKERY__";
        assert_ne!(lints(other, true), lints(other, false));
        assert_ne!(lints(other, true), lints("", true));
    }

    #[test]
    fn a_note_of_sources_says_how_many_are_others_now() {
        let of = |files: &[(&str, u8)]| {
            let files: Vec<_> = files
                .iter()
                .map(|(p, d)| (Path::new(p), [*d; 32]))
                .collect();
            SeenSources::of(files.iter().map(|(p, d)| (*p, d)))
        };
        let dir = tempfile::tempdir().unwrap();
        assert!(SeenSources::read(dir.path()).is_none());
        let made_of = of(&[("src/lib.rs", 1), ("src/a.rs", 2), ("src/gone.rs", 3)]);
        made_of.write(dir.path());
        let read = SeenSources::read(dir.path()).unwrap();
        assert_eq!(read.0, made_of.0);
        assert_eq!(read.apart(&made_of), 0);
        let now = of(&[("src/lib.rs", 1), ("src/a.rs", 9), ("src/new.rs", 3)]);
        assert_eq!(read.apart(&now), 2);
        // A shorter note leaves nothing of the longer one.
        now.write(dir.path());
        assert_eq!(SeenSources::read(dir.path()).unwrap().0, now.0);
        of(&[("src/lib.rs", 1)]).write(dir.path());
        assert_eq!(SeenSources::read(dir.path()).unwrap().0.len(), 1);
        // One that was cut short says nothing.
        let path = dir.path().join(DIAG_INC_SEEN_FILE);
        fs::write(&path, &fs::read(&path).unwrap()[..9]).unwrap();
        assert!(SeenSources::read(dir.path()).is_none());
        fs::write(&path, b"").unwrap();
        assert!(SeenSources::read(dir.path()).is_none());
    }

    #[test]
    fn identical_workspace_plans_need_no_copy_but_must_qualify_against_competitors() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let git = ws.join(".git");
        let store = Store::open_at(ws.join("cache")).unwrap();
        let mut local = example_plan(ws);
        let first = [1; 32];
        local.produced_rmeta_digest = Some(first);
        let mut other = local.clone();
        other.profile_deps_rel = "release/deps".into();
        other.is_metadata_only = false;
        let second = [2; 32];
        other.produced_rmeta_digest = Some(second);
        let key = plan_ws_key_v2(ws, false, &local.plan_key_hash());
        assert_eq!(local.plan_key_hash(), other.plan_key_hash());
        assert!(local.plan_rank() > other.plan_rank());
        let a = local.encode().unwrap();
        let b = other.encode().unwrap();
        store.put_check_plans(&[
            (&local.artifact_key(&git, &first), &a),
            (&other.artifact_key(&git, &second), &b),
            (&key, &a),
        ]);
        let debug = local.artifact_path();
        let release = other.artifact_path();
        let x = (&debug, &first);
        let y = (&release, &second);
        let now = now_secs();
        let location = PlanLocation::new(ws, None);
        let same = restored_plans_to_adopt(&store, ws, &git, location, now, [x], |_| {
            panic!("the local copy is already identical")
        });
        assert!(same.is_empty());
        for pair in [[x, y], [y, x]] {
            let best = restored_plans_to_adopt(&store, ws, &git, location, now, pair, |_| true);
            assert!(best.is_empty(), "the valid local plan wins");
            let fallback = restored_plans_to_adopt(&store, ws, &git, location, now, pair, |p| {
                p.produced_rmeta_digest == Some(second)
            });
            assert_eq!(fallback.len(), 1);
            assert_eq!(fallback[0].0, key);
            assert_eq!(fallback[0].1.artifact_path(), release);
        }
        // An entry that shares the slot but differs even in its recorded
        // time must still go through the complete adoption checks.
        local.recorded_at_secs -= 1;
        store.put_check_plans(&[(&key, &local.encode().unwrap())]);
        assert!(
            restored_plans_to_adopt(&store, ws, &git, location, now, [x], |_| false).is_empty()
        );
        assert_eq!(
            restored_plans_to_adopt(&store, ws, &git, location, now, [x], |_| true).len(),
            1
        );
    }

    #[test]
    fn batched_fingerprints_keep_the_original_byte_order_and_skip_link_stamps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        for name in ["normal", "edited", "unlinked"] {
            fs::write(root.join(name), name).unwrap();
        }
        std::os::unix::fs::symlink("normal", root.join("through-link")).unwrap();
        crate::stamps::wait_for_stable_stamp(&root.join("normal"));
        let editor = BTreeMap::from([(root.join("edited"), "buffer".to_owned())]);
        let mut sources = Vec::new();
        let mut expected = blake3::Hasher::new();
        let count = PLAN_BATCH + 7;
        expected.update(&(count as u64).to_le_bytes());
        for i in 0..count {
            let (name, value) = [
                ("normal", "normal"),
                ("through-link", "normal"),
                ("edited", "buffer"),
                ("unlinked", "unlinked"),
            ][i % 4];
            sources.push(SourceEntry {
                rel_path: name.into(),
                digest: [0; 32],
            });
            expected.update(&(name.len() as u64).to_le_bytes());
            expected.update(name.as_bytes());
            expected.update(blake3::hash(value.as_bytes()).as_bytes());
        }
        let mut info = FingerprintedSources::default();
        let mut hash = blake3::Hasher::new();
        info.feed(&mut hash, &sources, root, stamps, &editor)
            .unwrap();
        assert_eq!(hash.finalize(), expected.finalize());
        assert_eq!(
            info.digest(Path::new("normal")),
            Some(*blake3::hash(b"normal").as_bytes())
        );
        assert_eq!(info.digest(Path::new("through-link")), None);
        assert_eq!(info.digest(Path::new("edited")), None);
        fs::remove_file(root.join("unlinked")).unwrap();
        assert!(
            FingerprintedSources::default()
                .feed(&mut hash, &sources, root, stamps, &editor)
                .is_none()
        );
    }

    #[test]
    fn fingerprinted_sources_preserve_observed_attributes_and_exact_names() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        let editor = BTreeMap::new();
        let rel = Path::new("lib.rs");
        let path = root.join(rel);
        fs::write(&path, "source").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let digest = *blake3::hash(b"source").as_bytes();
        let guard = |check| {
            let mut g = GuardFile::observation(rel, check, None, None);
            g.digest = g.current(&path, stamps).unwrap();
            g
        };
        let file = guard(GuardCheck::ObservedFile);
        let attrs = guard(GuardCheck::Attributes);
        let inspect = || {
            let mut sources = FingerprintedSources::default();
            assert_eq!(sources.inspect(root, rel, stamps, &editor), Some(digest));
            sources
        };
        let sources = inspect();
        for g in [&file, &attrs] {
            assert_eq!(sources.matches_guard(g), Some(true));
            let mut other = g.clone();
            other.rel_path = "./lib.rs".into();
            assert_eq!(sources.matches_guard(&other), None);
        }
        assert_eq!(sources.matches_guard(&guard(GuardCheck::Contents)), None);
        let checks = CompilerInputs {
            files: vec![file.clone(), attrs.clone()],
            ..Default::default()
        };
        assert!(checks.holds_with_sources(root, &target, stamps, None, &sources));
        let target_checks = CompilerInputs {
            target: vec![file.clone()],
            ..Default::default()
        };
        assert!(!target_checks.holds_with_sources(root, &target, stamps, None, &sources));
        let buffers = BTreeMap::from([(path.clone(), String::from("edit"))]);
        let mut edited = FingerprintedSources::default();
        assert_eq!(
            edited.inspect(root, rel, stamps, &buffers),
            Some(*blake3::hash(b"edit").as_bytes())
        );
        assert_eq!(edited.matches_guard(&file), None);
        assert!(!checks.holds_with_sources(root, &target, stamps, Some(&buffers), &edited));

        fs::hard_link(&path, root.join("alias")).unwrap();
        assert_eq!(inspect().matches_guard(&file), Some(false));
        fs::remove_file(root.join("alias")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(inspect().matches_guard(&attrs), Some(false));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::rename(&path, root.join("other")).unwrap();
        symlink("other", &path).unwrap();
        let linked = inspect();
        assert_eq!(linked.matches_guard(&file), None);
        assert!(!checks.holds_with_sources(root, &target, stamps, None, &linked));
    }

    #[test]
    fn a_focused_lookup_includes_all_possible_upstream_variants() {
        let new = |pkg: &str| {
            let mut plan = example_plan(Path::new("root"));
            plan.package_name = pkg.into();
            plan.produced_stem = format!("lib{pkg}-0123456789abcdef");
            plan
        };
        let mut app = new("app");
        let middle = new("middle");
        let mut other_middle = middle.clone();
        let leaf = new("leaf");
        app.externs.push(PlanExtern {
            name: "alias".into(),
            stem: middle.produced_stem.clone(),
            target_rel: format!("deps/{}.rmeta", middle.produced_stem).into(),
        });
        other_middle.target_deps.push(TargetDep {
            rel_path: format!("deps/{}.rlib", leaf.produced_stem).into(),
            digest: [2; 32],
            size: 0,
            mode: 0o644,
        });
        let plans = [
            (new("unrelated"), false, true),
            (leaf, true, false),
            (middle, false, true),
            (app, false, true),
            (other_middle, true, false),
        ];
        let mut selection = Selection::default();
        selection.packages.insert("app".into());
        assert_eq!(
            relevant_plans(&plans, Some(&selection)),
            [false, true, true, true, true]
        );
        selection.all = true;
        assert_eq!(relevant_plans(&plans, Some(&selection)), [true; 5]);
        assert_eq!(relevant_plans(&plans, None), [true; 5]);
    }

    #[test]
    fn direct_metadata_and_escaped_diagnostics_follow_the_original_target() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let cache = tmp.path().join("overlay/cache");
        let shared = tmp.path().join("shared");
        let store = Store::at(tmp.path().join("store")).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let plan = example_plan(&work);
        let target = tmp.path().join("t\"arget");
        let other = tmp.path().join("other");
        let rmeta = tmp.path().join("compiled.rmeta");
        fs::write(&rmeta, target.as_os_str().as_bytes()).unwrap();
        let fp = [9; 32];
        let meta = cache.join(format!("{}.meta", plan.produced_stem));
        let src = cache.join(format!("{}.rmeta", plan.produced_stem));
        let dst = tmp.path().join("copy.rmeta");
        let deps = Depfile::default();
        let recorded = save_cached_rmeta(
            &plan,
            true,
            fp,
            &rmeta,
            &deps,
            &cache,
            &shared,
            &work,
            &target,
            Some(&[]),
            Some(&CompilerInputs::default()),
            store.stamps(),
            true,
        )
        .unwrap();
        let restore = |dir: &Path| {
            try_reuse_cached_rmeta(
                false,
                &meta,
                &src,
                fp,
                (&work, dir),
                &store,
                &BTreeMap::new(),
                &FingerprintedSources::default(),
            )?
            .stage(&store, &dst)
        };
        assert_eq!(restore(&target), Some(recorded));
        fs::remove_file(&dst).unwrap();
        assert_eq!(restore(&other), None);
        assert!(!dst.exists());

        let stderr = serde_json::to_vec(&serde_json::json!({
            "message": format!("warning for {}",target.display()),
            "level":"warning","spans":[],"children":[],
        }))
        .unwrap();
        let sources = vec![(PathBuf::from("lib.rs"), *blake3::hash(b"").as_bytes())];
        fs::write(work.join("lib.rs"), b"").unwrap();
        save_cached_verdict(
            &plan,
            fp,
            true,
            &stderr,
            &deps,
            &cache,
            &shared,
            &work,
            &target,
            sources,
            CompilerInputs::default(),
            true,
        );
        let v = cache.join(format!("{}.verdict", plan.produced_stem));
        let lookup = |dir: &Path| {
            try_reuse_cached_verdict(
                &v,
                fp,
                &work,
                dir,
                &work,
                &HashSet::new(),
                0,
                "test",
                store.stamps(),
                &BTreeMap::new(),
                &FingerprintedSources::default(),
            )
        };
        assert!(lookup(&target).is_some());
        assert!(lookup(&other).is_none());
        assert!(!shared.exists());
    }

    #[test]
    fn linked_profiles_exclude_every_host_path_on_the_observed_lock() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path();
        let lock = r#"version = 4
[[package]]
name = "outside"
dependencies = ["bridge 0.1.0"]
[[package]]
name = "bridge"
version = "0.1.0"
[[package]]
name = "bridge"
version = "0.2.0"
dependencies = ["inner"]
[[package]]
name = "inner"
[[package]]
name = "unrelated"
"#;
        std::fs::write(work.join("Cargo.lock"), lock).unwrap();
        let guards = [GuardFile {
            check: GuardCheck::Contents,
            rel_path: "Cargo.lock".into(),
            digest: Some(*blake3::hash(lock.as_bytes()).as_bytes()),
        }];
        let targets = || LinkedTargets {
            complete: true,
            possible_hosts: BTreeSet::from(["outside".to_owned()]),
            ..Default::default()
        };
        let proof = targets();
        assert!(proof.admits("unrelated", work, &guards));
        for name in ["outside", "bridge", "inner", "unlisted"] {
            assert!(!proof.admits(name, work, &guards));
        }
        let mut different = guards.clone();
        different[0].digest = Some([1; 32]);
        assert!(!proof.admits("unrelated", work, &different));
        assert!(!proof.admits("unrelated", work, &[]));
        assert!(!targets().admits("unrelated", work, &different));
        for invalid in [
            lock.replace("version = 4", "version = 5"),
            lock.replace("bridge 0.1.0", "unknown"),
            lock[..80].to_string(),
        ] {
            assert!(proof.target_only(&invalid).is_none());
        }
    }

    #[test]
    fn clippy_plan_slots_keep_primary_and_dependency_roles_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut dep = example_plan(root);
        let mut primary = dep.clone();
        primary
            .env
            .push((b"CARGO_PRIMARY_PACKAGE".to_vec(), b"1".to_vec()));
        assert_eq!(dep.plan_key_hash(), primary.plan_key_hash());
        dep.is_clippy = true;
        primary.is_clippy = true;
        assert_ne!(dep.plan_key_hash(), primary.plan_key_hash());
        assert_eq!(dep.index_key_hash(false), primary.plan_key_hash());
        let resident = |plan: &CheckPlan, key: &[u8]| {
            CheckPlan::decode_indexed(&plan.encode().unwrap(), key, root)
        };
        for repo in [false, true] {
            let key = |plan: &CheckPlan| {
                let id = plan.plan_key_hash();
                if repo {
                    plan_repo_key_v2(
                        root,
                        true,
                        &plan.lock_hash(),
                        &id,
                        &plan.repo_variant_hash(),
                    )
                    .to_vec()
                } else {
                    plan_ws_key_v2(root, true, &id).to_vec()
                }
            };
            assert!(
                resident(&primary, &key(&primary))
                    .unwrap()
                    .supports_primary()
            );
            assert!(resident(&primary, &key(&dep)).is_none());
            assert!(!resident(&dep, &key(&dep)).unwrap().supports_primary());
            // The shared key was valid for old dependency records.
            let legacy = key(&primary);
            assert!(!resident(&dep, &legacy).unwrap().supports_primary());
            let mut wrong = legacy.clone();
            *wrong.last_mut().unwrap() ^= 1;
            assert!(resident(&dep, &wrong).is_none());
            assert!(
                CheckPlan::decode_indexed(&dep.encode().unwrap(), &legacy, &root.join("elsewhere"))
                    .is_none()
            );
        }
    }

    #[test]
    fn upstream_plans_filter_by_artifact_and_check_the_complete_record() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let plan = example_plan(ws);
        let wanted = HashSet::from([plan.produced_stem.clone()]);
        let lookup = |bytes: &[u8], key: &[u8]| {
            CheckPlan::candidate(bytes, key, ws, PlanInterest::Upstream(&wanted))
        };
        for (kind, ext, suffix) in [
            ("lib", "rmeta", ""),
            ("lib", "rmeta", "4"),
            ("proc-macro", "so", ""),
            ("proc-macro", "so", "4"),
        ] {
            let mut candidate = plan.clone();
            candidate.target_kind = kind.to_owned();
            candidate.produced_stem.push_str(suffix);
            candidate.produced_rmeta_name = format!("{}.{ext}", candidate.produced_stem);
            let key = plan_ws_key_v2(ws, false, &candidate.plan_key_hash());
            let mut inconsistent = candidate.clone();
            inconsistent.produced_rmeta_name.push('0');
            assert!(CheckPlan::decode(&inconsistent.encode().unwrap()).is_none());
            let legacy = serde_json::to_vec(&inconsistent).unwrap();
            assert!(CheckPlan::decode(&zstd::bulk::compress(&legacy, 1).unwrap()).is_none());
            let bin = candidate.encode().unwrap();
            let raw = serde_json::to_vec(&candidate).unwrap();
            let json = zstd::bulk::compress(&raw, 1).unwrap();
            for blob in [&bin, &json] {
                assert!(CheckPlan::decode_indexed(blob, &key, ws).is_some());
                assert_eq!(lookup(blob, &key).is_some(), suffix.is_empty());
                let mut wrong = key;
                wrong[49] ^= 1;
                assert!(lookup(blob, &wrong).is_none());
                let mut raw = crate::wire::decompress_record(blob, 16 << 20).unwrap();
                raw.pop();
                assert!(lookup(&zstd::bulk::compress(&raw, 1).unwrap(), &key).is_none());
            }
        }
    }

    #[test]
    fn check_plan_rejects_older_integration_environments_only() {
        let tmp = tempfile::tempdir().unwrap();
        for version in [CHECK_PLAN_VERSION, DIAG_OVERRIDE_EPOCH] {
            let mut plan = example_plan(tmp.path());
            plan.version = version;
            if version == DIAG_OVERRIDE_EPOCH {
                plan.required_overrides.push(b"LOCAL_SETTING".to_vec());
            }
            assert!(CheckPlan::decode(&plan.encode().unwrap()).is_some());
            plan.env
                .push((b"CARGO_TARGET_TMPDIR".to_vec(), b"tmp".to_vec()));
            assert!(CheckPlan::decode(&plan.encode().unwrap()).is_none());
            plan.version = plan_version(&plan.env, &plan.required_overrides, &plan.args);
            plan.env
                .push((b"CARGO_BIN_EXE_tool".to_vec(), b"placeholder:tool".to_vec()));
            let decoded = CheckPlan::decode(&plan.encode().unwrap()).unwrap();
            assert_eq!(decoded.env, plan.env);
            assert_eq!(decoded.required_overrides, plan.required_overrides);
        }
    }

    #[test]
    fn check_plan_rejects_lost_dependency_reporting_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = example_plan(tmp.path());
        plan.args
            .push(b"--force-warn=unused_crate_dependencies".to_vec());
        assert!(CheckPlan::decode(&plan.encode().unwrap()).is_none());
        plan.args.push(b"--json=unused-externs-silent".to_vec());
        plan.version = plan_version(&plan.env, &plan.required_overrides, &plan.args);
        let decoded = CheckPlan::decode(&plan.encode().unwrap()).unwrap();
        assert_eq!(decoded.args, plan.args);
    }

    #[test]
    fn local_selection_slots_are_bounded_and_verify_the_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("work");
        fs::create_dir(&ws).unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let mut plan = example_plan(&ws);
        let base = plan_ws_key_v2(&ws, plan.is_clippy, &plan.plan_key_hash());
        let mut alternate = Vec::new();
        for id in 0..=LOCAL_SELECTIONS {
            plan.recorded_at_secs = 100 + id as u64;
            plan.selection = [id as u8; 32];
            store_check_plan(&store, &ws, &plan);
            if id > 0 {
                alternate = local_selection_key(&base, &plan.selection);
                let bytes = store.get_check_plan(&alternate).unwrap();
                let stored = CheckPlan::decode_indexed(&bytes, &alternate, &ws).unwrap();
                assert_eq!(stored.selection, plan.selection);
                let foreign = local_selection_key(&base, &[123; 32]);
                assert!(CheckPlan::decode_indexed(&bytes, &foreign, &ws).is_none());
            }
        }
        assert_eq!(store.list_check_plans(&base).len(), LOCAL_SELECTIONS);
        assert!(store.get_check_plan(&base).is_some());
        assert!(
            store
                .get_check_plan(&local_selection_key(&base, &[1; 32]))
                .is_none()
        );
        let previous = store.list_check_plan_entries(&base);
        store_check_plan(&store, &ws, &plan);
        assert_eq!(store.list_check_plan_entries(&base), previous);
        assert!(store.get_check_plan(&alternate).is_some());
    }

    #[test]
    fn check_plan_recovery_compares_matching_variants_and_trims_once() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("work");
        let repo = ws.join(".git");
        fs::create_dir_all(&repo).unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let mut hit = example_plan(&ws);
        hit.captured_inc_mark = None;
        hit.produced_rmeta_digest = Some([15; 32]);
        let id = hit.plan_key_hash();
        let repo = fs::canonicalize(repo).unwrap();
        let prefix = plan_repo_prefix_v2(&repo, false, &hit.lock_hash(), &id);
        let key = |p: &CheckPlan| {
            plan_repo_key_v2(&repo, false, &p.lock_hash(), &id, &p.repo_variant_hash())
        };
        let mut entries = Vec::new();
        for i in 0..REPO_GUARD_VARIANTS as u8 {
            let mut prev = hit.clone();
            prev.recorded_at_secs = i as u64;
            prev.captured_inc_mark = Some([i; 8]);
            prev.guard_files.push(GuardFile {
                check: GuardCheck::Contents,
                rel_path: "Cargo.toml".into(),
                digest: Some([i; 32]),
            });
            if i > 2 {
                prev.produced_rmeta_digest = Some([99; 32]);
            }
            entries.push((key(&prev), prev.encode().unwrap()));
        }
        let rows: Vec<_> = entries
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        store.put_check_plans(&rows);
        assert_eq!(store.list_check_plans(&prefix).len(), REPO_GUARD_VARIANTS);
        let prepare = |recover| {
            let mut write = crate::cas::PlanWrite::default();
            prepare_check_plan(&store, &ws, hit.clone(), recover, &mut write);
            let p = CheckPlan::decode_indexed(&write.encoded, &key(&hit), &repo).unwrap();
            (write, p.captured_inc_mark)
        };
        // A fresh observation has no need for a sibling's mark. A
        // manifest hit can use the newest compatible sibling.
        assert_eq!(prepare(false).1, None);
        let (write, mark) = prepare(true);
        assert_eq!(mark, Some([2; 8]));
        assert_eq!(write.deletes, [entries[0].0.to_vec()]);
        store.put_unit_plans(&[write]);
        assert_eq!(store.list_check_plans(&prefix).len(), REPO_GUARD_VARIANTS);
        // Repeating the identical hit within REFRESH_AFTER skips all index writes.
        let mut repeat = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &ws, hit.clone(), true, &mut repeat);
        assert!(repeat.keys.is_empty());
        assert!(repeat.deletes.is_empty());
        assert!(repeat.encoded.is_empty());
        // Advancing past REFRESH_AFTER refreshes the stored plan without trimming.
        let mut aged = hit.clone();
        aged.recorded_at_secs += crate::plans::REFRESH_AFTER;
        let mut replacement = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &ws, aged, true, &mut replacement);
        assert!(replacement.deletes.is_empty());
        let p = CheckPlan::decode_indexed(&replacement.encoded, &key(&hit), &repo).unwrap();
        assert_eq!(p.captured_inc_mark, Some([2; 8]));
        // Even with an exact variant, an artifact record can supply
        // an earlier observation which takes precedence on a hit.
        let mut by_digest = hit.clone();
        by_digest.captured_inc_mark = Some([91; 8]);
        by_digest.recorded_at_secs = hit.recorded_at_secs + 1;
        store.put_check_plans(&[(
            &hit.artifact_key(&repo, &[15; 32]),
            &by_digest.encode().unwrap(),
        )]);
        let (write, mark) = prepare(true);
        assert_eq!(mark, Some([91; 8]));
        assert_eq!(write.keys.len(), 2);
        // Without recovery, `hit` enriches from `existing_repo` (`[2; 8]`),
        // which already matches `ws_key` and `repo_key`, and `by_digest` outranks it.
        let mut unchanged = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &ws, hit.clone(), false, &mut unchanged);
        assert!(unchanged.keys.is_empty());
        let mut stale = hit.clone();
        stale.recorded_at_secs += crate::plans::REFRESH_AFTER;
        let mut refreshed = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &ws, stale, false, &mut refreshed);
        let p = CheckPlan::decode_indexed(&refreshed.encoded, &key(&hit), &repo).unwrap();
        assert_eq!(p.captured_inc_mark, Some([2; 8]));
    }

    #[test]
    fn check_plan_enrichment_validates_metadata_and_the_index_before_merging() {
        let ws = Path::new("/repo");
        let mut previous = example_plan(ws);
        previous.produced_rmeta_digest = Some([31; 32]);
        let mut hit = previous.clone();
        hit.captured_inc_mark = None;
        let key = plan_ws_key_v2(ws, previous.is_clippy, &previous.plan_key_hash());
        let wrong_key = plan_ws_key_v2(ws, true, &previous.plan_key_hash());
        for bytes in [
            previous.encode().unwrap(),
            zstd::bulk::compress(&serde_json::to_vec(&previous).unwrap(), 1).unwrap(),
        ] {
            let matching = |key: &[u8], hit: &CheckPlan| {
                let raw = crate::wire::decompress_record(&bytes, 16 << 20).unwrap();
                assert_eq!(CheckPlan::recorded_at_raw(&raw), previous.recorded_at_secs);
                CheckPlan::decode_indexed_raw(&raw, key, ws, PlanInterest::Enrich(hit))
            };
            let source = matching(&key, &hit).unwrap();
            assert_eq!(source.captured_inc_mark, previous.captured_inc_mark);
            assert!(matching(&wrong_key, &hit).is_none());
            assert!(matching(&key, &previous).is_none());
            let mut changed = hit.clone();
            changed.produced_rmeta_digest = Some([30; 32]);
            assert!(matching(&key, &changed).is_none());
            changed = hit.clone();
            changed.produced_stem.push('b');
            assert!(matching(&key, &changed).is_none());
            changed = hit.clone();
            changed.is_metadata_only = !hit.is_metadata_only;
            assert!(matching(&key, &changed).is_none());
            changed = hit.clone();
            changed.cargo_env[0] ^= 1;
            assert!(matching(&key, &changed).is_none());
            changed = hit.clone();
            changed.target_alias = Some([47; 32]);
            assert!(matching(&key, &changed).is_none());
        }
    }

    fn cached_metadata(root: &Path) -> (Store, Digest) {
        let mut store = Store::at(root.join("cache")).unwrap();
        let file = root.join("fixture");
        fs::write(&file, b"metadata").unwrap();
        let staged = store.stage(&file, &crate::roots::Roots::default()).unwrap();
        let found = staged.digest;
        let detail = crate::command::encode_detail(0, &[], &[]);
        let manifest = crate::manifest::Manifest {
            saved: vec![crate::manifest::Output {
                root: crate::roots::TARGET,
                path: "libone.rmeta".into(),
                digest: found,
                size: staged.size,
                mode: staged.mode,
                encoding: staged.encoding,
            }],
            detail: *blake3::hash(&detail).as_bytes(),
            ..Default::default()
        };
        store
            .commit("state", &[8; 32], &manifest, &detail, 0, &mut [staged])
            .unwrap()
            .unwrap();
        (store, found)
    }

    #[test]
    fn displaced_upstream_metadata_requires_a_matching_record_and_reopens_its_dependencies() {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().canonicalize().unwrap();
        let (store, digest) = cached_metadata(&work);
        let git = work.join(".git");
        fs::create_dir(&git).unwrap();
        fs::create_dir(work.join("src")).unwrap();
        fs::write(work.join("Cargo.toml"), b"").unwrap();
        let source = work.join("src/lib.rs");
        fs::write(&source, b"pub fn f() {}").unwrap();

        let mut producer = example_plan(&work);
        producer.program = env::current_exe().unwrap();
        producer.rustc_stamp = program_stamp(&producer.program, store.stamps()).unwrap();
        if let Some(value) = env::var_os("CARGO_INCREMENTAL") {
            producer
                .env
                .push((b"CARGO_INCREMENTAL".to_vec(), value.as_bytes().to_vec()));
        }
        producer.sources[0].digest = digest_file_fast(&source, store.stamps()).unwrap();
        producer.produced_stem = "libdemo-0123456789abcdef".into();
        producer.produced_rmeta_name = format!("{}.rmeta", producer.produced_stem);
        producer.produced_rmeta_digest = Some(digest);
        let key = producer.artifact_key(&git, &digest);
        let mut dep = producer.clone();
        dep.crate_name = "base".into();
        dep.produced_stem = "libbase-0123456789abcdef".into();
        dep.produced_rmeta_name = format!("{}.rmeta", dep.produced_stem);
        dep.produced_rmeta_digest = None;
        store_check_plan(&store, &work, &dep);
        producer.externs.push(PlanExtern {
            name: dep.crate_name.clone(),
            target_rel: dep.artifact_path(),
            stem: dep.produced_stem.clone(),
        });
        let mut client = example_plan(&work);
        client.target_deps.push(TargetDep {
            rel_path: producer.artifact_path(),
            digest,
            size: 8,
            mode: 0o644,
        });
        let mut local = LocalCrates::default();
        local.local.insert(producer.crate_name.clone());
        let lookup = |editor: &BTreeMap<PathBuf, String>| {
            let mut loaded = vec![
                LoadedPlan {
                    plan: client.clone(),
                    relocated: false,
                    guard_failure: None,
                    live_rmeta_matches: false,
                    sources_match: true,
                    also: Vec::new(),
                },
                LoadedPlan {
                    plan: dep.clone(),
                    relocated: false,
                    guard_failure: Some(GuardFailure::OutsideSelection),
                    live_rmeta_matches: false,
                    sources_match: false,
                    also: Vec::new(),
                },
            ];
            extend_upstream_plans(
                &store,
                &work,
                &work.join("target"),
                false,
                editor,
                || &local,
                &mut loaded,
            );
            loaded.split_off(2)
        };
        // No target, workspace row or ordinary repository variant for demo.
        let disk = BTreeMap::new();
        assert!(lookup(&disk).is_empty());
        for case in 0..7 {
            let mut invalid = producer.clone();
            match case {
                0 => invalid.is_clippy = true,
                1 => invalid.profile_deps_rel = "release/deps".into(),
                2 => invalid.produced_rmeta_digest = Some([21; 32]),
                3 => invalid.test_harness = true,
                4 => invalid.recorded_at_secs -= PLAN_MAX_AGE_SECS + 1,
                5 => invalid.cargo_env[0] ^= 1,
                _ => invalid.pinned = true,
            }
            store.put_check_plans(&[(&key, &invalid.encode().unwrap())]);
            assert!(lookup(&disk).is_empty(), "case {case}");
        }
        store.put_check_plans(&[(&key, &producer.encode().unwrap())]);
        let found = lookup(&disk);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].plan.produced_stem, producer.produced_stem);
        assert_eq!(found[1].plan.produced_stem, dep.produced_stem);
        assert!(
            found
                .iter()
                .all(|p| p.guard_failure.is_none() && p.sources_match)
        );

        // An earlier Clippy run filled this stem with different bytes.
        // Only the plain rustc record matches the --no-deps observation.
        let clippy = |mut plan: CheckPlan| {
            plan.is_clippy = true;
            LoadedPlan {
                plan,
                relocated: false,
                guard_failure: None,
                live_rmeta_matches: false,
                sources_match: true,
                also: Vec::new(),
            }
        };
        let mut earlier = producer.clone();
        earlier.produced_rmeta_digest = Some([21; 32]);
        let mut mixed = vec![clippy(client.clone()), clippy(earlier)];
        extend_upstream_plans(
            &store,
            &work,
            &work.join("target"),
            true,
            &disk,
            || &local,
            &mut mixed,
        );
        assert_eq!(mixed.len(), 3);
        assert!(!mixed[2].plan.is_clippy);
        assert_eq!(mixed[2].plan.produced_rmeta_digest, Some(digest));

        assert!(lookup(&BTreeMap::from([(source.clone(), "edit".into())])).is_empty());
        fs::write(source, b"edit").unwrap();
        assert!(lookup(&disk).is_empty());
    }

    #[test]
    fn check_plan_enrichment_keeps_current_dependencies_and_only_available_additions() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, found) = cached_metadata(tmp.path());
        let dep = |name: &str, digest: Digest| TargetDep {
            rel_path: name.into(),
            digest,
            mode: 0o644,
            size: 8,
        };
        let mut hit = example_plan(tmp.path());
        hit.captured_inc_mark = None;
        hit.target_deps = vec![dep("current", [6; 32])];
        let mut previous = example_plan(tmp.path());
        previous.target_deps = vec![
            dep("current", found),
            dep("missing", [7; 32]),
            dep("added", found),
        ];
        previous.target_deps.extend((0..520).map(|i| {
            dep(
                &format!("extra-{i:03}"),
                if i % 2 == 0 { found } else { [2; 32] },
            )
        }));
        enrich_plan_from_existing(&mut hit, &previous, &store);
        assert_eq!(hit.captured_inc_mark, previous.captured_inc_mark);
        assert_eq!(hit.target_deps.len(), 262);
        assert_eq!(hit.target_deps[0].rel_path, Path::new("added"));
        assert_eq!(hit.target_deps[1].digest, [6; 32]);
        assert_eq!(
            hit.target_deps.last().unwrap().rel_path,
            Path::new("extra-518")
        );
        assert!(hit.target_deps[2..].iter().all(|d| d.digest == found));
        let mut optional = vec![Some([6; 32]), None, Some(found), None];
        store.retain_indexed(&mut optional, |d| d.as_ref());
        assert_eq!(optional, [None, Some(found), None]);
    }

    #[test]
    fn only_a_check_plan_without_a_script_can_predate_the_program_guard() {
        let mut plan = example_plan(Path::new("ws"));
        assert!(CheckPlan::decode(&plan.encode().unwrap()).is_some());
        plan.out_dir_rel = Some("debug/build/demo-abc/out".into());
        assert!(CheckPlan::decode(&plan.encode().unwrap()).is_none());
        plan.version |= crate::command::SCRIPT_PLAN;
        assert!(CheckPlan::decode(&plan.encode().unwrap()).is_none());
        plan.guard_files.push(GuardFile {
            check: GuardCheck::Script,
            rel_path: plan.package_manifest.clone(),
            digest: Some([8; 32]),
        });
        assert!(CheckPlan::decode(&plan.encode().unwrap()).is_some());
    }

    #[test]
    fn check_plan_round_trips_compressed_in_mdbx() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let plan = example_plan(&ws);
        let encoded = plan.encode().unwrap();
        let tid = plan.target_id_hash();
        let key = plan_db_key(SCOPE_WORKSPACE, &ws, &tid);
        store.put_check_plans(&[(&key, &encoded)]);

        let empty_bufs = BTreeMap::new();
        let loaded = load_workspace_plans(&store, &ws, &ws.join("target"), false, &empty_bufs);
        assert_eq!(loaded.len(), 1);
        assert!(!loaded[0].relocated);
        assert_eq!(loaded[0].plan.package_name, "demo");
        assert_eq!(loaded[0].plan.produced_rmeta_name, "libdemo-abc123.rmeta");
        assert!(
            load_workspace_plans(&store, &ws, &ws.join("target"), true, &empty_bufs).is_empty()
        );
    }

    #[test]
    fn distinguish_unavailable_metadata_from_an_error_in_source() {
        let root = Path::new(".");
        for (code, message, unavailable) in [
            (
                Some("E0786"),
                "found invalid metadata files for crate `dep`",
                true,
            ),
            (
                None,
                "extern location for dep does not exist: libdep.rmeta",
                true,
            ),
            (
                None,
                "couldn't find file `target/debug/build/pkg/out/data`",
                true,
            ),
            (None, "couldn't find file `src/out/data`", false),
        ] {
            let line = json!({"level": "error", "code": {"code": code}, "message": message});
            let parsed = parse_rustc_json_diagnostics(
                line.to_string().as_bytes(),
                root,
                root,
                &HashSet::new(),
                1,
                "rustc",
            );
            assert_eq!(
                matches!(parsed.fallback, RustcFallback::Extern { .. }),
                unavailable,
                "{message}"
            );
        }
    }

    #[test]
    fn filtered_diagnostics_match_macro_calls_and_keep_the_primary_label() {
        let root = Path::new("/workspace");
        let raw = json!({
            "level": "error",
            "message": "evaluation panicked",
            "spans": [{
                "file_name": "panic.rs", "is_primary": true, "line_start": 61,
                "label": "evaluation failed here",
                "expansion": { "span": {
                    "file_name": "wrapper.rs", "line_start": 2,
                    "expansion": { "span": {
                        "file_name": "src/lib.rs", "line_start": 17, "column_start": 4
                    }}
                }}
            }]
        })
        .to_string();
        let parse = |filter: HashSet<PathBuf>| {
            parse_rustc_json_diagnostics(raw.as_bytes(), root, root, &filter, 1, "rustc")
        };
        let selected = parse(HashSet::from([root.join("src/lib.rs")]));
        assert!(selected.saw_filtered_error && !selected.saw_other_error);
        let diag = &selected.diags[0];
        assert_eq!(diag.file, "src/lib.rs");
        assert_eq!((diag.line, diag.col), (17, 4));
        assert!(diag.message.contains("evaluation failed here"));
        assert_eq!(parse(HashSet::new()).diags[0].file, "panic.rs");
        let other = parse(HashSet::from([root.join("unrelated.rs")]));
        assert!(other.saw_other_error && !other.saw_filtered_error);
        assert_eq!(other.other_errors[0].file, "panic.rs");
    }

    #[test]
    fn parses_direct_rustc_json_diagnostics_and_flags_missing_crate_fallback() {
        let ws = Path::new("/tmp/ws");
        let line1 = json!({
            "message": "mismatched types",
            "code": { "code": "E0308" },
            "level": "error",
            "spans": [{
                "file_name": "src/lib.rs",
                "line_start": 4,
                "line_end": 4,
                "column_start": 10,
                "column_end": 15,
                "is_primary": true
            }]
        });
        let line2 = json!({
            "message": "can't find crate for `missing_dep`",
            "code": { "code": "E0463" },
            "level": "error",
            "spans": []
        });
        let raw = format!("{line1}\n{line2}\n");
        let parsed =
            parse_rustc_json_diagnostics(raw.as_bytes(), ws, ws, &HashSet::new(), 2, "rustc");
        assert!(parsed.saw_filtered_error);
        assert_eq!(
            parsed.fallback,
            RustcFallback::Extern {
                code: Some("E0463".to_owned()),
                message: "can't find crate for `missing_dep`".to_owned(),
            },
            "E0463 must trigger automatic Cargo extern fallback"
        );
        assert_eq!(parsed.diags[0].code.as_deref(), Some("E0308"));
        assert_eq!(parsed.diags[0].file, "src/lib.rs");
        assert_eq!(parsed.diags[0].line, 4);
        assert_eq!(parsed.diags[0].col, 10);

        // When explicit downstream file filtering skips an upstream error, the
        // error MUST be preserved in `other_errors` so halted runs report it.
        let other_filter = HashSet::from([ws.join("src/downstream.rs")]);
        let filtered =
            parse_rustc_json_diagnostics(raw.as_bytes(), ws, ws, &other_filter, 2, "rustc");
        assert!(filtered.diags.is_empty());
        assert!(filtered.saw_other_error);
        assert!(
            filtered
                .other_errors
                .iter()
                .any(|d| d.code.as_deref() == Some("E0308") && d.file == "src/lib.rs"),
            "expected E0308 in other_errors: {:?}",
            filtered.other_errors
        );

        // Missing optimized MIR and incremental ICEs MUST map to `RustcFallback::Incremental`
        // (`diag_fb_rustc_inc`), distinct from `diag_fb_rustc_extern`.
        let mir_line = json!({
            "message": "missing optimized MIR for `PdfOptions::pages::<RangeInclusive<u32>>` in the crate `pdf_inspector`",
            "code": null,
            "level": "error",
            "spans": []
        });
        let mir = parse_rustc_json_diagnostics(
            format!("{mir_line}\n").as_bytes(),
            ws,
            ws,
            &HashSet::new(),
            2,
            "rustc",
        );
        assert_eq!(mir.fallback, RustcFallback::Incremental);

        let ice_line = json!({
            "message": "encountered incremental compilation error with shallow_lint_levels_on(foo[16ec])",
            "code": null,
            "level": "error: internal compiler error",
            "spans": []
        });
        let ice = parse_rustc_json_diagnostics(
            format!("{ice_line}\n").as_bytes(),
            ws,
            ws,
            &HashSet::new(),
            2,
            "rustc",
        );
        assert_eq!(ice.fallback, RustcFallback::Incremental);
        assert!(incremental_ice(ice_line.to_string().as_bytes(), false));
        let mut cargo = json!({
            "reason": "compiler-message",
            "target": {"kind": ["lib"]},
            "message": ice_line,
        });
        assert!(incremental_ice(cargo.to_string().as_bytes(), true));
        cargo["target"]["kind"] = json!(["custom-build"]);
        assert!(!incremental_ice(cargo.to_string().as_bytes(), true));
        let mut ordinary = ice_line;
        ordinary["level"] = json!("error");
        let output = ordinary.to_string();
        assert!(!incremental_ice(output.as_bytes(), false));
        ordinary["message"] = json!(
            "internal compiler error: encountered incremental compilation error with evaluate_obligation(foo)"
        );
        assert!(is_incremental_ice(&ordinary));
        ordinary["spans"] = json!([{"file_name":"src/lib.rs","is_primary":true}]);
        assert!(!is_incremental_ice(&ordinary));
        assert_eq!(
            parse_rustc_json_diagnostics(output.as_bytes(), ws, ws, &HashSet::new(), 2, "rustc")
                .fallback,
            RustcFallback::None
        );
    }

    #[test]
    fn a_selection_recorded_by_an_earlier_jato_is_known() {
        use serde_json::Value;
        let tmp = tempfile::tempdir().unwrap();
        let work = fs::canonicalize(tmp.path()).unwrap().join("ws");
        for name in ["app", "low", "util"] {
            fs::create_dir_all(work.join(name)).unwrap();
            fs::write(
                work.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n"),
            )
            .unwrap();
        }
        let dependency = |name: &str, path: Option<PathBuf>, kind: Option<&str>| {
            json!({"name": name, "path": path, "kind": kind, "target": null,
                   "optional": false, "uses_default_features": true})
        };
        let member = |name: &str, features: Value, dependencies: Vec<Value>| {
            json!({"name": name, "id": name, "features": features, "dependencies": dependencies,
                   "manifest_path": work.join(name).join("Cargo.toml"), "targets": []})
        };
        let inventory: CargoInventory = serde_json::from_value(json!({
            "workspace_default_members": null,
            "packages": [
                member("app", json!({}), vec![
                    dependency("low", Some(work.join("low")), None),
                    dependency("serde", None, None),
                ]),
                member("low", json!({"default": [], "extra": []}), vec![
                    dependency("util", Some(work.join("util")), Some("dev")),
                ]),
                member("util", json!({}), vec![]),
            ],
        }))
        .unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let before = Selection::recorded_before(&inventory, &work, &store);
        let of = |package: Option<&str>, dev| {
            let selection = Selection {
                all: package.is_none(),
                packages: package.into_iter().map(str::to_owned).collect(),
                dev,
            };
            selection
                .identity(&inventory, &work, &work, &store, None)
                .unwrap()
        };
        // As 0.22.333 made them.
        for (package, dev, recorded) in [
            (
                None,
                false,
                "884e0e2ca5466dc13d4966d8b9e7bf611731ceb87980ca2dd6b97001fdb78e18",
            ),
            (
                None,
                true,
                "b313f779d3f246181b791573f241c677e64828ffab1a9a3d2b9334c0a2f85d4c",
            ),
            (
                Some("app"),
                true,
                "884e0e2ca5466dc13d4966d8b9e7bf611731ceb87980ca2dd6b97001fdb78e18",
            ),
            (
                Some("low"),
                true,
                "c6090345a863479440afd1aadb30a93470908dcf1dc9f6f051c186ef60323773",
            ),
            (
                Some("util"),
                false,
                "6adef682a86067885440b18e45c419bc34827c326676d11c954449e6d7863492",
            ),
        ] {
            let recorded = *blake3::Hash::from_hex(recorded).unwrap().as_bytes();
            assert_eq!(before[&recorded], of(package, dev), "{package:?} {dev}");
        }
        assert!(under_same_manifests(
            &of(None, true),
            &of(Some("util"), false)
        ));
    }

    #[test]
    fn cargo_inventory_keeps_target_paths_and_rejects_incomplete_or_ambiguous_scopes() {
        let mut raw = json!({"packages":[{
            "name":"hello",
            "manifest_path":"/project/Cargo.toml",
            "dependencies":[{"name":"library","optional":false,"uses_default_features":true}],
            "targets":[
                {"name":"hello","kind":["lib"],"src_path":"/project/core.rs","test":true},
                {"name":"a-b","kind":["bin"],"src_path":"/project/a.rs","test":false},
                {"name":"a_b","kind":["bin"],"src_path":"/project/b.rs","test":false},
                {"name":"gated","kind":["example"],"src_path":"/project/feature.rs","test":false,"required-features":["optional"]},
                {"name":"build-script-build","kind":["custom-build"],"src_path":"/project/build.rs","test":false}
            ]
        }]});
        let mut truncated = raw.clone();
        truncated["packages"][0]["dependencies"][0]
            .as_object_mut()
            .unwrap()
            .remove("optional");
        assert!(serde_json::from_value::<CargoInventory>(truncated).is_err());
        let inventory: CargoInventory = serde_json::from_value(raw.clone()).unwrap();
        let mut def = BTreeSet::new();
        let mut extra = BTreeSet::new();
        let mut paths = HashMap::new();
        collect_pkg_metadata_targets(&inventory.packages[0], &mut def, &mut extra, &mut paths)
            .unwrap();
        assert_eq!(def.len(), 2);
        assert_eq!(extra.len(), 2);
        assert_eq!(
            paths["hello (lib)"].as_deref(),
            Some(Path::new("/project/core.rs"))
        );
        assert_eq!(paths["hello (lib tests)"], paths["hello (lib)"]);
        assert!(paths["hello (bin:a_b)"].is_none());
        assert!(paths["hello (example:gated)"].is_none());
        raw["packages"][0]["targets"][0]["kind"] = json!(["future-target"]);
        let bad: CargoInventory = serde_json::from_value(raw.clone()).unwrap();
        assert!(
            collect_pkg_metadata_targets(&bad.packages[0], &mut def, &mut extra, &mut paths)
                .is_err()
        );
        raw["packages"][0]["targets"][0]
            .as_object_mut()
            .unwrap()
            .remove("src_path");
        assert!(serde_json::from_value::<CargoInventory>(raw).is_err());
    }

    #[test]
    fn cargo_package_id_and_search_arg_helpers_handle_modern_and_legacy_layouts() {
        assert_eq!(
            parse_cargo_package_id("path+file:///ws/crates/shiftup-domain#0.1.0").as_deref(),
            Some("shiftup-domain")
        );
        assert_eq!(
            parse_cargo_package_id("path+file:///ws/crates/dir#custom-pkg@0.2.0").as_deref(),
            Some("custom-pkg")
        );
        assert_eq!(
            parse_cargo_package_id("shiftup-server 0.1.0 (path+file:///ws/crates/shiftup-server)")
                .as_deref(),
            Some("shiftup-server")
        );

        let tmp = tempfile::tempdir().unwrap();
        let ws = fs::canonicalize(tmp.path()).unwrap();
        let target = ws.join("target");
        let roots = Roots {
            work: Root::new(&ws),
            target: Root::target(&target),
        };
        let dep_s = format!(
            "dependency={}/debug/build/adler2/86815f2a/out",
            target.display()
        );
        let marked = roots.mark(dep_s.as_bytes());
        assert_eq!(
            extract_target_rel_from_search_arg(&marked, &roots, &target),
            Some(PathBuf::from("debug/build/adler2/86815f2a/out"))
        );
        let plain_s = format!("{}/debug/deps", target.display());
        let plain = roots.mark(plain_s.as_bytes());
        assert_eq!(
            extract_target_rel_from_search_arg(&plain, &roots, &target),
            Some(PathBuf::from("debug/deps"))
        );
    }

    #[test]
    fn target_label_formatting_matches_direct_and_cargo_conventions() {
        assert_eq!(
            format_cargo_target_label("shiftup-domain", "lib", "shiftup_domain", false),
            "shiftup-domain (lib)"
        );
        assert_eq!(
            format_cargo_target_label("shiftup-domain", "lib", "shiftup-domain", true),
            "shiftup-domain (lib tests)"
        );
        assert_eq!(
            format_cargo_target_label("shiftup-server", "bin", "shiftup", false),
            "shiftup-server (bin:shiftup)"
        );
        assert_eq!(
            format_cargo_target_label("shiftup-server", "bin", "shiftup-server", false),
            "shiftup-server (bin)"
        );
        assert_eq!(
            format_cargo_target_label("shiftup-server", "bin", "shiftup", true),
            "shiftup-server (bin:shiftup tests)"
        );
        assert_eq!(
            format_cargo_target_label("shiftup-loops", "test", "evals", true),
            "shiftup-loops (test:evals)"
        );
        assert_eq!(
            format_cargo_target_label("demo", "example", "my-ex", false),
            "demo (example:my_ex)"
        );
        assert_eq!(
            format_cargo_target_label("demo", "example", "my-ex", true),
            "demo (example:my_ex tests)"
        );
        assert_eq!(
            format_cargo_target_label("demo", "bench", "my-bench", false),
            "demo (bench:my_bench)"
        );
        let many: Vec<String> = (1..=10).map(|i| format!("t{i}")).collect();
        assert_eq!(
            summarize_target_list(&many),
            "t1, t2, t3, t4, t5, t6, and 4 more"
        );
        assert_eq!(summarize_target_list(&many[..3]), "t1, t2, t3");
    }

    #[test]
    fn git_porcelain_z_handles_deleted_renames_without_desync() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(ws.join("src")).unwrap();
        let kept = ws.join("src/kept.rs");
        fs::write(&kept, "fn ok() {}\n").unwrap();

        let raw = b"RD src/gone.rs\0src/old.rs\0 M src/kept.rs\0";
        let got = parse_git_porcelain_z(raw, &ws, &ws);
        assert_eq!(got.present, BTreeSet::from([kept]));
        assert_eq!(
            got.owner_paths,
            BTreeSet::from([ws.join("src/gone.rs"), ws.join("src/old.rs")])
        );
    }

    #[test]
    fn compiler_resolution_preserves_the_proxy_invocation_name() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let proxy = bin.join("rustup");
        fs::write(&proxy, "#!/bin/sh\necho \"${0##*/}\"\n").unwrap();
        fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("rustup", bin.join("rustc")).unwrap();
        let env = BTreeMap::from([(OsString::from("PATH"), OsString::from("bin"))]);
        for spelling in ["rustc", "bin/rustc"] {
            let program = resolve_program_path(OsStr::new(spelling), tmp.path(), &env);
            // Another test's child can still hold the script open for
            // writing between its fork and its exec.
            let output = (0..40)
                .find_map(|attempt| match Command::new(&program).output() {
                    Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 39 => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        None
                    }
                    other => Some(other),
                })
                .unwrap()
                .unwrap();
            assert_eq!(output.stdout, b"rustc\n");
        }
    }

    #[test]
    fn batched_attributes_keep_the_first_failure_and_only_checked_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let store = Store::at(root.join("store")).unwrap();
        let stamps = store.stamps();
        let mut guards = Vec::new();
        for i in 0..MIN_BATCH + 19 {
            let name = PathBuf::from(format!("{i}.rs"));
            let path = root.join(&name);
            fs::write(&path, "x").unwrap();
            let mut guard = GuardFile {
                rel_path: name,
                check: GuardCheck::Attributes,
                digest: None,
            };
            guard.digest = guard.current(&path, stamps).unwrap();
            guards.push(guard);
        }
        let later = &guards[MIN_BATCH].rel_path;
        let path = root.join(later);
        crate::stamps::wait_for_stable_stamp(&path);
        let digest = digest_file_fast(&path, stamps).unwrap();
        let verify = |cache: &mut SharedGuards| cache.first_changed(&guards, &root, &store, false);
        let mut editor = SharedGuards::default();
        assert_eq!(verify(&mut editor), None);
        assert!(editor.sources.values.is_empty());

        let first = root.join(&guards[51].rel_path);
        fs::hard_link(&first, root.join("new-link")).unwrap();
        fs::remove_file(root.join(&guards[MIN_BATCH + 2].rel_path)).unwrap();
        let mut disk = SharedGuards::on_disk();
        assert_eq!(verify(&mut disk), Some(51));
        assert!(!disk.sources.values.contains_key(later.as_os_str()));
        assert!(!disk.attributes.contains_key(later.as_os_str()));
        fs::remove_file(root.join("new-link")).unwrap();
        let mut disk = SharedGuards::on_disk();
        assert_eq!(verify(&mut disk), Some(MIN_BATCH + 2));
        assert_eq!(
            disk.sources.values.get(later.as_os_str()),
            Some(&Some(digest))
        );
    }

    #[test]
    fn batched_source_digests_keep_editor_changes_and_exact_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let store = Store::at(root.join("store")).unwrap();
        let stamps = store.stamps();
        let path = root.join("first");
        fs::write(&path, "saved").unwrap();
        crate::stamps::wait_for_stable_stamp(&path);
        let digest = digest_file_fast(&path, stamps).unwrap();
        let mut sources = vec![
            SourceEntry {
                rel_path: "first".into(),
                digest
            };
            PLAN_BATCH + MIN_BATCH
        ];
        let mut cache = SourceDigests::default();
        assert!(!sources_changed(
            &sources,
            &root,
            stamps,
            &BTreeMap::new(),
            Some(&mut cache)
        ));
        // Path equality can ignore a trailing slash. A file probe cannot.
        sources[PLAN_BATCH + 1].rel_path.push("");
        assert!(sources_changed(
            &sources,
            &root,
            stamps,
            &BTreeMap::new(),
            Some(&mut cache)
        ));
        sources[PLAN_BATCH + 1].rel_path = "first".into();
        let editor = BTreeMap::from([(path, "unsaved".into())]);
        assert!(sources_changed(&sources, &root, stamps, &editor, None));
        let edit = *blake3::hash(b"unsaved").as_bytes();
        for src in &mut sources {
            src.digest = edit;
        }
        assert!(!sources_changed(&sources, &root, stamps, &editor, None));
        assert!(sources_changed(
            &sources,
            &root,
            stamps,
            &BTreeMap::new(),
            None
        ));
    }

    #[test]
    fn guarded_sources_use_exact_paths_and_honor_unsaved_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let store = Store::at(root.join("store")).unwrap();
        let stamps = store.stamps();
        let mut plan = example_plan(&root);
        if let Some(value) = env::var_os("CARGO_INCREMENTAL") {
            plan.env
                .push((b"CARGO_INCREMENTAL".to_vec(), value.as_bytes().to_vec()));
        }
        plan.program = std::env::current_exe().unwrap();
        plan.rustc_stamp = program_stamp(&plan.program, stamps).unwrap();
        let source = root.join(&plan.crate_root);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "first").unwrap();
        crate::stamps::wait_for_stable_stamp(&source);
        let digest = digest_file_fast(&source, stamps).unwrap();
        plan.sources[0].digest = digest;
        let mut guard = GuardFile {
            rel_path: plan.crate_root.clone(),
            check: GuardCheck::Attributes,
            digest: None,
        };
        guard.digest = guard.current(&source, stamps).unwrap();
        plan.guard_files.push(guard.clone());
        let mut shared = SharedGuards {
            cache_source_stamps: true,
            ..SharedGuards::default()
        };
        assert_eq!(shared.current(&guard, &root, stamps).unwrap(), guard.digest);
        assert_eq!(
            shared.sources.values.get(plan.crate_root.as_os_str()),
            Some(&Some(digest))
        );
        let mut missing = plan.clone();
        missing.sources[0].rel_path.push("");
        assert!(plan_sources_changed_cached(
            &missing,
            &root,
            stamps,
            &BTreeMap::new(),
            &mut shared.sources
        ));
        assert!(!plan_sources_changed_cached(
            &plan,
            &root,
            stamps,
            &BTreeMap::new(),
            &mut shared.sources
        ));
        std::os::unix::fs::symlink(&source, root.join("alias.rs")).unwrap();
        guard.rel_path = "alias.rs".into();
        assert!(shared.current(&guard, &root, stamps).unwrap().is_some());
        assert!(!shared.sources.values.contains_key(OsStr::new("alias.rs")));

        store_check_plan(&store, &root, &plan);
        let matches = |buffers| {
            let loaded = load_workspace_plans(&store, &root, &root.join("target"), false, &buffers);
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].guard_failure, None);
            loaded[0].sources_match
        };
        assert!(matches(BTreeMap::new()));
        assert!(!matches(BTreeMap::from([(
            source.clone(),
            "unsaved".into()
        )])));
        fs::write(&source, "second").unwrap();
        assert!(!matches(BTreeMap::new()));
        assert!(matches(BTreeMap::from([(source, "first".into())])));
    }

    #[test]
    fn linked_plans_share_raw_target_reads_only_within_one_unit() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir_all(target.join("incremental")).unwrap();
        let store = Store::at(dir.path().join("store")).unwrap();
        let roots = Roots {
            work: Root::new(dir.path()),
            target: Root::new(&target),
        };
        let mut manifest = Manifest::default();
        for name in [
            "out.rs",
            "incremental/ignore.o",
            "alias.rs",
            "crate.d",
            "out.rs",
        ] {
            manifest.inputs.push(crate::manifest::Input {
                root: roots::TARGET,
                path: name.into(),
                link: None,
                state: State::File([9; 32], 0o644, 1),
            });
        }
        fs::write(target.join("incremental/ignore.o"), "ignored").unwrap();
        fs::write(target.join("crate.d"), "dep-info").unwrap();
        fs::write(target.join("out.rs"), "first").unwrap();
        std::os::unix::fs::symlink("out.rs", target.join("alias.rs")).unwrap();

        let inputs = UnitInputs::new(&roots, &manifest, None);
        let files = inputs.target_files(&target, &store).unwrap();
        assert_eq!(
            files.iter().map(|file| file.path).collect::<Vec<_>>(),
            [
                Path::new("crate.d"),
                Path::new("out.rs"),
                Path::new("out.rs")
            ]
        );
        assert_eq!(files[1].digest, *blake3::hash(b"first").as_bytes());
        assert!(files.iter().all(|file| file.stamped));
        assert!(std::ptr::eq(
            files,
            inputs.target_files(&target, &store).unwrap()
        ));
        assert!(
            inputs
                .target_files(&dir.path().join("other"), &store)
                .is_none()
        );

        fs::write(target.join("out.rs"), "second").unwrap();
        let next = UnitInputs::new(&roots, &manifest, None);
        assert_eq!(
            next.target_files(&target, &store).unwrap()[1].digest,
            *blake3::hash(b"second").as_bytes()
        );
    }

    #[test]
    fn linked_plan_observations_belong_to_one_unit_and_root() {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path();
        let store = Store::at(work.join("cache")).unwrap();
        let other = work.join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("optional"), b"present").unwrap();
        let mut unit = Manifest::default();
        unit.inputs.push(crate::manifest::Input {
            root: roots::WORK,
            path: "optional".into(),
            link: None,
            state: State::Absent,
        });
        let pair = || UnitGuards {
            work,
            shared: SharedGuards::default(),
        };
        let check = |work: &Path, guards: &mut UnitGuards<'_>| {
            let mut files = Vec::new();
            observed_plan_guards(
                &mut files,
                work,
                None,
                &BuildScriptMeta::default(),
                &unit,
                &store,
                Some(guards),
                None,
            )?;
            Ok::<_, &'static str>(files)
        };
        let mut guards = pair();
        let first = check(work, &mut guards).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(guards.shared.observed.len(), 1);
        assert_eq!(check(work, &mut guards).unwrap(), first);
        assert_eq!(check(&other, &mut guards), Err("guard_changed"));
        fs::write(work.join("optional"), b"new input").unwrap();
        assert_eq!(check(work, &mut pair()), Err("guard_changed"));
    }

    #[test]
    fn shared_guard_observations_are_scoped_to_one_load_and_check_kind() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        let mut cache = SharedGuards::default();
        let mut guard = GuardFile {
            rel_path: "Cargo.toml".into(),
            check: GuardCheck::Contents,
            digest: None,
        };
        let manifest = root.join("Cargo.toml");
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), None);
        assert_eq!(cache.contents.len(), 1);
        // The next load must see a newly created file. Within that load an
        // older variant must compare its own expected digest to the same bytes.
        fs::write(&manifest, b"[workspace]").unwrap();
        let mut cache = SharedGuards::default();
        let digest = cache.current(&guard, root, stamps).unwrap();
        assert!(digest.is_some());
        guard.digest = Some([5; 32]);
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), digest);
        assert_ne!(digest, guard.digest);
        guard.check = GuardCheck::Directory;
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), None);
        guard.check = GuardCheck::Link;
        assert!(cache.current(&guard, root, stamps).is_err());
        guard.check = GuardCheck::Contents;
        guard.rel_path = "Cargo.toml/".into();
        // A content guard cannot verify a lookup through a non-directory.
        // Do not remember that error as a nonexistent file.
        assert_eq!(
            cache
                .current(&guard, root, stamps)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ENOTDIR)
        );
        assert_eq!(cache.contents.len(), 1);
        guard.rel_path = "absent".into();
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), None);
        assert_eq!(cache.contents.len(), 2);

        assert_eq!(
            cache.compiler_stamp(&manifest, stamps),
            program_stamp(&manifest, stamps)
        );
        assert_eq!(cache.compiler_stamp(&root.join("missing"), stamps), None);
        assert_eq!(
            cache.compiler_stamp(&manifest, stamps),
            program_stamp(&manifest, stamps)
        );
    }

    #[test]
    fn shared_guard_listings_and_links_are_checked_again_on_the_next_load() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        let mut cache = SharedGuards::default();
        let mut guard = GuardFile {
            rel_path: "inputs".into(),
            check: GuardCheck::Observed,
            digest: None,
        };
        let inputs = root.join("inputs");
        fs::create_dir(&inputs).unwrap();
        let listing = cache.current(&guard, root, stamps).unwrap().unwrap();
        guard.digest = Some([5; 32]);
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), Some(listing));
        assert_eq!(cache.observed.len(), 1);
        guard.check = GuardCheck::Directory;
        let mode = crate::observe::file_mode(&fs::metadata(&inputs).unwrap());
        assert_eq!(
            cache.current(&guard, root, stamps).unwrap(),
            GuardFile::directory(None, mode).1
        );
        guard.rel_path = "alias".into();
        guard.check = GuardCheck::Link;
        assert!(cache.current(&guard, root, stamps).is_err());
        assert!(cache.links.is_empty());
        let alias = root.join("alias");
        std::os::unix::fs::symlink("inputs", &alias).unwrap();
        let link = cache.current(&guard, root, stamps).unwrap().unwrap();
        assert_eq!(cache.links.len(), 1);
        guard.check = GuardCheck::Observed;
        let linked = cache.current(&guard, root, stamps).unwrap();
        assert_ne!(linked, Some(listing));
        assert_eq!(linked, GuardFile::with_link(Some(listing), Some(b"inputs")));

        fs::write(inputs.join("new"), b"changed").unwrap();
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink("missing", &alias).unwrap();
        let mut next = SharedGuards::default();
        let dangling = next.current(&guard, root, stamps).unwrap();
        assert_ne!(dangling, None);
        assert_eq!(dangling, GuardFile::with_link(None, Some(b"missing")));
        guard.check = GuardCheck::Link;
        assert_ne!(next.current(&guard, root, stamps).unwrap(), Some(link));
        guard.check = GuardCheck::Observed;
        guard.rel_path = "inputs".into();
        assert_ne!(next.current(&guard, root, stamps).unwrap(), Some(listing));
    }

    #[test]
    fn shared_guard_prefixes_must_walk_back_to_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        fs::create_dir_all(root.join("crates/pkg")).unwrap();
        fs::write(root.join("data"), b"top").unwrap();
        fs::write(root.join("crates/data"), b"other").unwrap();
        std::os::unix::fs::symlink("crates/pkg", root.join("alias")).unwrap();
        let mut cache = SharedGuards::default();
        let mut read = |name: &str| {
            let guard = GuardFile {
                rel_path: name.into(),
                check: GuardCheck::Observed,
                digest: None,
            };
            cache.current(&guard, root, stamps).unwrap()
        };
        let top = read("crates/pkg/../../data");
        assert!(top.is_some());
        assert_eq!(read("data"), top);
        assert_eq!(read("crates/../data"), top);
        assert_eq!(read("missing/../data"), None);
        let not_dir = GuardFile::lookup_failure(crate::observe::LookupError::NotDirectory).1;
        assert!(not_dir.is_some());
        assert_ne!(not_dir, top);
        assert_eq!(read("data/../data"), not_dir);
        assert_eq!(read("crates/../data/"), not_dir);
        let other = read("alias/../data");
        assert!(other.is_some());
        assert_ne!(top, other);
        assert_eq!(read("crates/pkg/../data"), other);
        assert_eq!(cache.observed.len(), 6);
    }

    #[test]
    fn shared_guard_limits_do_not_skip_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store = Store::at(root.join("cache")).unwrap();
        let mut cache = SharedGuards::default();
        let mut guard = GuardFile {
            rel_path: "actual".into(),
            check: GuardCheck::Observed,
            digest: None,
        };
        fs::write(root.join("actual"), b"contents").unwrap();
        for i in 0..SharedGuards::MAX_NAMES {
            cache.contents.insert(i.to_string().into(), None);
        }
        assert!(
            cache
                .current(&guard, root, store.stamps())
                .unwrap()
                .is_some()
        );
        assert!(cache.observed.is_empty());
        let mut cache = SharedGuards {
            name_bytes: SharedGuards::MAX_NAME_BYTES - 1,
            ..SharedGuards::default()
        };
        assert!(
            cache
                .current(&guard, root, store.stamps())
                .unwrap()
                .is_some()
        );
        assert!(cache.observed.is_empty());
        guard.rel_path = "x".into();
        assert_eq!(cache.current(&guard, root, store.stamps()).unwrap(), None);
        assert_eq!(cache.name_bytes, SharedGuards::MAX_NAME_BYTES);
    }

    #[test]
    fn a_full_guard_cache_still_shares_source_stamps_and_checks_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        let mut plan = example_plan(&root);
        let src = &mut plan.sources[0];
        let file = root.join(&src.rel_path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "one").unwrap();
        crate::stamps::wait_for_stable_stamp(&file);
        src.digest = digest_file_fast(&file, stamps).unwrap();
        let guard = GuardFile {
            rel_path: src.rel_path.clone(),
            check: GuardCheck::Attributes,
            digest: None,
        };
        let mut cache = SharedGuards {
            name_bytes: SharedGuards::MAX_NAME_BYTES,
            cache_source_stamps: true,
            ..Default::default()
        };
        let expected = guard.current(&file, stamps).unwrap();
        assert_eq!(cache.current(&guard, &root, stamps).unwrap(), expected);
        assert!(cache.attributes.is_empty());
        assert_eq!(
            cache.sources.values.get(guard.rel_path.as_os_str()),
            Some(&Some(src.digest))
        );
        // A second plan with the same file does not charge the path twice.
        assert_eq!(cache.current(&guard, &root, stamps).unwrap(), expected);
        assert_eq!(cache.sources.bytes, guard.rel_path.as_os_str().len());

        let mut full = SourceDigests {
            bytes: SharedGuards::MAX_NAME_BYTES,
            ..Default::default()
        };
        let changed = |cache: &mut SourceDigests| {
            plan_sources_changed_cached(&plan, &root, stamps, &BTreeMap::new(), cache)
        };
        assert!(!changed(&mut full));
        assert!(full.values.is_empty());
        fs::write(&file, "changed").unwrap();
        assert!(changed(&mut full));
        assert!(changed(&mut SourceDigests::default()));
        let mut many = SourceDigests::default();
        for i in 0..SourceDigests::MAX_SOURCES {
            many.remember(OsStr::new(&i.to_string()), None);
        }
        assert!(changed(&mut many));
        assert_eq!(many.values.len(), SourceDigests::MAX_SOURCES);
    }

    #[test]
    fn a_program_requires_its_own_permission_check_on_every_load() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let store = Store::at(root.join("cache")).unwrap();
        let stamps = store.stamps();
        let path = root.join("tool");
        fs::write(&path, "contents").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let mut guard = GuardFile {
            rel_path: "tool".into(),
            check: GuardCheck::ObservedFile,
            digest: None,
        };
        let mut cache = SharedGuards::default();
        let first = cache.current(&guard, root, stamps).unwrap();
        assert!(first.is_some());
        guard.check = GuardCheck::Update;
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), first);
        guard.check = GuardCheck::Program;
        assert!(cache.current(&guard, root, stamps).is_err());
        assert!(cache.programs.is_empty());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let second = cache.current(&guard, root, stamps).unwrap();
        assert!(second.is_some());
        assert_ne!(second, first);
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), second);
        assert_eq!(cache.programs.len(), 1);
        assert_eq!(cache.updates.len(), 1);
        fs::create_dir(root.join("alias")).unwrap();
        guard.rel_path = "alias/../tool".into();
        assert_eq!(cache.current(&guard, root, stamps).unwrap(), second);
        assert_eq!(cache.programs.len(), 2);
        guard.rel_path = "tool".into();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            SharedGuards::default()
                .current(&guard, root, stamps)
                .is_err()
        );
    }

    #[test]
    fn build_script_output_does_not_override_an_observed_shell_input() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = fs::canonicalize(tmp.path()).unwrap();
        let target = ws.join("target");
        let build_dir = target.join("debug/build/demo-abc");
        let out_dir = build_dir.join("out");
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(
            build_dir.join("output"),
            "cargo:rerun-if-changed=src/rules.rs\ncargo:rustc-env=APP_RULES=deadbeef\ncargo::rustc-env=APP_TABLES=users posts\ncargo::rustc-cfg=feature_x\n",
        )
        .unwrap();

        let meta = parse_build_script_output(&target, Path::new("debug/build/demo-abc/out"));
        assert!(meta.rustc_env_keys.contains(&b"APP_RULES"[..]));
        assert!(meta.rustc_env_keys.contains(&b"APP_TABLES"[..]));
        assert!(meta.emits_cfg_or_flags);
        assert_eq!(meta.rerun_if_changed, vec![PathBuf::from("src/rules.rs")]);

        // A script can observe APP_RULES in its input environment and
        // then emit a rustc-env directive using the same name.
        let fake_bin = ws.join("rustc-bin");
        fs::write(&fake_bin, b"bin").unwrap();
        let store = Store::at(ws.join("cache")).unwrap();
        let plan = CheckPlan {
            version: CHECK_PLAN_VERSION,
            cargo_env: cargo_build_env(),
            by_finds: false,
            selection: [0; 32],
            recorded_at_secs: now_secs(),
            is_clippy: false,
            package_name: "demo".into(),
            package_manifest: PathBuf::from("Cargo.toml"),
            crate_name: "demo".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("src/lib.rs"),
            extra_filename: "-abc".into(),
            produced_rmeta_name: "libdemo-abc.rmeta".into(),
            produced_stem: "libdemo-abc".into(),
            produced_rmeta_digest: None,
            produced_rlib_digest: None,
            profile_deps_rel: PathBuf::from("debug/deps"),
            program: fake_bin.clone(),
            rustc_stamp: program_stamp(&fake_bin, store.stamps()).unwrap(),
            args: Vec::new(),
            cwd: PathBuf::new(),
            env: vec![(b"APP_RULES".to_vec(), b"deadbeef".to_vec())],
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: Some(PathBuf::from("debug/build/demo-abc/out")),
            sources: Vec::new(),
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            watched_env: vec![(b"APP_RULES".to_vec(), Some(b"deadbeef".to_vec()))],
            target_alias: None,
            captured_target_dir: target.clone(),
            state_recipe: None,
            is_metadata_only: true,
            captured_inc_mark: None,
            pinned: false,
            marker: Default::default(),
        };
        assert_eq!(
            plan_guard_failure(&plan, &ws, &store, false, &mut Default::default()),
            Some(GuardFailure::Environment)
        );
        fs::remove_file(&fake_bin).unwrap();
        assert_eq!(
            plan_guard_failure(&plan, &ws, &store, false, &mut Default::default()),
            Some(GuardFailure::Compiler)
        );
    }

    #[test]
    fn resolve_rustc_path_maps_proc_self_cwd_and_git_skips_cargo_target_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(ws.join("crates/a/src")).unwrap();
        fs::create_dir_all(ws.join("target-lint/debug/build/foo/out")).unwrap();
        let real_rs = ws.join("crates/a/src/lib.rs");
        let generated_rs = ws.join("target-lint/debug/build/foo/out/gen.rs");
        fs::write(&real_rs, "pub fn a() {}\n").unwrap();
        fs::write(&generated_rs, "pub fn gen() {}\n").unwrap();
        fs::write(
            ws.join("target-lint/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();

        assert_eq!(
            resolve_rustc_path(Path::new("/proc/self/cwd/crates/a/src/lib.rs"), &ws),
            real_rs
        );
        let raw = b"?? target-lint/debug/build/foo/out/gen.rs\0 M crates/a/src/lib.rs\0";
        let got = parse_git_porcelain_z(raw, &ws, &ws);
        assert_eq!(got.present, BTreeSet::from([real_rs]));
        assert!(got.owner_paths.is_empty());

        let file = ws.join("owned/target/mod.rs");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "pub fn f() {}").unwrap();
        let tag = ws.join("owned/target/CACHEDIR.TAG");
        let budget = DiagBudget::new(Instant::now(), None, Duration::from_secs(30), "rustc");
        let list = || {
            let mut out = Vec::new();
            collect_rs_files(&ws.join("owned"), &mut out, &budget).unwrap();
            out
        };
        assert_eq!(list(), vec![file.clone()]);
        fs::write(&tag, "Signature: unfinished").unwrap();
        assert_eq!(list(), vec![file]);
        fs::write(&tag, "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
        assert!(list().is_empty());
    }

    #[test]
    fn a_crash_report_of_a_compiler_started_here_goes_beside_the_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let overlay = tmp.path().join("overlay");
        // Whoever says where reports go is left to it.
        assert_eq!(crash_report_dir(&overlay, |name| name == "RUSTC_ICE"), None);
        assert!(!overlay.exists());
        let dir = crash_report_dir(&overlay, |_| false).unwrap();
        assert_eq!(dir, overlay.join("ice"));
        assert!(dir.is_dir());
        // A report from last week stays, one from last month goes.
        let (recent, old) = (
            dir.join("rustc-ice-recent.txt"),
            dir.join("rustc-ice-old.txt"),
        );
        fs::write(&recent, "recent").unwrap();
        fs::write(&old, "old").unwrap();
        let ago = |days: u64| std::time::SystemTime::now() - Duration::from_secs(days * 86_400);
        File::options()
            .write(true)
            .open(&recent)
            .unwrap()
            .set_modified(ago(6))
            .unwrap();
        File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(ago(30))
            .unwrap();
        assert_eq!(crash_report_dir(&overlay, |_| false), Some(dir));
        assert!(recent.exists() && !old.exists());
    }

    #[test]
    fn a_plan_follows_a_search_path_that_finds_the_same_programs() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let work = fs::canonicalize(tmp.path()).unwrap().join("ws");
        let target = work.join("target");
        let deps = target.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let mut here = SearchPaths::here();
        let Some(by_finds) = here.by_finds else {
            // This process has a search path that rustup adds to.
            return;
        };
        let old = work.join("old");
        fs::create_dir_all(&old).unwrap();
        let recorded = env::join_paths(
            std::iter::once(old.clone()).chain(env::split_paths(here.text.as_ref().unwrap())),
        )
        .unwrap();
        let usr = here.dirs.last().unwrap().clone();
        let absent = |path: PathBuf| GuardFile {
            check: GuardCheck::Observed,
            rel_path: path,
            digest: None,
        };
        let plan = CheckPlan {
            env: vec![
                (b"CARGO_PKG_NAME".to_vec(), b"demo".to_vec()),
                (b"PATH".to_vec(), recorded.as_bytes().to_vec()),
            ],
            cargo_env: cargo_build_env_along(Some(&recorded)),
            guard_files: vec![
                absent(old.join("jato-gnm")),
                absent(usr.join("jato-gnm")),
                absent("/nonexistent/settings".into()),
            ],
            ..example_plan(&work)
        };
        assert!(!here.admits(&plan));
        let depfile = deps.join("demo-abc123.d");
        let follow = |here: &mut SearchPaths, live: bool| {
            let mut plan = plan.clone();
            here.follow(&mut plan, &work, &target, live);
            plan
        };
        // Whether its source asked for the text, only the list that the
        // compiler wrote beside the library says.
        assert!(follow(&mut here, true).eq_fields(&plan, false));
        fs::write(&depfile, "low.rs:\n\n# env-dep:PATH=/usr/bin\n").unwrap();
        assert!(follow(&mut here, true).eq_fields(&plan, false));
        fs::write(&depfile, "low.rs:\n\n# env-dep:PATHS=1\n").unwrap();
        assert!(follow(&mut here, false).eq_fields(&plan, false));
        let followed = follow(&mut here, true);
        assert!(here.admits(&followed));
        assert_eq!(followed.cargo_env, by_finds);
        assert_eq!(
            followed.env[1].1,
            here.text.as_ref().unwrap().as_bytes(),
            "the compiler is given the path of its caller"
        );
        let guards: Vec<_> = followed
            .guard_files
            .iter()
            .map(|guard| (guard.check, guard.rel_path.to_str().unwrap(), guard.digest))
            .collect();
        assert_eq!(
            guards,
            [
                (GuardCheck::Observed, "/nonexistent/settings", None),
                (GuardCheck::Found, "jato-gnm", None),
            ]
        );
        // Two of the new form are one where only the path's text differs.
        let mut other = followed.clone();
        other.env[1].1 = b"/elsewhere".to_vec();
        assert!(other.eq_fields(&followed, false));
        assert_eq!(other.guard_hash(), followed.guard_hash());
        other.env[0].1 = b"high".to_vec();
        assert!(!other.eq_fields(&followed, false));
        // A program that only one of the paths finds.
        let tool = old.join("jato-gnm");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(follow(&mut here, true).eq_fields(&plan, false));
        fs::remove_file(&tool).unwrap();
        let again = follow(&mut here, true);
        assert!(here.admits(&again));
        // Another setting of Cargo's.
        let mut otherwise = plan.clone();
        otherwise.cargo_env[0] ^= 1;
        let before = otherwise.clone();
        here.follow(&mut otherwise, &work, &target, true);
        assert!(otherwise.eq_fields(&before, false));
    }

    #[test]
    fn a_plan_that_is_linted_otherwise_takes_no_saved_state() {
        let tmp = tempfile::tempdir().unwrap();
        let mut plan = example_plan(tmp.path());
        plan.is_clippy = true;
        plan.captured_inc_mark = Some(*b"12345678");
        plan.state_recipe = Some([7; 32]);
        plan.forget_saved_state();
        assert_eq!(plan.captured_inc_mark, None);
        assert_eq!(plan.state_recipe, None);
    }

    #[test]
    fn adopt_dep_graph_mark_rejects_header_mismatch_and_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let header = b"RSIC\x00\x00\x051.999".to_vec();
        let old_mark = *b"OLDMARK!";
        let new_mark = *b"NEWMARK!";
        let id = IncIdentity {
            dir_name: "demo-1234567890abc".to_owned(),
            header: header.clone(),
            mark: new_mark,
        };
        let encoded = id.encode().unwrap();
        let decoded = IncIdentity::decode(&encoded).unwrap();
        assert_eq!(decoded.dir_name, id.dir_name);
        assert_eq!(decoded.header, id.header);
        assert_eq!(decoded.mark, id.mark);

        // 1. Mismatched RSIC compiler-version header MUST be rejected untouched.
        let bad_dg = tmp.path().join("bad-dep-graph.bin");
        let mut bad_bytes = b"RSIC\x00\x00\x051.888".to_vec();
        bad_bytes.extend_from_slice(&old_mark);
        bad_bytes.extend_from_slice(b"payload");
        fs::write(&bad_dg, &bad_bytes).unwrap();
        assert!(!adopt_dep_graph_mark(
            &bad_dg,
            &id,
            MarkAdoption::SameOptionsDifferentRoot
        ));
        assert_eq!(fs::read(&bad_dg).unwrap(), bad_bytes);

        // 2. Hardlinked file (`nlink > 1`) MUST be rejected untouched.
        let good_dg = tmp.path().join("good-dep-graph.bin");
        let mut good_bytes = header.clone();
        good_bytes.extend_from_slice(&old_mark);
        good_bytes.extend_from_slice(b"payload");
        fs::write(&good_dg, &good_bytes).unwrap();
        let link = tmp.path().join("hardlink.bin");
        fs::hard_link(&good_dg, &link).unwrap();
        assert!(!adopt_dep_graph_mark(
            &good_dg,
            &id,
            MarkAdoption::SameOptionsDifferentRoot
        ));
        assert_eq!(fs::read(&link).unwrap(), good_bytes);

        // 3. `MarkAdoption::ExactOrCaptured` MUST reject a different mark
        //    (such as `--emit=link` or a lint-flag mismatch) while accepting
        //    either an exact match (`id.mark`) or the exact captured mark.
        fs::remove_file(&link).unwrap();
        assert!(!adopt_dep_graph_mark(
            &good_dg,
            &id,
            MarkAdoption::ExactOrCaptured(None)
        ));
        assert!(!adopt_dep_graph_mark(
            &good_dg,
            &id,
            MarkAdoption::ExactOrCaptured(Some(*b"WRONGMK!"))
        ));
        assert_eq!(fs::read(&good_dg).unwrap(), good_bytes);

        // 4. Matching `ExactOrCaptured(Some(old_mark))` adopts ONLY the 8-byte
        //    option mark and preserves payload verbatim.
        assert!(adopt_dep_graph_mark(
            &good_dg,
            &id,
            MarkAdoption::ExactOrCaptured(Some(old_mark))
        ));
        let mut expected = header;
        expected.extend_from_slice(&new_mark);
        expected.extend_from_slice(b"payload");
        assert_eq!(fs::read(&good_dg).unwrap(), expected);
        // Once equal to `id.mark`, even `ExactOrCaptured(None)` succeeds without rewrite.
        assert!(adopt_dep_graph_mark(
            &good_dg,
            &id,
            MarkAdoption::ExactOrCaptured(None)
        ));

        // 5. `stage_inc_session_from_dir` MUST stage ONLY `dep-graph.bin` and
        //    `query-cache.bin` (omitting `work-products.bin`, `metadata.rmeta`,
        //    and `*.o` so rustc never discards the cache on missing work products)
        //    and create the sibling `.lock` file.
        let src_sess = tmp.path().join("src/s-123456-abc-xyz");
        fs::create_dir_all(&src_sess).unwrap();
        fs::write(src_sess.join("dep-graph.bin"), &good_bytes).unwrap();
        fs::write(src_sess.join("query-cache.bin"), b"qcache").unwrap();
        fs::write(src_sess.join("work-products.bin"), b"wp-metadata.rmeta").unwrap();
        fs::write(src_sess.join("metadata.rmeta"), b"stale-rmeta").unwrap();
        fs::write(src_sess.join("cgu.rcgu.o"), b"stale-obj").unwrap();
        let dst_crate = tmp.path().join("dst/demo-1234567890abc");
        assert!(!stage_inc_session_from_dir(
            &src_sess,
            OsStr::new("s-123456-abc-xyz"),
            &dst_crate,
            &id,
            MarkAdoption::ExactOrCaptured(None),
            false
        ));
        assert!(stage_inc_session_from_dir(
            &src_sess,
            OsStr::new("s-123456-abc-xyz"),
            &dst_crate,
            &id,
            MarkAdoption::ExactOrCaptured(Some(old_mark)),
            false
        ));
        let dst_sess = dst_crate.join("s-123456-abc-xyz");
        assert_eq!(fs::read(dst_sess.join("dep-graph.bin")).unwrap(), expected);
        assert_eq!(
            fs::read(dst_sess.join("query-cache.bin")).unwrap(),
            b"qcache"
        );
        assert!(!dst_sess.join("work-products.bin").exists());
        assert!(!dst_sess.join("metadata.rmeta").exists());
        assert!(!dst_sess.join("cgu.rcgu.o").exists());
        assert!(dst_crate.join("s-123456-abc.lock").is_file());
    }

    #[test]
    fn check_plan_binary_roundtrip_legacy_json_migration_and_rmeta_rescue() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let ws = fs::canonicalize(tmp.path()).unwrap().join("ws");
        let target = ws.join("target");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(ws.join(".git")).unwrap();
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
        )
        .unwrap();
        fs::write(ws.join("Cargo.lock"), "version = 3\n").unwrap();
        fs::write(ws.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        let rmeta_bytes = b"fake-rmeta-payload-v1";
        let rmeta_path = target.join("debug/deps/libdemo-0123456789abcdef.rmeta");
        fs::write(&rmeta_path, rmeta_bytes).unwrap();
        let rmeta_digest = *blake3::hash(rmeta_bytes).as_bytes();

        let store = Store::open_at(cache).unwrap();
        let lock_digest = digest_file_fast(&ws.join("Cargo.lock"), store.stamps());
        let src_digest = digest_file_fast(&ws.join("src/lib.rs"), store.stamps()).unwrap();
        let exe = env::current_exe().unwrap();
        let exe_stamp = program_stamp(&exe, store.stamps()).unwrap();
        // The fixture stands in for a compiler launched by this Cargo.
        // A plan without the inherited incremental setting must fail validation.
        let mut compiler_env = vec![(b"CARGO_PKG_NAME".to_vec(), b"demo".to_vec())];
        if let Some(value) = env::var_os("CARGO_INCREMENTAL") {
            compiler_env.push((b"CARGO_INCREMENTAL".to_vec(), value.as_bytes().to_vec()));
        }
        let plan = CheckPlan {
            version: CHECK_PLAN_VERSION,
            cargo_env: cargo_build_env(),
            by_finds: false,
            selection: [0; 32],
            recorded_at_secs: now_secs(),
            is_clippy: false,
            package_name: "demo".into(),
            package_manifest: PathBuf::from("Cargo.toml"),
            crate_name: "demo".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("src/lib.rs"),
            extra_filename: "-0123456789abcdef".into(),
            produced_rmeta_name: "libdemo-0123456789abcdef.rmeta".into(),
            produced_stem: "libdemo-0123456789abcdef".into(),
            produced_rmeta_digest: Some(rmeta_digest),
            produced_rlib_digest: None,
            profile_deps_rel: PathBuf::from("debug/deps"),
            program: exe,
            rustc_stamp: exe_stamp,
            args: vec![b"--crate-name".to_vec(), b"demo".to_vec()],
            cwd: PathBuf::new(),
            env: compiler_env,
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: vec![SourceEntry {
                rel_path: PathBuf::from("src/lib.rs"),
                digest: src_digest,
            }],
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: vec![GuardFile {
                check: GuardCheck::Contents,
                rel_path: PathBuf::from("Cargo.lock"),
                digest: lock_digest,
            }],
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: target.clone(),
            state_recipe: Some([0x33; 32]),
            is_metadata_only: true,
            captured_inc_mark: Some(*b"12345678"),
            pinned: false,
            marker: Default::default(),
        };

        // 1. Binary JCP3 roundtrip & fast header timestamp peek.
        let bin = plan.encode().unwrap();
        let dec = CheckPlan::decode(&bin).unwrap();
        assert_eq!(dec.package_name, plan.package_name);
        assert_eq!(dec.produced_rmeta_digest, Some(rmeta_digest));
        assert_eq!(dec.produced_rlib_digest, None);
        let mut linked = plan.clone();
        linked.is_metadata_only = false;
        linked.produced_rlib_digest = Some([39; 32]);
        linked.target_alias = Some([83; 32]);
        linked.marker = crate::overlay::PackageMarker::Script;
        let paired = CheckPlan::decode(&linked.encode().unwrap()).unwrap();
        assert_eq!(paired.produced_rlib_digest, linked.produced_rlib_digest);
        assert_eq!(paired.target_alias, linked.target_alias);
        assert_eq!(paired.marker, linked.marker);
        assert_eq!(dec.captured_inc_mark, Some(*b"12345678"));
        assert_eq!(dec.state_recipe, Some([0x33; 32]));
        assert!(!dec.pinned);
        assert_eq!(
            CheckPlan::recorded_at_raw(&crate::wire::decompress_record(&bin, 16 << 20).unwrap()),
            plan.recorded_at_secs
        );

        // Even without a Cargo configuration, earlier plans could
        // treat a workspace-specific artifact as portable.
        for version in [3u32, 4] {
            let mut raw = zstd::bulk::decompress(&bin, 16 << 20).unwrap();
            raw[4..8].copy_from_slice(&version.to_le_bytes());
            if version == 3 {
                raw.truncate(raw.len() - 4);
            }
            assert!(CheckPlan::decode(&zstd::bulk::compress(&raw, 1).unwrap()).is_none());
        }

        // A plan that goes by what a search path finds has a form of its
        // own, which an earlier Jato doesn't read.
        let mut found = plan.clone();
        found.by_finds = true;
        found.guard_files.push(GuardFile {
            check: GuardCheck::Found,
            rel_path: "cc".into(),
            digest: None,
        });
        let stored = found.encode().unwrap();
        let raw = zstd::bulk::decompress(&stored, 16 << 20).unwrap();
        assert!(raw.starts_with(b"JCP4"));
        let read = CheckPlan::decode(&stored).unwrap();
        assert!(read.by_finds && read.eq_fields(&found, false));
        assert!(!read.eq_fields(&plan, false));
        assert_eq!(plan_made_at(&stored), Some(plan.recorded_at_secs));
        // What a later Jato writes behind it is passed over.
        let mut later = raw.clone();
        later.extend_from_slice(b"and more");
        let read = CheckPlan::decode(&zstd::bulk::compress(&later, 1).unwrap()).unwrap();
        assert!(read.eq_fields(&found, false));

        // Verify the `pinned` flag bit round-trips cleanly in JCP3 binary format.
        let mut pinned_plan = plan.clone();
        pinned_plan.pinned = true;
        let pbin = pinned_plan.encode().expect("encode pinned JCP3");
        let pdec = CheckPlan::decode(&pbin).expect("decode pinned JCP3");
        assert!(pdec.pinned);

        // 2. Legacy 0.22.11 JSON plan in SCOPE_REPO seamlessly migrates into
        //    SCOPE_REPO_V2 + SCOPE_REPO_BY_RMETA and deletes legacy key.
        let json_raw = serde_json::to_vec(&plan).unwrap();
        let mut comp = zstd::bulk::Compressor::new(1).unwrap();
        comp.include_checksum(true).unwrap();
        let legacy_json = comp.compress(&json_raw).unwrap();
        let git_dir = crate::ra::git_common_dir(&ws).unwrap();
        // An empty lookup must leave no migration marker. A legacy
        // record received afterwards still needs conversion.
        let unrelated = scope_prefix(SCOPE_REPO, &tmp.path().join("other"));
        store.put_check_plans(&[(&unrelated, b"other")]);
        assert!(store.has_check_plan_prefix(&unrelated));
        assert!(!store.has_check_plan_prefix(&scope_prefix(SCOPE_REPO, &git_dir)));
        ensure_plans_migrated(&store, &ws, Some(&git_dir));
        assert!(
            store
                .get_check_plan(&migrated_sentinel_key(false, &ws))
                .is_none()
        );
        assert!(
            store
                .get_check_plan(&migrated_sentinel_key(true, &git_dir))
                .is_none()
        );
        // A valid plan assigned to the wrong workspace slot, lock
        // epoch or variant cannot contribute a candidate.
        let mut foreign_key = plan_ws_key_v2(&ws, false, &plan.plan_key_hash());
        foreign_key[49] ^= 1;
        let mut wrong_variant = plan_repo_key_v2(
            &git_dir,
            false,
            &plan.lock_hash(),
            &plan.plan_key_hash(),
            &plan.repo_variant_hash(),
        );
        wrong_variant[61] ^= 1;
        for key in [foreign_key.as_slice(), wrong_variant.as_slice()] {
            store.put_check_plans(&[(key, &bin)]);
            let (loaded, lookup) =
                lookup_workspace_plans(&store, &ws, &target, false, &BTreeMap::new());
            assert!(loaded.is_empty(), "misfiled CheckPlan {key:?}");
            assert_eq!(lookup.local + lookup.repo, 1);
            assert_eq!(lookup.rejected, 1);
            assert_eq!(lookup.repo_scope, "matching_lock");
            store.put_check_plans_with_deletes(&[], &[key]);
        }
        let legacy_key = plan_db_key(SCOPE_REPO, &git_dir, &plan.plan_key_hash());
        store.put_check_plans(&[(&legacy_key, &legacy_json)]);

        let empty_bufs = BTreeMap::new();
        let loaded = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert_eq!(loaded.len(), 1, "legacy JSON plan must migrate cleanly");
        assert_eq!(loaded[0].guard_failure, None);
        assert!(loaded[0].live_rmeta_matches);
        assert!(
            store.get_check_plan(&legacy_key).is_none(),
            "legacy SCOPE_REPO key must be deleted after migration"
        );
        assert!(
            store
                .get_check_plan(&plan_rmeta_key(&git_dir, false, &rmeta_digest))
                .is_some(),
            "SCOPE_REPO_BY_RMETA index must be populated during migration"
        );

        // 3. Even if SCOPE_REPO_V2 is emptied, O(1) SCOPE_REPO_BY_RMETA still
        //    rescues a plan whose live `.rmeta` matches on disk.
        let repo_v2_entries = store.list_check_plan_entries(&plan_repo_epoch_prefix_v2(
            &git_dir,
            false,
            &plan.lock_hash(),
        ));
        assert!(!repo_v2_entries.is_empty());
        let del: Vec<&[u8]> = repo_v2_entries.iter().map(|(k, _)| k.as_slice()).collect();
        store.put_check_plans_with_deletes(&[], &del);
        // After the last ordinary variant disappears, the metadata
        // index can be the only way back from a fresh Cargo artifact.
        let ws_key = plan_ws_key_v2(&ws, false, &plan.plan_key_hash());
        let rk = plan_rmeta_key(&git_dir, false, &rmeta_digest);
        store.put_check_plans_with_deletes(&[], &[&ws_key]);
        let fresh = [FreshArtifact {
            manifest: plan.package_manifest.clone(),
            path: rmeta_path.clone(),
        }];
        let refresh = || {
            refresh_fresh_plans(&store, &ws, &target, false, &fresh);
            store.get_check_plan(&ws_key).is_some()
        };
        assert!(load_workspace_plans(&store, &ws, &target, false, &empty_bufs).is_empty());
        let mut expired = plan.clone();
        expired.recorded_at_secs -= PLAN_MAX_AGE_SECS + 1;
        store.put_check_plans(&[(&ws_key, &expired.encode().unwrap())]);
        let (loaded, lookup) = lookup_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert!(loaded.is_empty());
        assert_eq!(lookup.expired, 1);
        assert_eq!(lookup.rejected, 0);
        store.put_check_plans_with_deletes(&[], &[&ws_key]);
        store.put_check_plans(&[(&rk, &expired.encode().unwrap())]);
        assert!(!refresh());
        for case in 0..5 {
            let mut wrong = plan.clone();
            match case {
                0 => wrong.pinned = true,
                1 => wrong.package_manifest = "src/lib.rs".into(),
                2 => wrong.profile_deps_rel = "debug/elsewhere".into(),
                3 => {
                    wrong.guard_files[0].rel_path = "Cargo.toml".into();
                    wrong.guard_files[0].digest = Some([0xaa; 32]);
                }
                _ => {
                    wrong.guard_files[0].check = GuardCheck::Observed;
                    wrong.guard_files[0].digest = Some([0xaa; 32]);
                }
            }
            store.put_check_plans(&[(&rk, &wrong.encode().unwrap())]);
            assert!(!refresh());
        }
        store.put_check_plans(&[(&rk, &plan.encode().unwrap())]);
        fs::write(&rmeta_path, b"wrong metadata").unwrap();
        assert!(!refresh());
        fs::write(&rmeta_path, rmeta_bytes).unwrap();
        let unchanged = fs::read(ws.join("src/lib.rs")).unwrap();
        fs::write(ws.join("src/lib.rs"), "pub fn changed() {}").unwrap();
        assert!(!refresh());
        fs::write(ws.join("src/lib.rs"), unchanged).unwrap();
        assert!(
            refresh(),
            "a fresh verified artifact must restore its plan even without a sibling plan"
        );
        let recovered = store.list_check_plan_entries(&plan_repo_epoch_prefix_v2(
            &git_dir,
            false,
            &plan.lock_hash(),
        ));
        let del: Vec<&[u8]> = recovered.iter().map(|(k, _)| k.as_slice()).collect();
        store.put_check_plans_with_deletes(&[], &del);
        // Put a stale variant in SCOPE_WORKSPACE_V2 with a different digest so
        // `all_rels` knows the rmeta path and rescues the live `.rmeta` in O(1).
        let mut stale = plan.clone();
        stale.produced_rmeta_digest = Some([0xff; 32]);
        let ws_key = plan_ws_key_v2(&ws, false, &stale.plan_key_hash());
        store.put_check_plans(&[(&ws_key, &stale.encode().unwrap())]);
        // A point lookup is only a hint. A valid record filed under
        // someone else's digest must not introduce a second target.
        let key = plan_rmeta_key(&git_dir, false, &rmeta_digest);
        let bytes = plan.encode().unwrap();
        assert!(CheckPlan::decode_for_rmeta(&bytes, true, rmeta_digest).is_none());
        assert!(CheckPlan::decode_for_rmeta(&bytes, false, [0xff; 32]).is_none());
        let mut foreign = stale.clone();
        foreign.crate_name = "foreign".to_owned();
        store.put_check_plans(&[(&key, &foreign.encode().unwrap())]);
        let seen = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert!(!seen.iter().any(|p| p.plan.crate_name == "foreign"));
        // A byte-identical file in another profile is not evidence
        // that Cargo built that other profile in this target.
        foreign.produced_rmeta_digest = Some(rmeta_digest);
        foreign.profile_deps_rel = "release/deps".into();
        store.put_check_plans(&[(&key, &foreign.encode().unwrap())]);
        let seen = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert!(
            !seen.iter().any(|p| p.plan.crate_name == "foreign"),
            "metadata rescue must match the live artifact path"
        );
        foreign.profile_deps_rel = plan.profile_deps_rel.clone();
        foreign.produced_stem.push('b');
        store.put_check_plans(&[(&key, &foreign.encode().unwrap())]);
        let seen = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert!(
            !seen.iter().any(|p| p.plan.crate_name == "foreign"),
            "the artifact name and stem must identify the same dependency"
        );
        store.put_check_plans(&[(&key, &plan.encode().unwrap())]);
        let rescued = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert!(
            rescued
                .iter()
                .any(|p| p.live_rmeta_matches && p.plan.produced_rmeta_digest == Some(rmeta_digest)),
            "SCOPE_REPO_BY_RMETA must rescue evicted live `.rmeta` plan in O(1)"
        );

        // Clippy can need only one of many ordinary rustc artifacts.
        // Its filtered lookup must still rescue the matching live variant.
        let filtered = |stem: &str| {
            lookup_candidates(
                &store,
                &ws,
                &target,
                false,
                &empty_bufs,
                LookupScope::Upstream(&HashSet::from([stem.to_owned()])),
                &|| (None, None),
            )
            .0
        };
        assert!(filtered("libother").is_empty());
        let selected = filtered(&plan.produced_stem);
        assert_eq!(selected.len(), rescued.len());
        assert!(selected.iter().any(|p| p.live_rmeta_matches));

        // Identical repository and workspace records compete again when
        // the lockfile goes missing. Only the repository copy may match.
        store_check_plan(&store, &ws, &plan);
        let local = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        assert_eq!(local.len(), 1);
        assert!(!local[0].relocated && local[0].guard_failure.is_none());
        fs::remove_file(ws.join("Cargo.lock")).unwrap();
        let fallback = load_workspace_plans(&store, &ws, &target, false, &empty_bufs);
        let selected = filtered(&plan.produced_stem);
        assert_eq!(selected.len(), fallback.len());
        assert!(
            selected
                .iter()
                .any(|p| p.relocated && p.guard_failure.is_none())
        );
        assert!(
            fallback
                .iter()
                .any(|p| p.relocated && p.guard_failure.is_none())
        );
    }

    #[test]
    fn member_paths_resolve_symlinks_before_parent_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(ws.join("crates/one")).unwrap();
        fs::write(ws.join("crates/Cargo.toml"), "").unwrap();
        fs::write(ws.join("Cargo.toml"), "").unwrap();
        std::os::unix::fs::symlink("crates/one", ws.join("alias")).unwrap();
        std::os::unix::fs::symlink("crates/Cargo.toml", ws.join("linked")).unwrap();
        for name in [
            "crates/Cargo.toml",
            "crates",
            "alias",
            "alias/../Cargo.toml",
            "linked",
            "crates//./one/",
        ] {
            let path = ws.join(name);
            assert_eq!(
                canonical_member(&path).unwrap().as_os_str(),
                path.canonicalize().unwrap().as_os_str()
            );
        }
        assert!(canonical_member(&ws.join("missing/Cargo.toml")).is_err());
        assert!(canonical_member(&ws.join("Cargo.toml/")).is_err());
    }

    #[test]
    fn override_paths_expose_their_dependencies_even_when_also_members() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("Cargo.toml"),
            "[workspace]\n[workspace.dependencies]\nleaf={path='leaf'}\n[patch.crates-io]\nrenamed={package='leaf',path='leaf'}\n[replace]\n'old:1.0.0'={path='old'}\n").unwrap();
        let mut members = vec![];
        for (name, extra) in [
            (
                "leaf",
                "[target.'cfg(unix)'.dependencies]\nwidget={path='../widget'}",
            ),
            ("old", ""),
            ("widget", "[lib]\nname='custom'"),
            ("other", ""),
        ] {
            let dir = root.join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname='{name}'\n{extra}\n"),
            )
            .unwrap();
            members.push(dir);
        }
        // Discover leaf as a member first, then as a patch.
        let found =
            discover_local_repo_crates(root, &[], members.clone().into_iter(), &BTreeMap::new());
        for exposed in ["leaf", "old", "widget", "custom"] {
            assert!(found.contains(exposed));
            assert!(!found.only_local_edges(exposed));
        }
        assert!(found.only_local_edges("other"));
        let found = discover_local_repo_crates(
            root,
            &[root.join("other")],
            members.into_iter(),
            &BTreeMap::new(),
        );
        assert!(!found.only_local_edges("other"));
    }

    #[test]
    fn only_the_observed_manifest_supplies_cached_declarations() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("Cargo.toml");
        let source = r#"[package]
name = "test-client"
[lib]
name = "custom"
[target.'cfg(unix)'.dependencies]
dep = { package = "widgets", path = "../sibling" }
"#;
        fs::write(&file, source).unwrap();
        let expected = Some(*blake3::hash(source.as_bytes()).as_bytes());
        let declarations = Declarations::read(&file, expected).unwrap();
        assert_eq!(declarations.names, ["test_client", "custom"]);
        assert_eq!(declarations.paths, [PathBuf::from("../sibling")]);
        fs::write(&file, source.replace("sibling", "another")).unwrap();
        assert!(Declarations::read(&file, expected).is_none());
        let current = Declarations::read(&file, None).unwrap();
        assert_eq!(current.paths, [PathBuf::from("../another")]);
    }

    #[test]
    fn diagnostic_plan_requests_leave_known_libraries_and_primary_names_alone() {
        let mut crates = LocalCrates::default();
        for name in ["demo", "lib_name", "fresh"] {
            crates.local.insert(name.into());
            crates.opaque.insert(name.into());
        }
        crates.local.insert("ordinary".into());
        crates.opaque.insert("outside".into());
        let mut lib = example_plan(Path::new("workspace"));
        lib.crate_name = "lib_name".into();
        let mut meta = WorkspaceMetadata::default();
        meta.scripted_libraries
            .extend(["lib_name".to_owned(), "needs_script".to_owned()]);
        let extra = crates.missing_libraries(&[&lib], &meta);
        assert_eq!(extra, ["fresh", "needs_script"]);
        meta.all_pkgs.insert("ordinary".into());
        crates
            .renamed
            .insert(("alternate".into(), "ordinary".into()));
        crates
            .renamed
            .insert(("sibling".into(), "alternate".into()));
        crates
            .local
            .extend(["alternate".into(), "nonmember".into(), "sibling".into()]);
        assert_eq!(
            crates.missing_libraries(&[&lib], &meta),
            ["fresh", "needs_script", "nonmember", "sibling"]
        );
        let request = PlanRecovery::Primary {
            missing: Some(BTreeSet::from(["consumer".to_owned()])),
            extra,
        };
        assert!(request.names(["other"].into_iter()).is_empty());
        assert_eq!(
            request.names(["other", "consumer"].into_iter()),
            ["consumer", "fresh", "needs_script"]
        );
        let oversized = PlanRecovery::Primary {
            missing: None,
            extra: vec!["x".repeat(PLAN_REQUEST_LIMIT)],
        };
        assert_eq!(oversized.names(["consumer"].into_iter()), ["consumer"]);
    }

    #[test]
    fn workspace_member_crates_discovers_members_globs_excludes_and_lib_renames() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::create_dir_all(ws.join("crates/alpha-core")).unwrap();
        fs::create_dir_all(ws.join("crates/beta")).unwrap();
        fs::create_dir_all(ws.join("crates/skipped")).unwrap();
        fs::create_dir_all(ws.join("extra")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            r#"
[workspace]
members = [
    "crates/*", # glob members
    "extra",
]
exclude = ["crates/skipped"]
"#,
        )
        .unwrap();
        fs::write(
            ws.join("crates/alpha-core/Cargo.toml"),
            "[package]\nname = \"alpha-core\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"alpha_custom\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("crates/beta/Cargo.toml"),
            "[package]\nname = \"beta-lib\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("crates/skipped/Cargo.toml"),
            "[package]\nname = \"skipped-lib\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("extra/Cargo.toml"),
            "[package]\nname = \"extra-app\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        for member in [
            "crates/alpha-core",
            "crates/beta",
            "crates/skipped",
            "extra",
        ] {
            fs::create_dir_all(ws.join(member).join("src")).unwrap();
            fs::write(ws.join(member).join("src/lib.rs"), "").unwrap();
        }
        let budget = DiagBudget::new(Instant::now(), None, Duration::from_secs(60), "test");
        let meta = workspace_metadata(ws, None, &budget).unwrap();
        let dirs = || {
            meta.manifest_to_pkg
                .keys()
                .map(|manifest| manifest.parent().unwrap().to_owned())
        };
        let found = discover_local_repo_crates(ws, &[], dirs(), &meta.declarations);
        assert!(!found.incomplete);
        assert!(found.contains("alpha_core"), "{found:?}");
        assert!(found.contains("alpha_custom"), "{found:?}");
        assert!(found.contains("beta_lib"), "{found:?}");
        assert!(found.contains("extra_app"), "{found:?}");
        assert!(!found.contains("skipped_lib"), "{found:?}");

        let found_all = discover_local_repo_crates(
            ws,
            &[ws.join("crates/skipped")],
            dirs(),
            &meta.declarations,
        );
        assert!(!found_all.incomplete);
        assert!(found_all.contains("alpha_core"), "{found_all:?}");
        assert!(found_all.contains("skipped_lib"), "{found_all:?}");
    }

    #[test]
    fn space_and_nested_predicates_do_not_hide_test_attributes() {
        for src in [
            "#[test]",
            "# [ test ]",
            "#[cfg ( test )]",
            "#![cfg(any(target_os = \"none\", test))]",
            "#[cfg_attr(not(test), cfg(any()))]",
            "#[cfg(/* ] */ test)]",
            "# /* */ [test]",
            "#[cfg(all(target_os = \"]\", test))]",
            "#[tokio::test(flavor = \"current_thread\")]",
            "#[cfg(any(/*x*/unix, all(test, not(miri))))]",
            "#[then(regex = r#\"^\"([^\"]+)\" is left$\"#)] fn a() {} #[test] fn b() {}",
            "const QUOTE: char = '\"'; #[test] fn b() {}",
            // Without the end of a literal nothing is known for certain.
            "#[doc = \"] mod test;",
        ] {
            assert!(mentions_test_attribute(src), "{src}");
        }
        for src in [
            "fn test() {}",
            "#[derive(Clone)] struct Latest;",
            "#[cfg(feature = \"test_data\")] fn test() {}",
            "#[allow(unused)] pub fn name(){println!(\"test\");}",
            "#[then(regex = r#\"^\"([^\"]+)\" is (left|found)$\"#)] fn a() {} // a test",
            "#[given(regex = r\"^a test \\[[^\\]]+$\")] fn test() {}",
            "// Not #[test]\nfn test() {}",
            "#[path = \"test.rs\"] mod other; fn a<'a>(x: &'a [u8]) { test(x) }",
        ] {
            assert!(!mentions_test_attribute(src), "{src}");
        }
    }

    #[test]
    fn missing_target_samples_keep_whole_labels_within_the_byte_limit() {
        let first = format!("aa{}", "é".repeat(255));
        let second = "bb".to_owned();
        let missing = MissingTargets::new(&BTreeSet::from([&second, &first]));
        assert_eq!(missing.count, 2);
        assert_eq!(missing.sample, [first]);
    }

    #[test]
    fn diagnostic_learning_requires_plain_cargo_settings() {
        let work = env::current_dir().unwrap();
        let allowed = |s: &str| {
            can_record_plans(
                &s.split_ascii_whitespace()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
                &work,
            )
        };
        for command in [
            "check --all-targets -p app --color always",
            "test --no-run",
            "t --lib",
            "check --workspace --exclude helper --locked -j2",
            "build --bin cli --target-dir=other -papp",
            "check --manifest-path ./Cargo.toml -p app",
            "clippy --manifest-path=Cargo.toml --no-deps",
            "clippy --no-deps --message-format=json -- -D warnings",
        ] {
            assert!(allowed(command), "{command}");
        }
        for command in [
            "test --profile release --no-run",
            "t --lib --all-features",
            "check -qFextra",
            "build -F extra",
            "check --features=x",
            "check --all-features",
            "build --no-default-features",
            "build -qr",
            "check --release",
            "build --profile custom",
            "check --target=other",
            "--config a.toml build",
            "check --config=a.toml",
            "+stable check",
            "bench --no-run",
            "rustc -- --cfg a",
            "clippy -- --cfg one",
            "check -Zunstable-options",
            "check -j --features x",
            "check --manifest-path",
            "check --manifest-path=",
            "check --manifest-path Cargo.toml --manifest-path=Cargo.toml",
            "check --manifest-path=other/Cargo.toml",
            "check --manifest-path Cargo.toml --features x",
            "check --manifest-path=Cargo.toml --profile release",
            "check --manifest-path Cargo.toml --config a.toml",
            "check --manifest-path=Cargo.toml --target=other",
            "check --unknown",
        ] {
            assert!(!allowed(command), "{command}");
        }
    }

    #[test]
    fn extra_args_lint_only_and_dedup_detection() {
        let os = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(extra_args_are_lint_only(&os(&["-D", "warnings"])));
        assert!(extra_args_are_lint_only(&os(&[
            "-Dwarnings",
            "-W",
            "clippy::pedantic",
            "--allow=dead_code",
            "--cap-lints",
            "warn",
        ])));
        assert!(!extra_args_are_lint_only(&os(&["-D"])));
        assert!(!extra_args_are_lint_only(&os(&["-D", "-W"])));
        assert!(!extra_args_are_lint_only(&os(&["--cfg", "foo"])));
        assert!(!extra_args_are_lint_only(&os(&["-C", "opt-level=2"])));

        let plan = CheckPlan {
            version: CHECK_PLAN_VERSION,
            cargo_env: cargo_build_env(),
            by_finds: false,
            selection: [0; 32],
            recorded_at_secs: 0,
            is_clippy: true,
            package_name: "app".into(),
            package_manifest: PathBuf::from("Cargo.toml"),
            crate_name: "app".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("src/lib.rs"),
            extra_filename: String::new(),
            produced_rmeta_name: "libapp.rmeta".into(),
            produced_stem: "libapp".into(),
            produced_rmeta_digest: None,
            produced_rlib_digest: None,
            profile_deps_rel: PathBuf::from("debug/deps"),
            program: PathBuf::from("clippy-driver"),
            rustc_stamp: [0; 32],
            args: vec![
                b"--crate-name".to_vec(),
                b"app".to_vec(),
                b"-D".to_vec(),
                b"warnings".to_vec(),
            ],
            cwd: PathBuf::new(),
            env: Vec::new(),
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: Vec::new(),
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: PathBuf::new(),
            state_recipe: None,
            is_metadata_only: true,
            captured_inc_mark: None,
            pinned: false,
            marker: Default::default(),
        };
        let deny = os(&["-D", "warnings"]);
        assert!(effective_extra_args(&plan, &deny).is_empty());
        let pedantic = os(&["-W", "clippy::pedantic"]);
        assert_eq!(effective_extra_args(&plan, &pedantic), pedantic.as_slice());
    }

    #[test]
    fn diag_budget_soft_goal_reports_once_and_lets_command_finish() {
        assert_eq!(
            format_slow_notice("rustc", 600, 380.24, 64),
            "jato: diag still checking with rustc after 600 s (host load 380.2 on 64 CPUs); letting it finish (pass --timeout SECS for a hard limit)"
        );
        assert_eq!(
            format_slow_notice("clippy", 605, 0.0, 0),
            "jato: diag still checking with clippy after 605 s; letting it finish (pass --timeout SECS for a hard limit)"
        );

        let budget = DiagBudget::new(Instant::now(), None, Duration::from_millis(40), "rustc");
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 0.12; printf 'finished-ok'"]);
        let (st, out, _err) = capture_command_with_budget(cmd, Path::new("/"), &budget)
            .expect("soft goal must not kill");
        assert!(st.success());
        assert_eq!(out, b"finished-ok");
        assert!(budget.was_slow_reported());

        // Subsequent step under the same budget also succeeds cleanly without error.
        budget.check_before_step().unwrap();
        let mut cmd2 = Command::new("sh");
        cmd2.args(["-c", "printf 'second-ok'"]);
        let (st2, out2, _) = capture_command_with_budget(cmd2, Path::new("/"), &budget).unwrap();
        assert!(st2.success());
        assert_eq!(out2, b"second-ok");
    }

    #[test]
    fn a_compiler_is_watched_for_its_metadata_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let (metadata, late) = (dir.path().join("a.rmeta"), dir.path().join("late"));
        let budget = DiagBudget::new(Instant::now(), None, Duration::from_secs(600), "rustc");
        let run = |script: &str, stopped: &AtomicBool, written: &dyn Fn()| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            let watch = Watch {
                stopped,
                metadata: &metadata,
                metadata_written: written,
            };
            capture_observed(cmd, dir.path(), &budget, None, Some(&watch))
        };
        // Long before the end, and once.
        let stopped = AtomicBool::new(false);
        let told = AtomicUsize::new(0);
        let (status, out, err) = run(
            "echo said >&2; : >new; mv new a.rmeta
             until [ -e told ]; do sleep 0.01; done; sleep 0.3; echo out; exit 3",
            &stopped,
            &|| {
                told.fetch_add(1, Ordering::Relaxed);
                fs::write(dir.path().join("told"), "").unwrap();
            },
        )
        .unwrap();
        assert_eq!((status.code(), &*out), (Some(3), &b"out\n"[..]));
        assert_eq!(err, b"said\n");
        assert_eq!(told.load(Ordering::Relaxed), 1);
        // Stopped: the process and what it started are gone.
        let begun = Instant::now();
        let script = "(sleep 1; : >late) & sleep 600; : >late";
        let error = run(script, &stopped, &|| stopped.store(true, Ordering::Release));
        assert_eq!(error.unwrap_err().to_string(), NOT_WANTED);
        assert!(begun.elapsed() < Duration::from_secs(300));
        thread::sleep(Duration::from_millis(1500));
        assert!(!late.exists());
    }

    #[test]
    fn new_metadata_is_read_while_it_gets_other_names() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("cache")).unwrap();
        let (path, other) = (dir.path().join("a.rmeta"), dir.path().join("first"));
        let bytes = vec![7; 1 << 20];
        fs::write(&path, &bytes).unwrap();
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                while !stopped.load(Ordering::Relaxed) {
                    fs::hard_link(&path, &other).unwrap();
                    fs::remove_file(&other).unwrap();
                }
            });
            for _ in 0..200 {
                let digest = digest_new_metadata(&path, store.stamps()).unwrap();
                assert_eq!(digest, *blake3::hash(&bytes).as_bytes());
            }
            stopped.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn compilers_are_heard_as_they_go_and_stopped_with_their_owner() {
        let ended = AtomicUsize::new(0);
        thread::scope(|scope| {
            let mut compilers = Compilers::new(scope);
            let (go, wait) = mpsc::channel::<()>();
            let wait = std::sync::Mutex::new(wait);
            compilers.start(vec![(7, "a"), (8, "b")], 1, move |item, _, written| {
                written();
                if *item == "b" {
                    wait.lock().unwrap().recv().unwrap();
                }
                item.len()
            });
            while !compilers.has_metadata.contains(&8) {
                compilers.listen().unwrap();
            }
            // One thread for both, so the first has ended and the second not.
            assert_eq!(compilers.answers.remove(&7), Some(1));
            assert!(!compilers.answers.contains_key(&8));
            // Others are started meanwhile, one that never ends by itself.
            let ended = &ended;
            compilers.start(vec![(9, "c")], 4, move |_, stopped, written| {
                written();
                while !stopped.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
                ended.fetch_add(1, Ordering::Relaxed);
                0
            });
            while !compilers.has_metadata.contains(&9) {
                compilers.listen().unwrap();
            }
            go.send(()).unwrap();
            while !compilers.answers.contains_key(&8) {
                compilers.listen().unwrap();
            }
            // A thread that panics is heard as well, and waited for by nobody.
            compilers.start(vec![(10, "d")], 4, |_, _, _| panic!("on purpose"));
            let error = compilers.listen().unwrap_err();
            assert_eq!(error.to_string(), "a diagnostic worker failed");
        });
        assert_eq!(ended.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn diag_budget_collects_nonzero_exit_with_or_without_pidfd() {
        for use_fd in [true, false] {
            let budget = DiagBudget::new(Instant::now(), Some(10), Duration::ZERO, "rustc");
            let mut child = Command::new("sh")
                .args(["-c", "exit 7"])
                .process_group(0)
                .spawn()
                .unwrap();
            let fd = if use_fd {
                crate::command::child_exit_fd(&child)
            } else {
                None
            };
            let status = wait_for_diagnostic(&mut child, &budget, fd).unwrap();
            assert_eq!(status.code(), Some(7));
            assert!(!budget.was_slow_reported());
            assert_eq!(child.try_wait().unwrap(), Some(status));
        }
    }

    #[test]
    fn diagnostic_probe_results_share_one_bounded_write_across_waves() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let version = store.data_version();
        let mut marks = ProbeMarks::default();
        for idx in 0..65u8 {
            marks.push(&store, format!("identity-{idx}"), vec![idx; 76]);
        }
        assert_eq!(store.data_version(), version);
        marks.flush(&store);
        marks.flush(&store);
        assert_eq!(store.data_version(), version + 1);
        for idx in 0..65u8 {
            let key = format!("identity-{idx}");
            let (_, bytes) = store
                .get_aux(crate::index::AUX_KIND_MARK, key.as_bytes())
                .unwrap();
            assert_eq!(bytes, vec![idx; 76]);
        }

        for idx in 0..crate::cas::COMPILER_MARK_BATCH {
            marks.push(&store, format!("item-{idx}"), vec![0; 8]);
        }
        assert!(marks.records.is_empty());
        assert_eq!(store.data_version(), version + 2);
        marks.push(&store, "large".into(), vec![1; 40 * 1024]);
        marks.push(&store, "second".into(), vec![2; 40 * 1024]);
        assert_eq!(marks.records.len(), 1);
        assert_eq!(store.data_version(), version + 3);
        marks.flush(&store);
        assert_eq!(store.data_version(), version + 4);
    }

    #[test]
    fn failed_probe_does_not_poison_sibling_compiler_identities() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let source = tmp.path().join("identity.rs");
        fs::write(&source, "pub fn identity() {}\n").unwrap();
        let mut probes = Vec::new();
        for idx in 0..2 {
            let scratch = tempfile::tempdir_in(tmp.path()).unwrap();
            let (dirs, commands) =
                crate::command::prepare_mark_probes(scratch.path(), |dir, other| {
                    if idx == 0 && other {
                        return Some(Command::new("false"));
                    }
                    let mut cmd = Command::new("rustc");
                    cmd.arg(&source)
                        .args(["--crate-type=lib", "--emit=metadata"]);
                    IncIdentity::prepare_command(dir, other, cmd)
                })
                .unwrap();
            probes.push(DiagIncProbe {
                idx,
                key: format!("identity-{idx}"),
                _scratch: scratch,
                dirs,
                commands: commands.map(|c| (c, false)),
            });
        }
        let mut ids = HashMap::new();
        let budget = DiagBudget::from_cli(Instant::now(), None, false);
        let mut marks = ProbeMarks::default();
        run_inc_probes(&store, &mut marks, &mut probes, &mut ids, &budget, 4).unwrap();
        assert_eq!(marks.records.len(), 1);
        marks.flush(&store);
        assert_eq!(ids.len(), 1);
        assert!(ids[&1].dir_name.starts_with("identity-"));
        assert!(
            store
                .get_aux(crate::index::AUX_KIND_MARK, b"identity-0")
                .is_none()
        );
        let (_, value) = store
            .get_aux(crate::index::AUX_KIND_MARK, b"identity-1")
            .unwrap();
        assert_eq!(IncIdentity::decode(&value).unwrap().mark, ids[&1].mark);
    }

    #[test]
    fn diagnostic_deadline_reaps_compiler_probes_and_their_children() {
        use std::io::Read;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::at(tmp.path().join("cache")).unwrap();
        let mut readers = Vec::new();
        let commands = std::array::from_fn(|_| {
            let (rx, tx) = UnixStream::pair().unwrap();
            readers.push(rx);
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "sleep 30 & wait"])
                .stdout(std::process::Stdio::from(OwnedFd::from(tx)));
            (cmd, false)
        });
        let mut probes = vec![DiagIncProbe {
            idx: 0,
            key: "hung".into(),
            _scratch: tempfile::tempdir_in(tmp.path()).unwrap(),
            dirs: Default::default(),
            commands,
        }];
        let mut ids = HashMap::new();
        let started = Instant::now();
        let budget = DiagBudget::from_cli(started, Some(1), false);
        let err = run_inc_probes(
            &store,
            &mut ProbeMarks::default(),
            &mut probes,
            &mut ids,
            &budget,
            2,
        )
        .unwrap_err();
        assert!(err.to_string().contains("timed out after 1 s"), "{err:#}");
        assert!(ids.is_empty());
        // Close the copies held by the parent. A surviving grandchild
        // would keep its stdout open even after its shell is reaped.
        drop(probes);
        for mut rx in readers {
            rx.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            assert_eq!(rx.read(&mut [0]).unwrap(), 0);
        }
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn diag_budget_explicit_timeout_kills_and_bails() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::ExitStatusExt;

        // Start the budget only once the shell has a child of its own.
        // Its child waits for input we never send. If it survives to
        // the socket timeout, it reports that before closing the socket.
        let (mut parent, peer) = UnixStream::pair().unwrap();
        for socket in [&parent, &peer] {
            socket
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
        }
        let mut child = Command::new("sh")
            .args([
                "-c",
                "exec 3<&0; (printf r; read -r line <&3; printf survived) & wait",
            ])
            .process_group(0)
            .stdin(Stdio::from(OwnedFd::from(peer.try_clone().unwrap())))
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .spawn()
            .unwrap();
        let mut ready = [0];
        parent.read_exact(&mut ready).unwrap();
        assert_eq!(&ready, b"r");
        let completion = crate::command::child_exit_fd(&child);
        let started = Instant::now();
        let budget = DiagBudget::new(started, Some(1), Duration::from_millis(10), "rustc");
        let err = wait_for_diagnostic(&mut child, &budget, completion)
            .expect_err("explicit --timeout must abort");
        assert!(
            err.to_string()
                .contains("timed out after 1 s checking with rustc"),
            "unexpected error: {err:#}"
        );
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(!budget.was_slow_reported());
        let rc = unsafe { libc::waitpid(child.id() as i32, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(rc, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert_eq!(parent.read(&mut [0]).unwrap(), 0);

        // A later step must receive the same timeout before trying to
        // execute this invalid program.
        let late =
            capture_command_with_budget(Command::new("/"), Path::new("/"), &budget).unwrap_err();
        assert_eq!(late.to_string(), err.to_string());
    }

    #[test]
    fn live_archive_requires_exact_content_after_stamp_loss() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("cache")).unwrap();
        let path = dir.path().join("libdep.rlib");
        let expected = *blake3::hash(b"good").as_bytes();
        let matches = |read| live_dependency_matches(&path, 4, expected, store.stamps(), read);
        fs::write(&path, b"fake").unwrap();
        assert!(!matches(true));
        fs::write(&path, b"good").unwrap();
        assert!(!matches(false));
        crate::stamps::wait_for_stable_stamp(&path);
        assert!(matches(true));
        assert!(matches(false));
        let link = dir.path().join("symlink.rlib");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(!live_dependency_matches(
            &link,
            4,
            expected,
            store.stamps(),
            true
        ));
    }

    #[test]
    fn needed_libraries_count_where_they_stand_or_are_copied_once() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let store = Store::at(cache.clone()).unwrap();
        let (live, overlay) = (dir.path().join("live"), dir.path().join("overlay"));
        fs::create_dir_all(&live).unwrap();
        let object = |bytes: &[u8]| {
            let digest = *blake3::hash(bytes).as_bytes();
            let at = crate::cas::object_path(&cache, &digest, false);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(at, bytes).unwrap();
            digest
        };
        fn wanted(rel: &str, digest: Digest) -> NeededFile<'static> {
            NeededFile {
                rel: rel.into(),
                digest,
                size: 4,
                mode: 0o644,
                replace: false,
                unverified: false,
                crate_name: "app",
            }
        }
        let place = |needed: &[NeededFile<'_>]| {
            place_needed_files(&store, needed, &live, &overlay)
                .unwrap()
                .map_err(|(file, failure)| (file.rel.clone(), file.digest, failure))
        };

        // More of them than there are threads, each wanted by two crates.
        let mut needed = Vec::new();
        let mut copies = BTreeMap::new();
        for _ in 0..2 {
            for n in 0..60 {
                let (rel, bytes) = (format!("deps/lib{n}.rmeta"), format!("{n:04}"));
                let digest = object(bytes.as_bytes());
                if n % 3 == 0 {
                    copies.insert(PathBuf::from(&rel), digest);
                } else {
                    fs::create_dir_all(live.join("deps")).unwrap();
                    fs::write(live.join(&rel), &bytes).unwrap();
                }
                needed.push(wanted(&rel, digest));
            }
        }
        crate::stamps::wait_for_stable_stamp(&live.join("deps/lib59.rmeta"));
        let copied: BTreeMap<_, _> = place(&needed).unwrap().into_iter().collect();
        assert_eq!(copied, copies);
        for n in 0..60 {
            let at = overlay.join(format!("deps/lib{n}.rmeta"));
            let bytes = fs::read_to_string(&at).ok();
            assert_eq!(bytes, (n % 3 == 0).then(|| format!("{n:04}")), "{at:?}");
        }

        // What another compilation left in the place doesn't count.
        let standing = needed[1].digest;
        let mut other = wanted("deps/lib1.rmeta", standing);
        other.replace = true;
        assert_eq!(place(&[other]).unwrap().len(), 1);

        // A library of the workspace counts where it stands and is never copied.
        let unverified = |rel: &str, digest| NeededFile {
            unverified: true,
            ..wanted(rel, digest)
        };
        assert!(
            place(&[unverified("deps/lib2.rmeta", needed[2].digest)])
                .unwrap()
                .is_empty()
        );
        let absent = PathBuf::from("deps/lib3.rmeta");
        assert_eq!(
            place(&[unverified("deps/lib3.rmeta", needed[3].digest)]),
            Err((absent, needed[3].digest, NeededFailure::Unverified))
        );

        // The first that fails is the one that is named.
        let gone = |n: u8| wanted(&format!("deps/gone{n}.rmeta"), [n; 32]);
        let several: Vec<_> = (1..40).map(gone).collect();
        assert_eq!(
            place(&several),
            Err(("deps/gone1.rmeta".into(), [1; 32], NeededFailure::Missing))
        );
        let two = [
            wanted("deps/new.rmeta", needed[0].digest),
            wanted("deps/new.rmeta", needed[4].digest),
        ];
        assert_eq!(
            place(&two),
            Err((
                "deps/new.rmeta".into(),
                needed[4].digest,
                NeededFailure::Conflict
            ))
        );
        assert!(place(&[]).unwrap().is_empty());
    }

    #[test]
    fn diag_refuses_unverified_workspace_dep_and_increments_guard_counter() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = fs::canonicalize(tmp.path()).unwrap();
        let target = ws.join("target");
        fs::create_dir_all(ws.join("app/src")).unwrap();
        fs::create_dir_all(ws.join("vdep/src")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"vdep\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        fs::write(
            ws.join("app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(ws.join("app/src/lib.rs"), "pub fn f() -> u32 { 1 }\n").unwrap();
        fs::write(
            ws.join("vdep/Cargo.toml"),
            "[package]\nname = \"vdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(ws.join("vdep/src/lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();

        let fake_rustc = ws.join("fake-rustc");
        fs::write(&fake_rustc, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut store = Store::at(ws.join("cache")).unwrap();
        let stamp = program_stamp(&fake_rustc, store.stamps()).unwrap();
        let vdep_src_digest =
            digest_file_fast(&ws.join("vdep/src/lib.rs"), store.stamps()).unwrap();
        let app_src_digest = digest_file_fast(&ws.join("app/src/lib.rs"), store.stamps()).unwrap();

        // Match the caller's incremental override, just as recording a
        // compiler plan would, so the test reaches its upstream guard.
        let inherited_env = || {
            env::var_os("CARGO_INCREMENTAL")
                .into_iter()
                .map(|v| (b"CARGO_INCREMENTAL".to_vec(), v.as_bytes().to_vec()))
                .collect()
        };
        // Clean `vdep` plan under stem `libvdep-bbbb2222bbbb2222`.
        let vdep_plan = CheckPlan {
            version: CHECK_PLAN_VERSION,
            cargo_env: cargo_build_env(),
            by_finds: false,
            selection: [0; 32],
            recorded_at_secs: now_secs(),
            is_clippy: false,
            package_name: "vdep".into(),
            package_manifest: PathBuf::from("vdep/Cargo.toml"),
            crate_name: "vdep".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("vdep/src/lib.rs"),
            extra_filename: "-bbbb2222bbbb2222".into(),
            produced_rmeta_name: "libvdep-bbbb2222bbbb2222.rmeta".into(),
            produced_stem: "libvdep-bbbb2222bbbb2222".into(),
            produced_rmeta_digest: Some([0x22; 32]),
            produced_rlib_digest: None,
            profile_deps_rel: PathBuf::from("debug/deps"),
            program: fake_rustc.clone(),
            rustc_stamp: stamp,
            args: Vec::new(),
            cwd: PathBuf::new(),
            env: inherited_env(),
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: vec![SourceEntry {
                rel_path: PathBuf::from("vdep/src/lib.rs"),
                digest: vdep_src_digest,
            }],
            externs: Vec::new(),
            target_deps: Vec::new(),
            guard_files: Vec::new(),
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: target.clone(),
            state_recipe: None,
            is_metadata_only: true,
            captured_inc_mark: None,
            pinned: false,
            marker: Default::default(),
        };
        // `app` plan whose `target_deps` references a DIFFERENT stem for `vdep`
        // (`libvdep-aaaa1111aaaa1111.rmeta`) that is missing on disk. We
        // must refuse to materialize `dep.digest` and increment
        // `unverified_ws_dep_fallback`.
        let app_plan = CheckPlan {
            version: CHECK_PLAN_VERSION,
            cargo_env: cargo_build_env(),
            by_finds: false,
            selection: [0; 32],
            recorded_at_secs: now_secs(),
            is_clippy: false,
            package_name: "app".into(),
            package_manifest: PathBuf::from("app/Cargo.toml"),
            crate_name: "app".into(),
            target_kind: "lib".into(),
            test_harness: false,
            crate_root: PathBuf::from("app/src/lib.rs"),
            extra_filename: "-cccc3333cccc3333".into(),
            produced_rmeta_name: "libapp-cccc3333cccc3333.rmeta".into(),
            produced_stem: "libapp-cccc3333cccc3333".into(),
            produced_rmeta_digest: Some([0x33; 32]),
            produced_rlib_digest: None,
            profile_deps_rel: PathBuf::from("debug/deps"),
            program: fake_rustc,
            rustc_stamp: stamp,
            args: Vec::new(),
            cwd: PathBuf::new(),
            env: inherited_env(),
            env_defaults: Vec::new(),
            required_overrides: Vec::new(),
            out_dir_rel: None,
            sources: vec![SourceEntry {
                rel_path: PathBuf::from("app/src/lib.rs"),
                digest: app_src_digest,
            }],
            externs: Vec::new(),
            target_deps: vec![TargetDep {
                rel_path: PathBuf::from("debug/deps/libvdep-aaaa1111aaaa1111.rmeta"),
                digest: [0x99; 32],
                size: 128,
                mode: 0o644,
            }],
            guard_files: Vec::new(),
            watched_env: Vec::new(),
            target_alias: None,
            captured_target_dir: target,
            state_recipe: None,
            is_metadata_only: true,
            captured_inc_mark: None,
            pinned: false,
            marker: Default::default(),
        };
        store_check_plan(&store, &ws, &vdep_plan);
        store_check_plan(&store, &ws, &app_plan);

        let budget = DiagBudget::new(Instant::now(), Some(30), Duration::from_secs(600), "rustc");
        let outcome = try_direct_diag(
            &mut store,
            &ws,
            &ws,
            None,
            DiagnosticFiles {
                present: &[ws.join("app/src/lib.rs")],
                check_owners: false,
                named: false,
            },
            &[],
            false,
            false,
            false,
            false,
            None,
            &mut None,
            2,
            &budget,
            &BTreeMap::new(),
            None,
        )
        .unwrap();
        match outcome {
            DirectOutcome::Fallback(fallback) => {
                assert_eq!(fallback.reason, "missing upstream workspace CheckPlan");
                assert_eq!(fallback.upstream_crate.as_deref(), Some("vdep"));
                assert_eq!(fallback.upstream_reason, Some("transitive_artifact"));
            }
            _ => {
                panic!("expected Fallback refusing unverified ws dep");
            }
        }
        let stats = store.stats(false).unwrap();
        assert_eq!(
            stats.counters.get("unverified_ws_dep_fallback").copied(),
            Some(1)
        );

        // A probed sibling `.rmeta` for an exclusively proc-macro crate is
        // benign only when the same plan also observed that proc-macro's `.so`
        // in the same directory and that `.so` stem is tracked in `by_stem`.
        let mut mac_plan = example_plan(&ws);
        mac_plan.package_name = "mac".into();
        mac_plan.crate_name = "mac".into();
        mac_plan.target_kind = "proc-macro".into();
        mac_plan.produced_stem = "libmac-7be8d8e2f9450369".into();
        mac_plan.produced_rmeta_name = "libmac-7be8d8e2f9450369.so".into();
        let mut app_plan = example_plan(&ws);
        app_plan.target_deps = vec![
            TargetDep {
                rel_path: PathBuf::from("debug/deps/libmac-6dd685d4ecb2d472.rmeta"),
                digest: [1; 32],
                size: 100,
                mode: 0o644,
            },
            TargetDep {
                rel_path: PathBuf::from("debug/deps/libmac-7be8d8e2f9450369.so"),
                digest: [2; 32],
                size: 200,
                mode: 0o755,
            },
        ];
        let plans_arr = [&mac_plan, &app_plan];
        let mut by_stem = HashMap::new();
        by_stem.insert(mac_plan.produced_stem.clone(), 0usize);
        let empty_non_pm = BTreeSet::new();
        assert!(is_probed_proc_macro_rmeta(
            &app_plan,
            Path::new("debug/deps/libmac-6dd685d4ecb2d472.rmeta"),
            &plans_arr,
            &by_stem,
            &empty_non_pm,
        ));
        // Fails closed when a non-proc-macro library shares the crate name.
        let non_pm: BTreeSet<String> = ["mac".to_owned()].into_iter().collect();
        assert!(!is_probed_proc_macro_rmeta(
            &app_plan,
            Path::new("debug/deps/libmac-6dd685d4ecb2d472.rmeta"),
            &plans_arr,
            &by_stem,
            &non_pm,
        ));
        // Fails closed when the `.so` is in a different directory, not tracked,
        // or the probed file is not an `.rmeta`.
        assert!(!is_probed_proc_macro_rmeta(
            &app_plan,
            Path::new("debug/other/libmac-6dd685d4ecb2d472.rmeta"),
            &plans_arr,
            &by_stem,
            &empty_non_pm,
        ));
        assert!(!is_probed_proc_macro_rmeta(
            &app_plan,
            Path::new("debug/deps/libmac-6dd685d4ecb2d472.rlib"),
            &plans_arr,
            &by_stem,
            &empty_non_pm,
        ));
        assert!(!is_probed_proc_macro_rmeta(
            &app_plan,
            Path::new("debug/deps/libmac-6dd685d4ecb2d472.rmeta"),
            &plans_arr,
            &HashMap::new(),
            &empty_non_pm,
        ));
    }

    #[test]
    fn redundant_check_plan_writes_are_skipped_until_changed_or_stale() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_at(tmp.path().join("cache")).unwrap();
        let writes = || store.stamps().index_writers()["check_plans"].writes;

        // 1. Git repository with two sibling worktrees sharing one `.git`.
        let wt1 = tmp.path().join("wt1");
        let wt2 = tmp.path().join("wt2");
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
        let mut p1 = example_plan(&wt1);
        p1.recorded_at_secs = base_ts;
        p1.produced_rmeta_digest = Some([0x44; 32]);
        p1.captured_target_dir = wt1.join("target");
        p1.captured_inc_mark = Some([1; 8]);

        let mut w1 = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt1, p1.clone(), false, &mut w1);
        assert_eq!(
            w1.keys.len(),
            3,
            "cold git write should populate ws/repo/rmeta"
        );
        store.put_unit_plans(&[w1]);
        assert_eq!(writes(), 1);

        // Repeat in wt1 with only a newer timestamp within REFRESH_AFTER -> 0 writes.
        let mut p1_repeat = p1.clone();
        p1_repeat.recorded_at_secs = base_ts + 60;
        let mut w1_repeat = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt1, p1_repeat, true, &mut w1_repeat);
        assert!(w1_repeat.keys.is_empty() && w1_repeat.deletes.is_empty());
        assert!(w1_repeat.encoded.is_empty());
        store.put_unit_plans(&[w1_repeat]);
        assert_eq!(writes(), 1);

        // Sibling worktree wt2 with its own live target dir and mark only writes its own ws_key,
        // without ping-ponging repo_key or rmeta_key.
        let mut p2 = p1.clone();
        p2.recorded_at_secs = base_ts + 120;
        p2.captured_target_dir = wt2.join("target");
        p2.captured_inc_mark = Some([2; 8]);
        let mut w2 = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt2, p2.clone(), false, &mut w2);
        assert_eq!(
            w2.keys,
            vec![plan_ws_key_v2(&wt2, p2.is_clippy, &p2.plan_key_hash()).to_vec()],
            "sibling worktree should not rewrite shared repo/rmeta keys"
        );
        store.put_unit_plans(&[w2]);
        assert_eq!(writes(), 2);

        // Repeat in wt2 within REFRESH_AFTER -> 0 writes.
        let mut p2_repeat = p2.clone();
        p2_repeat.recorded_at_secs = base_ts + 180;
        let mut w2_repeat = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt2, p2_repeat, false, &mut w2_repeat);
        assert!(w2_repeat.keys.is_empty() && w2_repeat.deletes.is_empty());
        store.put_unit_plans(&[w2_repeat]);
        assert_eq!(writes(), 2);

        // If wt1's target directory is deleted (and state_recipe is None), wt2 refreshes
        // the shared repo/rmeta rows so future worktrees keep a live incremental dir.
        fs::remove_dir_all(wt1.join("target")).unwrap();
        let mut p2_live = p2.clone();
        p2_live.recorded_at_secs = base_ts + 240;
        let mut w2_live = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt2, p2_live, false, &mut w2_live);
        assert_eq!(
            w2_live.keys.len(),
            2,
            "deleted target dir must refresh shared repo and rmeta keys"
        );
        store.put_unit_plans(&[w2_live]);
        assert_eq!(writes(), 3);

        // Advancing past REFRESH_AFTER refreshes all 3 keys.
        let mut p2_aged = p2.clone();
        p2_aged.recorded_at_secs = base_ts + crate::plans::REFRESH_AFTER + 240;
        let mut w2_aged = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt2, p2_aged, false, &mut w2_aged);
        assert_eq!(w2_aged.keys.len(), 3);
        store.put_unit_plans(&[w2_aged]);
        assert_eq!(writes(), 4);

        // Changing a real field writes immediately even within REFRESH_AFTER.
        let mut p2_changed = p2.clone();
        p2_changed.recorded_at_secs = base_ts + crate::plans::REFRESH_AFTER + 300;
        p2_changed.pinned = true;
        let mut w2_changed = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &wt2, p2_changed, false, &mut w2_changed);
        assert_eq!(w2_changed.keys.len(), 3);

        // 2. Non-git workspace also skips redundant writes until changed or stale.
        let nongit = tmp.path().join("nongit");
        fs::create_dir_all(nongit.join("target")).unwrap();
        let mut ng = example_plan(&nongit);
        ng.recorded_at_secs = base_ts;
        let mut wn1 = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &nongit, ng.clone(), false, &mut wn1);
        assert_eq!(wn1.keys.len(), 1);
        store.put_unit_plans(&[wn1]);
        assert_eq!(writes(), 5);

        let mut ng_repeat = ng.clone();
        ng_repeat.recorded_at_secs = base_ts + 30;
        let mut wn2 = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &nongit, ng_repeat, false, &mut wn2);
        assert!(wn2.keys.is_empty() && wn2.deletes.is_empty());
        store.put_unit_plans(&[wn2]);
        assert_eq!(writes(), 5);

        let mut ng_aged = ng.clone();
        ng_aged.recorded_at_secs = base_ts + crate::plans::REFRESH_AFTER;
        let mut wn3 = crate::cas::PlanWrite::default();
        prepare_check_plan(&store, &nongit, ng_aged, false, &mut wn3);
        assert_eq!(wn3.keys.len(), 1);
    }

    #[test]
    fn pre_wave_unverified_upstream_detects_opaque_and_transitive_reads_before_waves() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        let target = ws.join("target");
        fs::create_dir_all(target.join("debug/deps")).unwrap();

        let make_lib = |name: &str, stem: &str| {
            let mut p = example_plan(&ws);
            p.package_name = name.into();
            p.crate_name = name.into();
            p.produced_stem = stem.into();
            p.produced_rmeta_name = format!("{stem}.rmeta");
            p.profile_deps_rel = PathBuf::from("debug/deps");
            p
        };

        let core = make_lib("core_lib", "libcore_lib-1111111111111111");
        let mut mid = make_lib("mid_lib", "libmid_lib-2222222222222222");
        mid.externs.push(PlanExtern {
            name: "core_lib".into(),
            target_rel: PathBuf::from("debug/deps/libcore_lib-1111111111111111.rmeta"),
            stem: core.produced_stem.clone(),
        });
        let mut app = make_lib("app_lib", "libapp_lib-3333333333333333");
        app.externs.push(PlanExtern {
            name: "mid_lib".into(),
            target_rel: PathBuf::from("debug/deps/libmid_lib-2222222222222222.rmeta"),
            stem: mid.produced_stem.clone(),
        });
        app.externs.push(PlanExtern {
            name: "bridge".into(),
            target_rel: PathBuf::from("debug/deps/libbridge-9999999999999999.rmeta"),
            stem: "libbridge-9999999999999999".into(),
        });
        app.target_deps.push(TargetDep {
            rel_path: PathBuf::from("debug/deps/libcore_lib-1111111111111111.rmeta"),
            digest: [7; 32],
            size: 10,
            mode: 0o644,
        });

        let plans = [&core, &mid, &app];
        let by_stem: HashMap<String, usize> = plans
            .iter()
            .enumerate()
            .map(|(i, p)| (p.produced_stem.clone(), i))
            .collect();
        let all: BTreeSet<usize> = [0, 1, 2].into_iter().collect();
        let empty_expected = HashMap::new();

        // 1. All-local edges keep direct waves enabled even with an opaque registry dep.
        let mut local_only = LocalCrates::default();
        for name in ["core_lib", "mid_lib", "app_lib"] {
            local_only.local.insert(name.into());
        }
        let core_art = target.join(core.artifact_path());
        fs::write(&core_art, b"old rmeta").unwrap();
        assert_eq!(
            pre_wave_unverified_upstream(
                true,
                &all,
                &all,
                &plans,
                &by_stem,
                &empty_expected,
                &target,
                || &local_only,
            ),
            None
        );

        // 2. With opaque_unknown (e.g. inherited patch manifest) and old artifact on disk,
        //    transitive app -> mid -> core falls back pre-wave with core_lib.
        let mut opaque_unknown = local_only.clone();
        opaque_unknown.opaque_unknown = true;
        assert_eq!(
            pre_wave_unverified_upstream(
                true,
                &all,
                &all,
                &plans,
                &by_stem,
                &empty_expected,
                &target,
                || &opaque_unknown,
            ),
            Some("core_lib")
        );
        // Without an opaque dep in closure, no pre-wave fallback triggers.
        assert_eq!(
            pre_wave_unverified_upstream(
                false,
                &all,
                &all,
                &plans,
                &by_stem,
                &empty_expected,
                &target,
                || &opaque_unknown,
            ),
            None
        );
        // Direct --extern only (mid -> core, without app) still stays direct.
        let direct_only: BTreeSet<usize> = [0, 1].into_iter().collect();
        assert_eq!(
            pre_wave_unverified_upstream(
                true,
                &direct_only,
                &direct_only,
                &plans,
                &by_stem,
                &empty_expected,
                &target,
                || &opaque_unknown,
            ),
            None
        );

        // 3. Removing the live target artifact allows local chain app -> mid -> core in a cold
        //    target, while a purely opaque edge (client -> bridge -> widget) STILL falls back
        //    pre-wave even in an empty target!
        fs::remove_file(&core_art).unwrap();
        assert_eq!(
            pre_wave_unverified_upstream(
                true,
                &all,
                &all,
                &plans,
                &by_stem,
                &empty_expected,
                &target,
                || &opaque_unknown,
            ),
            None
        );

        let mut client = make_lib("client", "libclient-4444444444444444");
        client.externs.push(PlanExtern {
            name: "bridge".into(),
            target_rel: PathBuf::from("debug/deps/libbridge-9999999999999999.rmeta"),
            stem: "libbridge-9999999999999999".into(),
        });
        client.target_deps.push(TargetDep {
            rel_path: PathBuf::from("debug/deps/libcore_lib-1111111111111111.rmeta"),
            digest: [7; 32],
            size: 10,
            mode: 0o644,
        });
        let opaque_plans = [&core, &client];
        let opaque_stems: HashMap<String, usize> = opaque_plans
            .iter()
            .enumerate()
            .map(|(i, p)| (p.produced_stem.clone(), i))
            .collect();
        let pair: BTreeSet<usize> = [0, 1].into_iter().collect();
        let mut patched = local_only.clone();
        patched.opaque.insert("core_lib".into());
        assert_eq!(
            pre_wave_unverified_upstream(
                true,
                &pair,
                &pair,
                &opaque_plans,
                &opaque_stems,
                &empty_expected,
                &target,
                || &patched,
            ),
            Some("core_lib")
        );

        // 4. Clean CAS-shadowed `expected_ws_rmeta` with a stale artifact on disk and
        //    `!only_local_edges` also falls back pre-wave.
        fs::write(&core_art, b"stale rmeta").unwrap();
        let mut expected = HashMap::new();
        expected.insert(core.artifact_path(), ([8; 32], 10, 0o644));
        let only_app: BTreeSet<usize> = [2].into_iter().collect();
        assert_eq!(
            pre_wave_unverified_upstream(
                true,
                &only_app,
                &all,
                &plans,
                &by_stem,
                &expected,
                &target,
                || &opaque_unknown,
            ),
            Some("core_lib")
        );
    }

    #[test]
    fn seed_overlay_inc_restates_shown_mark_and_guards_marker_and_forget() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache");
        let store = Store::at(cache_dir.clone()).unwrap();
        let Some(target_mp) = crate::mount::available(&store.dir) else {
            return;
        };
        let work_mp = crate::mount::work_mountpoint(&target_mp);

        let ws = tmp.path().join("ws");
        let target = ws.join("target");
        let other_target = tmp.path().join("other/target");
        fs::create_dir_all(ws.join("src")).unwrap();
        fs::create_dir_all(target.join("debug/incremental")).unwrap();
        fs::create_dir_all(&other_target).unwrap();
        fs::write(ws.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();

        let sysroot_out = Command::new(
            env::var_os("RUSTC")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("rustc")),
        )
        .args(["--print", "sysroot"])
        .output()
        .expect("rustc --print sysroot");
        assert!(sysroot_out.status.success());
        let sysroot = PathBuf::from(String::from_utf8(sysroot_out.stdout).unwrap().trim());
        let rustc = sysroot.join("bin/rustc");
        let mut plan = example_plan(&ws);
        plan.program = rustc;
        plan.args = vec![
            b"--crate-name".to_vec(),
            b"demo".to_vec(),
            b"--edition=2021".to_vec(),
            b"src/lib.rs".to_vec(),
            b"--crate-type".to_vec(),
            b"lib".to_vec(),
            b"-C".to_vec(),
            b"metadata=1122334455667788".to_vec(),
            b"-C".to_vec(),
            b"extra-filename=-abc123".to_vec(),
        ];
        plan.captured_target_dir = other_target;
        plan.captured_inc_mark = Some(*b"OLDTOLD!");

        let reloc_roots = Roots::detect(&ws, Some(&target), Some(&target));
        let overlay = tmp.path().join("overlay");
        let overlay_target = overlay.join("target");
        let overlay_inc = overlay.join("inc");
        fs::create_dir_all(&overlay_inc).unwrap();

        // Learn the diag probe identity (`id.dir_name`, `id.header`, `id.mark`).
        let mut pending = Vec::new();
        let mut identities = HashMap::new();
        let mut marks = ProbeMarks::default();
        let budget = DiagBudget::from_cli(Instant::now(), None, false);
        if let Some(id) = prepare_inc_probe(
            &store,
            0,
            &mut pending,
            &plan,
            &reloc_roots,
            &ws,
            &target,
            &overlay_target,
            false,
            &[],
        ) {
            identities.insert(0, id);
        }
        run_inc_probes(
            &store,
            &mut marks,
            &mut pending,
            &mut identities,
            &budget,
            1,
        )
        .unwrap();
        let id = identities.remove(&0).expect("diag probe identity");
        let copy_id = || IncIdentity {
            dir_name: id.dir_name.clone(),
            header: id.header.clone(),
            mark: id.mark,
        };

        // Learn the exact `Shown` mark from rustc, and verify caching + header guard.
        let shown_mark = learn_diag_alt_mark(
            &store,
            &mut marks,
            &budget,
            &plan,
            &ws,
            &target,
            &id.header,
            DiagAltMark::Shown {
                target_mp: &target_mp,
                work_mp: &work_mp,
            },
        )
        .expect("shown mark");
        assert_ne!(shown_mark, id.mark);
        marks.flush(&store);
        assert_eq!(
            learn_diag_alt_mark(
                &store,
                &mut marks,
                &budget,
                &plan,
                &ws,
                &target,
                &id.header,
                DiagAltMark::Shown {
                    target_mp: &target_mp,
                    work_mp: &work_mp,
                },
            ),
            Some(shown_mark)
        );
        assert_eq!(
            learn_diag_alt_mark(
                &store,
                &mut marks,
                &budget,
                &plan,
                &ws,
                &target,
                b"RSIC\x00\x00\x05wrong",
                DiagAltMark::Shown {
                    target_mp: &target_mp,
                    work_mp: &work_mp,
                },
            ),
            None
        );

        // Place a completed local session carrying `shown_mark` WITHOUT `.jato-shown.demo`.
        let inc_root = target.join("debug/incremental");
        let sess_dir = inc_root.join(&id.dir_name).join("s-123456-abc-xyz");
        fs::create_dir_all(&sess_dir).unwrap();
        let mut dg_bytes = id.header.clone();
        dg_bytes.extend_from_slice(&shown_mark);
        dg_bytes.extend_from_slice(b"dep-graph-body");
        let dg_path = sess_dir.join("dep-graph.bin");
        fs::write(&dg_path, &dg_bytes).unwrap();
        fs::write(sess_dir.join("query-cache.bin"), b"qcache").unwrap();
        assert_eq!(read_dep_graph_mark(&dg_path, &id.header), Some(shown_mark));
        assert_eq!(
            read_dep_graph_mark(&dg_path, b"RSIC\x00\x00\x05wrong"),
            None
        );

        // 1. Without `.jato-shown.demo`, `Shown` state MUST NOT be restated.
        let res_no_marker = seed_overlay_inc_for_crate(
            &store,
            &mut marks,
            &budget,
            &overlay_inc,
            &ws,
            &target,
            &reloc_roots,
            &plan,
            copy_id(),
            false,
            &[],
        )
        .unwrap();
        assert!(!res_no_marker.seeded);
        assert_eq!(res_no_marker.restated_counter, None);

        // 2. With `.jato-shown.demo` AND `forget_saved_state()` (Clippy `--no-deps`
        //    primary-to-dependency guard), state MUST still be refused.
        let marker = crate::command::shown_here(&inc_root, &plan.crate_name);
        fs::write(&marker, b"").unwrap();
        let mut forgotten = plan.clone();
        forgotten.forget_saved_state();
        let res_forgotten = seed_overlay_inc_for_crate(
            &store,
            &mut marks,
            &budget,
            &overlay_inc,
            &ws,
            &target,
            &reloc_roots,
            &forgotten,
            copy_id(),
            false,
            &[],
        )
        .unwrap();
        assert!(!res_forgotten.seeded);
        assert_eq!(res_forgotten.restated_counter, None);

        // 3. With `.jato-shown.demo` and a foreign mark (e.g. `--emit=link` or
        //    different lints), state MUST be refused.
        let mut wrong_dg = id.header.clone();
        wrong_dg.extend_from_slice(b"FOREIGN!");
        wrong_dg.extend_from_slice(b"dep-graph-body");
        fs::write(&dg_path, &wrong_dg).unwrap();
        let res_foreign = seed_overlay_inc_for_crate(
            &store,
            &mut marks,
            &budget,
            &overlay_inc,
            &ws,
            &target,
            &reloc_roots,
            &plan,
            copy_id(),
            false,
            &[],
        )
        .unwrap();
        assert!(!res_foreign.seeded);
        assert_eq!(res_foreign.restated_counter, None);

        // 4. With `.jato-shown.demo` and exact `shown_mark`, state IS restated
        //    to `id.mark` and attributed to `diag_inc_shown_restated`.
        fs::write(&dg_path, &dg_bytes).unwrap();
        let res_ok = seed_overlay_inc_for_crate(
            &store,
            &mut marks,
            &budget,
            &overlay_inc,
            &ws,
            &target,
            &reloc_roots,
            &plan,
            copy_id(),
            false,
            &[],
        )
        .unwrap();
        assert!(res_ok.seeded);
        assert_eq!(res_ok.restated_counter, Some("diag_inc_shown_restated"));
        let staged_dg = overlay_inc
            .join(&id.dir_name)
            .join("s-123456-abc-xyz/dep-graph.bin");
        assert_eq!(read_dep_graph_mark(&staged_dg, &id.header), Some(id.mark));
        // Source `dep-graph.bin` in Cargo's target directory stays untouched.
        assert_eq!(read_dep_graph_mark(&dg_path, &id.header), Some(shown_mark));
    }
}
