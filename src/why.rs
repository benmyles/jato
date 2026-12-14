//! Reports for the last Cargo or diagnostic command in a workspace and the
//! last supervised build in a target. Each writer keeps its own open inode.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

const RUN: &str = "JATO_WHY_RUN";
const MAX: u64 = 8 << 20;
static REPORT: OnceLock<Option<(String, File)>> = OnceLock::new();
#[cfg(target_os = "linux")]
static DIAG_DECISION: OnceLock<String> = OnceLock::new();
static TARGET_REPORT: OnceLock<Option<File>> = OnceLock::new();
const TARGET_MAX: u64 = 32 << 10;

fn workspace() -> io::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    Ok(crate::roots::workspace_above(&cwd).unwrap_or(cwd))
}

fn key(path: &Path) -> String {
    blake3::hash(path.as_os_str().as_bytes())
        .to_hex()
        .to_string()
}

// The workspace key is already propagated to children. Look up the name
// once, even if a newer run in the same workspace replaced the report.
pub fn admission_checkout(cache: &Path) -> &'static str {
    static CHECKOUT: OnceLock<String> = OnceLock::new();
    CHECKOUT.get_or_init(|| {
        let token = REPORT
            .get()
            .and_then(Option::as_ref)
            .map(|(token, _)| token.clone())
            .or_else(|| std::env::var(RUN).ok());
        if let Some((id, _)) = token.as_deref().and_then(|s| s.split_once('.'))
            && id.len() == 64
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let read = || -> Option<String> {
                let mut data = Vec::new();
                File::open(cache.join("why").join(id))
                    .ok()?
                    .take(32768)
                    .read_to_end(&mut data)
                    .ok()?;
                let line = data
                    .split(|c| *c == b'\n')
                    .nth(2)?
                    .strip_prefix(b"Workspace ")?;
                let value: String = serde_json::from_slice(line).ok()?;
                (key(Path::new(&value)) == id).then_some(value)
            };
            return read().unwrap_or_else(|| format!("workspace {id}"));
        }
        // Cargo used jato as RUSTC_WRAPPER without a top-level jato.
        // A registry compiler runs inside the registry; its Cargo parent's
        // invocation directory identifies the build requesting it.
        #[cfg(target_os = "linux")]
        {
            let parent = PathBuf::from(format!("/proc/{}", unsafe { libc::getppid() }));
            if std::fs::read_link(parent.join("exe"))
                .is_ok_and(|p| p.file_name().is_some_and(|n| n == "cargo"))
                && let Ok(cwd) = std::fs::read_link(parent.join("cwd"))
            {
                return crate::roots::workspace_above(&cwd)
                    .unwrap_or(cwd)
                    .to_string_lossy()
                    .into_owned();
            }
        }
        "(unattributed)".into()
    })
}

fn dir() -> Option<PathBuf> {
    Some(crate::cas::cache_dir().ok()?.join("why"))
}

fn open(token: String) -> Option<(String, File)> {
    let (workspace, nonce) = token.split_once('.')?;
    if workspace.len() != 64
        || nonce.len() > 64
        || !token.bytes().all(|b| b.is_ascii_hexdigit() || b == b'.')
    {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .open(dir()?.join(workspace))
        .ok()?;
    let header = format!("{token}\n");
    let mut read = vec![0; header.len()];
    file.read_exact_at(&mut read, 0).ok()?;
    (read == header.as_bytes()).then_some((token, file))
}

pub fn begin(subcommand: &str) {
    REPORT.get_or_init(|| {
        if std::env::var_os("JATO_SESSION").is_some() {
            return open(std::env::var(RUN).ok()?);
        }
        let root = workspace().ok()?;
        let workspace = key(&root);
        let token = format!(
            "{}.{:x}{:x}",
            workspace,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos()
        );
        let dir = dir()?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .ok()?;
        let mut file = tempfile::NamedTempFile::new_in(&dir).ok()?;
        let driver = if subcommand == "diag" {
            "Jato"
        } else {
            "Cargo"
        };
        writeln!(
            file,
            "{token}\n{driver} {subcommand}\nWorkspace {}",
            serde_json::to_string(&root.to_string_lossy()).ok()?
        )
        .ok()?;
        let writer = OpenOptions::new().append(true).open(file.path()).ok()?;
        file.persist(dir.join(workspace)).ok()?;
        Some((token, writer))
    });
}

pub fn pass(cmd: &mut Command) {
    if let Some(Some((token, _))) = REPORT.get() {
        cmd.env(RUN, token);
    }
}

/// A diagnostic may start more than one Cargo check. Keep all of them
/// in the parent's workspace report. Each supervised target also gets
/// the reason, even if a concurrent command replaced the workspace report.
#[cfg(target_os = "linux")]
pub fn diagnostic_decision(message: &str) {
    event("diag", message);
    let _ = DIAG_DECISION.set(bounded(message, 1536).to_owned());
}

#[cfg(target_os = "linux")]
pub fn pass_diagnostic(cmd: &mut Command) {
    if let Some(decision) = DIAG_DECISION.get() {
        cmd.arg("__diag-cargo").arg(decision);
        pass(cmd);
    }
}

#[cfg(target_os = "linux")]
pub fn is_diagnostic() -> bool {
    DIAG_DECISION.get().is_some()
}

#[cfg(target_os = "linux")]
pub fn join_diagnostic(decision: &str) {
    // Never open the replacement by name alone or start a new report
    // when the inherited token no longer matches.
    REPORT.get_or_init(|| open(std::env::var(RUN).ok()?));
    let _ = DIAG_DECISION.set(bounded(decision, 1536).to_owned());
}

const TARGETS_PER_SHARD: usize = 16;

fn target_report_path(cache: &Path, id: &str) -> PathBuf {
    cache.join("why-targets").join(&id[..2]).join(&id[2..])
}

// Only a new target enumerates its shard. Ordinary repeats cost one rename.
fn trim_target_reports(shard: &Path, current: &Path) {
    let Ok(entries) = fs::read_dir(shard) else {
        return;
    };
    let mut older: Vec<_> = entries
        .take(TARGETS_PER_SHARD * 4)
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p != current
                && p.file_name().is_some_and(|s| {
                    s.len() == 62 && s.as_bytes().iter().all(u8::is_ascii_hexdigit)
                })
        })
        .collect();
    if older.len() < TARGETS_PER_SHARD {
        return;
    }
    older.sort_by_cached_key(|p| fs::symlink_metadata(p).and_then(|s| s.modified()).ok());
    for p in &older[..older.len() + 1 - TARGETS_PER_SHARD] {
        let _ = fs::remove_file(p);
    }
}

