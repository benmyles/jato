//! The two directories whose location must not matter: the directory Cargo
//! runs the compiler in, and the target directory.
//!
//! Paths beneath them are stored relative to them, so a result recorded in
//! one checkout or target directory is found from another. Whether a result
//! can really be used elsewhere is decided separately, from its bytes.
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Executable paths of this running `jato` process (raw, canonicalized, and
/// matching `RUSTC_WRAPPER` spelling if symlinked). Captured once at startup so
/// an atomic install swap mid-build never loses the original path to Linux's
/// `" (deleted)"` `/proc/self/exe` suffix.
pub fn startup_jato_paths() -> &'static [PathBuf] {
    static PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    PATHS.get_or_init(|| {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if !p.as_os_str().is_empty() && !out.contains(&p) {
                out.push(p);
            }
        };
        let strip_deleted = |p: &Path| -> PathBuf {
            let b = p.as_os_str().as_bytes();
            if let Some(prefix) = b.strip_suffix(b" (deleted)") {
                PathBuf::from(OsStr::from_bytes(prefix))
            } else {
                p.to_path_buf()
            }
        };
        let mut canon_exe = None;
        if let Ok(exe) = std::env::current_exe() {
            let clean = strip_deleted(&exe);
            if let Ok(c) = std::fs::canonicalize(&clean) {
                canon_exe = Some(c.clone());
                push_unique(c);
            }
            push_unique(clean);
        }
        if let Some(arg0) = std::env::args_os().next() {
            let p = PathBuf::from(&arg0);
            if p.is_absolute()
                && canon_exe
                    .as_ref()
                    .is_some_and(|ce| std::fs::canonicalize(&p).ok().as_ref() == Some(ce))
            {
                push_unique(p);
            }
        }
        if let Some(wrapper) = std::env::var_os("RUSTC_WRAPPER") {
            let p = PathBuf::from(&wrapper);
            if p.is_absolute()
                && canon_exe
                    .as_ref()
                    .is_some_and(|ce| std::fs::canonicalize(&p).ok().as_ref() == Some(ce))
            {
                push_unique(p);
            }
        }
        out
    })
}

/// Include both the public spelling captured at startup and the image
/// passed to Cargo. Neither changes when the next release is installed.
pub fn own_jato_paths() -> &'static [PathBuf] {
    let startup = startup_jato_paths();
    let Some(image) = crate::install_lock::image() else {
        return startup;
    };
    static PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    PATHS.get_or_init(|| {
        let mut paths = startup.to_vec();
        if !paths.iter().any(|p| p == image) {
            paths.push(image.to_owned());
        } else if let Ok(public) = std::fs::read_link(image.with_file_name("source"))
            && public.is_absolute()
            && !paths.contains(&public)
        {
            paths.push(public);
        }
        paths
    })
}

/// Whether `path` names this `jato` executable (raw, canonicalized, or
/// lexically normalized `..` workspace-twin path).
pub fn is_own_jato_path(path: &Path) -> bool {
    let own = own_jato_paths();
    if own.iter().any(|p| p == path) {
        return true;
    }
    if crate::install_lock::image().is_some_and(|image| crate::tools::image_alias(path, image)) {
        return true;
    }
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        let norm = lexical(path);
        return own.iter().any(|p| p == &norm);
    }
    false
}

/// Compare spellings only. Opening a path still requires the kernel's
/// resolution of links and parent components.
pub(crate) fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut norm = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                norm.pop();
            }
            other => norm.push(other.as_os_str()),
        }
    }
    norm
}

pub const ABSOLUTE: u8 = 0;
pub const WORK: u8 = 1;
pub const TARGET: u8 = 2;
/// An extra absolute condition paired with a relative input. Retain
/// this spelling even in another checkout. Only inputs may use it.
pub const ORIGINAL: u8 = 3;

/// Stands for a root in stored text. Text never contains a NUL.
const MARKS: [&[u8]; 3] = [b"", b"\0jato:work\0", b"\0jato:target\0"];

// A build script can print both OUT_DIR and its canonical path. Even on
// a hit in the same directory those spellings have to stay different.
const REAL_MARKS: [&[u8]; 3] = [b"", b"\0jato:real-work\0", b"\0jato:real-target\0"];

/// Stored text never contains a NUL except as part of a root marker.
pub(crate) fn marks_root(bytes: &[u8], id: u8) -> bool {
    matches!(id, WORK | TARGET)
        && [MARKS[id as usize], REAL_MARKS[id as usize]]
            .into_iter()
            .any(|mark| memchr::memmem::find(bytes, mark).is_some())
}

/// Whether stored text is a root's name and nothing more.
pub(crate) fn is_root(bytes: &[u8], id: u8) -> bool {
    matches!(id, WORK | TARGET) && (bytes == MARKS[id as usize] || bytes == REAL_MARKS[id as usize])
}

/// Whether `said` is the end of the name of `dir`: a name that does not
/// start at the top of the filesystem, goes nowhere up, and leads to
/// `dir` from one of the directories above it.
pub(crate) fn ends_as(dir: &Path, said: &[u8]) -> bool {
    use std::path::Component;
    let said = Path::new(OsStr::from_bytes(said));
    let mut parts = said.components().peekable();
    while parts.peek() == Some(&Component::CurDir) {
        parts.next();
    }
    let rest: PathBuf = parts.collect();
    dir.is_absolute()
        && !rest.as_os_str().is_empty()
        && rest.components().all(|c| matches!(c, Component::Normal(_)))
        && dir.ends_with(&rest)
}

