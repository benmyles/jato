//! Account-wide agent setup. The executable carries its own skill, so
//! installing from an archive works without Python or a source checkout.
use crate::target_cleanup::Directory;
use anyhow::{Context, Result, ensure};
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const SKILL: &[u8] = include_bytes!("../skills/jato/SKILL.md");
const FILE: &str = "SKILL.md";

pub const HELP: &str = "\
  jato install-agent-kit
  jato install-agent-kit --uninstall

Install or update the bundled Jato skill for Claude Code, Codex, Pi and
Antigravity CLI. Older Jato skills are replaced automatically. Uninstall
removes the skill and leaves other files and build caches alone.
";

enum Action {
    Install,
    Update,
    Current,
    Remove,
}

struct Destination {
    path: PathBuf,
    directory: Option<Directory>,
    action: Action,
}

fn create_directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// A skills root may be shared by symlink. Pin the individual Jato
/// directory and refuse links at that directory and its skill file.
fn contents(directory: &Directory) -> Result<Option<Vec<u8>>> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.anchored().join(FILE));
    let file = match file {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.context("expected a regular SKILL.md file")?,
    };
    ensure!(
        file.metadata()?.is_file(),
        "expected a regular SKILL.md file"
    );
    let mut bytes = Vec::new();
    file.take(SKILL.len() as u64 + 1).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

impl Destination {
    fn inspect(path: &Path, active: bool, uninstall: bool) -> Result<Option<Self>> {
        let directory = match Directory::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            result => Some(result.context("expected a real Jato skill directory")?),
        };
        let bytes = directory.as_ref().map(contents).transpose()?.flatten();
        let action = match bytes.as_deref() {
            None if active && !uninstall => Action::Install,
            None => return Ok(None),
            // Every published Jato skill starts with this front matter.
            // Leave unrelated client-specific files in place.
            Some(b) if !active && !b.starts_with(b"---\nname: jato\n") => return Ok(None),
            Some(_) if !active || uninstall => Action::Remove,
            Some(b) if b == SKILL => Action::Current,
            Some(_) => Action::Update,
        };
        Ok(Some(Self {
            path: path.into(),
            directory,
            action,
        }))
    }

    fn apply(self, seen: &mut Vec<(u64, u64)>) -> Result<Option<&'static str>> {
        let directory = match self.directory {
            Some(dir) => dir,
            None => {
                create_directory(&self.path)?;
                Directory::open(&self.path)?
            }
        };
        // A client-specific root can alias the active shared root. Give
        // active destinations priority even if created by this invocation.
        let meta = directory.anchored().metadata()?;
        let id = (meta.dev(), meta.ino());
        if seen.contains(&id) {
            return Ok(None);
        }
        seen.push(id);
        ensure!(directory.still_named(&self.path), "skill directory changed");
        let dest = directory.anchored().join(FILE);
        let result = match self.action {
            Action::Current => "current",
            Action::Install | Action::Update => {
                let mut file = tempfile::NamedTempFile::new_in(directory.anchored())?;
                file.write_all(SKILL)?;
                file.as_file().sync_all()?;
                file.persist(dest)?;
                if matches!(self.action, Action::Install) {
                    "installed"
                } else {
                    "updated"
                }
            }
            Action::Remove => {
                directory.remove_file(&dest)?;
                // Never recursively delete personal notes or other files.
                match fs::remove_dir(&self.path) {
                    Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                    result => result?,
                }
                "removed"
            }
        };
        Ok(Some(result))
    }
}

pub fn run(uninstall: bool) -> Result<i32> {
    let home = env::home_dir().context("set HOME to your home directory")?;
    let claude = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map_or_else(|| home.join(".claude"), PathBuf::from);
    ensure!(
        home.is_absolute() && claude.is_absolute(),
        "HOME and CLAUDE_CONFIG_DIR must be absolute"
    );
    let roots = [
        (claude.join("skills"), true),
        (home.join(".agents/skills"), true),
        (home.join(".gemini/antigravity-cli/skills"), true),
        (home.join(".codex/skills"), false),
        (home.join(".pi/agent/skills"), false),
    ];
    // Validate every destination before creating directories or modifying files.
    let mut plan = Vec::new();
    let mut missing_roots = Vec::new();
    for (root, active) in roots {
        let path = root.join("jato");
        if let Some(dest) = Destination::inspect(&path, active, uninstall)
            .with_context(|| format!("checking {}", path.display()))?
        {
            if dest.directory.is_none() && !root.is_symlink() {
                missing_roots.push(root);
            }
            plan.push(dest);
        }
    }
    // On first install a skills link can point to a root later in the plan.
    for root in missing_roots {
        create_directory(&root).with_context(|| format!("creating {}", root.display()))?;
    }
    let mut report = String::new();
    let mut seen = Vec::new();
    for target in plan {
        let file = target.path.join(FILE);
        if let Some(action) = target
            .apply(&mut seen)
            .with_context(|| format!("updating {}", file.display()))?
        {
            report.push_str(&format!("jato: {action} {}\n", file.display()));
        }
    }
    if report.is_empty() {
        report.push_str("jato: agent kit already absent\n");
    }
    crate::say(&report)
}
