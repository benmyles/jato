//! Cargo's settings, with what they take in from other files.
//!
//! From 1.94 on a `.cargo/config.toml` can name others under `include`. A
//! checkout can have settings of its own that way: the file they all share
//! names one that need not be there. Whoever goes by Cargo's settings here
//! reads them with those files in their place, as Cargo does.
//!
//! Only files beside the one that names them are followed, because Cargo
//! resolves the paths in a file from where that file is. Anything else, and
//! what Cargo itself would turn down, leaves the `include` in the text, and
//! whoever finds it there leaves the settings to Cargo.
use crate::scan::Digest;
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::OnceLock;

const INCLUDE: &str = "include";

/// Lists that a file replaces. Any other is put behind the one it finds. A
/// star is one name of any kind.
const REPLACED: [&[&str]; 6] = [
    &["credential-alias", "*"],
    &["doc", "browser"],
    &["host", "runner"],
    &["registries", "*", "credential-provider"],
    &["registry", "credential-provider"],
    &["target", "*", "runner"],
];

/// More than one set of settings names in earnest.
const MOST: usize = 32;

/// A file that the settings of a directory name, whether it is there or not.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Taken {
    /// Its name in that directory.
    pub name: String,
    /// What was in it, if it was there.
    pub digest: Option<Digest>,
}

/// The settings in one `.cargo` directory and the name of the file that
/// holds them. Cargo prefers the one without an extension even when the
/// setting we need occurs only in the other.
pub(crate) fn read(dir: &Path) -> Result<Option<(&'static str, String)>> {
    for name in ["config", "config.toml"] {
        if let Some(text) = text_of(&dir.join(name))? {
            let text = whole(dir, name, &text).unwrap_or(text);
            return Ok(Some((name, text)));
        }
    }
    Ok(None)
}

/// Never consume a pipe on Cargo's behalf.
fn text_of(path: &Path) -> Result<Option<String>> {
    // Opening even a nonblocking FIFO could wake a waiting writer.
    match std::fs::metadata(path) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_file() => bail!("Cargo must read a special configuration file"),
        Ok(_) => (),
    }
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        bail!("Cargo must read a special configuration file");
    }
    const LIMIT: u64 = 1024 * 1024;
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        bail!("Cargo configuration exceeds the 1 MiB inspection limit");
    }
    Ok(Some(text))
}

/// The settings in `text` with those of the files it names. None where it
/// names none, and where they are Cargo's to put together.
fn whole(dir: &Path, name: &str, text: &str) -> Option<String> {
    let (table, _) = followed(dir, name, text)?;
    toml::to_string(&table).ok()
}

/// The same as a table, with the files.
pub(crate) fn followed(dir: &Path, name: &str, text: &str) -> Option<(toml::Table, Vec<Taken>)> {
    let table = named(text)?;
    let mut files = Files {
        dir,
        first: name,
        taken: Vec::new(),
    };
    let table = files.follow(table)?;
    let there = files.taken.iter().any(|file| file.digest.is_some());
    (!there || cargo_follows()).then_some((table, files.taken))
}

/// Whether the word is there at all, or could be, a letter of it written
/// by its number.
fn may_name(text: &[u8]) -> bool {
    memchr::memmem::find(text, INCLUDE.as_bytes()).is_some()
        || memchr::memchr(b'\\', text).is_some()
}

fn named(text: &str) -> Option<toml::Table> {
    if !may_name(text.as_bytes()) {
        return None;
    }
    let table = text.parse::<toml::Table>().ok()?;
    table.contains_key(INCLUDE).then_some(table)
}

/// The files beside them that the settings in `dir` name, as far as they
/// can be followed.
#[cfg(test)]
fn taken_in(dir: &Path) -> Vec<Taken> {
    for name in ["config", "config.toml"] {
        match text_of(&dir.join(name)) {
            Ok(None) => (),
            Ok(Some(text)) => {
                let mut files = Files {
                    dir,
                    first: name,
                    taken: Vec::new(),
                };
                if let Some(table) = named(&text) {
                    files.follow(table);
                }
                return files.taken;
            }
            Err(_) => break,
        }
    }
    Vec::new()
}