#[derive(Clone, Debug, Default)]
pub struct Root {
    /// As Cargo spells it.
    pub path: PathBuf,
    /// With symbolic links resolved, when that differs.
    real: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct Roots {
    pub work: Option<Root>,
    pub target: Option<Root>,
}

/// Paths are found in text by their bytes. One that needs escaping in JSON
/// or in a Makefile would not be found, so it is not treated as a root.
fn plain_spelling(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    bytes.len() > 1
        && bytes[0] == b'/'
        && bytes[bytes.len() - 1] != b'/'
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+@,=~".contains(b))
}

fn plain(path: &Path) -> bool {
    plain_spelling(path)
        && !path
            .components()
            .any(|c| c == std::path::Component::ParentDir)
}

/// Resolve the existing prefix of a target before the first build creates it.
/// Leave an unresolved component intact if its meaning depends on a symlink.
pub fn canonical_target(path: &Path) -> PathBuf {
    for ancestor in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(ancestor) {
            let suffix = path.strip_prefix(ancestor).expect("ancestor of this path");
            return if suffix.as_os_str().is_empty() {
                real
            } else {
                real.join(suffix)
            };
        }
    }
    path.to_owned()
}

impl Root {
    pub fn new(path: &Path) -> Option<Self> {
        if !plain(path) {
            return None;
        }
        let real = std::fs::canonicalize(path)
            .ok()
            .filter(|real| real != path && plain(real));
        crate::stamps::note_clock_at(path);
        Some(Self {
            path: path.to_owned(),
            real,
        })
    }

    /// Cargo preserves `..` in configured target paths, including in its
    /// emitted depfiles. Record that spelling and the kernel-resolved one.
    pub fn target(path: &Path) -> Option<Self> {
        if !plain_spelling(path) {
            return None;
        }
        let real = canonical_target(path);
        if !plain(&real) {
            return None;
        }
        crate::stamps::note_clock_at(&real);
        Some(Self {
            path: path.to_owned(),
            real: (real != path).then_some(real),
        })
    }

    pub fn resolved(&self) -> &Path {
        self.real.as_deref().unwrap_or(&self.path)
    }

    /// A lexical parent such as ../artifacts moves with the workspace.
    /// A link can be repointed without changing any command-line bytes.
    fn linked(&self) -> bool {
        self.real
            .as_ref()
            .is_some_and(|real| lexical(&self.path) != *real)
    }

    /// A direct compiler must reproduce Cargo's OUT_DIR and any path a
    /// build script canonicalized. Keep non-canonical spellings (including
    /// a lexical parent) separate even when they lead to the same files.
    pub fn alias_key(&self) -> Option<[u8; 32]> {
        let real = self.real.as_ref()?;
        let mut h = blake3::Hasher::new_derive_key("jato direct compiler target v1");
        crate::command::field(&mut h, self.path.as_os_str().as_bytes());
        crate::command::field(&mut h, real.as_os_str().as_bytes());
        Some(*h.finalize().as_bytes())
    }

    fn strip<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.path)
            .ok()
            .or_else(|| path.strip_prefix(self.real.as_ref()?).ok())
    }
}

/// The directory Cargo marks as a target directory at or above `hint`.
fn target_above(hint: &Path) -> Option<&Path> {
    hint.ancestors()
        .take(8)
        .find(|dir| dir.join("CACHEDIR.TAG").is_file())
}

/// The nearest package's explicit workspace, an enclosing workspace
/// that includes it, or the nearest directory with a manifest.
pub fn workspace_above(from: &Path) -> Option<PathBuf> {
    // Resolve parent components without changing the spelling of links.
    let normalized = from.is_absolute().then(|| lexical(from));
    let from = normalized.as_deref().unwrap_or(from);
    let mut nearest = None;
    for dir in from.ancestors() {
        // Cargo stops looking for an enclosing workspace where it unpacks
        // crates for verification, even with a custom target directory.
        if nearest.is_some() && dir.ends_with("target/package") {
            break;
        }
        let manifest = dir.join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let declaration = workspace_declaration(&text);
        // An enclosing package's setting does not apply to another package.
        if nearest.is_none()
            && let WorkspaceDeclaration::Named(workspace) = &declaration
        {
            return Some(lexical(&dir.join(workspace)));
        }
        if matches!(declaration, WorkspaceDeclaration::Root) {
            if nearest
                .as_deref()
                .is_some_and(|package| excluded(&text, dir, package))
            {
                return nearest;
            }
            return Some(dir.to_owned());
        }
        nearest.get_or_insert_with(|| dir.to_owned());
    }
    nearest
}

// Cargo treats excluded directories and their descendants as independent
// packages, unless the package is explicitly named as a member. Unlike
// members, exclude entries are paths, not glob patterns.
fn excluded(text: &str, workspace: &Path, package: &Path) -> bool {
    if !text.contains("exclude") && !text.contains('\\') {
        return false;
    }
    let Ok(table) = text.parse::<toml::Table>() else {
        return false;
    };
    let Some(settings) = table.get("workspace").and_then(toml::Value::as_table) else {
        return false;
    };
    let named = |key: &str| {
        settings
            .get(key)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(|name| workspace.join(name))
    };
    named("exclude").any(|path| package.starts_with(path))
        && !named("members").any(|member| member == package)
}

// A member can have a description containing an entire example
// Cargo.toml. Only a top-level table marks the workspace. A quoted
// key can even spell part of its name with Unicode escapes.
enum WorkspaceDeclaration {
    Root,
    Named(String),
    None,
}

fn workspace_declaration(text: &str) -> WorkspaceDeclaration {
    // Avoid parsing the rest of a large workspace manifest when the
    // table header is the very first line, outside any string or value.
    if text.starts_with("[workspace]\n") {
        return WorkspaceDeclaration::Root;
    }
    if !text.contains("workspace") && !text.contains('\\') {
        return WorkspaceDeclaration::None;
    }
    let Ok(manifest) = text.parse::<toml::Table>() else {
        return WorkspaceDeclaration::None;
    };
    if manifest.get("workspace").is_some_and(toml::Value::is_table) {
        return WorkspaceDeclaration::Root;
    }
    let workspace = manifest
        .get("package")
        .or_else(|| manifest.get("project"))
        .and_then(toml::Value::as_table)
        .and_then(|package| package.get("workspace"))
        .and_then(toml::Value::as_str);
    workspace.map_or(WorkspaceDeclaration::None, |path| {
        WorkspaceDeclaration::Named(path.to_owned())
    })
}

#[cfg(test)]
fn declares_workspace(text: &str) -> bool {
    matches!(workspace_declaration(text), WorkspaceDeclaration::Root)
}

