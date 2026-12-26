//! One native leaf edit. The last Cargo build remains the sole authority
//! for selection, inputs and libraries. An edited executable can only be
//! launched by the process that just compiled it.
use super::*;
use crate::command::{self, LookupCache};
use crate::direct_exec::{self, ResolvedBinary, run_output};
use crate::manifest::{Encoding, Manifest};
use crate::target_cleanup::{Directory, Target};
use crate::target_lock::{CargoLocks, Profiles};
use anyhow::{bail, ensure};
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

const HINT: &str = ".jato-run-v1";
const HINT_TAG: &[u8; 4] = b"JAR2";
const PROFILE: &str = "debug";
const DIAGNOSTICS: &[&str] = &[
    "--error-format=json",
    "--json=diagnostic-rendered-ansi,artifacts",
];

/// Stored both in the launch sealed against the whole build and in the
/// linked plan. A newer plan under the same stem may use different flags.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Binding {
    plan: [u8; 16],
    unit: Digest,
    invocation: Digest,
    incremental: bool,
}

fn invocation(work: &Path, target: &Path) -> Digest {
    let mut h = blake3::Hasher::new_derive_key("jato local run v1");
    h.update(&crate::overlay::location(work, target));
    command::hash_cargo_build_env(&mut h);
    if let Some(value) = env::var_os("CARGO_INCREMENTAL") {
        h.update(value.as_bytes());
    }
    *h.finalize().as_bytes()
}

impl Binding {
    pub(crate) fn capture(t: &ExecTarget, job: &Job) -> Option<Self> {
        if t.kind != "bin"
            || job.facts.unpacked_debug
            || job.facts.parallel_linker != ParallelLinker::None
        {
            return None;
        }
        let id = target_id_hash(
            false,
            &t.pkg_name,
            &t.crate_name,
            "bin",
            &t.manifest_dir_rel.join(t.source_rel.as_ref()?),
        );
        Some(Self {
            plan: plan_key_hash(id, t.exe_rel.file_stem()?.to_str()?),
            unit: job.recipe(),
            invocation: invocation(job.roots.path(roots::WORK)?, job.roots.path(roots::TARGET)?),
            incremental: job.facts.incremental.is_some(),
        })
    }
}

pub(crate) fn eligible(args: &[OsString], at: usize) -> bool {
    let mut value = false;
    for (i, arg) in args.iter().enumerate() {
        if i == at {
            continue;
        }
        if value {
            value = false;
            continue;
        }
        match arg.to_str() {
            Some("--") => break,
            Some("-q" | "--quiet") => {}
            Some("-p" | "--package" | "--bin" | "--color") => value = true,
            Some(s)
                if s.starts_with("--bin=")
                    || s.starts_with("--package=")
                    || s.starts_with("--color=") => {}
            _ => return false,
        }
    }
    !value
        && env::var_os("JATO_RECIPES").is_none()
        && !["JATO_NEAR", "JATO_RECORD_EDITS"]
            .iter()
            .any(|k| env::var_os(k).is_some_and(|v| v == "0"))
        && direct_exec::can_run_binary(args, at).unwrap_or(false)
}

fn standard_compiler(cwd: &Path, plan: &BuildPlan, quiet: bool) -> Result<()> {
    for (k, v) in env::vars_os() {
        let k = k.as_bytes();
        if !v.is_empty()
            && (matches!(
                k,
                b"RUSTFLAGS"
                    | b"CARGO_ENCODED_RUSTFLAGS"
                    | b"CARGO_BUILD_RUSTFLAGS"
                    | b"RUSTC"
                    | b"RUSTC_WRAPPER"
                    | b"RUSTC_WORKSPACE_WRAPPER"
                    | b"CARGO_BUILD_RUSTC"
                    | b"CARGO_BUILD_BUILD_DIR"
            ) || k.starts_with(b"CARGO_PROFILE_")
                || (k.starts_with(b"CARGO_TARGET_")
                    && (k.ends_with(b"_RUSTFLAGS") || k.ends_with(b"_LINKER"))))
        {
            bail!("custom compiler settings");
        }
    }
    for dir in crate::cargo_config_dirs(cwd) {
        if let Some((_, text)) = crate::read_cargo_config(&dir)? {
            let config = text.parse::<toml::Table>()?;
            ensure!(
                quiet || !config.contains_key("term"),
                "custom terminal settings"
            );
            ensure!(
                !["build", "target", "profile", "unstable", "include"]
                    .iter()
                    .any(|k| config.contains_key(*k)),
                "custom Cargo settings"
            );
        }
    }
    ensure!(
        plan.program.file_name() == Some(OsStr::new("rustc"))
            && matches!(plan.emit_arg.as_str(), "dep-info,link" | "link,dep-info")
            && !plan.args.iter().any(|a| a.starts_with(b"--target")
                || a.starts_with(b"-Z")
                || a.starts_with(b"-l")
                || a.starts_with(b"--sysroot")
                || a.starts_with(b"--remap-path-prefix")
                || (a.starts_with(b"--json=") && a != b"--json=unused-externs-silent")
                || [
                    b"linker=".as_slice(),
                    b"link-arg",
                    b"split-debuginfo=",
                    b"prefer-dynamic",
                    b"save-temps",
                    b"rpath",
                    b"opt-level="
                ]
                .iter()
                .any(|prefix| a.strip_prefix(b"-C").unwrap_or(a).starts_with(prefix))),
        "unsupported link or output options"
    );
    Ok(())
}

