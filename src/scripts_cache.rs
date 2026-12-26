//! Observed Cargo build-script execution caching.
//!
//! When a supervised Cargo build runs, `libjato_script.so` intercepts Cargo's
//! execution of `<TARGET>/.../build/.../build-script-*` and hands off to
//! `jato __script <exe> [args...]`. That process asks the active build
//! supervisor (`JATO_SESSION`) to look up or record the build script keyed on
//! the build-script binary's content digest, arguments, working directory, and
//! normalized environment, verified against every file, directory, symlink,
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

pub const REQ_SCRIPT: u8 = 1;
pub const HIT: u8 = 0;
pub const RUN: u8 = 1;
pub const DECLINE: u8 = 2;
pub const RUN_OWN: u8 = 5;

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

pub struct ScriptRequest {
    /// A compiler plan in the caller's workspace can consult a script
    /// binding only under that workspace's name.
    pub bind_plan: Option<Digest>,
    pub cwd: PathBuf,
    pub binary: PathBuf,
    pub args: Vec<OsString>,
    pub env: Env,
}

#[derive(Default)]
pub struct ScriptChildren {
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

/// Environment variables included in a build script's recipe key.
///
/// Mirrors Cargo + Jato whole-build semantics: key on toolchain, Cargo,
/// compiler, linker, and native-sys build variables (plus `JATO_KEY_ENV`),
/// while leaving unrelated shell/agent/session/runtime variables out of the
/// recipe and recording every `cargo:rerun-if-env-changed=` variable the script
/// emits in `manifest.env`. `PATH` is omitted because `manifest.which` records
/// and verifies every `PATH` lookup; `LD_LIBRARY_PATH` is verified via
/// loader-equivalence in `manifest.env`.
fn script_keyed_env(name: &[u8]) -> bool {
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

pub fn script_recipe(req: &ScriptRequest, roots: &Roots, binary_digest: &Digest) -> Digest {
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

/// Associate Cargo's captured stdout with the observed script that supplied
/// it. A compiler plan needs the script's original inputs even when its only
/// output was a rustc-env directive. Eviction simply makes Cargo run again.
fn plan_input_key(work: &Path, out: &Path) -> Option<Digest> {
    let mut hash = command::observed_hasher("jato build script plan inputs v10");
    field(&mut hash, work.canonicalize().ok()?.as_os_str().as_bytes());
    field(&mut hash, out.canonicalize().ok()?.as_os_str().as_bytes());
    Some(*hash.finalize().as_bytes())
}

fn script_plan_key(req: &ScriptRequest, roots: &Roots) -> Option<Digest> {
    plan_input_key(roots.path(roots::WORK)?, &out_dir_of(req)?)
}

/// Cargo 1.89 gives the executable a second name beside the compiler
/// output. Both layouts keep each unit in its own directory. Identical
/// executable bytes under different feature sets can have different inputs.
pub(crate) fn script_program(binary: &Path, digest: &Digest) -> Digest {
    let mut key = command::observed_hasher("jato build script compilation v1");
    field(
        &mut key,
        binary
            .parent()
            .unwrap_or(Path::new(""))
            .as_os_str()
            .as_bytes(),
    );
    key.update(digest);
    *key.finalize().as_bytes()
}

/// Bind Cargo's stdout to the precise recipe and verified manifest. Use
/// the same bytes for a local publication and a restored script.
pub(crate) fn plan_input_value(
    stdout: &Digest,
    recipe: &Digest,
    key: &Digest,
    program: &Digest,
) -> [u8; 128] {
    let mut value = [0; 128];
    value[..32].copy_from_slice(stdout);
    value[32..64].copy_from_slice(recipe);
    value[64..96].copy_from_slice(key);
    value[96..].copy_from_slice(program);
    value
}

fn previous_plan_inputs(
    req: &ScriptRequest,
    roots: &Roots,
    store: &Store,
) -> Option<(Digest, Vec<u8>)> {
    let out = script_plan_key(req, roots)?;
    let (_, value) = store.get_aux(crate::index::AUX_KIND_SCRIPT_INPUTS, &out)?;
    (!value.is_empty()).then_some((out, value))
}

pub(crate) fn forget_plan_inputs(req: &ScriptRequest, roots: &Roots, store: &Store) {
    if let Some((out, _)) = previous_plan_inputs(req, roots, store) {
        store.refresh_script_inputs(out, None);
    }
}

pub(crate) fn plan_inputs(
    work: &Path,
    out: &Path,
    stdout: &Digest,
    store: &Store,
) -> Option<(Manifest, Digest)> {
    let key = plan_input_key(work, out)?;
    let (_, value) = store.get_aux(crate::index::AUX_KIND_SCRIPT_INPUTS, &key)?;
    let (recipe, key) = value
        .strip_prefix(stdout.as_slice())?
        .split_at_checked(32)?;
    // Older bindings lack the identity of the program that supplied the directives.
    let (key, program) = key.split_at_checked(32)?;
    let key = key.try_into().ok()?;
    let record = store.record(&store.entry(key).ok()??)?;
    Some((
        Manifest::decode_verified(&record, recipe.try_into().ok()?, key).ok()?,
        program.try_into().ok()?,
    ))
}

/// Look up a cached passing build-script execution.
pub fn lookup(
    req: &ScriptRequest,
    roots: &Roots,
    recipe: &Digest,
    store: &mut Store,
) -> Result<Option<(Outcome, Manifest)>> {
    if out_dir_of(req).is_none() || !crate::manifest::executable(&req.binary) {
        return Ok(None);
    }
    let mut previous = previous_plan_inputs(req, roots, store);
    let path = path_dirs(&req.cwd, &req.env);
    for attempt in 0..2 {
        let mut forget = Vec::new();
        let mut matched = None;
        store.read(|store| {
            let candidates = store.candidates(recipe)?;
            if attempt == 0 && candidates.is_empty() {
                store.miss_reason(recipe, "build script");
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
                let has_dirty_out_input = manifest.inputs.iter().any(|i| {
                    i.root == roots::TARGET
                        && i.state.is_file()
                        && Manifest::is_build_script_out_path(&i.path)
                });
                decoded.push((candidate, manifest, has_dirty_out_input));
            }
            decoded.sort_by_key(|(_, _, dirty)| *dirty);
            for (candidate, mut manifest, _) in decoded {
                if manifest.placed(roots).is_err() || manifest.holds(&mut here, store).is_err() {
                    continue;
                }
                // Preserve the old binding only for the exact same observed
                // inputs. Invalidate a different one before changing OUT_DIR,
                // even if the restore fails part way through.
                if let Some((out, _)) = previous.take_if(|(_, old)| {
                    old.get(32..64) != Some(recipe.as_slice())
                        || old.get(64..96) != Some(candidate.key.as_slice())
                        || req
                            .bind_plan
                            .as_ref()
                            .is_none_or(|program| old.get(96..) != Some(program.as_slice()))
                }) {
                    store.refresh_script_inputs(out, None);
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
        // A script outside this workspace can have an earlier binding
        // from its own build. Keep invalidation on both hits and misses
        // even when there is no use for a new binding here.
        if let Some((outcome, manifest)) = &matched
            && let Some(program) = req.bind_plan
            && let Some(out) = script_plan_key(req, roots)
        {
            let value = plan_input_value(
                blake3::hash(&outcome.stdout).as_bytes(),
                recipe,
                &manifest.key(recipe),
                &program,
            );
            // Only a fully verified restore with identical relocated
            // stdout can leave the existing lookup in place.
            if let Some((old_out, old)) = previous.take() {
                if old_out == out && old == value {
                    return Ok(matched);
                }
                store.refresh_script_inputs(old_out, None);
            }
            store.refresh_script_inputs(out, Some(value));
        } else if matched.is_some()
            && let Some((out, _)) = previous.take()
        {
            // We are not publishing a binding or the restored
            // output directory no longer resolves.
            store.refresh_script_inputs(out, None);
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
        .filter(|(path, access)| !command::cargo_lock_or_cache(path, access, &report.paths))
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
    // Publish the script and its input lookup under one writer lease.
    // The next compiler must see the lookup before it prepares a plan.
    let secondary = if let Some(program) = req.bind_plan
        && let Some(out) = script_plan_key(req, roots)
    {
        RecordIndex::Script {
            out,
            stdout: *blake3::hash(stdout).as_bytes(),
            program,
        }
    } else {
        RecordIndex::Plans(&[])
    };
    timing.next("publish");
    let committed = store.commit_with_missing(
        "build script",
        recipe,
        &manifest,
        &detail,
        ran.millis,
        &mut staged,
        secondary,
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
    let begun = Instant::now();
    let mut cmd = direct_command(binary, rest, strip_session);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, session) = match observed {
        Some(config) => {
            let (child, session) = observe::spawn(&mut cmd, config)?;
            (child, Some(session))
        }
        None => (cmd.spawn()?, None),
    };
    drop(cmd);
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
    let report = session.map(observe::Session::finish).unwrap_or_default();
    Ok((
        Ran {
            code: exit_code(status),
            success: status.success(),
            stdout,
            stderr,
            millis: begun.elapsed().as_millis() as u64,
        },
        report,
    ))
}

pub fn runner(args: &[OsString]) -> Result<i32> {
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
    let vars: Vec<_> = own_environment().collect();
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
            let (ran, _) = run_script_piped(binary, rest, None, false)?;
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
        RUN_OWN => {
            let store_dir = PathBuf::from(os(r.bytes()?));
            let mut ignore = Vec::new();
            for _ in 0..r.count()? {
                ignore.push(PathBuf::from(os(r.bytes()?)));
            }
            let config = observe::Config {
                roots: Roots::read_target_alias(&mut r)?,
                test_event_limit: None,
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
    fn one_program_can_have_two_names_and_two_units_can_make_the_same_program() {
        let id = |path: &str, byte| script_program(Path::new(path), &[byte; 32]);
        let run = id("debug/build/app-aa/build-script-build", 1);
        assert_eq!(run, id("debug/build/app-aa/build_script_build-aa", 1));
        assert_ne!(run, id("debug/build/app-aa/build_script_build-aa", 2));
        assert_ne!(run, id("debug/build/app-bb/build_script_build-bb", 1));
    }

    #[test]
    fn script_and_plan_inputs_share_one_commit_even_on_duplicate_publication() {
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
            bind_plan: Some([9; 32]),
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
            stderr: Some(vec![]),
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
        let hash = *blake3::hash(stdout).as_bytes();
        // The first publication also records completion of the legacy
        // cache sweep. Keep that separate from the per-script writes.
        let previous = record(
            &req,
            &roots,
            &[42; 32],
            &ran,
            &Report::default(),
            &ScriptChildren::default(),
            &mut store,
        )
        .unwrap();
        forget_plan_inputs(&req, &roots, &store);
        // The script binding contains its own recipe and record key.
        // Identical directives from an earlier generation cannot supply
        // a plan with observations through that binding.
        let mut key = blake3::Hasher::new_derive_key("jato build script plan inputs v10");
        for path in [&work, &out] {
            field(
                &mut key,
                path.canonicalize().unwrap().as_os_str().as_bytes(),
            );
        }
        let old = [42; 32];
        let value = plan_input_value(&hash, &old, &previous.key(&old), &[9; 32]);
        store.put_aux(
            crate::index::AUX_KIND_SCRIPT_INPUTS,
            key.finalize().as_bytes(),
            &value,
        );
        assert!(plan_inputs(&work, &out, &hash, &store).is_none());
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
            assert_eq!(
                plan_inputs(&work, &out, &hash, &store)
                    .unwrap()
                    .0
                    .key(&recipe),
                manifest.key(&recipe)
            );
            assert!(plan_inputs(&work, &out, &[0; 32], &store).is_none());
            forget_plan_inputs(&req, &roots, &store);
            assert!(plan_inputs(&work, &out, &hash, &store).is_none());
            let cleared = writes(&store);
            forget_plan_inputs(&req, &roots, &store);
            assert_eq!(writes(&store), cleared);
        }

        // The same package can be built on its own and later as an
        // external dependency. A prior workspace binding must be retired
        // even if this lookup will not install a new binding.
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &req.binary).unwrap();
        let mut req = req;
        assert!(lookup(&req, &roots, &recipe, &mut store).unwrap().is_some());
        assert!(plan_inputs(&work, &out, &hash, &store).is_some());
        req.bind_plan = None;
        assert!(lookup(&req, &roots, &recipe, &mut store).unwrap().is_some());
        assert!(plan_inputs(&work, &out, &hash, &store).is_none());
        req.bind_plan = Some([9; 32]);
        assert!(lookup(&req, &roots, &recipe, &mut store).unwrap().is_some());
        assert!(plan_inputs(&work, &out, &hash, &store).is_some());
        req.bind_plan = None;
        assert!(
            lookup(&req, &roots, &[44; 32], &mut store)
                .unwrap()
                .is_none()
        );
        forget_plan_inputs(&req, &roots, &store);
        assert!(plan_inputs(&work, &out, &hash, &store).is_none());
    }
}
