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

// Classify the launcher's variables only. Cargo's own additions and
// overrides stay visible through keyed(), including new Cargo settings.
fn toolchain(name: &[u8]) -> bool {
    if name.starts_with(b"JATO_") {
        // Explicit inputs, command rewriting and build-script instrumentation.
        // Storage, observation, scheduling and reporting are operational.
        return matches!(
            name,
            b"JATO_KEY_ENV"
                | b"JATO_REMAP"
                | b"JATO_RELOCATE"
                | b"JATO_CACHE_SCRIPTS"
                | b"JATO_TOOLS"
                | b"JATO_ACCELERATE"
                | b"JATO_LINKER_THREADS"
        );
    }
    if name.starts_with(b"CARGO_") {
        // Keep resolution, profiles, generated package settings and output
        // controls that affect recorded diagnostics. Progress, transport
        // retries and Cargo's own cache management do not select a build.
        return matches!(
            name,
            b"CARGO_HOME"
                | b"CARGO_TARGET_DIR"
                | b"CARGO_INCREMENTAL"
                | b"CARGO_ENCODED_RUSTFLAGS"
                | b"CARGO_ENCODED_RUSTDOCFLAGS"
                | b"CARGO_MAKEFLAGS"
                | b"CARGO_PRIMARY_PACKAGE"
                | b"CARGO_CRATE_NAME"
                | b"CARGO_BIN_NAME"
                | b"CARGO_MANIFEST_DIR"
                | b"CARGO_MANIFEST_PATH"
                | b"CARGO_SBOM_PATH"
                | b"CARGO_NET_OFFLINE"
                | b"CARGO_LOG"
                | b"CARGO_TERM_COLOR"
                | b"CARGO_TERM_QUIET"
                | b"CARGO_TERM_VERBOSE"
                | b"CARGO_TERM_UNICODE"
                | b"CARGO_TERM_HYPERLINKS"
                | b"CARGO_FUTURE_INCOMPAT_REPORT_FREQUENCY"
                | b"CARGO_REGISTRY_DEFAULT"
                | b"CARGO_REGISTRY_INDEX"
                | b"CARGO_PROFILE"
                | b"CARGO_RUSTC_CURRENT_DIR"
        ) || [
            b"CARGO_BUILD_".as_slice(),
            b"CARGO_TARGET_",
            b"CARGO_CFG_",
            b"CARGO_FEATURE_",
            b"CARGO_PKG_",
            b"CARGO_BIN_EXE_",
            b"CARGO_PROFILE_",
            b"CARGO_ALIAS_",
            b"CARGO_UNSTABLE_",
            b"CARGO_RESOLVER_",
            b"CARGO_SOURCE_",
            b"CARGO_PATCH_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
            || name.starts_with(b"CARGO_REGISTRIES_")
                && (name.ends_with(b"_INDEX") || name.ends_with(b"_PROTOCOL"));
    }
    if name.starts_with(b"RUSTUP_") {
        return matches!(
            name,
            b"RUSTUP_TOOLCHAIN" | b"RUSTUP_HOME" | b"RUSTUP_DIST_SERVER"
        );
    }
    if name.starts_with(b"RUST_") {
        return matches!(
            name,
            b"RUST_MIN_STACK"
                | b"RUST_BACKTRACE"
                | b"RUST_LIB_BACKTRACE"
                | b"RUST_LOG"
                | b"RUST_TARGET_PATH"
                | b"RUST_PATH"
                | b"RUST_THREADS"
        ) || name.starts_with(b"RUST_TEST_");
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
            | b"RUSTFLAGS"
            | b"RUSTDOCFLAGS"
            | b"LANGUAGE"
    ) || [b"LD_".as_slice(), b"DYLD_"]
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

pub(crate) fn searches(env: &Env) -> bool {
    #[cfg(target_os = "linux")]
    return super::search_path::inherited(env) && !command::declares_env_name(env, b"PATH");
    #[cfg(not(target_os = "linux"))]
    {
        let _ = env;
        false
    }
}

pub(crate) fn keyed(env: &Env, name: &OsStr, value: &OsStr) -> bool {
    if name == "PATH" {
        return !searches(env);
    }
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
    WithPath,
    WithControls,
    WithBudgets,
    Literal,
}

// Before the controls were separated, these prefixes were keyed
// even for inherited settings. Both policies are lookup-only.
fn previously_keyed(name: &[u8]) -> bool {
    if name.starts_with(b"JATO_") {
        return !matches!(
            name,
            b"JATO_SESSION"
                | b"JATO_TARGET_INCREMENTAL_MAX_BYTES"
                | b"JATO_INCREMENTAL_MAX_AGE"
                | b"JATO_SUBVOLUME"
                | b"JATO_CACHE_TESTS"
                | b"JATO_LOG"
                | b"JATO_RECIPES"
                | b"JATO_WHY_RUN"
                | b"JATO_TEST_STATS"
        );
    }
    name.starts_with(b"CARGO_") || name.starts_with(b"RUSTUP_") || name.starts_with(b"RUST_")
}

impl Policy {
    pub(crate) fn epoch(self, env: &Env) -> &'static [u8] {
        if self == Self::Project && searches(env) {
            command::SEARCH_EPOCH
        } else {
            command::DEV_EPOCH
        }
    }

    pub(crate) fn inputs(self, env: &Env) -> impl Iterator<Item = (&OsString, &OsString)> {
        env.iter().filter(move |(k, v)| {
            self == Self::Literal
                || (self != Self::Project && *k == "PATH")
                || keyed(env, k, v)
                || (matches!(self, Self::WithControls | Self::WithBudgets)
                    && previously_keyed(k.as_bytes())
                    && (self == Self::WithBudgets || !budget(k.as_bytes())))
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
    super::search_path::send(w);
    let shell = SHELL.get();
    w.number(shell.map_or(0, Env::len) as u64);
    for (name, value) in shell.into_iter().flatten() {
        w.bytes(name.as_bytes());
        w.0.extend_from_slice(blake3::hash(value.as_bytes()).as_bytes());
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn receive(r: &mut crate::wire::Reader<'_>, env: &Env) -> anyhow::Result<()> {
    super::search_path::receive(r, env)?;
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
            "ANTIGRAVITY_SOURCE_METADATA",
            "CODEX_TOOL_CALL_ID",
            "SHLVL",
            "JATO_LOG",
            "JATO_RECIPES",
            "JATO_CACHE_TESTS",
            "JATO_SUBVOLUME",
            "JATO_MAX_SIZE",
            "JATO_MIN_FREE",
            "JATO_MEMORY",
            "JATO_STAMPS_MB",
            "JATO_STORAGE",
            "JATO_CACHE_DIR",
            "JATO_JOBS",
            "JATO_WHOLE_BUILDS",
            "JATO_OBSERVE",
            "JATO_REMOTE_TOKEN",
            "JATO_UNRELATED_SETTING",
            "CARGO_CACHE_RUSTC_INFO",
            "CARGO_NET_RETRY",
            "CARGO_HTTP_TIMEOUT",
            "CARGO_TERM_PROGRESS_WIDTH",
            "CARGO_UNRELATED_SETTING",
            "RUST_RECURSION_COUNT",
            "RUSTUP_TOOLCHAIN_SOURCE",
            "RUSTUP_LOG",
            "RUST_UNRELATED_SETTING",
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
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CARGO_PRIMARY_PACKAGE",
            "CARGO_BUILD_TARGET",
            "CARGO_NET_OFFLINE",
            "CARGO_REGISTRIES_CRATES_IO_PROTOCOL",
            "CARGO_FEATURE_BUILD",
            "CARGO_CFG_TARGET_OS",
            "CARGO_ENCODED_RUSTFLAGS",
            "NUM_JOBS",
            "JATO_KEY_ENV",
            "JATO_CACHE_SCRIPTS",
            "JATO_TOOLS",
            "JATO_REMAP",
            "JATO_LINKER_THREADS",
            "RUST_MIN_STACK",
            "RUST_TEST_THREADS",
            "RUST_TARGET_PATH",
        ] {
            assert!(toolchain(name.as_bytes()), "{name}");
        }
        let mut shell: Env = [
            ("SETTING".into(), "same".into()),
            ("JATO_SUBVOLUME".into(), "1".into()),
            ("JATO_MAX_SIZE".into(), "200GiB".into()),
            ("OTHER".into(), "unused".into()),
        ]
        .into();
        let mut literal = Literal::default();
        explicit(
            "[env]\nSETTING='same'\nJATO_SUBVOLUME='1'\nJATO_MAX_SIZE='200GiB'\nLANG='C'\nPATH='/bin'",
            &mut shell,
            &mut literal,
        )
        .unwrap();
        assert!(literal.path && literal.locale);
        assert_eq!(shell.len(), 1);
        assert!(shell.contains_key(OsStr::new("OTHER")));
    }
}