fn normal_relative(path: &Path) -> bool {
    path.as_os_str()
        .as_bytes()
        .split(|&b| b == b'/')
        .all(|part| !matches!(part, b"" | b"." | b".."))
}

/// Cargo build can skip a feature-gated bin or produce multiple binaries.
/// A lone survivor is not proof of Cargo run's implicit choice. Only narrow
/// a multi-bin build for an edit with the exact manifest Cargo read.
pub(crate) fn implicit_binary<'a>(
    work: &Path,
    targets: &[&'a ExecTarget],
    edit: Option<&Manifest>,
) -> Option<&'a ExecTarget> {
    let first = *targets.first()?;
    if (edit.is_none() && targets.len() != 1)
        || targets
            .iter()
            .any(|t| t.manifest_dir_rel != first.manifest_dir_rel || t.pkg_name != first.pkg_name)
    {
        return None;
    }
    let rel = first.manifest_dir_rel.join("Cargo.toml");
    if !normal_relative(&rel) {
        return None;
    }
    let bytes = bounded_read(&work.join(&rel), 1024 * 1024).ok()?;
    if let Some(m) = edit {
        let digest = *blake3::hash(&bytes).as_bytes();
        if !m.inputs.iter().any(|i| {
            i.root == roots::WORK
                && i.path == rel
                && i.link.is_none()
                && matches!(i.state, State::File(d, _, _) if d == digest)
        }) {
            return None;
        }
    }
    let manifest = std::str::from_utf8(&bytes)
        .ok()?
        .parse::<toml::Table>()
        .ok()?;
    let package = manifest.get("package")?;
    if package.get("name")?.as_str()? != first.pkg_name {
        return None;
    }
    if let Some(name) = package.get("default-run") {
        let name = name.as_str()?;
        let mut found = targets.iter().copied().filter(|t| t.target_name == name);
        let selected = found.next()?;
        return found.next().is_none().then_some(selected);
    }
    if targets.len() != 1 {
        return None;
    }
    if let Some(bins) = manifest.get("bin") {
        for bin in bins.as_array()? {
            if bin.get("required-features").is_some()
                || bin.get("name")?.as_str()? != first.target_name
            {
                return None;
            }
        }
    }
    if package.get("autobins").and_then(toml::Value::as_bool) != Some(false) {
        let dir = work.join(&first.manifest_dir_rel);
        check_other_bins(&dir, &dir.join(first.source_rel.as_ref()?))?;
    }
    Some(first)
}

// A warm build may have compiled only one of several automatic bins.
// Discovery here can veto a launch, never supply another candidate.
fn check_other_bins(dir: &Path, root: &Path) -> Option<()> {
    let main = dir.join("src/main.rs");
    if main != root && main.try_exists().ok()? {
        return None;
    }
    let entries = match fs::read_dir(dir.join("src/bin")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(()),
        Err(_) => return None,
    };
    let mut left = 8192usize;
    for entry in entries {
        left = left.checked_sub(1)?;
        let entry = entry.ok()?;
        let kind = entry.file_type().ok()?;
        if kind.is_symlink() {
            return None;
        }
        if kind.is_dir() {
            let main = entry.path().join("main.rs");
            if main != root && main.try_exists().ok()? {
                return None;
            }
        } else if entry.path() != root && entry.path().extension() == Some(OsStr::new("rs")) {
            return None;
        }
    }
    Some(())
}

/// Both the plan and the launch canonicalize the source. Also require the
/// original rustc argument so an alias cannot silently select its referent.
fn local_root(t: &ExecTarget, plan: &BuildPlan, roots: &Roots) -> bool {
    let Some(rel) = t.source_rel.as_deref() else {
        return false;
    };
    let root = t.manifest_dir_rel.join(rel);
    let full = roots.path(roots::WORK).unwrap().join(&root);
    rel.extension() == Some(OsStr::new("rs"))
        && normal_relative(&root)
        && root.as_os_str() == plan.crate_root.as_os_str()
        && plan.args.iter().any(|a| {
            a == root.as_os_str().as_bytes()
                || roots.unmark(a).as_deref() == Some(full.as_os_str().as_bytes())
        })
        && plan
            .env
            .iter()
            .any(|(k, v)| k == b"CARGO_BIN_NAME" && v == t.target_name.as_bytes())
        && full
            .canonicalize()
            .is_ok_and(|p| p.as_os_str() == full.as_os_str())
        && full
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.nlink() == 1)
}

// With separate metadata Cargo passes two --externs for the same name.
// Keep both arguments. A metadata file alone cannot supply the code.
fn linked_externs(externs: &[PlanExtern]) -> bool {
    externs.iter().all(
        |ext| match ext.target_rel.extension().and_then(OsStr::to_str) {
            Some("rlib") => true,
            Some("rmeta") => {
                let archive = ext.target_rel.with_extension("rlib");
                externs
                    .iter()
                    .any(|e| e.name == ext.name && e.target_rel == archive)
            }
            _ => false,
        },
    )
}

