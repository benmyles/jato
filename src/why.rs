//! Diagnostics collected by the integration harness. Compiler wrappers
//! share a checkout report. Only the supervisor writes target events.
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

const RUN: &str = "JATO_WHY_RUN";
const MAX: usize = 8 << 20;
const TARGET_MAX: usize = 32 << 10;
static REPORT: OnceLock<Option<Report>> = OnceLock::new();
static TARGET: OnceLock<Option<Target>> = OnceLock::new();

fn testing() -> bool {
    std::env::var_os("JATO_TEST_STATS").is_some_and(|v| v == "1")
}

struct Report {
    token: String,
    file: Mutex<File>,
}

impl Report {
    // Publish a complete header on a new inode. A previous invocation
    // and any wrappers already attached to it retain their own file.
    fn start(cache: &Path, root: &Path, subcommand: &str) -> Option<Self> {
        crate::cas::make_cache_dir(cache).ok()?;
        let dir = cache.join("why");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .ok()?;
        if !dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let id = blake3::hash(root.as_os_str().as_bytes()).to_hex();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        let token = format!("{id}.{:x}{:x}", std::process::id(), now.as_nanos());
        let mut file = tempfile::Builder::new()
            .append(true)
            .tempfile_in(&dir)
            .ok()?;
        writeln!(file, "{token}\nCargo {subcommand}\nWorkspace {root:?}").ok()?;
        let file = file.persist(dir.join(id.as_str())).ok()?;
        Some(Self {
            token,
            file: Mutex::new(file),
        })
    }

    // A delayed child must never append to a newer command's report.
    fn join(cache: &Path, token: String) -> Option<Self> {
        let (id, nonce) = token.split_once('.')?;
        if id.len() != 64
            || !(1..=64).contains(&nonce.len())
            || !id
                .bytes()
                .chain(nonce.bytes())
                .all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let dir = cache.join("why");
        if !dir.symlink_metadata().ok()?.is_dir() {
            return None;
        }
        let file = File::options()
            .read(true)
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(id))
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return None;
        }
        let mut header = vec![0; token.len() + 1];
        file.read_exact_at(&mut header, 0).ok()?;
        (header.strip_suffix(b"\n")? == token.as_bytes()).then_some(Self {
            token,
            file: Mutex::new(file),
        })
    }

    fn append(&self, line: &str) {
        let Ok(mut file) = self.file.lock() else {
            return;
        };
        // Serialize the size check across processes as well as recorder
        // threads. Each wrapper opened its own file description.
        if file.lock().is_err() {
            return;
        }
        if file.metadata().is_ok_and(|m| {
            m.nlink() <= 1 && m.len().saturating_add(line.len() as u64) <= MAX as u64
        }) {
            let _ = file.write_all(line.as_bytes());
        }
        let _ = file.unlock();
    }

    fn text(&self) -> Option<String> {
        let file = self.file.lock().ok()?;
        let mut bytes = vec![0; file.metadata().ok()?.len().min(MAX as u64) as usize];
        file.read_exact_at(&mut bytes, 0).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let (token, rest) = text.split_once('\n')?;
        (token == self.token).then(|| rest.to_owned())
    }
}

fn child_report() -> Option<Report> {
    if !testing() {
        return None;
    }
    let token = std::env::var(RUN).ok()?;
    Report::join(&crate::cas::cache_dir().ok()?, token)
}

pub fn begin(subcommand: &str) {
    REPORT.get_or_init(|| {
        if !testing() {
            return None;
        }
        if std::env::var_os("JATO_SESSION").is_some() {
            return child_report();
        }
        let cwd = std::env::current_dir().ok()?;
        let root = crate::roots::workspace_above(&cwd).unwrap_or(cwd);
        Report::start(&crate::cas::cache_dir().ok()?, &root, subcommand)
    });
}

pub fn pass(cmd: &mut Command) {
    if let Some(Some(report)) = REPORT.get() {
        cmd.env(RUN, &report.token);
    }
}

pub fn last() -> Option<String> {
    REPORT.get()?.as_ref()?.text()
}

struct Target {
    cache: PathBuf,
    path: PathBuf,
    text: Mutex<String>,
}

impl Target {
    fn append(&self, line: &str) {
        if let Ok(mut text) = self.text.lock()
            && text.len().saturating_add(line.len()) <= TARGET_MAX
        {
            text.push_str(line);
        }
    }