/// How many directories deep a path is.
fn depth(path: &Path) -> usize {
    path.components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .count()
}

/// What lies around a workspace: the directories a path written with `..`
/// from inside it would lead to.
///
/// A command reaches such a place by going up from the workspace: Cargo
/// for a package named by `path = "../shared"`, a compiler for a file
/// included from beside the crate, Cargo and rustup for the settings they
/// look for in every directory above. In another checkout the same steps
/// lead somewhere else. What a command examined there is therefore
/// recorded a second time, by the way from the workspace, and a result is
/// reused only where both places are as they were.
pub struct Surroundings {
    work: PathBuf,
    /// The directory, some way above the workspace, below which anything
    /// may have been reached from it.
    reach: Option<PathBuf>,
    /// Directories the environment names in full. What is in them was
    /// reached by that name, wherever the workspace is.
    named: Vec<PathBuf>,
    /// The home directory, if the workspace is somewhere in it.
    home: Option<PathBuf>,
}

impl Surroundings {
    pub fn of(work: &Path, env: &std::collections::BTreeMap<OsString, OsString>) -> Self {
        // What moves with the workspace: the repository it is part of.
        let moved = work
            .ancestors()
            .take(8)
            .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
            .unwrap_or(work);
        // Two directories further up, but not as far as the top two
        // levels of the filesystem, which hold everybody's files.
        let above: Vec<&Path> = moved.ancestors().skip(1).take(2).collect();
        let reach = above
            .iter()
            .rev()
            .find(|dir| depth(dir) >= 3)
            .or_else(|| above.first().filter(|dir| depth(dir) >= 2))
            .map(|dir| dir.to_path_buf())
            .or_else(|| (moved != work).then(|| moved.to_owned()));
        let mut named = Vec::new();
        let mut name = |dir: PathBuf| {
            if dir.is_absolute() && depth(&dir) > 0 && !work.starts_with(&dir) {
                named.push(dir);
            }
        };
        for (variable, value) in env {
            // Where a shell is and was says nothing about the build.
            if variable == "PWD" || variable == "OLDPWD" {
                continue;
            }
            std::env::split_paths(value).for_each(&mut name);
        }
        // Where Cargo and rustup keep their own files when nothing says.
        if let Some(home) = env.get(OsStr::new("HOME")) {
            for (variable, dir) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
                if !env.contains_key(OsStr::new(variable)) {
                    name(Path::new(home).join(dir));
                }
            }
        }
        let home = env
            .get(OsStr::new("HOME"))
            .map(PathBuf::from)
            .filter(|home| home.is_absolute() && depth(home) > 0 && work.starts_with(home));
        Self {
            work: work.to_owned(),
            reach,
            named,
            home,
        }
    }

    /// Whether `path` was reached by a name of its own.
    pub fn named(&self, path: &Path) -> bool {
        self.named.iter().any(|dir| path.starts_with(dir))
    }

    /// A component visited only by readlink on the way to an absolute
    /// directory in the environment (for example RUSTUP_HOME).
    pub fn leads_to_named(&self, path: &Path) -> bool {
        self.named.iter().any(|dir| dir.starts_with(path))
    }

    /// Whether `path` is one of the places in the home directory where
    /// programs keep a person's settings and their own files: a name
    /// there that begins with a dot, as git's `.gitconfig` is and
    /// `.config` and `.cache`. A program finds such a place by the home
    /// directory's name, wherever the workspace is. One that looks for a
    /// name in every directory above the workspace comes by there too,
    /// and that is a search, recorded as one.
    pub fn kept(&self, path: &Path) -> bool {
        let Some(home) = &self.home else {
            return false;
        };
        let first = path
            .strip_prefix(home)
            .ok()
            .and_then(|rest| rest.components().next());
        match first {
            Some(std::path::Component::Normal(first)) => {
                first.as_encoded_bytes().starts_with(b".")
                    && !self.work.starts_with(home.join(first))
            }
            _ => false,
        }
    }

    /// Whether `path`, which is outside the workspace, is close enough
    /// that anything may have led there from it.
    pub fn beside(&self, path: &Path) -> bool {
        self.reach
            .as_ref()
            .is_some_and(|reach| path.starts_with(reach))
    }

    /// How far above the workspace the directory is that `path` and the
    /// workspace are both in, and the way down from there.
    pub fn above<'a>(&self, path: &'a Path) -> (usize, &'a Path) {
        Self::above_work(&self.work, path)
    }

    pub(crate) fn above_work<'a>(work: &Path, path: &'a Path) -> (usize, &'a Path) {
        let shared = work
            .ancestors()
            .skip(1)
            .enumerate()
            .find_map(|(up, dir)| Some((up + 1, path.strip_prefix(dir).ok()?)));
        shared.unwrap_or((depth(work), path))
    }

    /// `rest` in the directory `up` levels above a workspace, written from
    /// the workspace.
    pub fn from_inside(up: usize, rest: &Path) -> PathBuf {
        let mut way: PathBuf = std::iter::repeat_n("..", up).collect();
        if !rest.as_os_str().is_empty() {
            way.push(rest);
        }
        way
    }
}

impl Root {
    /// A root at `path`, which is what it is called everywhere.
    #[cfg(test)]
    pub fn at(path: PathBuf) -> Self {
        Self { path, real: None }
    }
}

impl Roots {
    /// `hint` is any path inside the target directory, such as the
    /// compiler's output directory. `known` is the target directory if
    /// something other than Cargo's mark says where it is; it counts only
    /// when the hint is inside it.
    pub fn detect(cwd: &Path, hint: Option<&Path>, known: Option<&Path>) -> Self {
        if std::env::var_os("JATO_RELOCATE").is_some_and(|v| v == "0") {
            return Self::default();
        }
        let target = hint
            .and_then(|hint| {
                target_above(hint).or_else(|| known.filter(|known| hint.starts_with(known)))
            })
            .and_then(Root::target);
        // A workspace that is a whole filesystem or a home directory would
        // claim every path on the machine.
        let work = Root::new(cwd).filter(|_| cwd.components().count() > 2);
        Self { work, target }
    }