fn load_plan(store: &Store, roots: &Roots, t: &ExecTarget, quiet: bool) -> Result<BuildPlan> {
    let work = roots.path(roots::WORK).context("no workspace")?;
    let target = roots.path(roots::TARGET).context("no target")?;
    let binding = t.run_unit.as_ref().context("no local compiler binding")?;
    ensure!(
        binding.invocation == invocation(work, target),
        "different invocation"
    );
    let key = build_ws_key(work, &binding.plan);
    let plan = store
        .get_check_plan(&key)
        .and_then(|bytes| BuildPlan::decode_indexed(&bytes, &key, work))
        .context("missing linked plan")?;
    ensure!(
        plan.exec_target
            .as_ref()
            .is_some_and(|p| p.run_unit.as_ref() == Some(binding)
                && p.target_name == t.target_name
                && p.source_rel == t.source_rel)
            && plan.target_kind == "bin"
            && !plan.test_harness
            && plan.out_dir_rel.is_none()
            && plan.package_name == t.pkg_name
            && plan.crate_name == t.crate_name
            && plan.package_manifest == t.manifest_dir_rel.join("Cargo.toml")
            && local_root(t, &plan, roots)
            && plan.cwd.as_os_str().is_empty()
            && plan.captured_target_dir == target
            && linked_externs(&plan.externs)
            && !plan.compiler_messages
            && !plan.script_warnings
            && now_secs().saturating_sub(plan.recorded_at_secs) <= PLAN_MAX_AGE_SECS,
        "linked plan changed"
    );
    standard_compiler(work, &plan, quiet)?;
    ensure!(
        check_plan_guards(&plan, work, store.stamps(), false, &mut Default::default()).is_ok(),
        "compiler guard changed"
    );
    Ok(plan)
}

struct Files {
    raw: usize,
    public: usize,
    dep: usize,
    marker: usize,
    libs: Vec<usize>,
}

fn output(m: &Manifest, path: &Path) -> Result<usize> {
    m.outputs
        .binary_search_by(|o| (o.root, o.path.as_path()).cmp(&(roots::TARGET, path)))
        .ok()
        .with_context(|| format!("missing output {}", path.display()))
}

fn binary_files(m: &Manifest, part: usize, plan: &BuildPlan, t: &ExecTarget) -> Result<Files> {
    let profile = Path::new(PROFILE);
    let raw = output(m, &plan.primary_artifact_rel)?;
    let public = output(m, &profile.join(&t.target_name))?;
    let dep = output(m, &plan.primary_artifact_rel.with_extension("d"))?;
    let public_dep = output(m, &profile.join(format!("{}.d", t.target_name)))?;
    let own = |i: usize| m.ours.contains(&(i as u32));
    let primary = &m.outputs[raw];
    ensure!(
        t.exe_rel == m.outputs[public].path
            && raw != public
            && own(public)
            && own(public_dep)
            && primary.encoding == Encoding::Raw
            && primary.mode & 0o111 != 0
            && Some(primary.digest) == plan.primary_artifact_digest
            && primary.size == plan.primary_artifact_size
            && m.outputs[public].digest == primary.digest
            && m.outputs[public].mode == primary.mode
            && m.parts[part].outputs.len() == 2
            && [raw, dep]
                .iter()
                .all(|i| m.parts[part].outputs.contains(&(*i as u32))),
        "ambiguous binary outputs"
    );
    let name = format!("dep-bin-{}", t.target_name);
    let mut markers = m.ours.iter().filter_map(|&i| {
        let o = &m.outputs[i as usize];
        if o.root != roots::TARGET || o.path.file_name()? != OsStr::new(&name) {
            return None;
        }
        let (p, h) = command::cargo_dep_unit(&o.path)?;
        if p != profile {
            return None;
        }
        let h = std::str::from_utf8(h).ok()?;
        let legacy = profile
            .join(".fingerprint")
            .join(format!("{}-{h}", t.pkg_name));
        let modern = profile.join("build").join(&t.pkg_name).join(h);
        let paired = (o.path == legacy.join(&name)
            && primary.path == profile.join("deps").join(format!("{}-{h}", t.crate_name)))
            || (o.path == modern.join("fingerprint").join(&name)
                && primary.path.parent() == Some(modern.join("out").as_path()));
        paired.then_some(i as usize)
    });
    let marker = markers.next().context("missing Cargo binary marker")?;
    ensure!(markers.next().is_none(), "ambiguous Cargo binary marker");
    Ok(Files {
        raw,
        public,
        dep,
        marker,
        libs: Vec::new(),
    })
}

