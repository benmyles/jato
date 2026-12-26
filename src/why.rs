//! Reports for the last eight Cargo or diagnostic commands in a workspace and the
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
        if let Some(id) = token.as_deref().and_then(workspace_id) {
            let read = || -> Option<String> {
                let mut data = Vec::new();
                reader(&cache.join("why").join(id), false)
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

// The first writer publishes a complete header by rename. Give new reports
// an inode-local mark so that an older Jato, which never took a lock, can
// finish writing its own report. On filesystems without user attributes we
// always use the original publication path.
#[cfg(target_os = "linux")]
mod reuse {
    use super::*;
    use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
    use std::os::unix::fs::MetadataExt;

    const MARK: &std::ffi::CStr = c"user.jato.report1";

    pub(super) fn marked(file: &File, id: &str) -> bool {
        let mut value = [0u8; 64];
        fgetxattr(file, MARK, &mut value[..]) == Ok(value.len()) && value == id.as_bytes()
    }

    fn hold(file: &File) -> io::Result<()> {
        crate::ofd_lock::fcntl_ofd_type(file, libc::F_OFD_SETLKW, libc::F_RDLCK as _, 0)
    }

    pub(super) fn protect(file: &File) -> io::Result<()> {
        match hold(file) {
            // Without OFD locks, no writer here can reuse a file.
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
                ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    pub(super) fn mark(file: &File, id: &str) {
        if hold(file).is_ok() {
            let _ = fsetxattr(file, MARK, id.as_bytes(), XattrFlags::CREATE);
        }
    }

    pub(super) fn replace(
        path: &Path,
        id: &str,
        header: &str,
        save: Option<&Path>,
    ) -> Option<File> {
        let mut file = report_file(path, true).ok()?;
        crate::ofd_lock::fcntl_ofd_type(&file, libc::F_OFD_SETLK, libc::F_WRLCK as _, 0).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.mode() & 0o7777 != 0o600
            || meta.uid() != unsafe { libc::geteuid() }
            || !marked(&file, id)
        {
            return None;
        }
        // Only a matching workspace token or target key is ours to reset.
        let mut prefix = [0u8; 65];
        file.read_exact_at(&mut prefix, 0).ok()?;
        if header.as_bytes().get(..65)? != prefix {
            return None;
        }
        if let Some(save) = save {
            // Avoid a rename for each warm hit. The exclusive lock holds
            // this report still until its successor has a complete header.
            if meta.len() > 64 << 10 {
                return None;
            }
            let mut old = String::new();
            (&file).take(meta.len()).read_to_string(&mut old).ok()?;
            publish(save, id, &old)?;
        }
        file.set_len(0).ok()?;
        file.write_all(header.as_bytes()).ok()?;
        // Convert the same OFD lock without a gap. All readers and writers
        // now pin this generation, even a child that outlives its parent.
        hold(&file).ok()?;
        Some(file)
    }
}

fn report_file(path: &Path, append: bool) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .append(append)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn reader(path: &Path, append: bool) -> io::Result<File> {
    let file = report_file(path, append)?;
    #[cfg(target_os = "linux")]
    reuse::protect(&file)?;
    Ok(file)
}

fn publish(path: &Path, id: &str, header: &str) -> Option<File> {
    #[cfg(target_os = "linux")]
    if let Some(file) = reuse::replace(path, id, header, None) {
        return Some(file);
    }
    let dir = path.parent()?;
    // Usually the first thing a command writes to a new cache.
    crate::cas::make_cache_dir(dir.parent()?).ok()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .ok()?;
    let mut file = tempfile::Builder::new()
        .append(true)
        .tempfile_in(dir)
        .ok()?;
    file.write_all(header.as_bytes()).ok()?;
    #[cfg(target_os = "linux")]
    reuse::mark(file.as_file(), id);
    file.persist(path).ok()
}

fn open(token: String) -> Option<(String, File)> {
    join(&dir()?, token)
}

fn workspace_id(token: &str) -> Option<&str> {
    let (workspace, nonce) = token.split_once('.')?;
    if workspace.len() != 64
        || nonce.is_empty()
        || nonce.len() > 64
        || !workspace
            .bytes()
            .chain(nonce.bytes())
            .all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(workspace)
}

/// The current report remains at why/KEY. Its nonce starts with the slot
/// it will take among the seven older reports when the next command starts.
/// No clock comparison or directory scan is needed, even for overlapping runs.
pub const OLDER: usize = 7;

fn slot(digit: u8) -> usize {
    usize::from(digit.wrapping_sub(b'0')) % OLDER
}

fn history_path(directory: &Path, id: &str, slot: usize) -> PathBuf {
    directory
        .with_file_name("why-history")
        .join(format!("{id}.{slot}"))
}

fn current_slot(path: &Path, id: &str) -> Option<usize> {
    let mut prefix = [0; 66];
    reader(path, false)
        .ok()?
        .read_exact_at(&mut prefix, 0)
        .ok()?;
    (workspace_id(std::str::from_utf8(&prefix).ok()?)? == id).then(|| slot(prefix[65]))
}

fn history_lock(directory: &Path, id: &str) -> Option<crate::ofd_lock::OfdLock> {
    use crate::ofd_lock::{OfdLock, key_offset};
    OfdLock::lock(
        directory.parent()?,
        "why",
        key_offset("jato why", id.as_bytes()),
    )
    .ok()
}

fn workspace_report(
    directory: &Path,
    id: &str,
    nonce: &str,
    title: &str,
) -> Option<(String, File)> {
    let guard = history_lock(directory, id);
    let path = directory.join(id);
    let previous = guard.as_ref().and_then(|_| current_slot(&path, id));
    let next = previous.map_or(0, |n| (n + 1) % OLDER);
    let token = format!("{id}.{next}{nonce}");
    let header = format!("{token}\n{title}");
    if let Some(n) = previous {
        let saved = history_path(directory, id, n);
        #[cfg(target_os = "linux")]
        if let Some(file) = reuse::replace(&path, id, &header, Some(&saved)) {
            return Some((token, file));
        }
        // A writer still holds the report, or it is large. Keep its inode,
        // and let publish replace the current name with a fresh file.
        if fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(saved.parent()?)
            .is_ok()
        {
            let _ = fs::remove_file(&saved);
            let _ = fs::hard_link(&path, &saved);
        }
    }
    Some((token, publish(&path, id, &header)?))
}

fn join(directory: &Path, token: String) -> Option<(String, File)> {
    let workspace = workspace_id(&token)?;
    let header = format!("{token}\n");
    let mut read = vec![0; header.len()];
    let mut find = |path: &Path| {
        let file = reader(path, true).ok()?;
        file.read_exact_at(&mut read, 0).ok()?;
        (read == header.as_bytes()).then_some(file)
    };
    let file = find(&directory.join(workspace)).or_else(|| {
        find(&history_path(
            directory,
            workspace,
            slot(token.as_bytes()[65]),
        ))
    })?;
    Some((token, file))
}

pub fn begin(subcommand: &str) {
    REPORT.get_or_init(|| {
        if std::env::var_os("JATO_SESSION").is_some() {
            return open(std::env::var(RUN).ok()?);
        }
        let root = workspace().ok()?;
        let workspace = key(&root);
        let nonce = format!(
            "{:x}{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos()
        );
        let driver = if subcommand == "diag" {
            "Jato"
        } else {
            "Cargo"
        };
        let header = format!(
            "{driver} {subcommand}\nWorkspace {}\n",
            serde_json::to_string(&root.to_string_lossy()).ok()?
        );
        workspace_report(&dir()?, &workspace, &nonce, &header)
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

// Only a new target enumerates its shard.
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
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis();
        let header = format!(
            "{id}\nCargo {subcommand}\nWorkspace {}\nTarget {}\nObserved at Unix ms {at}\n",
            serde_json::to_string(&work.to_string_lossy()).ok()?,
            serde_json::to_string(&target.to_string_lossy()).ok()?,
        );
        let new_target = !path.exists();
        let published = publish(&path, &id, &header)?;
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
    let file = match reader(&target_report_path(cache, &id), false) {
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

pub fn last(cache: &Path, ago: usize) -> Option<String> {
    read_report(&cache.join("why"), &key(&workspace().ok()?), ago)
}

fn read_report(directory: &Path, id: &str, ago: usize) -> Option<String> {
    let mut bytes = Vec::new();
    let mut path = directory.join(id);
    let file = if ago == 0 {
        reader(&path, false).ok()?
    } else {
        if ago > OLDER || !path.exists() {
            return None;
        }
        let _lock = history_lock(directory, id)?;
        let current = current_slot(&path, id)?;
        path = history_path(directory, id, (current + OLDER - ago) % OLDER);
        reader(&path, false).ok()?
    };
    file.take(MAX + 2049).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let (token, report) = text.split_once('\n')?;
    (workspace_id(token)? == id).then(|| report.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Until nobody has the report open any more. A child that another
    /// test starts holds a copy of every open file until it runs its
    /// program, and on a busy host that takes a while.
    #[cfg(target_os = "linux")]
    fn let_go(path: &Path) {
        use crate::ofd_lock::fcntl_ofd_type;
        let file = report_file(path, true).unwrap();
        let lock = |kind| fcntl_ofd_type(&file, libc::F_OFD_SETLK, kind, 0);
        let begun = std::time::Instant::now();
        while lock(libc::F_WRLCK as _).is_err() {
            assert!(begun.elapsed().as_secs() < 60, "a closed report stays open");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        lock(libc::F_UNLCK as _).unwrap();
    }

    #[test]
    fn an_earlier_command_can_finish_in_its_own_report() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("why");
        let id = key(scratch.path());
        let start = |n| {
            workspace_report(&dir, &id, &format!("{n:x}"), &format!("Cargo build {n}\n")).unwrap()
        };
        let (token, writer) = start(1);
        drop(start(2));
        let child = join(&dir, token.clone()).unwrap().1;
        append(&writer, MAX, "first", "finished");
        append(&child, MAX, "child", "late");
        let saved = || read_report(&dir, &id, 1).unwrap();
        assert_eq!(saved(), "Cargo build 1\n[first] finished\n[child] late\n");
        for n in 3..=10 {
            drop(start(n));
        }
        append(&child, MAX, "child", "too late");
        assert!(join(&dir, token).is_none());
        assert_eq!(saved(), "Cargo build 9\n");
        assert_eq!(read_report(&dir, &id, 7).unwrap(), "Cargo build 3\n");
        assert_eq!(
            fs::read_dir(scratch.path().join("why-history"))
                .unwrap()
                .count(),
            7
        );
    }

    #[test]
    fn a_writer_a_child_and_a_reader_each_keep_the_open_report() {
        use std::io::Seek;
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let id = key(dir);
        let path = dir.join(&id);
        let start = |n| publish(&path, &id, &format!("{id}.{n}\nCargo check {n}\n")).unwrap();
        let first = start(1);
        let mut child = join(dir, format!("{id}.1")).unwrap().1;
        drop(first);
        let second = start(2);
        append(&child, MAX, "first", "late event");
        assert!(join(dir, format!("{id}.1")).is_none());
        let mut previous = String::new();
        child.rewind().unwrap();
        child.read_to_string(&mut previous).unwrap();
        assert!(previous.ends_with("Cargo check 1\n[first] late event\n"));
        let mut reading = reader(&path, false).unwrap();
        drop(second);
        let third = start(3);
        previous.clear();
        reading.read_to_string(&mut previous).unwrap();
        assert_eq!(previous, format!("{id}.2\nCargo check 2\n"));
        let fourth = start(4);
        append(&third, MAX, "third", "not current");
        append(&fourth, MAX, "fourth", "current");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{id}.4\nCargo check 4\n[fourth] current\n")
        );
    }

    #[test]
    fn an_idle_report_can_start_over_without_carrying_events_or_tokens() {
        use std::os::unix::fs::MetadataExt;
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let id = key(dir);
        let path = dir.join(&id);
        let first = publish(&path, &id, &format!("{id}.1\nCargo build\n")).unwrap();
        append(&first, MAX, "build", &"obsolete".repeat(256));
        let old = first.metadata().unwrap();
        #[cfg(target_os = "linux")]
        let supported = reuse::marked(&first, &id) && old.mode() & 0o7777 == 0o600;
        drop(first);
        #[cfg(target_os = "linux")]
        if supported {
            let_go(&path);
        }
        let latest = format!("{id}.2\nJato diag\n");
        let second = publish(&path, &id, &latest).unwrap();
        let same = old.ino() == second.metadata().unwrap().ino();
        #[cfg(target_os = "linux")]
        assert_eq!(same, supported);
        #[cfg(not(target_os = "linux"))]
        assert!(!same);
        assert!(join(dir, format!("{id}.1")).is_none());
        let child = join(dir, format!("{id}.2")).unwrap().1;
        append(&child, MAX, "cargo", "done");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{latest}[cargo] done\n")
        );
    }

    #[test]
    fn replacing_a_report_never_resets_a_link_or_an_older_writers_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let id = key(dir);
        let path = dir.join(&id);
        let other = dir.join("another");
        let start = |n| publish(&path, &id, &format!("{id}\nCargo check {n}\n")).unwrap();
        fs::write(&path, format!("{id}\nCargo build\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let legacy = File::open(&path).unwrap();
        let first = start(1);
        assert_eq!(legacy.metadata().unwrap().nlink(), 0);
        drop(first);
        fs::hard_link(&path, &other).unwrap();
        drop(start(2));
        let expected = format!("{id}\nCargo check 1\n");
        assert_eq!(fs::read_to_string(&other).unwrap(), expected);
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        drop(start(3));
        assert_eq!(fs::read_to_string(&other).unwrap(), expected);
        fs::write(&path, format!("{}\nCargo check 3\n", key(&other))).unwrap();
        let wrong = File::open(&path).unwrap();
        drop(start(4));
        assert_eq!(wrong.metadata().unwrap().nlink(), 0);
    }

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
