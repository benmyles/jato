//! The last top-level Cargo invocation in each workspace. A process that
//! finishes late continues writing to its own inode after a newer run starts.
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
pub fn admission_checkout(cache: &Path) -> &str {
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
        writeln!(
            file,
            "{token}\nCargo {subcommand}\nWorkspace {}",
            serde_json::to_string(&root.to_string_lossy()).ok()?
        )
        .ok()?;
        file.persist(dir.join(workspace)).ok()?;
        open(token)
    });
}

pub fn pass(cmd: &mut Command) {
    if let Some(Some((token, _))) = REPORT.get() {
        cmd.env(RUN, token);
    }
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
    if file.metadata().is_ok_and(|m| m.len() < MAX) {
        let mut line = format!("[{name}] {message}");
        if line.len() > 2048 {
            line.truncate(bounded(&line, 2048).len());
        }
        let line = line.replace(['\n', '\r'], " ") + "\n";
        let _ = (&*file).write(line.as_bytes());
    }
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