/// Cargo build may have made other bins alongside a package's default-run.
/// Verify those units as siblings and keep their outputs out of rustc's
/// library search path. They remain subject to both whole-build checks.
fn files(
    m: &Manifest,
    part: usize,
    plan: &BuildPlan,
    t: &ExecTarget,
    ready: &ReadyExec,
    store: &Store,
) -> Result<Files> {
    let mut files = binary_files(m, part, plan, t)?;
    let mut binaries = vec![false; m.parts.len()];
    binaries[part] = true;
    for other in ready
        .targets
        .iter()
        .filter(|o| o.kind != t.kind || o.target_name != t.target_name)
    {
        ensure!(
            other.kind == "bin"
                && other.pkg_name == t.pkg_name
                && other.manifest_dir_rel == t.manifest_dir_rel,
            "unrelated executable"
        );
        let sibling = load_plan(store, &ready.roots, other, true)?;
        let raw = output(m, &sibling.primary_artifact_rel)?;
        let i = m
            .parts
            .iter()
            .position(|p| p.outputs.contains(&(raw as u32)))
            .context("missing sibling binary")?;
        ensure!(
            !binaries[i] && sibling.crate_root != plan.crate_root,
            "aliased binary"
        );
        binary_files(m, i, &sibling, other)?;
        binaries[i] = true;
    }

    // Even a newly used extern must have a local library producer.
    let profile = Path::new(PROFILE);
    let libs = &mut files.libs;
    for (n, lib) in m.parts.iter().enumerate() {
        if binaries[n] {
            continue;
        }
        ensure!(
            lib.inputs.iter().any(|&i| {
                let input = &m.inputs[i as usize];
                input.root == roots::WORK
                    && input.state.is_file()
                    && input.path.extension() == Some(OsStr::new("rs"))
                    && input
                        .path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
            }),
            "non-local library"
        );
        let mut rlibs = 0;
        for &index in &lib.outputs {
            let o = &m.outputs[index as usize];
            ensure!(
                o.root == roots::TARGET && o.path.starts_with(profile),
                "other profile"
            );
            match o.path.extension().and_then(OsStr::to_str) {
                Some("d") => continue,
                Some("rlib") => rlibs += 1,
                Some("rmeta") => {
                    let archive = output(m, &o.path.with_extension("rlib"))?;
                    ensure!(
                        lib.outputs.contains(&(archive as u32)),
                        "unpaired library metadata"
                    );
                }
                _ => bail!("non-library dependency"),
            }
            libs.push(index as usize);
        }
        ensure!(rlibs == 1, "ambiguous library producer");
    }
    for (path, digest) in plan.externs.iter().map(|e| (&e.target_rel, None)).chain(
        plan.target_deps
            .iter()
            .map(|d| (&d.rel_path, Some(d.digest))),
    ) {
        let index = output(m, path)?;
        ensure!(
            libs.contains(&index) && digest.is_none_or(|d| m.outputs[index].digest == d),
            "unproved dependency {}",
            path.display()
        );
    }
    Ok(files)
}

fn bounded_read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "not a regular file");
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf)?;
    ensure!(buf.len() as u64 <= limit, "oversized dep-info or hint");
    Ok(buf)
}

/// Always compare with the original sealed build. Consecutive saves can
/// edit another module, or undo just one of several outstanding edits.
fn changes<'a>(
    job: &Job,
    store: &mut Store,
    m: &'a Manifest,
    plan: &BuildPlan,
) -> Result<(usize, BTreeMap<&'a Path, Digest>)> {
    let work = job.roots.path(roots::WORK).context("no workspace")?;
    let package = plan.package_manifest.parent().context("no package")?;
    let (part, differences) =
        command::edited_part(job, store, m).context("not a single compiler edit")?;
    let mut changed = BTreeMap::new();
    for d in differences {
        let input = &m.inputs[d.input as usize];
        let path = input.path.as_path();
        let full = work.join(path);
        let digest = d.contents.context("not a content edit")?;
        ensure!(
            normal_relative(path)
                && path.starts_with(package)
                && full.canonicalize()?.as_os_str() == full.as_os_str()
                && plan.sources.iter().any(|s| {
                    s.rel_path.as_os_str() == path.as_os_str()
                        && s.digest != digest
                        && matches!(input.state, State::File(original, _, 1) if original == s.digest)
                })
                && changed.insert(path, digest).is_none(),
            "unverified binary input {}",
            path.display()
        );
    }
    Ok((part, changed))
}

fn edit_digest(binding: &Binding, changes: &BTreeMap<&Path, Digest>) -> Digest {
    let mut hash = blake3::Hasher::new_derive_key("jato direct run edits v2");
    command::field(&mut hash, &binding.plan);
    command::field(&mut hash, &binding.unit);
    for (path, digest) in changes {
        command::field(&mut hash, path.as_os_str().as_bytes());
        command::field(&mut hash, digest);
    }
    *hash.finalize().as_bytes()
}

#[derive(Debug, PartialEq, Eq)]
struct Dependencies {
    files: HashSet<PathBuf>,
    normalized: Vec<u8>,
}

/// Strip the output names (the temporary directory differs) and compare
/// everything else, including environment dependencies. This is only a
/// veto on publication. It can never prove a reusable compiler result.
fn deps(path: &Path, work: &Path, source: &Path) -> Result<Dependencies> {
    let bytes = bounded_read(path, 64 * 1024)?;
    let deps = crate::diag::read_depfile(bytes.as_slice(), work)?;
    ensure!(
        deps.files.contains(source)
            && deps.routes.is_empty()
            && CompilerInputs::default()
                .guard_sources(&deps, work)
                .is_some(),
        "changed source set"
    );
    let mut normalized = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let rest = if line.starts_with(b"#") || line.ends_with(b":") {
            line
        } else {
            memchr::memmem::find(line, b": ").map_or(line, |i| &line[i..])
        };
        normalized.extend_from_slice(rest);
        normalized.push(b'\n');
    }
    Ok(Dependencies {
        files: deps.files,
        normalized,
    })
}

/// No positive freshness information lives in this file. While Cargo's
/// marker is missing we may replace these two names again, but we must
/// relink even if the executable is byte-identical. An unchanged edit set
/// goes back to observed Cargo to warm the ordinary whole-build record.
fn hint(build: &Digest, edits: &Digest, binary: &Digest) -> Vec<u8> {
    [HINT_TAG.as_slice(), build, edits, binary].concat()
}

// An exchange leaves the old destination in our stage. A directory
// raced into that name must never become part of a recursive cleanup.
struct Stage<'a> {
    path: PathBuf,
    dir: Directory,
    raw: &'a OsStr,
    dep: &'a OsStr,
}

