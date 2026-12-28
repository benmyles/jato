//! Managed builds take the project and toolchain environment as inputs.
//! Compare against the actual launcher so Cargo and build scripts can
//! add their own settings without needing another list of variable names.
use crate::{command, facts, manifest::Env};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

static SHELL: OnceLock<Env> = OnceLock::new();

const BUDGETS: [&str; 2] = ["JATO_MAX_SIZE", "JATO_MIN_FREE"];

fn budget(name: &[u8]) -> bool {
    BUDGETS.iter().any(|k| name == k.as_bytes())
}

fn toolchain(name: &[u8]) -> bool {
    if budget(name) {
        return false;
    }
    if matches!(
        name,
        // Storage, test history and reporting controls do not change
        // which compilers and build scripts Cargo invokes.
        b"JATO_TARGET_INCREMENTAL_MAX_BYTES"
            | b"JATO_INCREMENTAL_MAX_AGE"
            | b"JATO_SUBVOLUME"
            | b"JATO_CACHE_TESTS"
            | b"JATO_LOG"
            | b"JATO_RECIPES"
            | b"JATO_WHY_RUN"
            | b"JATO_TEST_STATS"
    ) {
        return false;
    }
    if matches!(
        name,
        b"PATH"
            | b"CARGO"
            | b"NUM_JOBS"
            | b"MAKEFLAGS"
            | b"MFLAGS"
            | b"RUSTDOC"
            | b"RUSTC_WRAPPER"
            | b"RUSTC_WORKSPACE_WRAPPER"
            | b"RUSTUP_HOME"
            | b"RUSTFLAGS"
            | b"RUSTDOCFLAGS"
            | b"LANGUAGE"
    ) || [b"JATO_".as_slice(), b"CARGO_", b"LD_", b"DYLD_"]
        .iter()
        .any(|p| name.starts_with(p))
        || facts::keyed(name)
    {
        return true;
    }
    #[cfg(target_os = "linux")]
    if !matches!(
        name,
        b"CI" | b"NO_COLOR" | b"CLICOLOR" | b"CLICOLOR_FORCE" | b"TZ"
    ) && crate::scripts_cache::script_keyed_env(name)
    {
        return true;
    }
    false
}

/// The value of a name explicitly set in Cargo's [env] matters even if
/// Cargo would use an equal value inherited from the shell.
fn explicit(text: &str, shell: &mut Env, literal: &mut Literal) -> Option<()> {
    let table = text.parse::<toml::Table>().ok()?;
    if table.contains_key("include") {
        return None;
    }
    if let Some(values) = table.get("env") {
        for name in values.as_table()?.keys() {
            shell.remove(OsStr::new(name));
            literal.add(name.as_bytes());
        }
    }
    Some(())
}

#[derive(Default)]
pub(crate) struct Literal {
    pub path: bool,
    pub locale: bool,
}

impl Literal {
    fn add(&mut self, name: &[u8]) {
        self.path |= name == b"PATH";
        self.locale |= matches!(name, b"LANG" | b"LANGUAGE") || name.starts_with(b"LC_");
    }
}

fn original(cwd: &Path, args: &[OsString]) -> Option<(Env, Literal)> {
    let mut literal = Literal::default();
    let mut shell: Env = std::env::vars_os()
        .filter(|(name, _)| !toolchain(name.as_bytes()))
        .collect();
    for dir in crate::cargo_config_dirs(cwd) {
        if let Some((_, text)) = crate::read_cargo_config(&dir).ok()? {
            explicit(&text, &mut shell, &mut literal)?;
        }
    }
    let mut args = args.iter().take_while(|s| *s != "--");
    while let Some(arg) = args.next() {
        let (name, value) = crate::cargo_option(arg);
        if name == b"--config" {
            let setting = value.or_else(|| args.next().map(OsString::as_os_str))?;
            explicit(setting.to_str()?, &mut shell, &mut literal)?;
        } else if crate::takes_value(arg) {
            args.next();
        }
    }
    if let Some(names) = std::env::var_os("JATO_KEY_ENV") {
        for name in names.as_bytes().split(|b| *b == b',') {
            shell.remove(OsStr::from_bytes(name));
            literal.add(name);
        }
    }
    Some((shell, literal))
}