/// Whether the settings in `dir` name a file that isn't followed.
#[cfg(test)]
fn names_a_stranger(dir: &Path) -> bool {
    matches!(read(dir), Ok(Some((_, text))) if named(&text).is_some())
}

/// What a reader that looks for words in the settings of `dir` has to look
/// through, given the bytes of one of the two files, and whether they take
/// in what Jato doesn't follow. The word alone says nothing of that: it is
/// in `--include-ignored`, which an alias may hold.
pub(crate) fn to_look_through(dir: &Path, bytes: Vec<u8>) -> (Vec<u8>, bool) {
    if !may_name(&bytes) {
        return (bytes, false);
    }
    match read(dir) {
        Ok(Some((_, text))) => {
            let more = may_name(text.as_bytes())
                && (text.parse::<toml::Table>())
                    .map_or(true, |settings| settings.contains_key(INCLUDE));
            (text.into_bytes(), more)
        }
        _ => (bytes, true),
    }
}

/// Whether these settings give `cargo clippy` a meaning of their own, or
/// might. Cargo knows its own commands before any alias, and Clippy is none.
pub(crate) fn renames_clippy(text: &[u8]) -> bool {
    if ![&b"alias"[..], b"\\"]
        .iter()
        .any(|word| memchr::memmem::find(text, word).is_some())
    {
        return false;
    }
    let settings = std::str::from_utf8(text)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok());
    settings.is_none_or(|settings| {
        settings.get("alias").is_some_and(|alias| {
            (alias.as_table()).is_none_or(|aliases| aliases.contains_key("clippy"))
        })
    })
}

struct Files<'a> {
    dir: &'a Path,
    first: &'a str,
    taken: Vec<Taken>,
}

impl Files<'_> {
    /// The files are put together from the first to the last, a later one
    /// over an earlier one, and the settings that name them over all.
    fn follow(&mut self, mut own: toml::Table) -> Option<toml::Table> {
        let Some(list) = own.remove(INCLUDE) else {
            return Some(own);
        };
        let mut root = toml::Table::new();
        for file in list.as_array()? {
            let (name, optional) = match file {
                toml::Value::String(name) => (name.as_str(), false),
                toml::Value::Table(file) => (
                    file.get("path")?.as_str()?,
                    match file.get("optional") {
                        Some(optional) => optional.as_bool()?,
                        None => false,
                    },
                ),
                _ => return None,
            };
            // Cargo takes a second look at a file for a circle.
            if !beside(name)
                || name == self.first
                || self.taken.len() == MOST
                || self
                    .taken
                    .iter()
                    .any(|file| file.name == name && file.digest.is_some())
            {
                return None;
            }
            let text = text_of(&self.dir.join(name)).ok()?;
            self.taken.push(Taken {
                name: name.to_owned(),
                digest: text
                    .as_ref()
                    .map(|text| *blake3::hash(text.as_bytes()).as_bytes()),
            });
            match text {
                Some(text) => {
                    let table = self.follow(text.parse().ok()?)?;
                    put_over(&mut root, table, &mut Vec::new())?;
                }
                None if optional => (),
                None => return None,
            }
        }
        put_over(&mut root, own, &mut Vec::new())?;
        Some(root)
    }
}

/// Whether a file is one directly beside the settings that name it, and
/// Cargo takes the name.
fn beside(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
        && Path::new(name).extension() == Some(OsStr::new("toml"))
        && !name.contains(['*', '?', '[', ']', '{', '}'])
}

/// Put one file's settings over what others said before.
fn put_over(old: &mut toml::Table, new: toml::Table, at: &mut Vec<String>) -> Option<()> {
    use toml::Value::{Array, Table};
    use toml::map::Entry;
    for (key, value) in new {
        at.push(key.clone());
        match old.entry(key) {
            Entry::Vacant(free) => {
                free.insert(value);
            }
            Entry::Occupied(mut held) => match (held.get_mut(), value) {
                (Table(held), Table(value)) => put_over(held, value, at)?,
                (Array(held), Array(value)) => {
                    if replaced(at) {
                        *held = value;
                    } else {
                        held.extend(value);
                    }
                }
                // Cargo turns such settings down.
                (Array(_) | Table(_), _) | (_, Array(_) | Table(_)) => return None,
                (held, value) => *held = value,
            },
        }
        at.pop();
    }
    Some(())
}