impl<'a> Stage<'a> {
    fn new(profile: &Path, raw: &'a OsStr, dep: &'a OsStr) -> io::Result<Self> {
        let tmp = tempfile::Builder::new()
            .prefix(".jato-run-")
            .tempdir_in(profile)?;
        let dir = Directory::open(tmp.path())?;
        Ok(Self {
            path: tmp.keep(),
            dir,
            raw,
            dep,
        })
    }

    // Both parents stay pinned through publication. On Btrfs an
    // ordinary rename over either old executable can stall the edit.
    fn publish_executable(&self, from: &OsStr, dest: &Directory, to: &OsStr) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{RenameFlags, renameat_with};
            use rustix::io::Errno;
            match renameat_with(&self.dir, from, dest, to, RenameFlags::EXCHANGE) {
                Ok(()) => return Ok(()),
                Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP | Errno::NOENT) => (),
                Err(e) => return Err(e.into()),
            }
        }
        fs::rename(self.dir.anchored().join(from), dest.anchored().join(to))
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        let base = self.dir.anchored();
        for name in [
            self.raw,
            self.dep,
            OsStr::new(".hint"),
            OsStr::new(".uplift"),
        ] {
            let path = base.join(name);
            if path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                let _ = self.dir.remove_file(&path);
            }
        }
        if !self.dir.still_named(&self.path) || fs::remove_dir(&self.path).is_err() {
            log(
                "direct-run",
                format_args!("left unexpected stage contents at {}", self.path.display()),
            );
        }
    }
}

impl Files {
    fn verify(&self, job: &Job, store: &mut Store, m: &Manifest, edits: &Digest) -> Result<bool> {
        let target = job.roots.path(roots::TARGET).unwrap();
        ensure!(
            m.target_outputs_avoid_symlinks(target) && m.removals_hold(&job.roots),
            "target changed"
        );
        let path = |i: usize| target.join(&m.outputs[i].path);
        let marker = path(self.marker);
        let first = match marker.symlink_metadata() {
            Ok(info) => {
                ensure!(
                    info.is_file() && info.nlink() == 1 && command::profile_marker(&marker, target),
                    "unsafe marker"
                );
                true
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let mut skip = vec![false; m.outputs.len()];
        let previous = match bounded_read(&target.join(HINT), 100) {
            Ok(bytes) => {
                ensure!(
                    bytes.len() == 100
                        && (bytes.starts_with(HINT_TAG) || first && bytes.starts_with(b"JAR1")),
                    "unrecognized hint"
                );
                Some(bytes)
            }
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) =>
            {
                None
            }
            Err(e) => return Err(e),
        };
        if !first {
            let previous = previous.context("missing edit hint")?;
            let key = m.verified_key.context("unverified build")?;
            ensure!(
                previous[4..36] == key && previous[36..68] != *edits,
                "different build or no further edit"
            );
            let (a, b) = (
                path(self.raw).symlink_metadata()?,
                path(self.public).symlink_metadata()?,
            );
            ensure!(
                a.is_file()
                    && b.is_file()
                    && (a.dev(), a.ino(), a.nlink()) == (b.dev(), b.ino(), 2)
                    && a.mode() & 0o7777 == m.outputs[self.raw].mode & 0o7777
                    && digest_file_fast(&path(self.raw), store.stamps())
                        .is_some_and(|d| previous[68..] == d),
                "edited output replaced"
            );
            for i in [self.marker, self.raw, self.public] {
                skip[i] = true;
            }
        }
        ensure!(
            m.check_target(&job.roots, store, Some(&skip), true).is_ok(),
            "target inputs changed"
        );
        let (failure, _) = store.holds_all_parallel(&m.outputs, &skip, &job.roots);
        if let Some(f) = failure {
            bail!(
                "retained output changed: {:?}",
                f.index.map(|i| &m.outputs[i].path)
            );
        }
        Ok(first)
    }

    fn publish(
        &self,
        target: &Path,
        m: &Manifest,
        stage: &Stage<'_>,
        edits: &Digest,
        first: bool,
    ) -> Result<()> {
        let raw = &m.outputs[self.raw];
        let path = |i: usize| target.join(&m.outputs[i].path);
        let root = Target::open(target)?;
        let raw_dir = root.directory(path(self.raw).parent().unwrap())?;
        let public_dir = root.directory(&target.join(PROFILE))?;
        let hint_dir = root.directory(target)?;
        let staged = stage.dir.anchored();
        let file = staged.join(stage.raw);
        let meta = file.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o7777 == raw.mode & 0o7777,
            "unexpected compiler output"
        );
        let digest = scan::digest_file(&file, &[])?.0;
        let data = hint(&m.verified_key.context("unverified build")?, edits, &digest);
        let hint_file = staged.join(".hint");
        File::create_new(&hint_file)?.write_all(&data)?;
        let uplift = staged.join(".uplift");
        fs::hard_link(&file, &uplift)?;
        // No public operation before this point. A partial publication
        // must always leave Cargo needing to remake this particular unit.
        if first {
            command::invalidate_marker(&root, &path(self.marker))?;
        }
        stage.publish_executable(stage.raw, &raw_dir, stage.raw)?;
        fs::rename(hint_file, hint_dir.anchored().join(HINT))?;
        stage.publish_executable(
            OsStr::new(".uplift"),
            &public_dir,
            m.outputs[self.public].path.file_name().unwrap(),
        )?;
        Ok(())
    }
}