    /// The roots for a program that a build script started in `cwd`, the
    /// directory of the package `manifest_dir`: the workspace the package
    /// belongs to where the program runs inside it, and otherwise the
    /// directory it runs in, as for a compiler there. `out_dir` is the
    /// build script's own directory, and `known` the target directory if
    /// whoever started the build knows it.
    pub fn of_script(
        cwd: &Path,
        manifest_dir: Option<&Path>,
        out_dir: Option<&Path>,
        known: Option<&Path>,
    ) -> Self {
        let found = Self::detect(cwd, out_dir, known);
        let workspace = workspace_above(manifest_dir.unwrap_or(cwd))
            .and_then(|dir| Root::new(&dir))
            .filter(|work| work.path.components().count() > 2 && work.strip(cwd).is_some());
        Self {
            work: workspace.or(found.work),
            target: found.target,
        }
    }

    fn root(&self, id: u8) -> Option<&Root> {
        match id {
            WORK => self.work.as_ref(),
            TARGET => self.target.as_ref(),
            _ => None,
        }
    }

    fn roots(&self) -> impl Iterator<Item = (u8, &Root)> {
        [(WORK, self.work.as_ref()), (TARGET, self.target.as_ref())]
            .into_iter()
            .filter_map(|(id, root)| Some((id, root?)))
    }

    /// Verification also runs in directories whose names cannot be marked
    /// in cached text. Map descriptor paths to the Cargo spelling just for
    /// the observer, without adding a relocation root to the job.
    pub fn for_observation(&self, target: &Path, canonical: &Path) -> Self {
        let mut observed = self.clone();
        if target != canonical {
            observed.target = Some(Root {
                path: target.to_owned(),
                real: Some(canonical.to_owned()),
            });
        }
        observed
    }

    /// A directory fd names the physical target. Cargo and its children
    /// also use the configured spelling. Track both under the same name
    /// before combining reads, writes, renames and directory listings.
    pub fn target_spelling(&self, path: &Path) -> Option<PathBuf> {
        let target = self.target.as_ref()?;
        let real = target.real.as_deref()?;
        let rest = path.strip_prefix(real).ok()?;
        if path.starts_with(&target.path) || self.split(path).0 != TARGET {
            return None;
        }
        Some(target.path.join(rest))
    }

    /// Trailing optional fields for an observer started by a wrapper.
    pub fn write_target_alias(&self, w: &mut crate::wire::Writer) {
        if let Some(target) = self.target.as_ref().filter(|r| r.real.is_some()) {
            w.bytes(target.path.as_os_str().as_bytes());
            w.optional(self.path(WORK).map(|p| p.as_os_str().as_bytes()));
        }
    }

    pub fn read_target_alias(r: &mut crate::wire::Reader<'_>) -> anyhow::Result<Self> {
        if r.0.is_empty() {
            return Ok(Self::default());
        }
        let target = Root::target(Path::new(OsStr::from_bytes(r.bytes()?)));
        let work = r
            .optional()?
            .and_then(|p| Root::new(Path::new(OsStr::from_bytes(p))));
        Ok(Self { work, target })
    }

    pub fn split<'a>(&self, path: &'a Path) -> (u8, &'a Path) {
        // The longest matching spelling owns the path. Resolving symlinks
        // or `..` can change which of two nested roots is more specific.
        self.roots()
            .filter_map(|(id, root)| Some((id, root.strip(path)?)))
            .min_by_key(|(_, rest)| rest.as_os_str().len())
            .unwrap_or((ABSOLUTE, path))
    }

    /// Whether a recorded name leads to neither root, as far as its spelling
    /// says: one from the top of the filesystem, or one that goes up out of
    /// a root and does not come back.
    pub fn outside(&self, id: u8, rest: &Path) -> bool {
        self.join(id, rest)
            .is_some_and(|path| self.split(&lexical(&path)).0 == ABSOLUTE)
    }

    pub fn join(&self, id: u8, rest: &Path) -> Option<PathBuf> {
        if matches!(id, ABSOLUTE | ORIGINAL) {
            return Some(rest.to_owned());
        }
        let root = &self.root(id)?.path;
        Some(if rest.as_os_str().is_empty() {
            root.clone()
        } else {
            root.join(rest)
        })
    }

    /// Write the full path for `(id, rest)` into `buf`, reusing its allocation.
    /// Returns `false` if `id` names a root this `Roots` lacks.
    pub fn join_into(&self, id: u8, rest: &Path, buf: &mut PathBuf) -> bool {
        buf.clear();
        if matches!(id, ABSOLUTE | ORIGINAL) {
            buf.push(rest);
            return true;
        }
        let Some(root) = self.root(id) else {
            return false;
        };
        buf.push(&root.path);
        if !rest.as_os_str().is_empty() {
            buf.push(rest);
        }
        true
    }

    pub fn path(&self, id: u8) -> Option<&Path> {
        self.root(id).map(|r| r.path.as_path())
    }

    /// The two spellings of a symlinked root are jointly part of the
    /// invocation. A program can use either without opening another file.
    pub fn link_identity(&self) -> Option<[u8; 32]> {
        let mut key = None;
        for (id, root) in self.roots().filter(|(_, r)| r.linked()) {
            let h =
                key.get_or_insert_with(|| blake3::Hasher::new_derive_key("jato linked roots v1"));
            h.update(&[id]);
            for path in [root.path.as_path(), root.resolved()] {
                crate::command::field(h, path.as_os_str().as_bytes());
            }
        }
        key.map(|hash| *hash.finalize().as_bytes())
    }

    /// Every spelling of each root, to look for in a command's output.
    pub fn spellings(&self) -> Vec<(u8, &[u8])> {
        let mut all = Vec::new();
        for (id, root) in self.roots() {
            all.push((id, root.path.as_os_str().as_bytes()));
            if let Some(real) = &root.real {
                all.push((id, real.as_os_str().as_bytes()));
            }
        }
        all.sort_by_key(|(_, spelling)| std::cmp::Reverse(spelling.len()));
        all
    }

    /// Replace each root in `text` by its mark.
    pub fn mark<'a>(&self, text: &'a [u8]) -> Cow<'a, [u8]> {
        let mut text = Cow::Borrowed(text);
        for (id, spelling) in self.spellings() {
            let marker = if self
                .root(id)
                .and_then(|r| r.real.as_ref())
                .is_some_and(|p| p.as_os_str().as_bytes() == spelling)
            {
                REAL_MARKS[id as usize]
            } else {
                MARKS[id as usize]
            };
            if let Some(changed) = replace_path(&text, spelling, marker) {
                text = Cow::Owned(changed);
            }
        }
        text
    }

    /// Replace each mark in `text` by the root as it is here. None if the
    /// text names a root this command does not have.
    pub fn unmark<'a>(&self, text: &'a [u8]) -> Option<Cow<'a, [u8]>> {
        if memchr::memchr(0, text).is_none() {
            return Some(Cow::Borrowed(text));
        }
        let mut out = text.to_vec();
        for id in [WORK, TARGET] {
            for (mark, real) in [(MARKS[id as usize], false), (REAL_MARKS[id as usize], true)] {
                if memchr::memmem::find(&out, mark).is_none() {
                    continue;
                }
                let root = self.root(id)?;
                let path = if real { root.resolved() } else { &root.path };
                out = replace_all(&out, mark, path.as_os_str().as_bytes());
            }
        }
        Some(Cow::Owned(out))
    }

    pub fn mark_os<'a>(&self, text: &'a OsStr) -> Cow<'a, [u8]> {
        self.mark(text.as_bytes())
    }
}