fn replaced(at: &[String]) -> bool {
    REPLACED.iter().any(|list| {
        list.len() == at.len()
            && (list.iter())
                .zip(at)
                .all(|(name, key)| *name == "*" || name == key)
    })
}

/// Whether the Cargo that runs here follows an `include` without being told
/// to by a flag. It is only asked where one names a file that is there.
#[cfg(target_os = "linux")]
fn cargo_follows() -> bool {
    static FOLLOWS: OnceLock<bool> = OnceLock::new();
    *FOLLOWS.get_or_init(|| {
        let chosen = chosen_toolchain(std::env::args_os().skip(1));
        // With `-v` it would look up the system's name and version too.
        cargo_says(chosen.as_deref(), "-V").is_some_and(|said| follows(&said))
    })
}

#[cfg(not(target_os = "linux"))]
fn cargo_follows() -> bool {
    false
}

/// The `+toolchain` a command was given, which stands first or behind the
/// word `cargo`.
#[cfg(target_os = "linux")]
fn chosen_toolchain(mut args: impl Iterator<Item = OsString>) -> Option<OsString> {
    let first = args.next()?;
    let first = if first == "cargo" {
        args.next()?
    } else {
        first
    };
    first.as_bytes().starts_with(b"+").then_some(first)
}

/// Whether the settings or the environment have compilers go by the package
/// selection: Clippy's driver is given `--no-deps` by a variable, or a
/// program that is no toolchain's own, as `own` says of one that is named
/// from a directory, stands in front of the compiler or in its place.
/// Settings nobody can make out count as such.
pub(crate) fn compilers_go_by_the_selection(
    env: &BTreeMap<OsString, OsString>,
    args: &[OsString],
    cwd: &Path,
    clippy: bool,
    own: impl Fn(&OsStr, &Path) -> bool,
) -> bool {
    const SELECTS: &[u8] = b"--no-deps";
    check_compilers(env, args, cwd, clippy, own, |text| {
        memchr::memmem::find(text, SELECTS).is_some()
    })
}

/// A custom compiler or workspace wrapper in the environment or Cargo's
/// settings. Clippy's flags alone do not select a different program.
pub(crate) fn custom_compiler(
    env: &BTreeMap<OsString, OsString>,
    args: &[OsString],
    cwd: &Path,
    own: impl Fn(&OsStr, &Path) -> bool,
) -> bool {
    check_compilers(env, args, cwd, false, own, |_| false)
}