// Cargo requests this empty inventory even when all dependencies were
// used. It carries no diagnostic. Leave any named dependency to Cargo.
const EMPTY_EXTERNS: &[u8] =
    br#"{"$message_type":"unused_extern","lint_level":"force-warn","unused_extern_names":[]}"#;

fn clean_artifacts(stderr: &[u8], stage: &Stage<'_>, mut silent: bool) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Artifact<'a> {
        #[serde(rename = "$message_type")]
        kind: &'a str,
        artifact: PathBuf,
        emit: &'a str,
    }
    let mut dep = false;
    let mut link = false;
    for line in stderr.split_inclusive(|b| *b == b'\n') {
        if silent && dep && !link && line.strip_suffix(b"\n") == Some(EMPTY_EXTERNS) {
            silent = false;
            continue;
        }
        let Ok(msg) = serde_json::from_slice::<Artifact<'_>>(line) else {
            return false;
        };
        let name = match msg.emit {
            "dep-info" if !dep => {
                dep = true;
                stage.dep
            }
            "link" if !link => {
                link = true;
                stage.raw
            }
            _ => return false,
        };
        if msg.kind != "artifact" || msg.artifact != stage.path.join(name) {
            return false;
        }
    }
    dep && link
}

fn compile(
    plan: &BuildPlan,
    job: &Job,
    cache: &Path,
    stage: &Stage<'_>,
    search: &Path,
    incremental: bool,
    quiet: bool,
) -> Result<(bool, CompilerText)> {
    let roots = &job.roots;
    let work = roots.path(roots::WORK).unwrap();
    let mut cmd = Command::new(&plan.program);
    cmd.env_clear().current_dir(work).stdin(Stdio::null());
    crate::overlay::compiler_env(&mut cmd, &plan.env, &plan.env_defaults, roots);
    let mut args = plan.args.iter();
    let mut externs = 0;
    while let Some(raw) = args.next() {
        if raw == b"-L" {
            let v = args.next().context("missing library path")?;
            ensure!(v.starts_with(b"dependency="), "custom search path");
            continue;
        }
        ensure!(!raw.starts_with(b"-L"), "custom search path");
        if raw == b"--extern" || raw.starts_with(b"--extern=") {
            externs += 1;
        }
        cmd.arg(OsString::from_vec(
            roots
                .unmark(raw)
                .context("unknown compiler root")?
                .into_owned(),
        ));
    }
    ensure!(externs == plan.externs.len(), "unresolved extern");
    let mut dep = OsString::from("dependency=");
    dep.push(search);
    cmd.arg("-L")
        .arg(dep)
        .arg(format!("--emit={}", plan.emit_arg))
        .arg("--out-dir")
        .arg(&stage.path)
        .args(DIAGNOSTICS);
    // Rustc alone owns these sessions. No transplant to or from Cargo's
    // incremental directory, no direct unit cache and no observation.
    if incremental {
        let mut inc = OsString::from("incremental=");
        inc.push(search.parent().unwrap().join("inc"));
        cmd.arg("-C").arg(inc);
    }
    let place = crate::jobs::take_with_priority(cache, crate::jobs::Priority::Normal)?;
    crate::jobs::Place::attach(Some(&place), &mut cmd);
    let output = cmd.output()?;
    drop(place);
    ensure!(
        output.stdout.is_empty() && output.status.code().is_some(),
        "unexpected compiler exit"
    );
    // read_compiler_text intentionally suppresses some summaries. A
    // normal launch must let Cargo render *all* diagnostics itself.
    if !quiet {
        ensure!(
            output.status.success()
                && clean_artifacts(
                    &output.stderr,
                    stage,
                    plan.args
                        .iter()
                        .any(|a| a == b"--json=unused-externs-silent")
                ),
            "compiler output needs Cargo"
        );
    }
    let messages = read_compiler_text(&output.stderr[..], work, |_| {})?;
    Ok((output.status.success(), messages))
}