fn replace_all(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = memchr::memmem::find(rest, from) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// Replace `from` where it stands for that directory, not for the start of
/// a sibling's name. None if nothing was replaced.
pub(crate) fn replace_path(text: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let finder = memchr::memmem::Finder::new(from);
    let mut out = Vec::new();
    let mut copied = 0;
    let mut search = 0;
    let mut changed = false;
    while let Some(at) = finder.find(&text[search..]) {
        let start = search + at;
        let end = start + from.len();
        let sibling = text
            .get(end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || b"._-+@~".contains(b));
        if sibling {
            search = start + 1;
            continue;
        }
        out.extend_from_slice(&text[copied..start]);
        out.extend_from_slice(to);
        copied = end;
        search = end;
        changed = true;
    }
    if !changed {
        return None;
    }
    out.extend_from_slice(&text[copied..]);
    Some(out)
}

/// Rewrite root paths inside Cargo's binary `dep-*` fingerprint file,
/// replacing each root with its mark and adjusting the length prefixes.
/// Returns `None` if `bytes` is not in Cargo's `dep-*` format or contains
/// no root path.
pub fn mark_cargo_dep(bytes: &[u8], roots: &Roots) -> Option<Vec<u8>> {
    transform_cargo_dep(bytes, |field| {
        // Neither Unix paths nor environment values contain a NUL.
        // Never expand literal markers found in a binary lookalike.
        if memchr::memchr(0, field).is_some() {
            return None;
        }
        let marked = roots.mark(field);
        let changed = matches!(marked, Cow::Owned(_));
        Some((marked.into_owned(), changed))
    })
}

/// Inverse of `mark_cargo_dep`: restore real root paths for this checkout
/// and adjust the length prefixes. Returns `None` if `bytes` is not valid
/// or references a root this command lacks.
pub fn unmark_cargo_dep(bytes: &[u8], roots: &Roots) -> Option<Vec<u8>> {
    let mut changed_any = false;
    let out = transform_cargo_dep(bytes, |field| {
        let unmarked = roots.unmark(field)?;
        let changed = matches!(unmarked, Cow::Owned(_));
        changed_any |= changed;
        Some((unmarked.into_owned(), true))
    })?;
    let _ = changed_any;
    Some(out)
}

fn transform_cargo_dep(
    bytes: &[u8],
    mut rewrite: impl FnMut(&[u8]) -> Option<(Vec<u8>, bool)>,
) -> Option<Vec<u8>> {
    struct Bytes<'a>(&'a [u8]);
    impl<'a> Bytes<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn count(&mut self) -> Option<usize> {
            let n = u32::from_le_bytes(self.take(4)?.try_into().ok()?) as usize;
            (n <= self.0.len()).then_some(n)
        }
        fn text(&mut self) -> Option<&'a [u8]> {
            let n = self.count()?;
            self.take(n)
        }
    }
    let mut b = Bytes(bytes);
    let mut out = Vec::with_capacity(bytes.len() + 32);
    let mut changed = false;
    let first = b.take(4)?;
    out.extend_from_slice(first);
    let mut files = u32::from_le_bytes(first.try_into().ok()?) as usize;
    let checksums = b.0.first() == Some(&0xff);
    if checksums {
        out.extend_from_slice(b.take(2)?);
        let count_bytes = b.take(4)?;
        out.extend_from_slice(count_bytes);
        files = u32::from_le_bytes(count_bytes.try_into().ok()?) as usize;
    }
    if files > b.0.len() {
        return None;
    }
    for _ in 0..files {
        out.extend_from_slice(b.take(1)?);
        let path = b.text()?;
        let (new_path, did) = rewrite(path)?;
        changed |= did;
        out.extend_from_slice(&u32::try_from(new_path.len()).ok()?.to_le_bytes());
        out.extend_from_slice(&new_path);
        if checksums {
            let has = b.take(1)?;
            out.extend_from_slice(has);
            if has != [0] {
                out.extend_from_slice(b.take(8)?);
                let csum = b.text()?;
                out.extend_from_slice(&(csum.len() as u32).to_le_bytes());
                out.extend_from_slice(csum);
            }
        }
    }
    let env_count = b.count()?;
    out.extend_from_slice(&(env_count as u32).to_le_bytes());
    for _ in 0..env_count {
        let name = b.text()?;
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name);
        let has = b.take(1)?;
        out.extend_from_slice(has);
        if has != [0] {
            let val = b.text()?;
            let (new_val, did) = rewrite(val)?;
            changed |= did;
            out.extend_from_slice(&u32::try_from(new_val.len()).ok()?.to_le_bytes());
            out.extend_from_slice(&new_val);
        }
    }
    (b.0.is_empty() && changed).then_some(out)
}