fn check_compilers(
    env: &BTreeMap<OsString, OsString>,
    args: &[OsString],
    cwd: &Path,
    clippy: bool,
    own: impl Fn(&OsStr, &Path) -> bool,
    selects: impl Fn(&[u8]) -> bool,
) -> bool {
    let said = |name: &str| env.get(OsStr::new(name));
    // `cargo clippy` says itself what its driver is given, and that its
    // driver is started.
    if !clippy && said("CLIPPY_ARGS").is_some_and(|flags| selects(flags.as_bytes())) {
        return true;
    }
    // The first to say something counts, and an empty name says that there
    // is none.
    let mut wrapper = (said("RUSTC_WORKSPACE_WRAPPER"))
        .or_else(|| said("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"))
        .map(|name| name.is_empty() || own(name, cwd));
    let mut compiler = (said("RUSTC"))
        .or_else(|| said("CARGO_BUILD_RUSTC"))
        .map(|name| name.is_empty() || own(name, cwd));
    let mut look = |text: &str, base: &Path| -> Option<()> {
        if !["rustc", "CLIPPY_ARGS", "\\"]
            .iter()
            .any(|word| text.contains(word))
        {
            return Some(());
        }
        let table = text.parse::<toml::Table>().ok()?;
        let build = table.get("build").and_then(toml::Value::as_table);
        let named = |key: &str| {
            let name = build?.get(key)?;
            Some(
                name.as_str()
                    .is_some_and(|name| name.is_empty() || own(OsStr::new(name), base)),
            )
        };
        wrapper = wrapper.or_else(|| named("rustc-workspace-wrapper"));
        compiler = compiler.or_else(|| named("rustc"));
        let flags = table.get("env").and_then(|env| env.get("CLIPPY_ARGS"));
        match flags {
            Some(flags) if selects(flags.to_string().as_bytes()) => None,
            _ => Some(()),
        }
    };
    let mut args = args.iter().take_while(|arg| *arg != "--");
    let mut unclear = false;
    while let Some(arg) = args.next() {
        let value = match arg.to_str() {
            Some("--config") => args.next().and_then(|value| value.to_str()),
            Some(arg) => match arg.strip_prefix("--config=") {
                Some(value) => Some(value),
                None => continue,
            },
            None => continue,
        };
        unclear |= value.is_none_or(|value| look(value, cwd).is_none());
    }
    for dir in crate::cargo_config_dirs(cwd) {
        match read(&dir) {
            Ok(Some((_, text))) => {
                unclear |= look(&text, dir.parent().unwrap_or(cwd)).is_none();
            }
            Ok(None) => (),
            Err(_) => unclear = true,
        }
    }
    unclear || compiler == Some(false) || (!clippy && wrapper == Some(false))
}

#[cfg(target_os = "linux")]
fn follows(version: &str) -> bool {
    version
        .strip_prefix("cargo ")
        .and_then(|release| {
            let mut parts = release.split('.');
            let major = parts.next()?.parse::<u32>().ok()?;
            Some((major, parts.next()?.parse::<u32>().ok()?))
        })
        .is_some_and(|release| release >= (1, 94))
}