pub(crate) fn start(cwd: &Path, args: &[OsString]) -> (&'static Env, Option<Literal>) {
    // Unknown settings cannot prove that a variable is just ambient.
    let (shell, literal) = original(cwd, args)
        .map(|(shell, literal)| (shell, Some(literal)))
        .unwrap_or_default();
    (SHELL.get_or_init(|| shell), literal)
}

pub(crate) fn keyed(env: &Env, name: &OsStr, value: &OsStr) -> bool {
    // The socket is transport, including when a live script has a
    // separate supervisor. A caller can explicitly ask to key it too.
    (name != "JATO_SESSION"
        && SHELL
            .get()
            .and_then(|shell| shell.get(name))
            .is_none_or(|v| v != value))
        || command::declares_env_name(env, name.as_bytes())
}

/// Earlier dev commands keyed even inherited cache budgets. Try that
/// encoding only with the actual values of this launch. Never guess what
/// the host limit used to be or relax a project's declarations.
pub(crate) fn inherited_budget(env: &Env) -> bool {
    BUDGETS.iter().any(|name| {
        let key = OsStr::new(name);
        env.get(key).is_some_and(|value| !keyed(env, key, value))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    Project,
    WithBudgets,
    Literal,
}

impl Policy {
    pub(crate) fn inputs(self, env: &Env) -> impl Iterator<Item = (&OsString, &OsString)> {
        env.iter().filter(move |(k, v)| {
            self == Self::Literal
                || keyed(env, k, v)
                || (self == Self::WithBudgets && budget(k.as_bytes()))
        })
    }
}

pub(crate) fn inputs(env: &Env) -> impl Iterator<Item = (&OsString, &OsString)> {
    Policy::Project.inputs(env)
}

// The supervisor is the only process that saw the original environment.
// Its script and test observers inherit the decision, never the values.
// An override in either child stays a real input.
#[cfg(target_os = "linux")]
pub(crate) fn send(w: &mut crate::wire::Writer) {
    let shell = SHELL.get();
    w.number(shell.map_or(0, Env::len) as u64);
    for (name, value) in shell.into_iter().flatten() {
        w.bytes(name.as_bytes());
        w.0.extend_from_slice(blake3::hash(value.as_bytes()).as_bytes());
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn receive(r: &mut crate::wire::Reader<'_>, env: &Env) -> anyhow::Result<()> {
    let mut shell = Env::new();
    for _ in 0..r.count()? {
        let name = OsStr::from_bytes(r.bytes()?);
        let expected = r.digest()?;
        if let Some(value) = env.get(name)
            && blake3::hash(value.as_bytes()).as_bytes() == &expected
        {
            shell.insert(name.to_owned(), value.clone());
        }
    }
    let _ = SHELL.set(shell);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_metadata_is_separate_from_cargo_and_toolchain_settings() {
        for name in [
            "INVOCATION_ID",
            "CODEX_TOOL_CALL_ID",
            "ANTIGRAVITY_SOURCE_METADATA",
            "SHLVL",
            "JATO_LOG",
            "JATO_RECIPES",
            "JATO_CACHE_TESTS",
            "JATO_SUBVOLUME",
            "JATO_MAX_SIZE",
            "JATO_MIN_FREE",
            "JATO_TARGET_INCREMENTAL_MAX_BYTES",
            "JATO_INCREMENTAL_MAX_AGE",
            "DYNAMIC_LABEL",
            "TERM",
        ] {
            assert!(!toolchain(name.as_bytes()), "{name}");
        }
        for name in [
            "RUSTFLAGS",
            "CC",
            "AR",
            "PATH",
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "RUSTUP_TOOLCHAIN",
            "CARGO_PROFILE_DEV_DEBUG",
            "CARGO_CFG_TARGET_OS",
            "CARGO_ENCODED_RUSTFLAGS",
            "NUM_JOBS",
            "JATO_KEY_ENV",
        ] {
            assert!(toolchain(name.as_bytes()), "{name}");
        }
        let mut shell: Env = [
            ("SETTING".into(), "same".into()),
            ("JATO_SUBVOLUME".into(), "1".into()),
            ("OTHER".into(), "unused".into()),
        ]
        .into();
        let mut literal = Literal::default();
        explicit(
            "[env]\nSETTING='same'\nJATO_SUBVOLUME='1'\nLANG='C'\nPATH='/bin'",
            &mut shell,
            &mut literal,
        )
        .unwrap();
        assert!(literal.path && literal.locale);
        assert_eq!(shell.len(), 1);
        assert!(shell.contains_key(OsStr::new("OTHER")));
    }
}