#[cfg(test)]
mod surroundings {
    use super::*;

    fn around(work: &str, env: &[(&str, &str)]) -> Surroundings {
        let env = env
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect();
        Surroundings::of(Path::new(work), &env)
    }

    #[test]
    fn what_is_beside_a_workspace_is_told_from_what_has_a_name_of_its_own() {
        let here = around(
            "/nowhere/user/src/app",
            &[
                ("HOME", "/nowhere/user"),
                (
                    "PATH",
                    "/usr/bin:/nowhere/user/bin:/nowhere/user/src/tools/bin",
                ),
                ("PWD", "/nowhere/user/src/app"),
                ("OLDPWD", "/nowhere/user/src/other"),
            ],
        );
        // A crate next to the checkout, and the directory both are in.
        assert!(here.beside(Path::new("/nowhere/user/src/shared/Cargo.toml")));
        assert!(here.beside(Path::new("/nowhere/user/src/.cargo/config.toml")));
        assert!(!here.named(Path::new("/nowhere/user/src/other/lib.rs")));
        // The person's other files and the system's are further away.
        assert!(!here.beside(Path::new("/nowhere/user/notes.txt")));
        assert!(!here.beside(Path::new("/usr/lib64/libc.so.6")));
        // Cargo's home, and a directory PATH names, are reached by name.
        assert!(here.named(Path::new("/nowhere/user/.cargo/registry/index")));
        assert!(here.named(Path::new("/nowhere/user/src/tools/bin/protoc")));
        assert!(here.named(Path::new("/usr/bin/cc")));
        let tools = Path::new("/nowhere/user/src/tools");
        assert!(!here.named(tools));
        assert!(here.leads_to_named(tools));
        assert!(!here.leads_to_named(&tools.join("other")));
        // A home directory the workspace is in names nothing in particular.
        assert!(!here.named(Path::new("/nowhere/user/notes.txt")));

        // Directly in a home directory, everything else there is beside it.
        let low = around("/nowhere/user/app", &[("HOME", "/nowhere/user")]);
        assert!(low.beside(Path::new("/nowhere/user/shared/lib.rs")));
        assert!(!low.beside(Path::new("/nowhere/other/file")));
        // All but what programs keep there for the person, under names
        // that begin with a dot: those they find by the home directory.
        assert!(low.beside(Path::new("/nowhere/user/.gitconfig")));
        assert!(low.kept(Path::new("/nowhere/user/.gitconfig")));
        assert!(low.kept(Path::new("/nowhere/user/.config/git/config")));
        assert!(!low.kept(Path::new("/nowhere/user/shared/.gitconfig")));
        assert!(!low.kept(Path::new("/nowhere/user/shared/lib.rs")));
        assert!(!low.kept(Path::new("/nowhere/user")));
        assert!(!low.kept(Path::new("/nowhere/other/.gitconfig")));
        // Not a workspace that is itself in such a place, nor one that is
        // not in the home directory at all.
        let hidden = around("/nowhere/user/.work/app", &[("HOME", "/nowhere/user")]);
        assert!(!hidden.kept(Path::new("/nowhere/user/.work/shared/lib.rs")));
        assert!(hidden.kept(Path::new("/nowhere/user/.gitconfig")));
        let away = around("/elsewhere/src/app", &[("HOME", "/nowhere/user")]);
        assert!(!away.kept(Path::new("/nowhere/user/.gitconfig")));
        // At the top of the filesystem nothing is.
        assert!(!around("/app", &[]).beside(Path::new("/shared/lib.rs")));
    }

