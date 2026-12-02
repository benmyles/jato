//! Compiler diagnostics for saved files, including the automatic second opinion on inference.
use super::{CliLspSession, DiagItem, display_path, lsp_severity_name, uri_to_path};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Verification {
    pub(super) packages: Vec<OsString>,
    pub(super) failed: bool,
    pub(super) other_failed: bool,
    pub(super) unverified: Vec<DiagItem>,
    pub(super) unverified_files: Vec<String>,
}

pub(super) struct CompilerCheck<'a> {
    pub(super) workspace: &'a Path,
    pub(super) base: &'a Path,
    pub(super) deadline: Instant,
    pub(super) timeout_secs: u64,
    metadata: std::cell::OnceCell<Value>,
}

impl<'a> CompilerCheck<'a> {
    pub(super) fn new(
        workspace: &'a Path,
        base: &'a Path,
        deadline: Instant,
        timeout_secs: u64,
    ) -> Self {
        Self {
            workspace,
            base,
            deadline,
            timeout_secs,
            metadata: std::cell::OnceCell::new(),
        }
    }

    fn workspace_metadata(&self) -> Result<&Value> {
        if let Some(m) = self.metadata.get() {
            return Ok(m);
        }
        let mut cmd = crate::cargo_command(&[], crate::CargoOptions::default())?;
        cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
        let (status, out, err) = self.capture(cmd)?;
        if !status.success() {
            bail!(
                "could not identify the Cargo packages for compiler verification: {}",
                std::io::read_to_string(err)?
            );
        }
        let metadata: Value = serde_json::from_reader(out)?;
        let _ = self.metadata.set(metadata);
        Ok(self.metadata.get().unwrap())
    }
    // Use files so a verbose Cargo child cannot block on pipe capacity or leave
    // the caller hanging if a descendant inherits its output descriptors.
    fn capture(&self, mut cmd: Command) -> Result<(ExitStatus, fs::File, fs::File)> {
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        cmd.current_dir(self.workspace)
            .stdin(Stdio::null())
            .process_group(0)
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?);
        let mut child = cmd.spawn().context("starting Cargo for diagnostics")?;
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if Instant::now() >= self.deadline {
                // The child is unreaped and owns this process group. Compilers
                // and build scripts should release the target and their permits.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "timed out after {} s checking with rustc. Compiler verification is incomplete.",
                    self.timeout_secs
                );
            }
            thread::sleep(Duration::from_millis(25));
        };
        stdout.rewind()?;
        stderr.rewind()?;
        Ok((status, stdout, stderr))
    }

    pub(super) fn verify_diagnostics(
        &self,
        sess: &mut CliLspSession,
        items: &mut Vec<DiagItem>,
        target_files: &[PathBuf],
        max_sev: u8,
    ) -> Result<Verification> {
        let mut verification = Verification::default();
        // A full, empty LSP report is also rust-analyzer's fallback for a
        // file missing from its VFS or classified as a library. A global
        // ready notification cannot establish coverage of this worktree.
        let reported: BTreeSet<_> = items.iter().map(|d| self.base.join(&d.file)).collect();
        let empty: BTreeSet<_> = target_files
            .iter()
            .filter(|p| !reported.contains(*p))
            .cloned()
            .collect();
        let suspects: BTreeSet<_> = empty
            .iter()
            .cloned()
            .chain(
                items
                    .iter()
                    .filter(|d| d.inference_error())
                    .map(|d| self.base.join(&d.file)),
            )
            .collect();
        if suspects.is_empty() {
            return Ok(verification);
        }
        let mut scope = CheckScope::default();
        let mut compiler = Vec::new();
        // The previous daemon already identifies dirty buffers on each
        // pull. Its saved-file clients can verify immediately on upgrade.
        let before = if sess.supports_snapshots {
            let snapshots = editor_snapshots(sess)?;
            sess.editor_buffers
                .extend(snapshots.keys().filter_map(|uri| uri_to_path(uri)));
            snapshots
        } else {
            BTreeMap::new()
        };
        let mut snapshot = None;
        let can_check = if before.is_empty() {
            sess.editor_buffers.is_empty()
        } else {
            snapshot = EditorFiles::prepare(self.workspace, &before)?;
            snapshot.is_some()
        };
        if can_check {
            scope = self.package_scope(&suspects)?;
            verification.packages.extend(scope.packages.iter().cloned());
            if !verification.packages.is_empty() {
                let pkg_selection = verification
                    .packages
                    .iter()
                    .flat_map(|p| [OsString::from("-p"), p.clone()])
                    .collect::<Vec<_>>();
                let (first_selection, first_all_targets) =
                    scope.initial_check_args(&suspects, &pkg_selection, &before);
                let result = self.run(
                    &first_selection,
                    first_all_targets,
                    target_files,
                    max_sev,
                    Some(&mut scope),
                    snapshot.as_ref(),
                );
                match result {
                    Ok((items, failed, other)) => {
                        compiler = items;
                        verification.failed = failed;
                        verification.other_failed = other;
                        // If a targeted check (lib/bins or single test) passed
                        // without covering every suspect file (for example a
                        // helper module included only under `#[cfg(test)]` or
                        // an unreferenced file), escalate once to `--all-targets`
                        // so coverage remains sound.
                        if !first_all_targets && !failed {
                            let errors_so_far: BTreeSet<_> = compiler
                                .iter()
                                .filter(|d| d.severity == "error")
                                .map(|d| self.base.join(&d.file))
                                .collect();
                            let uncovered = suspects
                                .iter()
                                .any(|p| !scope.covered.contains(p) && !errors_so_far.contains(p));
                            if uncovered {
                                match self.run(
                                    &pkg_selection,
                                    true,
                                    target_files,
                                    max_sev,
                                    Some(&mut scope),
                                    snapshot.as_ref(),
                                ) {
                                    Ok((more_items, more_failed, more_other)) => {
                                        compiler.extend(more_items);
                                        compiler.sort();
                                        compiler.dedup();
                                        verification.failed |= more_failed;
                                        verification.other_failed |= more_other;
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                        }
                    }
                    Err(e)
                        if snapshot.is_some()
                            && e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                                matches!(
                                    e.raw_os_error(),
                                    Some(libc::EPERM | libc::EACCES | libc::EINVAL | libc::ENOSYS)
                                )
                            }) =>
                    {
                        verification.packages.clear();
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let changed = if sess.supports_snapshots {
            editor_snapshots(sess)? != before
        } else if can_check {
            let file = suspects.first().unwrap();
            sess.pull_diagnostics(
                file,
                &super::path_to_uri(file),
                self.base,
                max_sev,
                &mut Vec::new(),
                sess.deadline,
            )?;
            !sess.editor_buffers.is_empty()
        } else {
            false
        };
        if changed {
            bail!("an editor buffer changed during compiler verification. Run `jato diag` again.");
        }
        let errors_here: BTreeSet<_> = compiler
            .iter()
            .filter(|d| d.severity == "error")
            .map(|d| self.base.join(&d.file))
            .collect();
        verification.unverified_files = empty
            .iter()
            .filter(|p| !scope.covered.contains(*p) && !errors_here.contains(*p))
            .map(|p| display_path(p, self.base))
            .collect();
        items.retain(|d| {
            if !d.inference_error() {
                return true;
            }
            // A diagnostic in this file proves rustc reached it, even when
            // the crate failed before Cargo emitted a completed artifact.
            let file = self.base.join(&d.file);
            if !scope.covered.contains(&file) && !errors_here.contains(&file) {
                verification.unverified.push(d.clone());
            }
            false
        });
        items.extend(compiler);
        Ok(verification)
    }

    /// Package directories owning `files`, plus transitive local workspace
    /// path-dependency package directories. Used to scope `git status`
    /// synchronization and stale-view detection when explicit files are queried.
    pub(super) fn relevant_dirs(&self, files: &[PathBuf]) -> Result<Vec<PathBuf>> {
        let metadata = self.workspace_metadata()?;
        let members = metadata["packages"]
            .as_array()
            .context("missing Cargo packages")?;
        let mut dir_by_name: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut deps_by_dir: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        let mut pkg_entries: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
        for pkg in members {
            let Some(manifest) = pkg["manifest_path"].as_str().map(Path::new) else {
                continue;
            };
            let Some(dir) = manifest.parent() else {
                continue;
            };
            let canon_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
            if let Some(name) = pkg["name"].as_str() {
                dir_by_name.insert(name.to_owned(), canon_dir.clone());
            }
            let target_srcs: Vec<PathBuf> = pkg["targets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["src_path"].as_str())
                .map(|p| fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p)))
                .collect();
            pkg_entries.push((canon_dir.clone(), target_srcs));
            let mut dep_dirs = Vec::new();
            for dep in pkg["dependencies"].as_array().into_iter().flatten() {
                if let Some(path) = dep["path"].as_str() {
                    let p = PathBuf::from(path);
                    dep_dirs.push(fs::canonicalize(&p).unwrap_or(p));
                }
            }
            deps_by_dir.insert(canon_dir, dep_dirs);
        }
        // Also resolve any workspace dependencies named without explicit `path`
        // (though `--no-deps` populates `path` for all path deps).
        let _ = dir_by_name;
        let mut queue: Vec<PathBuf> = Vec::new();
        let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
        for file in files {
            let owner = pkg_entries
                .iter()
                .filter_map(|(dir, srcs)| {
                    let exact = srcs.iter().any(|p| p == file);
                    (exact || file.starts_with(dir))
                        .then_some(((exact, dir.components().count()), dir))
                })
                .max_by_key(|(rank, _)| *rank)
                .map(|(_, dir)| dir.clone());
            if let Some(dir) = owner
                && seen.insert(dir.clone())
            {
                queue.push(dir);
            }
        }
        while let Some(dir) = queue.pop() {
            if let Some(deps) = deps_by_dir.get(&dir) {
                for dep in deps {
                    if seen.insert(dep.clone()) {
                        queue.push(dep.clone());
                    }
                }
            }
        }
        Ok(seen.into_iter().collect())
    }

    fn package_scope(&self, files: &BTreeSet<PathBuf>) -> Result<CheckScope> {
        let metadata = self.workspace_metadata()?;
        let members = metadata["packages"]
            .as_array()
            .context("missing Cargo packages")?;
        let mut scope = CheckScope::default();
        for file in files {
            let owner = members
                .iter()
                .filter_map(|pkg| {
                    let manifest = Path::new(pkg["manifest_path"].as_str()?);
                    let dir = manifest.parent()?;
                    let target = pkg["targets"]
                        .as_array()?
                        .iter()
                        .any(|t| t["src_path"].as_str().is_some_and(|p| Path::new(p) == file));
                    (target || file.starts_with(dir)).then_some((
                        (target, dir.components().count()),
                        manifest,
                        dir,
                        pkg["name"].as_str()?,
                        pkg["targets"].as_array()?,
                    ))
                })
                .max_by_key(|(rank, ..)| *rank);
            if let Some((_, manifest, dir, name, targets)) = owner {
                scope.packages.insert(OsString::from(name));
                scope
                    .by_manifest
                    .entry(manifest.to_owned())
                    .or_default()
                    .insert(file.clone());
                scope.pkg_dir_by_file.insert(file.clone(), dir.to_owned());
                if let Some(exact) = targets.iter().find_map(|t| {
                    let src = Path::new(t["src_path"].as_str()?);
                    if src != file {
                        return None;
                    }
                    let tname = t["name"].as_str()?;
                    let kind = t["kind"].as_array()?.first()?.as_str()?;
                    let flag = match kind {
                        "test" => "--test",
                        "example" => "--example",
                        "bench" => "--bench",
                        _ => return None,
                    };
                    Some((OsString::from(name), flag, OsString::from(tname)))
                }) {
                    scope.exact_target_by_file.insert(file.clone(), exact);
                }
            }
        }
        Ok(scope)
    }

    pub(super) fn run(
        &self,
        selection: &[OsString],
        all_targets: bool,
        filter_files: &[PathBuf],
        max_sev: u8,
        mut scope: Option<&mut CheckScope>,
        snapshot: Option<&EditorFiles>,
    ) -> Result<(Vec<DiagItem>, bool, bool)> {
        let mut cmd =
            Command::new(crate::ra::own_jato_exe().context("locating current jato binary")?);
        cmd.arg("check").args(selection);
        if all_targets {
            cmd.arg("--all-targets");
        }
        cmd.arg("--message-format=json");
        if let Some(files) = snapshot {
            files.apply(&mut cmd)?;
        }
        let (status, stdout, stderr) = self.capture(cmd)?;
        let workspace_root = self.workspace;
        let base = self.base;
        let stdout_len = stdout.metadata()?.len();
        let filter_set: HashSet<PathBuf> = filter_files
            .iter()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();

        let mut diags = Vec::new();
        let mut finished = false;
        let mut saw_filtered_error = false;
        let mut saw_other_error = false;
        for line in BufReader::new(stdout.take(stdout_len)).split(b'\n') {
            let Ok(val) = serde_json::from_slice::<Value>(&line?) else {
                continue;
            };
            if val["reason"] == "build-finished" && val["success"] == true {
                finished = true;
            }
            if val["reason"] == "compiler-artifact"
                && let Some(scope) = scope.as_deref_mut()
            {
                scope.record_artifact(&val, self.workspace);
            }
            if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
                continue;
            }
            let Some(msg) = val.get("message") else {
                continue;
            };
            let level = msg.get("level").and_then(Value::as_str).unwrap_or("");
            let sev_num: u8 = match level {
                "error" | "error: internal compiler error" => 1,
                "warning" => 2,
                "note" => 3,
                "help" => 4,
                _ => continue,
            };
            let text = msg
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let code = msg
                .pointer("/code/code")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let spans = msg
                .get("spans")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let primary = spans
                .iter()
                .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                .or_else(|| spans.first());
            let Some(span) = primary else {
                if text.starts_with("aborting due to")
                    || text.contains("warning emitted")
                    || text.contains("warnings emitted")
                {
                    continue;
                }
                if sev_num == 1 {
                    if filter_set.is_empty() {
                        saw_filtered_error = true;
                    } else {
                        saw_other_error = true;
                    }
                }
                if filter_set.is_empty() && sev_num <= max_sev {
                    diags.push(DiagItem {
                        file: String::new(),
                        line: 0,
                        col: 0,
                        end_line: 0,
                        end_col: 0,
                        severity: lsp_severity_name(u64::from(sev_num)).to_owned(),
                        code,
                        source: Some("rustc".to_owned()),
                        message: text.to_owned(),
                    });
                }
                continue;
            };
            let Some(fname) = span.get("file_name").and_then(Value::as_str) else {
                continue;
            };
            let full_path = {
                let p = Path::new(fname);
                let joined = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    workspace_root.join(p)
                };
                fs::canonicalize(&joined).unwrap_or(joined)
            };
            if !filter_set.is_empty() && !filter_set.contains(&full_path) {
                if sev_num == 1 {
                    saw_other_error = true;
                }
                continue;
            }
            if sev_num == 1 {
                saw_filtered_error = true;
            }
            if sev_num > max_sev {
                continue;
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
            diags.push(DiagItem {
                file: display_path(&full_path, base),
                line: line_start,
                col: col_start,
                end_line: line_end,
                end_col: col_end,
                severity: lsp_severity_name(u64::from(sev_num)).to_owned(),
                code,
                source: Some("rustc".to_owned()),
                message: text.to_owned(),
            });
        }
        if status.success() && !finished {
            bail!(
                "Cargo exited without a successful build-finished message; compiler verification is incomplete."
            );
        }
        diags.sort();
        diags.dedup();
        if !status.success() && !saw_filtered_error && !saw_other_error {
            let length = stderr.metadata()?.len();
            let mut stderr_bytes = Vec::new();
            stderr.take(length).read_to_end(&mut stderr_bytes)?;
            let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
            if stderr.is_empty() {
                bail!("`jato check` failed with {status}");
            }
            bail!("`jato check` failed: {stderr}");
        }
        // If the workspace check failed (including due to errors in another crate
        // that prevented checking the requested file), fail the command cleanly.
        Ok((diags, !status.success(), saw_other_error))
    }
}

// A passing check of some other target cannot disprove an analyzer finding.
// Only consider sources of the selected package's artifacts in this check.
#[derive(Default)]
pub(super) struct CheckScope {
    packages: BTreeSet<OsString>,
    by_manifest: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    pkg_dir_by_file: BTreeMap<PathBuf, PathBuf>,
    exact_target_by_file: BTreeMap<PathBuf, (OsString, &'static str, OsString)>,
    covered: BTreeSet<PathBuf>,
}

impl CheckScope {
    /// Choose the cheapest sound initial `jato check` target selection for
    /// `suspects`:
    /// - If every suspect maps to explicit `--test`/`--example`/`--bench`
    ///   targets inside a single package, check only those targets.
    /// - If no suspect lives in `tests/`/`examples/`/`benches/` and none
    ///   contains `cfg(test)` or `#[test]`, check Cargo's default targets
    ///   (library + binaries, skipping integration tests, benches, examples,
    ///   and dev-dependencies); the caller escalates to `--all-targets` if any
    ///   suspect remains uncovered.
    /// - Otherwise check `--all-targets` directly.
    fn initial_check_args(
        &self,
        suspects: &BTreeSet<PathBuf>,
        pkg_selection: &[OsString],
        editor_buffers: &BTreeMap<String, String>,
    ) -> (Vec<OsString>, bool) {
        if self.packages.len() == 1
            && !suspects.is_empty()
            && suspects
                .iter()
                .all(|f| self.exact_target_by_file.contains_key(f))
        {
            let mut args = vec![
                OsString::from("-p"),
                self.packages.iter().next().unwrap().clone(),
            ];
            let mut seen = BTreeSet::new();
            for f in suspects {
                if let Some((_, flag, name)) = self.exact_target_by_file.get(f)
                    && seen.insert((*flag, name.clone()))
                {
                    args.push(OsString::from(*flag));
                    args.push(name.clone());
                }
            }
            return (args, false);
        }
        let need_all = suspects.iter().any(|f| {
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
        self.covered
            .extend(files.iter().filter(|p| Some(p.as_path()) == root).cloned());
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
                }
                if bytes.contains(&b' ') {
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
            // Cargo check emits a hashed .rmeta beside rustc's .d file.
            // The .d has a separate empty Make rule for each source.
            if output.extension() != Some(OsStr::new("rmeta")) {
                continue;
            }
            let Some(stem) = output.file_stem().and_then(OsStr::to_str) else {
                continue;
            };
            for name in [Some(stem), stem.strip_prefix("lib")].into_iter().flatten() {
                let Ok(dep) = fs::File::open(output.with_file_name(name).with_extension("d"))
                else {
                    continue;
                };
                for line in BufReader::new(dep).split(b'\n').map_while(Result::ok) {
                    let Some(source) = line.strip_suffix(b":") else {
                        continue;
                    };
                    if let Some(file) = needles.get(source) {
                        self.covered.insert((*file).clone());
                    }
                }
            }
        }
    }
}

fn file_has_inline_tests(path: &Path, editor_buffers: &BTreeMap<String, String>) -> bool {
    let uri = super::path_to_uri(path);
    let owned;
    let text = match editor_buffers.get(&uri) {
        Some(buf) => buf.as_str(),
        None => match fs::read_to_string(path) {
            Ok(s) => {
                owned = s;
                owned.as_str()
            }
            Err(_) => return true,
        },
    };
    text.contains("cfg(test)")
        || text.contains("#[test]")
        || text.contains("::test]")
        || text.contains("::test(")
}

fn editor_snapshots(sess: &mut CliLspSession) -> Result<BTreeMap<String, String>> {
    let value = sess.request("jato/editorSnapshots", serde_json::json!({}))?;
    serde_json::from_value(value).context("reading the editor source view from the Jato daemon")
}

/// Compile the captured editor text at its normal source paths in a private
/// mount namespace. Cargo artifacts and transient cache records stay private.
pub(super) struct EditorFiles {
    temp: tempfile::TempDir,
    files: Vec<(PathBuf, PathBuf)>,
}

impl EditorFiles {
    fn prepare(workspace: &Path, buffers: &BTreeMap<String, String>) -> Result<Option<Self>> {
        // With an unlocked dependency graph a check might write a new
        // Cargo.lock in the workspace. Only use the existing resolution.
        if !workspace.join("Cargo.lock").is_file() {
            return Ok(None);
        }
        let temp = tempfile::Builder::new()
            .prefix("jato-editor-check-")
            .tempdir()?;
        let mut files = Vec::new();
        for (uri, text) in buffers {
            let Some(path) = uri_to_path(uri) else {
                return Ok(None);
            };
            if !path.starts_with(workspace)
                || path.extension() != Some(OsStr::new("rs"))
                || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            {
                return Ok(None);
            }
            let copy = temp.path().join(files.len().to_string());
            fs::write(&copy, text)?;
            files.push((copy, path));
        }
        Ok(Some(Self { temp, files }))
    }

    fn apply(&self, cmd: &mut Command) -> Result<()> {
        let dir = self.temp.path();
        cmd.arg("--locked")
            .env("CARGO_TARGET_DIR", dir.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", dir.join("build"))
            .env("JATO_CACHE_DIR", dir.join("cache"))
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env("JATO_WHOLE_BUILDS", "0");
        crate::mount::attach_files(cmd, &self.files)?;
        Ok(())
    }
}
