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

fn workspace() -> io::Result<String> {
    let cwd = std::env::current_dir()?;
    let root = crate::roots::workspace_above(&cwd).unwrap_or(cwd);
    Ok(blake3::hash(root.as_os_str().as_bytes())
        .to_hex()
        .to_string())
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
        let workspace = workspace().ok()?;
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
        writeln!(file, "{token}\nCargo {subcommand}").ok()?;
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
    File::open(cache.join("why").join(workspace().ok()?))
        .ok()?
        .take(MAX + 2049)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.split_once('\n')?.1.to_owned())
}