    fn read(&self, cache: &Path, path: &Path) -> Option<String> {
        if self.cache != cache || self.path != path {
            return None;
        }
        Some(self.text.lock().ok()?.clone())
    }
}

pub fn begin_target(cache: &Path, target: &Path, work: &Path, subcommand: &str) {
    TARGET.get_or_init(|| {
        testing().then(|| Target {
            cache: cache.to_owned(),
            path: target.to_owned(),
            text: Mutex::new(format!(
                "Cargo {subcommand}\nWorkspace {work:?}\nTarget {target:?}\n"
            )),
        })
    });
}

pub fn for_target(cache: &Path, path: &Path) -> Option<String> {
    let target = TARGET.get()?.as_ref()?;
    let resolved = crate::roots::canonical_target(&std::env::current_dir().ok()?.join(path));
    target.read(cache, &resolved)
}

pub fn bounded(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn line(name: &str, message: &str) -> String {
    let text = format!("[{}] {}", bounded(name, 2048), bounded(message, 2048));
    bounded(&text, 2048).replace(['\n', '\r'], " ") + "\n"
}

pub fn event(name: &str, message: &str) {
    if let Some(report) = REPORT.get_or_init(child_report) {
        report.append(&line(name, message));
    }
}

pub fn build_event(name: &str, message: &str) {
    event(name, message);
    if let Some(Some(target)) = TARGET.get() {
        target.append(&line(name, message));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_commands_and_their_wrappers_keep_separate_reports() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let first = Report::start(cache, cache, "check").unwrap();
        let child = Report::join(cache, first.token.clone()).unwrap();
        let second = Report::start(cache, cache, "build").unwrap();
        child.append("late event\n");
        first.append("done\n");
        second.append("current\n");
        assert!(Report::join(cache, first.token.clone()).is_none());
        assert!(first.text().unwrap().ends_with("late event\ndone\n"));
        let current = Report::join(cache, second.token.clone()).unwrap();
        assert_eq!(current.text(), second.text());
        assert_eq!(
            current.text().unwrap(),
            format!("Cargo build\nWorkspace {cache:?}\ncurrent\n")
        );
        assert_eq!(fs::read_dir(cache.join("why")).unwrap().count(), 1);
    }

    #[test]
    fn reports_never_follow_links_or_reset_an_existing_file() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let first = Report::start(cache, cache, "check").unwrap();
        let id = first.token.split_once('.').unwrap().0;
        let path = cache.join("why").join(id);
        let other = cache.join("other");
        fs::hard_link(&path, &other).unwrap();
        let original = fs::read(&other).unwrap();
        assert!(Report::join(cache, first.token.clone()).is_none());
        first.append("ignored\n");
        drop(Report::start(cache, cache, "build").unwrap());
        fs::remove_file(&path).unwrap();
        symlink(&other, &path).unwrap();
        assert!(Report::join(cache, first.token.clone()).is_none());
        drop(Report::start(cache, cache, "build").unwrap());
        assert_eq!(fs::read(&other).unwrap(), original);
        assert!(Report::join(cache, format!("{id}.../other")).is_none());
    }

    #[test]
    fn reports_check_their_identity_and_bound_complete_lines() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let report = Report::start(cache, cache, "build").unwrap();
        let child = Report::join(cache, report.token.clone()).unwrap();
        report
            .file
            .lock()
            .unwrap()
            .set_len((MAX - 4) as u64)
            .unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| child.append("abc\n"));
            report.append("xyz\n");
        });
        let file = report.file.lock().unwrap();
        assert_eq!(file.metadata().unwrap().len(), MAX as u64);
        file.set_len(0).unwrap();
        (&*file).write_all(b"different\n").unwrap();
        drop(file);
        assert!(report.text().is_none());

        let path = cache.join("target");
        let target = Target {
            cache: cache.to_owned(),
            path: path.clone(),
            text: Mutex::default(),
        };
        let entry = line("build", &format!("a\nb\r{}", "€".repeat(2048)));
        assert!(!entry.contains('\r'));
        assert_eq!(entry.lines().count(), 1);
        assert!(entry.len() <= 2049);
        for _ in 0..100 {
            target.append(&entry);
        }
        let text = target.read(cache, &path).unwrap();
        assert!(text.len() <= TARGET_MAX && text.ends_with(&entry));
        assert!(target.read(cache, cache).is_none());
        assert!(target.read(&path, &path).is_none());
        assert!(!path.exists());
    }
}