/// Called once the supervisor has taken its turn in the resolved target.
/// A later run can replace the name but never the open report.
pub fn begin_target(cache: &Path, target: &Path, work: &Path, subcommand: &str) {
    TARGET_REPORT.get_or_init(|| {
        let id = key(target);
        let path = target_report_path(cache, &id);
        let dir = path.parent()?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .ok()?;
        let mut file = tempfile::NamedTempFile::new_in(dir).ok()?;
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis();
        writeln!(
            file,
            "{id}\nCargo {subcommand}\nWorkspace {}\nTarget {}\nObserved at Unix ms {at}",
            serde_json::to_string(&work.to_string_lossy()).ok()?,
            serde_json::to_string(&target.to_string_lossy()).ok()?,
        )
        .ok()?;
        let new_target = !path.exists();
        let published = file.persist(&path).ok()?;
        #[cfg(target_os = "linux")]
        if let Some(decision) = DIAG_DECISION.get() {
            append(&published, TARGET_MAX, "diag", decision);
        }
        if new_target {
            trim_target_reports(dir, &path);
        }
        Some(published)
    });
}

pub fn bounded(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn event(name: &str, message: &str) {
    let Some((_, file)) = REPORT.get_or_init(|| open(std::env::var(RUN).ok()?)) else {
        return;
    };
    append(file, MAX, name, message);
}

pub fn build_event(name: &str, message: &str) {
    event(name, message);
    if let Some(Some(file)) = TARGET_REPORT.get() {
        append(file, TARGET_MAX, name, message);
    }
}

fn append(file: &File, limit: u64, name: &str, message: &str) {
    if file.metadata().is_ok_and(|m| m.len() < limit) {
        let mut line = format!("[{name}] {message}");
        if line.len() > 2048 {
            line.truncate(bounded(&line, 2048).len());
        }
        let line = line.replace(['\n', '\r'], " ") + "\n";
        let _ = (&*file).write(line.as_bytes());
    }
}

/// Read only the requested target. In particular, do not open the cache
/// index or create a missing target or cache just to explain a build.
pub fn for_target(cache: &Path, path: &Path) -> io::Result<Option<String>> {
    let target = crate::roots::canonical_target(&std::env::current_dir()?.join(path));
    let id = key(&target);
    let file = match File::open(target_report_path(cache, &id)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut text = String::new();
    file.take(TARGET_MAX + 2049).read_to_string(&mut text)?;
    Ok(text
        .split_once('\n')
        .and_then(|(header, rest)| (header == id).then(|| rest.to_owned())))
}

pub fn last(cache: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(cache.join("why").join(key(&workspace().ok()?)))
        .ok()?
        .take(MAX + 2049)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.split_once('\n')?.1.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_reports_check_identity_and_keep_a_bounded_shard() {
        let scratch = tempfile::tempdir().unwrap();
        let cache = scratch.path();
        let target = cache.join("target");
        let id = key(&crate::roots::canonical_target(&target));
        let report = target_report_path(cache, &id);
        let shard = report.parent().unwrap();
        fs::create_dir_all(shard).unwrap();
        fs::write(&report, format!("{id}\nCargo check\n")).unwrap();
        assert_eq!(
            for_target(cache, &target).unwrap().as_deref(),
            Some("Cargo check\n")
        );
        fs::write(&report, "different header\nCargo build\n").unwrap();
        assert!(for_target(cache, &target).unwrap().is_none());
        assert!(!target.exists());

        let unrelated = shard.join("z".repeat(62));
        fs::write(&unrelated, "").unwrap();
        for n in 0..TARGETS_PER_SHARD + 2 {
            fs::write(shard.join(format!("{n:062x}")), "").unwrap();
        }
        trim_target_reports(shard, &report);
        assert!(report.is_file() && unrelated.is_file());
        assert_eq!(fs::read_dir(shard).unwrap().count(), TARGETS_PER_SHARD + 1);
    }
}