fn cargo_says(toolchain: Option<&OsStr>, asked: &str) -> Option<String> {
    use std::process::{Command, Stdio};
    let (cargo, unset_cargo) = crate::cargo_program().ok()?;
    let mut cmd = Command::new(cargo);
    if unset_cargo {
        cmd.env_remove("CARGO");
    }
    if let Some(tc) = toolchain {
        cmd.arg(tc);
    }
    let out = cmd
        .arg(asked)
        // A silent version query must never start toolchain installation.
        .env("RUSTUP_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    /// What the settings in `dir` come to, whatever Cargo runs here, and the
    /// names of the files they took in.
    fn followed(dir: &Path) -> Option<(toml::Table, Vec<(String, bool)>)> {
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        let mut files = Files {
            dir,
            first: "config.toml",
            taken: Vec::new(),
        };
        let table = files.follow(named(&text)?)?;
        let taken = (files.taken.into_iter())
            .map(|file| (file.name, file.digest.is_some()))
            .collect();
        Some((table, taken))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_toolchain_can_stand_behind_the_word_cargo() {
        let chosen = |args: &[&str]| {
            let args = args.iter().map(OsString::from);
            chosen_toolchain(args).map(|found| found.into_string().unwrap())
        };
        assert_eq!(chosen(&["+nightly", "check"]).as_deref(), Some("+nightly"));
        let behind = chosen(&["cargo", "+1.89.0", "build"]);
        assert_eq!(behind.as_deref(), Some("+1.89.0"));
        for none in [&["check"][..], &["cargo", "check"], &["check", "+x"], &[]] {
            assert_eq!(chosen(none), None);
        }
    }

    #[test]
    fn compiler_overrides_are_distinct_from_flags_for_the_compiler() {
        let home = tempfile::tempdir().unwrap();
        let configured = |args: &[&str]| {
            let env = BTreeMap::from([("CLIPPY_ARGS".into(), "--no-deps".into())]);
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            custom_compiler(&env, &args, home.path(), |name, _| {
                name == "/toolchain/bin/rustc"
            })
        };
        assert!(!configured(&["check", "--config", "build.jobs=1"]));
        assert!(!configured(&[
            "check",
            "--config=build.rustc='/toolchain/bin/rustc'"
        ]));
        assert!(!configured(&[
            "check",
            "--config=build.rustflags=['--cfg=rustc']"
        ]));
        assert!(!configured(&["run", "--", "--config=build.rustc='mine'"]));
        assert!(configured(&["build", "--config=build.rustc='mine'"]));
        assert!(configured(&[
            "build",
            "--config",
            "build.rustc-workspace-wrapper='driver'"
        ]));
    }

    /// Compilers go by the package selection where somebody else than Cargo
    /// says something to them, or stands in front of them.
    #[test]
    fn who_goes_by_the_selection_is_seen_in_settings_and_variables() {
        type Said<'a> = &'a [(&'a str, &'a str)];
        let own = |program: &OsStr, _: &Path| {
            let own = ["clippy-driver", "rustc", "/own/bin/rustc"];
            own.iter().any(|own| program == *own)
        };
        let goes = |text: &str, said: Said<'_>, args: &[&str], clippy: bool| {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir(home.path().join(".cargo")).unwrap();
            std::fs::write(home.path().join(".cargo/config.toml"), text).unwrap();
            let env = (said.iter()).map(|(name, value)| (name.into(), value.into()));
            let args: Vec<_> = args.iter().map(OsString::from).collect();
            compilers_go_by_the_selection(&env.collect(), &args, home.path(), clippy, own)
        };
        assert!(!goes("", &[], &["check"], false));
        assert!(!goes("[build]\njobs = 2\n", &[], &["check"], false));
        // Clippy's driver in front of every compiler, and another program.
        let wrapper = |name: &str| format!("[build]\nrustc-workspace-wrapper = '{name}'\n");
        assert!(!goes(&wrapper("clippy-driver"), &[], &["check"], false));
        assert!(goes(&wrapper("lint.sh"), &[], &["check"], false));
        // Clippy's own subcommand starts its driver whatever stands there.
        assert!(!goes(&wrapper("lint.sh"), &[], &["clippy"], true));
        // An empty name takes it away, and the environment comes first.
        let none = [("RUSTC_WORKSPACE_WRAPPER", "")];
        assert!(!goes(&wrapper("lint.sh"), &none, &["check"], false));
        let other = [("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER", "lint.sh")];
        assert!(goes(&wrapper("clippy-driver"), &other, &["check"], false));
        // A program in the compiler's place, for Clippy as well.
        for clippy in [false, true] {
            let compiler = "[build]\nrustc = 'mine.sh'\n";
            assert!(goes(compiler, &[], &["check"], clippy));
            assert!(goes("", &[("RUSTC", "/other/rustc")], &["check"], clippy));
            assert!(!goes(
                "",
                &[("RUSTC", "/own/bin/rustc")],
                &["check"],
                clippy
            ));
        }
        // What the driver is given.
        let given = [("CLIPPY_ARGS", "--no-deps__CLIPPY_HACKERY__")];
        assert!(goes("", &given, &["check"], false));
        assert!(!goes("", &given, &["clippy"], true));
        assert!(!goes(
            "",
            &[("CLIPPY_ARGS", "-Dwarnings")],
            &["check"],
            false
        ));
        for clippy in [false, true] {
            let given = "[env]\nCLIPPY_ARGS = { value = '--no-deps', force = true }\n";
            assert!(goes(given, &[], &["check"], clippy));
        }
        // On the command line, in both spellings, and not behind the dashes.
        let line = "build.rustc-workspace-wrapper='lint.sh'";
        assert!(goes("", &[], &["check", "--config", line], false));
        let joined = format!("--config={line}");
        assert!(goes("", &[], &[&joined, "check"], false));
        assert!(!goes("", &[], &["run", "--", "--config", line], false));
        // Words nobody can make out count.
        assert!(goes("[build\nrustc = 1\n", &[], &["check"], false));
    }

    #[test]
    fn settings_are_put_together_as_cargo_does() {
        let dir = settings(&[
            (
                "config.toml",
                r#"
include = ["one.toml", { path = "two.toml", optional = true }, { path = "gone.toml", optional = true }]
[build]
rustflags = ["--cfg", "own"]
jobs = 3
[target.x86_64-unknown-linux-gnu]
runner = ["own", "runner"]
[env]
A = "own"
C = { value = "own", force = true }
[alias]
b1 = ["build", "own"]
"#,
            ),
            (
                "one.toml",
                r#"
include = ["three.toml"]
build.rustflags = ["--cfg", "one"]
build.jobs = 1
build.target-dir = "one"
target.x86_64-unknown-linux-gnu.runner = ["one"]
env.A = "one"
env.B = "one"
alias.b1 = ["build", "one"]
"#,
            ),
            (
                "two.toml",
                r#"
[build]
rustflags = ["--cfg", "two"]
target-dir = "two"
[env]
B = "two"
C = { value = "two", relative = true }
[target.x86_64-unknown-linux-gnu]
runner = ["two"]
[term]
quiet = true
"#,
            ),
            (
                "three.toml",
                r#"
[build]
rustflags = ["--cfg", "three"]
target-dir = "three"
incremental = false
[env]
D = "three"
"#,
            ),
        ]);
        // What `cargo config get` of 1.100 says of these files.
        let cargo = r#"
alias.b1 = ["build", "one", "build", "own"]
build.incremental = false
build.jobs = 3
build.rustflags = ["--cfg", "three", "--cfg", "one", "--cfg", "two", "--cfg", "own"]
build.target-dir = "two"
env.A = "own"
env.B = "two"
env.C.force = true
env.C.relative = true
env.C.value = "own"
env.D = "three"
target.x86_64-unknown-linux-gnu.runner = ["own", "runner"]
term.quiet = true
"#;
        let (table, taken) = followed(dir.path()).unwrap();
        assert_eq!(table, cargo.parse::<toml::Table>().unwrap());
        let taken: Vec<_> = taken.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(taken, ["one.toml", "three.toml", "two.toml", "gone.toml"]);
        // Written out again it says the same.
        let text = toml::to_string(&table).unwrap();
        assert_eq!(text.parse::<toml::Table>().unwrap(), table);
    }

    #[test]
    fn a_file_that_need_not_be_there_changes_nothing() {
        let own = "[build]\njobs = 3\n";
        let named = "include = [{ path = \"lane.toml\", optional = true }]\n";
        let dir = settings(&[("config.toml", &format!("{named}{own}"))]);
        // No Cargo has to be asked for it.
        let (name, text) = read(dir.path()).unwrap().unwrap();
        assert_eq!(name, "config.toml");
        assert_eq!(
            text.parse::<toml::Table>().unwrap(),
            own.parse::<toml::Table>().unwrap()
        );
        assert_eq!(
            taken_in(dir.path()),
            [Taken {
                name: "lane.toml".into(),
                digest: None
            }]
        );
        let bytes = std::fs::read(dir.path().join("config.toml")).unwrap();
        let (through, more) = to_look_through(dir.path(), bytes);
        assert!(!more && memchr::memmem::find(&through, b"include").is_none());
        std::fs::write(dir.path().join("lane.toml"), "[build]\njobs = 9\n").unwrap();
        let there = taken_in(dir.path());
        assert_eq!(there.len(), 1);
        assert!(there[0].digest.is_some());
    }

    #[test]
    fn what_is_cargos_to_put_together_is_left_to_it() {
        let plain = ("lane.toml", "[build]\njobs = 9\n");
        for (own, others) in [
            // A file that has to be there and is not.
            ("include = [\"gone.toml\"]\n", vec![]),
            ("include = [{ path = \"gone.toml\" }]\n", vec![]),
            // Files whose paths would mean another directory's.
            ("include = [\"../lane.toml\"]\n", vec![plain]),
            ("include = [\"./lane.toml\"]\n", vec![plain]),
            ("include = [\"/nowhere/lane.toml\"]\n", vec![plain]),
            // Names Cargo turns down.
            ("include = [\"lane\"]\n", vec![("lane", plain.1)]),
            ("include = [\"*.toml\"]\n", vec![plain]),
            ("include = \"lane.toml\"\n", vec![plain]),
            ("include = [3]\n", vec![plain]),
            // A circle, and a file that is named twice.
            (
                "include = [\"lane.toml\"]\n",
                vec![("lane.toml", "include = [\"config.toml\"]\n")],
            ),
            ("include = [\"lane.toml\", \"lane.toml\"]\n", vec![plain]),
            // A list for a word.
            (
                "include = [\"lane.toml\"]\n[build]\njobs = [1]\n",
                vec![plain],
            ),
            // Not a file of settings at all.
            ("include = [\"lane.toml\"]\n", vec![("lane.toml", "= 3")]),
        ] {
            let dir = settings(&[&[("config.toml", own)], &others[..]].concat());
            assert_eq!(followed(dir.path()), None, "{own}");
            let (_, text) = read(dir.path()).unwrap().unwrap();
            assert_eq!(text, own);
            assert!(names_a_stranger(dir.path()));
            let (through, more) = to_look_through(dir.path(), own.into());
            assert!(more && through == own.as_bytes());
        }
    }

    #[test]
    fn a_word_that_names_no_file_is_no_include() {
        let own = "# What the lanes include\n[env]\nWHAT = \"include\"\n[alias]\nlint = \"test -- --include-ignored\"\n";
        let dir = settings(&[("config.toml", own), ("lane.toml", "[build]\njobs = 9\n")]);
        assert_eq!(read(dir.path()).unwrap().unwrap().1, own);
        let (through, more) = to_look_through(dir.path(), own.into());
        assert!(!more && through == own.as_bytes());
        let odd = "\"inc\\u006cude\" = [\"gone.toml\"]\n";
        let strange = settings(&[("config.toml", odd)]);
        assert!(names_a_stranger(strange.path()));
        assert!(to_look_through(strange.path(), odd.into()).1);
        // What cannot be read may take in anything.
        let broken = settings(&[("config.toml", "include\n")]);
        assert!(to_look_through(broken.path(), "include\n".into()).1);
        assert!(taken_in(dir.path()).is_empty());
        assert!(!names_a_stranger(dir.path()));
        // Cargo reads the one without an ending where both are there.
        std::fs::write(dir.path().join("config"), "[build]\njobs = 1\n").unwrap();
        assert_eq!(read(dir.path()).unwrap().unwrap().0, "config");
        assert!(read(&dir.path().join("nowhere")).unwrap().is_none());
    }

    #[test]
    fn an_alias_of_another_name_leaves_clippy_what_it_is() {
        let renames = |text: &str| renames_clippy(text.as_bytes());
        assert!(!renames("[build]\njobs = 9\n"));
        assert!(!renames(
            "[alias]\nlint = \"clippy --all-targets\"\nt = [\"test\", \"-q\"]\n"
        ));
        assert!(!renames("# An alias for clippy = a longer word\n"));
        assert!(!renames("[env]\nWORDS = \"one\\ttwo\"\n"));
        assert!(renames("[alias]\nclippy = \"check\"\n"));
        assert!(renames("alias.clippy = \"check\"\n"));
        assert!(renames("alias = { \"clip\\u0070y\" = \"check\" }\n"));
        assert!(renames("\"\\u0061lias\" = { clippy = \"check\" }\n"));
        // What Cargo turns down may mean anything.
        assert!(renames("alias = 3\n"));
        assert!(renames("[alias\n"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_a_cargo_that_follows_includes_is_taken_to() {
        for (release, does) in [
            ("1.89.0", false),
            ("1.93.1", false),
            ("1.94.0", true),
            ("1.100.1", true),
            ("1.101.0-nightly", true),
            ("2.0.0", true),
            ("unknown", false),
        ] {
            let said = format!("cargo {release} (3acc79c0c 2026-11-05)\n");
            assert_eq!(follows(&said), does, "{release}");
        }
        assert!(!follows(""));
    }
}