pub(crate) fn edit(
    args: &[OsString],
    at: usize,
    job: &Job,
    store: &mut Store,
    recipe: &Digest,
    lookup: &mut LookupCache,
    live: std::ops::Range<Instant>,
) -> Result<Option<(ResolvedBinary, CargoLocks)>> {
    let started = Instant::now();
    let work = job.roots.path(roots::WORK).context("no workspace")?;
    let target = job.roots.path(roots::TARGET).context("no target")?;
    ensure!(
        env::current_dir()? == work && target.canonicalize()? == target,
        "non-local run"
    );
    let (m, ready, selection) =
        command::run_base(job, store, recipe, lookup, |m, ready, stderr| {
            ensure!(
                m.scripts.is_empty()
                    && m.theirs.is_empty()
                    && m.parts.len() <= 128
                    && m.placed(&job.roots).is_ok()
                    && ready.same_settings()
                    && ready.targets.len() <= m.parts.len()
                    && ready.diagnostics.is_empty(),
                "not a clean local build"
            );
            let binary =
                direct_exec::resolve_binary(args, at, ready, Some(m))?.context("ambiguous run")?;
            let template = if binary.display.quiet {
                ensure!(
                    args.iter()
                        .take_while(|s| *s != "--")
                        .any(|a| a == "-q" || a == "--quiet"),
                    "configured quiet run"
                );
                None
            } else {
                Some(
                    run_output::template(&binary, m, ready, stderr)
                        .context("unsupported run transcript")?,
                )
            };
            Ok::<_, anyhow::Error>((binary, template))
        })
        .context("no local launch")?;
    let (mut binary, template) = selection?;
    let t = &binary.target;
    ensure!(t.kind == "bin", "not a native binary");
    let display = binary.display;
    let plan = load_plan(store, &job.roots, t, display.quiet)?;
    let profiles = Profiles::manifest(&m).lock_existing(target)?;
    let binding = t.run_unit.as_ref().context("missing unit")?;
    let (part, changed) = changes(job, store, &m, &plan)?;
    let files = files(&m, part, &plan, t, &ready, store)?;
    let digest = edit_digest(binding, &changed);
    let first = files.verify(job, store, &m, &digest)?;
    let source = work.join(&plan.crate_root);
    let recorded = deps(&target.join(&m.outputs[files.dep].path), work, &source)?;
    ensure!(
        changed
            .keys()
            .all(|p| recorded.files.contains(&work.join(p))),
        "edited file outside recorded dep-info"
    );

    let name = blake3::derive_key(
        "jato direct run incremental v1",
        &crate::overlay::location(work, target),
    );
    let libraries: Vec<_> = files
        .libs
        .iter()
        .map(|&i| target.join(&m.outputs[i].path))
        .collect();
    let overlay = overlays().acquire_for_run(
        &store.dir,
        &blake3::Hash::from(name).to_hex()[..16],
        &libraries,
    )?;
    let search = overlay.dir.join("deps");
    let stage = Stage::new(
        &target.join(PROFILE),
        m.outputs[files.raw].path.file_name().unwrap(),
        m.outputs[files.dep].path.file_name().unwrap(),
    )?;
    let compiling = Instant::now();
    let (success, mut text) = compile(
        &plan,
        job,
        &store.dir,
        &stage,
        &search,
        binding.incremental,
        display.quiet,
    )?;
    let verifying = Instant::now();
    ensure!(
        changes(job, store, &m, &plan)? == (part, changed),
        "binary inputs changed during compile"
    );
    if !success {
        ensure!(
            classify_rustc_failure(&text.rendered) == BuildRustcFallback::None,
            "compiler needs Cargo"
        );
        ensure!(text.reason.is_some(), "unrecognized compiler failure");
        text.finish_failure(&plan, None, display.colour)?;
        log("direct-run", "compiler error, retained previous binary");
        io::stderr().write_all(&display.render(&text.rendered))?;
        return Ok(None);
    }
    let dep = stage.dir.anchored().join(stage.dep);
    ensure!(
        stage.dir.still_named(&stage.path)
            && deps(&dep, work, &source)? == recorded
            && stage.dir.entries()?.count() == 2,
        "compiler outputs or dependencies changed"
    );
    ensure!(
        files.verify(job, store, &m, &digest)? == first,
        "build changed during compile"
    );
    let swapping = Instant::now();
    if let Some(template) = template {
        binary.announcement = Some(
            template
                .finish(live.start.elapsed())
                .context("unsupported duration or terminal change")?,
        );
    }
    files.publish(target, &m, &stage, &digest, first)?;
    let done = Instant::now();
    let ms = |from: Instant, to: Instant| to.duration_since(from).as_secs_f64() * 1000.0;
    log(
        "direct-run",
        format_args!(
            "compiled and published a private binary edit live_lookup_ms={:.3} ready_ms={:.3} \
             pre_check_ms={:.3} compile_ms={:.3} post_verify_ms={:.3} swap_ms={:.3} direct_run_ms={:.3}",
            ms(live.start, live.end),
            ms(live.end, started),
            ms(started, compiling),
            ms(compiling, verifying),
            ms(verifying, swapping),
            ms(swapping, done),
            ms(started, done),
        ),
    );
    crate::why::build_event(
        "cargo",
        "compiled the edited binary directly, left Cargo's unit stale",
    );
    if display.quiet {
        io::stderr().write_all(&display.render(&text.rendered))?;
    }
    Ok(Some((binary, profiles)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_metadata_needs_its_own_archive() {
        let ext = |name: &str, path: &str| PlanExtern {
            name: name.into(),
            target_rel: path.into(),
            stem: "libleaf".into(),
        };
        let archive = ext("leaf", "a/libleaf.rlib");
        let meta = || ext("leaf", "a/libleaf.rmeta");
        assert!(linked_externs(std::slice::from_ref(&archive)));
        assert!(linked_externs(&[archive, meta()]));
        assert!(!linked_externs(&[meta()]));
        assert!(!linked_externs(&[meta(), ext("other", "a/libleaf.rlib")]));
        assert!(!linked_externs(&[meta(), ext("leaf", "b/libleaf.rlib")]));
        assert!(!linked_externs(&[ext("leaf", "a/libleaf.so")]));
    }

    #[test]
    fn only_the_two_staged_artifact_messages_are_silent() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let stage = Stage::new(tmp.path(), OsStr::new("app"), OsStr::new("app.d"))?;
        let line = |name: &str, emit: &str| {
            serde_json::json!({
                "$message_type": "artifact", "artifact":stage.path.join(name), "emit": emit,
            })
            .to_string()
        };
        let dep = line("app.d", "dep-info");
        let link = line("app", "link");
        let pair = format!("{dep}\n{link}\n");
        let clean = |text: &str| clean_artifacts(text.as_bytes(), &stage, true);
        assert!(clean(&pair));
        let empty = std::str::from_utf8(EMPTY_EXTERNS).unwrap();
        let silent = format!("{dep}\n{empty}\n{link}\n");
        assert!(clean(&silent));
        assert!(!clean_artifacts(silent.as_bytes(), &stage, false));
        assert!(!clean(&silent.replace("[]", r#"["leaf"]"#)));
        assert!(!clean(&silent.replace(empty, &format!("{empty}\n{empty}"))));
        for extra in [
            &link,
            r#"{"$message_type":"future_incompat"}"#,
            r#"{"$message_type":"diagnostic","level":"warning","message":"1 warning emitted"}"#,
            r#"{"$message_type":"other"}"#,
            "wrapper text",
        ] {
            assert!(!clean(&format!("{pair}{extra}\n")));
        }
        assert!(!clean(&dep));
        assert!(!clean(&pair.replace("app.d", "other.d")));
        Ok(())
    }

    #[test]
    fn a_missing_executable_uses_rename_in_the_pinned_parent() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let dest = tmp.path().join("dest");
        let moved = tmp.path().join("moved");
        fs::create_dir(&dest)?;
        let parent = Directory::open(&dest)?;
        fs::rename(&dest, &moved)?;
        fs::create_dir(&dest)?;
        let stage = Stage::new(tmp.path(), OsStr::new("app"), OsStr::new("app.d"))?;
        let path = stage.path.clone();
        fs::write(path.join("app"), b"new")?;
        fs::write(path.join("app.d"), b"inputs")?;
        stage.publish_executable(stage.raw, &parent, stage.raw)?;
        drop(stage);
        assert_eq!(fs::read(moved.join("app"))?, b"new");
        assert!(!dest.join("app").exists() && !path.exists());
        Ok(())
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn stage_cleanup_leaves_an_exchanged_directory_intact() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let parent = Directory::open(tmp.path())?;
        let dest = tmp.path().join("app");
        let stage = Stage::new(tmp.path(), OsStr::new("raw"), OsStr::new("raw.d"))?;
        let path = stage.path.clone();
        fs::write(path.join(".uplift"), b"new")?;
        fs::write(path.join("raw.d"), b"inputs")?;
        std::os::unix::fs::symlink("elsewhere", path.join("raw"))?;
        fs::write(path.join("unknown"), b"unrelated")?;
        // A directory appeared in place of the verified executable.
        fs::create_dir(&dest)?;
        fs::write(dest.join("keep"), b"old")?;
        let kept = match stage.publish_executable(OsStr::new(".uplift"), &parent, OsStr::new("app"))
        {
            Ok(()) => {
                assert_eq!(fs::read(&dest)?, b"new");
                path.join(".uplift")
            }
            // Plain rename cannot replace a directory on filesystems
            // without exchange support.
            Err(e) if e.kind() == io::ErrorKind::IsADirectory => dest,
            Err(e) => return Err(e),
        };
        drop(stage);
        assert_eq!(fs::read(kept.join("keep"))?, b"old");
        assert_eq!(fs::read(path.join("unknown"))?, b"unrelated");
        assert!(path.join("raw").is_symlink());
        assert!(!path.join("raw.d").exists());
        Ok(())
    }

    #[test]
    fn binary_roots_require_a_normal_relative_path() {
        assert!(normal_relative(Path::new("tools/my-bin/main.rs")));
        for path in [
            "",
            "/entry.rs",
            "../entry.rs",
            "./entry.rs",
            "dir/./entry.rs",
            "dir//entry.rs",
            "dir/../entry.rs",
        ] {
            assert!(!normal_relative(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn edit_hint_binds_the_unit_and_each_edited_path_and_digest() {
        let mut unit = Binding {
            plan: [1; 16],
            unit: [2; 32],
            invocation: [3; 32],
            incremental: true,
        };
        let a = (Path::new("src/a"), [4; 32]);
        let b = (Path::new("src/b"), [4; 32]);
        let both = BTreeMap::from([a, b]);
        let digest = edit_digest(&unit, &both);
        assert_eq!(digest, edit_digest(&unit, &BTreeMap::from([b, a])));
        assert_ne!(digest, edit_digest(&unit, &BTreeMap::from([a])));
        assert_ne!(
            edit_digest(&unit, &BTreeMap::from([a])),
            edit_digest(&unit, &BTreeMap::from([b]))
        );
        assert_ne!(
            digest,
            edit_digest(&unit, &BTreeMap::from([(a.0, [5; 32]), b]))
        );
        unit.unit[0] ^= 1;
        assert_ne!(digest, edit_digest(&unit, &both));
    }

    #[test]
    fn run_dep_info_ignores_output_paths_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let source = root.join("main.rs");
        let path = root.join("unit.d");
        fs::write(&source, "").unwrap();
        fs::write(root.join("more"), "").unwrap();
        let check = |out: &str, extra: &str| {
            fs::write(&path, format!("{out}: main.rs\n\nmain.rs:\n{extra}")).unwrap();
            deps(&path, &root, &source)
        };
        let old = check("a/app", "").unwrap();
        assert_eq!(old, check("b/app", "").unwrap());
        assert_ne!(old, check("b/app", "# env-dep:NEW=1\n").unwrap());
        let added = check("b/app", "more:\n").unwrap();
        assert_ne!(old, added);
        assert!(added.files.contains(&root.join("more")));
        assert!(check("b/app", "missing:\n").is_err());
        std::os::unix::fs::symlink("more", root.join("alias")).unwrap();
        assert!(check("b/app", "alias:\n").is_err());
        assert!(check("b/app", &" ".repeat(64 * 1024)).is_err());
    }
}