    #[test]
    fn a_place_above_a_workspace_is_written_from_inside_it() {
        let here = around("/nowhere/user/src/app", &[]);
        for (path, up, rest) in [
            ("/nowhere/user/src/shared/lib.rs", 1, "shared/lib.rs"),
            ("/nowhere/user/src", 1, ""),
            ("/nowhere/.cargo/config.toml", 3, ".cargo/config.toml"),
            ("/.cargo/config.toml", 4, ".cargo/config.toml"),
            ("/usr/lib/libc.so", 4, "usr/lib/libc.so"),
        ] {
            assert_eq!(here.above(Path::new(path)), (up, Path::new(rest)), "{path}");
            let way = Surroundings::from_inside(up, Path::new(rest));
            // Followed from the workspace, the way leads back.
            let mut back = PathBuf::from("/nowhere/user/src/app");
            for part in way.components() {
                match part {
                    std::path::Component::ParentDir => drop(back.pop()),
                    part => back.push(part),
                }
            }
            assert_eq!(back, Path::new(path));
        }
        assert_eq!(
            Surroundings::from_inside(2, Path::new("")),
            Path::new("../..")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(work: &str, target: &str) -> Roots {
        Roots {
            work: Some(Root {
                path: work.into(),
                real: None,
            }),
            target: Some(Root {
                path: target.into(),
                real: None,
            }),
        }
    }

    #[test]
    fn the_end_of_a_directorys_name_leads_to_it_from_above() {
        let dir = Path::new("/home/u/checkout/target");
        for said in [
            "target",
            "./target",
            "target/",
            "checkout/target",
            "././checkout/target",
        ] {
            assert!(ends_as(dir, said.as_bytes()), "{said}");
        }
        for said in [
            "",
            ".",
            "/home/u/checkout/target",
            "/target",
            "../target",
            "checkout/../target",
            "arget",
            "out",
            "target/debug",
        ] {
            assert!(!ends_as(dir, said.as_bytes()), "{said}");
        }
        assert!(!ends_as(Path::new("target"), b"target"));
        let roots = roots("/home/u/checkout", "/home/u/checkout/target");
        assert!(is_root(&roots.mark(b"/home/u/checkout/target"), TARGET));
        assert!(!is_root(&roots.mark(b"/home/u/checkout/target"), WORK));
        assert!(!is_root(
            &roots.mark(b"/home/u/checkout/target/debug"),
            TARGET
        ));
        assert!(!is_root(b"target", TARGET));
    }

    #[test]
    fn workspace_table_is_a_top_level_toml_key() {
        for manifest in [
            "[workspace]\nmembers = []",
            "[workspace]",
            "[ workspace ]",
            "workspace.members = []",
            r#"["work\u0073pace".dependencies]"#,
            "['workspace'.package]",
        ] {
            assert!(declares_workspace(manifest), "{manifest}");
        }
        for manifest in [
            "[package]\nworkspace = '..'",
            "[package.metadata.workspace]",
            "[workspace_tools]",
            "[package]\ndescription = \"\"\"\n[workspace]\n\"\"\"",
        ] {
            assert!(!declares_workspace(manifest), "{manifest}");
        }
    }

    #[test]
    fn a_package_can_name_its_workspace_outside_its_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let package = root.join("member");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(package.join("src")).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let manifest = package.join("Cargo.toml");
        for text in [
            "[package]\nworkspace = '../workspace'\n".to_owned(),
            "['package']\n\"work\\u0073pace\" = '../workspace'\n".to_owned(),
            "[project]\nworkspace = '../workspace'\n".to_owned(),
            format!("[package]\nworkspace = '{}'\n", workspace.display()),
        ] {
            std::fs::write(&manifest, text).unwrap();
            assert_eq!(
                workspace_above(&package.join("src")),
                Some(workspace.clone())
            );
        }
        let other = root.join("other/via");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(root.join("other/ws")).unwrap();
        std::fs::create_dir_all(package.join("ws")).unwrap();
        std::os::unix::fs::symlink(&other, package.join("via")).unwrap();
        std::fs::write(&manifest, "[package]\nworkspace = 'via/../ws'\n").unwrap();
        assert_eq!(workspace_above(&package), Some(package.join("ws")));
        std::fs::write(
            &manifest,
            "[package.metadata]\nworkspace = '../workspace'\n",
        )
        .unwrap();
        assert_eq!(workspace_above(&package), Some(package.clone()));
        // Do not recursively follow a malformed package that points to itself.
        std::fs::write(&manifest, "[package]\nworkspace = '.'\n").unwrap();
        assert_eq!(workspace_above(&package), Some(package));
    }

    #[test]
    fn excluded_packages_are_their_own_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let package = root.join("foo/bar");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("Cargo.toml"),
            "[package]\nname = 'x'\nversion = '0.1.0'\n",
        )
        .unwrap();
        let workspace = |text: &str| std::fs::write(root.join("Cargo.toml"), text).unwrap();
        workspace("[workspace]\nexclude = ['foo']\n");
        assert_eq!(workspace_above(&package), Some(package.clone()));
        workspace("[workspace]\nexclude = ['foo/*']\n");
        assert_eq!(workspace_above(&package), Some(root.to_owned()));
        workspace("[workspace]\nexclude = ['foo']\nmembers = ['foo/bar']\n");
        assert_eq!(workspace_above(&package), Some(root.to_owned()));
        workspace("[workspace]\nexclude = ['foo']\nmembers = ['foo/*']\n");
        assert_eq!(
            workspace_above(&package.join("../bar")),
            Some(package.clone())
        );
        std::os::unix::fs::symlink(&package, root.join("linked")).unwrap();
        workspace("[workspace]\nexclude = ['linked']\nmembers = ['linked']\n");
        assert_eq!(workspace_above(&root.join("linked")), Some(root.to_owned()));
    }

    #[test]
    fn text_moves_between_checkouts_and_target_directories() {
        let here = roots("/home/a/ws", "/home/a/ws/target");
        let text =
            b"/home/a/ws/target/debug/x.d: /home/a/ws/src/lib.rs /home/a/ws-old/y /home/a/ws";
        let marked = here.mark(text);
        assert!(!names(&marked, b"/home/a/ws/"));
        assert!(names(&marked, b"/home/a/ws-old/y"));
        assert_eq!(&*here.unmark(&marked).unwrap(), text);
        let there = roots("/srv/b", "/var/tmp/t");
        assert_eq!(
            &*there.unmark(&marked).unwrap(),
            b"/var/tmp/t/debug/x.d: /srv/b/src/lib.rs /home/a/ws-old/y /srv/b"
        );
        let no_target = Roots {
            target: None,
            ..there
        };
        assert!(no_target.unmark(&marked).is_none());
    }

    fn names(text: &[u8], path: &[u8]) -> bool {
        memchr::memmem::find(text, path).is_some()
    }

    #[test]
    fn paths_split_at_the_nearest_root() {
        let r = roots("/w", "/w/target");
        assert_eq!(
            r.split(Path::new("/w/src/a.rs")),
            (WORK, Path::new("src/a.rs"))
        );
        assert_eq!(
            r.split(Path::new("/w/target/debug/a")),
            (TARGET, Path::new("debug/a"))
        );
        assert_eq!(r.split(Path::new("/w")), (WORK, Path::new("")));
        assert_eq!(r.split(Path::new("/w2/x")), (ABSOLUTE, Path::new("/w2/x")));
        assert_eq!(
            r.join(TARGET, Path::new("debug/a")).unwrap(),
            Path::new("/w/target/debug/a")
        );
        assert_eq!(r.join(WORK, Path::new("")).unwrap(), Path::new("/w"));
        let alias = Roots {
            work: Some(Root::at("/tree/ws".into())),
            target: Some(Root {
                path: "/tree/ws/../out/..".into(),
                real: Some("/tree".into()),
            }),
        };
        let source = Path::new("/tree/ws/file");
        assert_eq!(alias.split(source), (WORK, Path::new("file")));
        assert_eq!(
            alias
                .unmark(&alias.mark(b"/tree/ws/file"))
                .unwrap()
                .as_ref(),
            b"/tree/ws/file"
        );
        assert_eq!(
            alias.split(Path::new("/tree/ws/../out/../debug/app")),
            (TARGET, Path::new("debug/app"))
        );
        let inside = roots("/t/tests/trybuild/x", "/t");
        assert_eq!(
            inside.split(Path::new("/t/tests/trybuild/x/src/a.rs")),
            (WORK, Path::new("src/a.rs"))
        );
        assert_eq!(
            inside.split(Path::new("/t/debug/a")),
            (TARGET, Path::new("debug/a"))
        );
    }

    #[test]
    fn a_target_directory_is_known_by_its_mark_or_by_being_told() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let (marked, bare) = (base.join("marked"), base.join("bare"));
        for target in [&marked, &bare] {
            std::fs::create_dir_all(target.join("debug/deps")).unwrap();
        }
        std::fs::write(marked.join("CACHEDIR.TAG"), "Signature: x").unwrap();
        let found = |hint: &Path, known: Option<&Path>| {
            Roots::detect(&base.join("ws"), Some(hint), known)
                .path(TARGET)
                .map(Path::to_owned)
        };
        assert_eq!(
            found(&marked.join("debug/deps"), None),
            Some(marked.clone())
        );
        assert_eq!(found(&bare.join("debug/deps"), None), None);
        assert_eq!(
            found(&bare.join("debug/deps"), Some(&bare)),
            Some(bare.clone())
        );
        // Being told of a directory the command does not write to is no
        // reason to treat it as this command's target directory.
        assert_eq!(found(&bare.join("debug/deps"), Some(&marked)), None);
        assert_eq!(
            found(&marked.join("debug/deps"), Some(&bare)),
            Some(marked.clone())
        );
    }

    #[test]
    fn escaped_targets_merge_descriptor_paths_only_in_the_observer() {
        let cargo = Path::new("/work/artifacts link");
        let real = Path::new("/physical path");
        let job = Roots {
            work: Root::new(Path::new("/work")),
            target: Root::target(cargo),
        };
        let observer = job.for_observation(cargo, real);
        let marker = "debug/.fingerprint/pkg-0123456789abcdef/dep-lib-pkg";
        assert_eq!(
            observer.target_spelling(&real.join(marker)),
            Some(cargo.join(marker))
        );
        assert!(observer.target_spelling(&cargo.join(marker)).is_none());
        assert!(
            observer
                .target_spelling(Path::new("/physical path2/debug"))
                .is_none()
        );
        assert!(job.target.is_none());
        assert!(job.target_spelling(&real.join(marker)).is_none());
    }

    #[test]
    fn a_missing_child_of_a_link_retains_both_target_spellings() {
        let temp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let link = base.join("link");
        let cwd = base.join("project");
        std::fs::create_dir(&cwd).unwrap();
        let make = |target: &Path| Roots {
            work: Root::new(&cwd),
            target: Root::target(target),
        };
        let mut previous = None;
        for dest in ["first", "second"] {
            let real = base.join(dest);
            std::fs::create_dir(&real).unwrap();
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let roots = make(&link.join("target"));
            let text = format!(
                "{}/target/file {}/target/file",
                link.display(),
                real.display()
            );
            let marked = roots.mark(text.as_bytes());
            assert!(marks_root(&marked, TARGET));
            assert_eq!(roots.unmark(&marked).unwrap().as_ref(), text.as_bytes());
            assert_ne!(roots.link_identity(), previous);
            previous = roots.link_identity();
            std::fs::create_dir(link.join("target")).unwrap();
            assert_eq!(make(&link.join("target")).link_identity(), previous);
            std::fs::remove_file(&link).unwrap();
        }
        assert_eq!(make(&cwd.join("../target")).link_identity(), None);
    }

    #[test]
    fn paths_that_text_would_escape_are_not_roots() {
        assert!(plain(Path::new("/home/a/ws")));
        assert!(!plain(Path::new("/home/a/my project")));
        assert!(!plain(Path::new("/home/a/x\"y")));
        assert!(!plain(Path::new("/")));
        assert!(!plain(Path::new("/a/../b")));
        assert!(!plain(Path::new("relative/dir")));
    }

    #[test]
    fn cargo_dep_files_relocate_root_paths_in_both_layouts() {
        let a = roots("/checkouts/first", "/checkouts/first/target");
        let b = roots("/other/second", "/other/second/target");
        // New checksum layout (Cargo 1.100): one absolute path under WORK and one env value under TARGET.
        let mut dep = b"\x01\0\0\0\xff\x01\x01\0\0\0\x02".to_vec();
        let p = b"/checkouts/first/data/input.txt";
        dep.extend_from_slice(&(p.len() as u32).to_le_bytes());
        dep.extend_from_slice(p);
        dep.push(0); // no checksum
        dep.extend_from_slice(&1u32.to_le_bytes()); // 1 env
        dep.extend_from_slice(&3u32.to_le_bytes());
        dep.extend_from_slice(b"DIR");
        dep.push(1);
        let v = b"/checkouts/first/target/out";
        dep.extend_from_slice(&(v.len() as u32).to_le_bytes());
        dep.extend_from_slice(v);

        let marked = mark_cargo_dep(&dep, &a).expect("should mark");
        assert!(!names(&marked, b"/checkouts/first"));
        let restored = unmark_cargo_dep(&marked, &b).expect("should unmark");
        assert!(names(&restored, b"/other/second/data/input.txt"));
        assert!(names(&restored, b"/other/second/target/out"));
        // Round-trip back to `a` matches byte for byte.
        assert_eq!(unmark_cargo_dep(&marked, &a).unwrap(), dep);

        // Old layout (Cargo 1.89) without checksum marker.
        let mut old = b"\x01\0\0\0\x00".to_vec();
        old.extend_from_slice(&(p.len() as u32).to_le_bytes());
        old.extend_from_slice(p);
        old.extend_from_slice(&0u32.to_le_bytes());
        let marked_old = mark_cargo_dep(&old, &a).expect("should mark old");
        assert_eq!(unmark_cargo_dep(&marked_old, &a).unwrap(), old);
        assert!(names(
            &unmark_cargo_dep(&marked_old, &b).unwrap(),
            b"/other/second/data/input.txt"
        ));

        // Relative-only dep file returns None (no root to mark).
        let rel = b"\x01\0\0\0\xff\x01\x01\0\0\0\0\x0a\0\0\0src/lib.rs\0\0\0\0\0";
        assert_eq!(mark_cargo_dep(rel, &a), None);
        // Malformed bytes return None.
        assert_eq!(mark_cargo_dep(b"not a dep file", &a), None);
    }
}
