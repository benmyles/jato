//! Dev miss diagnostics. The earlier request is a hint for explaining a
//! recipe change. Nothing here participates in lookup or admission.
use crate::command::{self, Job, Scope};
use crate::manifest::Env;
use crate::scan::Digest;
use crate::scripts_cache::{ScriptRequest, script_label};
use crate::wire;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const MAX_UNITS: usize = 4096;
const MAX_BYTES: usize = 8 << 20;
const UNKNOWN: &str = "no matching record (cold or unknown)";

static SINK: OnceLock<Sink> = OnceLock::new();
static REUSED: AtomicBool = AtomicBool::new(false);
static OBSERVED: Mutex<std::collections::BTreeSet<String>> =
    Mutex::new(std::collections::BTreeSet::new());

pub(crate) fn observed(name: &str) {
    if let Ok(mut seen) = OBSERVED.lock() {
        seen.insert(name.to_owned());
    }
}

const PRIORITY: [&str; 5] = [
    "CODEX_TOOL_CALL_ID",
    "INVOCATION_ID",
    "SHLVL",
    "JATO_LOG",
    "JATO_RECIPES",
];
const MAX_SHELL_BYTES: usize = 64 << 10;
const MAX_SHELL_KEYS: usize = 512;
type ShellValues = BTreeMap<String, u64>;

// The old map left out Jato and Cargo controls. Use a distinct encoding
// in the same file so their first appearance is never reported as a change.
#[derive(Serialize, Deserialize)]
struct ShellSnapshot<T> {
    ambient: T,
}

struct Shell {
    path: PathBuf,
    quiet: bool,
    values: ShellValues,
}

/// One snapshot for the whole command, including a whole build hit which
/// never starts the unit reporter. Keep no file open while Cargo runs.
pub(crate) fn shell(checkout_root: &Path, quiet: bool, ignored: &Env) -> impl Drop + use<> {
    REUSED.store(false, Ordering::Relaxed);
    Shell {
        path: checkout_root.join("env-v1"),
        quiet,
        values: shell_values(ignored),
    }
}

pub(crate) fn reused() {
    REUSED.store(true, Ordering::Relaxed);
}

fn shell_values(ignored: &Env) -> ShellValues {
    let extra = PRIORITY
        .iter()
        .filter(|_| ignored.len() > MAX_SHELL_KEYS)
        .filter_map(|name| ignored.get_key_value(OsStr::new(name)));
    ignored
        .iter()
        .take(MAX_SHELL_KEYS)
        .chain(extra)
        .filter_map(|(key, value)| {
            let key = key.to_str().filter(|k| variable(k))?;
            Some((key.to_owned(), fingerprint(value.as_bytes())))
        })
        .collect()
}

impl Drop for Shell {
    fn drop(&mut self) {
        if let Some(warning) = shell_change(
            &self.path,
            &self.values,
            self.quiet,
            REUSED.load(Ordering::Relaxed),
        ) {
            command::tell("dev", warning);
        }
    }
}

fn shell_change(path: &Path, now: &ShellValues, quiet: bool, hit: bool) -> Option<String> {
    let before = read_history::<ShellSnapshot<ShellValues>>(path, MAX_SHELL_BYTES)
        .map(|snapshot| snapshot.ambient);
    if before.as_ref() == Some(now) {
        return None;
    }
    let _ = write_history(path, &ShellSnapshot { ambient: now }, MAX_SHELL_BYTES);
    if quiet || !hit {
        return None;
    }
    let before = before.filter(|v| v.len() <= MAX_SHELL_KEYS + PRIORITY.len())?;
    let explicit = std::env::var_os("JATO_KEY_ENV").unwrap_or_default();
    let mut changed = changed_names(now, &before);
    if let Ok(seen) = OBSERVED.lock() {
        changed.retain(|name| !seen.contains(*name));
    }
    changed.retain(|&name| {
        // A variable still in the shell but newly set in Cargo's [env]
        // or explicitly named by the caller is no longer ignored.
        if !now.contains_key(name) && std::env::var_os(name).is_some() {
            return false;
        }
        // In a large shell, a new key may push a name over the limit.
        if !PRIORITY.contains(&name)
            && ((now.len() >= MAX_SHELL_KEYS && !now.contains_key(name))
                || (before.len() >= MAX_SHELL_KEYS && !before.contains_key(name)))
        {
            return false;
        }
        now.contains_key(name)
            || !explicit
                .as_bytes()
                .split(|&b| b == b',')
                .any(|key| key == name.as_bytes())
    });
    changed.sort_unstable_by_key(|&name| {
        (
            PRIORITY
                .iter()
                .position(|&key| key == name)
                .unwrap_or(PRIORITY.len()),
            name,
        )
    });
    let mut keys = String::new();
    let mut shown = 0;
    for name in &changed {
        if keys.len() + 1 + name.len() > 112 {
            break;
        }
        if !keys.is_empty() {
            keys.push(',');
        }
        keys.push_str(name);
        shown += 1;
    }
    if keys.is_empty() {
        return None;
    }
    let more = if shown == changed.len() {
        String::new()
    } else {
        format!(" (+{} more)", changed.len() - shown)
    };
    Some(format!(
        "warning: cache hit despite changed shell variables {keys}{more}. To key them, set JATO_KEY_ENV={keys}"
    ))
}

enum Sink {
    Local(Reporter),
    Forward(Mutex<UnixStream>),
}

struct Reporter {
    path: PathBuf,
    quiet: bool,
    testing: bool,
    shared: bool,
    cargo_json_for_build: bool,
    history: Mutex<Option<History>>,
}

pub(crate) struct Guard;

/// The dev supervisor owns the checkout lock until after this guard drops.
pub(crate) fn start(
    checkout_root: &Path,
    quiet: bool,
    testing: bool,
    shared: bool,
    cargo_json_for_build: bool,
) -> Guard {
    let _ = SINK.set(Sink::Local(Reporter {
        path: checkout_root.join("misses-v1"),
        quiet,
        testing,
        shared,
        cargo_json_for_build,
        history: Mutex::new(None),
    }));
    Guard
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(Sink::Local(reporter)) = SINK.get()
            && let Ok(mut history) = reporter.history.lock()
            && let Some(history) = history.take()
        {
            let _ = history.save(&reporter.path);
        }
    }
}

pub(crate) fn active() -> bool {
    SINK.get().is_some()
}

/// Native tool misses belong to the supervisor's diagnostics, never in
/// the build script's captured output.
pub(crate) fn forward(stream: &UnixStream) {
    if let Ok(stream) = stream.try_clone() {
        let _ = SINK.set(Sink::Forward(Mutex::new(stream)));
    }
}

pub(crate) fn receive(data: &[u8]) {
    if let Some(Sink::Local(reporter)) = SINK.get()
        && data.len() <= 64 << 10
        && let Ok(event) = serde_json::from_slice(data)
    {
        reporter.report(event);
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cargo,
    Compiler,
    Probe,
    Native,
    Script,
}

#[derive(Serialize, Deserialize)]
struct Event {
    key: u64,
    name: String,
    package: Option<String>,
    kind: Kind,
    cause: Option<String>,
    inputs: Inputs,
}

impl Event {
    fn send(self) {
        match SINK.get() {
            Some(Sink::Local(reporter)) => reporter.report(self),
            Some(Sink::Forward(stream)) => {
                let mut message = vec![2];
                if serde_json::to_writer(&mut message, &self).is_ok()
                    && let Ok(mut stream) = stream.lock()
                {
                    let _ = wire::send(&mut *stream, &message);
                }
            }
            None => (),
        }
    }
}

fn line(text: &str, limit: usize) -> String {
    crate::why::bounded(text, limit).replace(
        |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'),
        " ",
    )
}

// Only a short fingerprint is needed to compare two descriptions. Neither
// argument text nor environment values go into the file or the message.
fn fingerprint(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(blake3::hash(bytes).as_bytes()[..8].try_into().unwrap())
}

fn key(kind: Kind, name: &str, env: &Env, variant: &[u8]) -> u64 {
    let mut hash = blake3::Hasher::new();
    hash.update(&[kind as u8]);
    command::field(&mut hash, name.as_bytes());
    command::field(&mut hash, variant);
    for var in [
        "CARGO_PKG_NAME",
        "CARGO_PKG_VERSION",
        "CARGO_BIN_NAME",
        "TARGET",
    ] {
        command::field(
            &mut hash,
            env.get(OsStr::new(var)).map_or(&[], |v| v.as_bytes()),
        );
    }
    fingerprint(hash.finalize().as_bytes())
}

pub(crate) fn unit(job: &Job, recipe: &Digest, cause: Option<&str>) {
    if !active() {
        return;
    }
    let req = &job.request;
    let kind = if job.scope == Scope::Build {
        Kind::Cargo
    } else if job.tool {
        Kind::Native
    } else if job.facts.compiles() {
        Kind::Compiler
    } else {
        Kind::Probe
    };
    let inputs = Inputs::new(
        recipe,
        &req.args,
        &req.cwd,
        req.program.as_bytes(),
        &req.env,
    );
    // Cargo asks several different questions under the same probe name.
    let probe = inputs.args.to_le_bytes();
    let flags = [job.facts.test_harness as u8, job.facts.emits_rlib as u8];
    let variant: &[u8] = match kind {
        Kind::Probe => &probe,
        Kind::Cargo => req.args.first().map_or(&[], |a| a.as_bytes()),
        _ => &flags,
    };
    let package = if job.name().starts_with("build_script_") {
        req.env
            .get(OsStr::new("CARGO_PKG_NAME"))
            .and_then(|v| v.to_str())
            .map(|name| line(name, 64))
    } else if kind == Kind::Probe && job.name() == "___" {
        Some("rustc target probe".into())
    } else if kind == Kind::Compiler && job.facts.test_harness {
        Some("test".into())
    } else if kind == Kind::Compiler && req.env.contains_key(OsStr::new("CARGO_BIN_NAME")) {
        Some("binary".into())
    } else {
        None
    };
    Event {
        key: key(kind, job.name(), &req.env, variant),
        name: line(job.name(), 96),
        package,
        kind,
        cause: cause.map(|s| line(s, 240)),
        inputs,
    }
    .send();
}

pub(crate) fn script(
    req: &ScriptRequest,
    recipe: &Digest,
    binary_digest: &Digest,
    cause: Option<&str>,
) {
    if !active() {
        return;
    }
    let name = script_label(req);
    Event {
        key: key(Kind::Script, &name, &req.env, &[]),
        name: line(&name, 96),
        package: None,
        kind: Kind::Script,
        cause: cause.map(|s| line(s, 240)),
        inputs: Inputs::new(recipe, &req.args, &req.cwd, binary_digest, &req.env),
    }
    .send();
}

impl Reporter {
    fn report(&self, mut event: Event) {
        event.inputs.shared = self.shared;
        event.inputs.cargo_json = self.cargo_json_for_build;
        let name = line(&event.name, 96);
        let package = event.package.take();
        let reason = if let Ok(mut history) = self.history.lock() {
            let history =
                history.get_or_insert_with(|| History::load(&self.path).unwrap_or_default());
            history.explain(event, self.testing)
        } else {
            event.cause
        };
        let mut message = format!("miss: {}", line(reason.as_deref().unwrap_or(UNKNOWN), 240));
        if let Some(package) = package {
            message.push_str(&format!(" ({})", line(&package, 64)));
        }
        if !self.quiet && std::env::var_os("JATO_LOG").is_none_or(|log| log != "debug") {
            let _ = writeln!(io::stderr(), "jato [{name}] {message}");
        }
        command::log(&name, message);
    }
}

// In the history a missing key means "same as the common environment".
// An explicit None means the variable was absent from this command.
type Variables = BTreeMap<String, Option<u64>>;

fn variable(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

fn changed_names<'a, T: Eq>(
    now: &'a BTreeMap<String, T>,
    before: &'a BTreeMap<String, T>,
) -> Vec<&'a str> {
    let mut names = now
        .keys()
        .chain(before.keys())
        .filter(|name| variable(name) && now.get(*name) != before.get(*name))
        .map(String::as_str)
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    names
}

#[derive(Serialize, Deserialize)]
struct Inputs {
    recipe: u64,
    args: u64,
    cwd: u64,
    program: u64,
    shared: bool,
    cargo_json: bool,
    #[serde(default)]
    searched_path: bool,
    vars: Option<Variables>,
}

impl Inputs {
    fn new(recipe: &Digest, args: &[OsString], cwd: &Path, program: &[u8], env: &Env) -> Self {
        let mut hash = blake3::Hasher::new();
        for arg in args {
            command::field(&mut hash, arg.as_bytes());
        }
        let vars = (env.len() <= 512).then(|| {
            env.iter()
                .filter(|(key, value)| crate::managed::environment::keyed(env, key, value))
                .filter_map(|(key, value)| {
                    let key = key.to_str().filter(|k| variable(k))?;
                    Some((key.to_owned(), Some(fingerprint(value.as_bytes()))))
                })
                .collect()
        });
        Self {
            recipe: fingerprint(recipe),
            args: fingerprint(hash.finalize().as_bytes()),
            cwd: fingerprint(cwd.as_os_str().as_bytes()),
            program: fingerprint(program),
            shared: false,
            cargo_json: false,
            searched_path: crate::managed::environment::searches(env),
            vars,
        }
    }

    fn difference(&self, old: &Self, kind: Kind, testing: bool) -> Option<String> {
        if self.recipe == old.recipe {
            return None;
        }
        if self.shared != old.shared {
            let mut reason = String::from("build paths changed");
            if self.cargo_json || old.cargo_json {
                reason.push_str(" — use --export-executables DIR for executable paths");
            }
            return Some(reason);
        }
        if self.program != old.program {
            return Some(
                if kind == Kind::Script {
                    "build script binary changed"
                } else {
                    "program path changed"
                }
                .into(),
            );
        }
        if self.cwd != old.cwd {
            return Some("working directory changed".into());
        }
        if let (Some(vars), Some(before)) = (&self.vars, &old.vars) {
            let mut names = changed_names(vars, before);
            if self.searched_path {
                // A literal PATH in older history is not evidence of a
                // different tool. An observed lookup has its own reason.
                names.retain(|name| *name != "PATH");
            }
            if names.contains(&"NUM_JOBS") {
                return Some("NUM_JOBS changed — match the Cargo jobs setting (-j)".into());
            }
            if testing
                && kind == Kind::Compiler
                && let Some(name) = names.iter().find(|name| {
                    !name.starts_with("CARGO_")
                        && name
                            .split('_')
                            .any(|word| word == "TEST" || word == "TESTS")
                })
            {
                return Some(format!(
                    "{name} changed — if test-only, use --test-env {name}=VALUE"
                ));
            }
            if let Some(first) = names.first() {
                let mut reason = format!("environment changed ({first}");
                if let Some(second) = names.get(1) {
                    reason.push_str(&format!(", {second}"));
                }
                if names.len() > 2 {
                    reason.push_str(&format!(", +{} more", names.len() - 2));
                }
                reason.push(')');
                return Some(reason);
            }
        }
        (self.args != old.args).then(|| "arguments changed".into())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct History {
    // Earlier snapshots included every shell variable. A name omitted
    // by the new policy is not evidence that the user's shell changed.
    #[serde(rename = "build_environment")]
    common: Variables,
    units: BTreeMap<u64, Inputs>,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    dirty: bool,
}

// A conservative allowance for JSON numbers, keys and punctuation.
fn size(inputs: &Inputs) -> usize {
    256 + inputs
        .vars
        .iter()
        .flat_map(|v| v.keys())
        .map(|name| name.len() + 26)
        .sum::<usize>()
}

fn read_history<T: serde::de::DeserializeOwned>(path: &Path, limit: usize) -> Option<T> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > limit as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > limit {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn write_history(path: &Path, data: &impl Serialize, limit: usize) -> Option<()> {
    let bytes = serde_json::to_vec(data).ok()?;
    if bytes.len() > limit {
        return None;
    }
    let mut file = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
    file.write_all(&bytes).ok()?;
    file.persist(path).ok()?;
    Some(())
}

impl History {
    fn load(path: &Path) -> Option<Self> {
        let mut history: Self = read_history(path, MAX_BYTES)?;
        if history.units.len() > MAX_UNITS || history.common.len() > 512 {
            return None;
        }
        history.bytes = history.units.values().map(size).sum();
        Some(history)
    }

    fn explain(&mut self, event: Event, testing: bool) -> Option<String> {
        let mut inputs = event.inputs;
        // Source edits change the observation, not the recipe. An edit
        // should not rewrite a checkout's entire diagnostics file.
        if self
            .units
            .get(&event.key)
            .is_some_and(|old| old.recipe == inputs.recipe)
        {
            return event.cause;
        }
        self.dirty = true;
        if let Some(vars) = &mut inputs.vars {
            if self.units.is_empty() {
                self.common.clone_from(vars);
            }
            for (name, value) in &self.common {
                if vars.get(name) == Some(value) {
                    vars.remove(name);
                } else if !vars.contains_key(name) {
                    vars.insert(name.clone(), None);
                }
            }
        }
        let old = self.units.remove(&event.key);
        let reason = event
            .cause
            .or_else(|| inputs.difference(old.as_ref()?, event.kind, testing));
        if let Some(old) = &old {
            self.bytes -= size(old);
        }
        let cost = size(&inputs);
        while self.units.len() >= MAX_UNITS || self.bytes + cost > MAX_BYTES - (64 << 10) {
            let Some((_, removed)) = self.units.pop_first() else {
                return reason;
            };
            self.bytes -= size(&removed);
        }
        self.bytes += cost;
        self.units.insert(event.key, inputs);
        reason
    }

    fn save(&self, path: &Path) -> Option<()> {
        if !self.dirty {
            return Some(());
        }
        write_history(path, self, MAX_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_from_before_shell_filtering_cannot_explain_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        std::fs::write(&path, br#"{"common":{"BROWSER":42},"units":{}}"#).unwrap();
        assert!(History::load(&path).is_none());
    }

    #[test]
    fn only_a_hit_with_changed_ignored_variables_warns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env-v1");
        let first = shell_values(
            &[
                ("INVOCATION_ID".into(), "private-one".into()),
                ("REMOVED_DIAGNOSTIC_INPUT".into(), "gone".into()),
            ]
            .into(),
        );
        let next = shell_values(
            &[
                ("INVOCATION_ID".into(), "private-two".into()),
                ("ADDED_DIAGNOSTIC_INPUT".into(), "new".into()),
                ("private\nname".into(), "invalid".into()),
            ]
            .into(),
        );
        let earlier = ShellValues::new();
        write_history(&path, &earlier, MAX_SHELL_BYTES).unwrap();
        assert!(shell_change(&path, &first, false, true).is_none());
        let original = File::open(&path).unwrap();
        assert!(shell_change(&path, &first, false, true).is_none());
        assert_eq!(
            original.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );
        let warning = shell_change(&path, &next, false, true).unwrap();
        assert!(
            warning.contains("cache hit")
                && warning.contains(
                    "JATO_KEY_ENV=INVOCATION_ID,ADDED_DIAGNOSTIC_INPUT,REMOVED_DIAGNOSTIC_INPUT"
                ),
            "{warning}"
        );
        assert!(!warning.contains("private"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("private"));
        assert!(shell_change(&path, &first, false, false).is_none());
        assert!(shell_change(&path, &first, false, true).is_none());
        assert!(shell_change(&path, &next, true, true).is_none());
        assert!(shell_change(&path, &next, false, true).is_none());
    }

    #[test]
    fn many_changes_still_fit_one_line_and_include_launch_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env-v1");
        let shell = |value: &str| {
            let mut env: Env = (0..600)
                .map(|i| (format!("A_{i}").into(), value.into()))
                .collect();
            env.extend(PRIORITY.map(|name| (OsString::from(name), OsString::from(value))));
            shell_values(&env)
        };
        assert!(shell_change(&path, &shell("private-old"), false, false).is_none());
        let warning = shell_change(&path, &shell("private-new"), false, true).unwrap();
        assert_eq!(warning.lines().count(), 1);
        assert!(warning.len() < 400 && warning.contains("more"), "{warning}");
        assert!(warning.contains(&PRIORITY.join(",")), "{warning}");
        assert!(!warning.contains("private"));
    }

    fn event(recipe: u8, env: &[(&str, &str)]) -> Event {
        let mut environment: Env = env.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        environment.insert("JATO_KEY_ENV".into(), "TOKEN,TEST_TOKEN,NUM_JOBS".into());
        Event {
            key: 1,
            name: "library".into(),
            kind: Kind::Compiler,
            package: None,
            cause: None,
            inputs: Inputs::new(
                &[recipe; 32],
                &["--cfg=private-argument".into()],
                Path::new("/private-workspace"),
                b"/private-compiler",
                &environment,
            ),
        }
    }

    #[test]
    fn upgrading_to_observed_searches_does_not_blame_path_for_another_change() {
        let mut history = History::default();
        let old = event(1, &[("PATH", "/old"), ("RESULT", "one")]);
        history.explain(old, false);
        let mut new = event(2, &[("RESULT", "two")]);
        new.inputs.searched_path = true;
        assert_eq!(
            history.explain(new, false).unwrap(),
            "environment changed (RESULT)"
        );
    }

    #[test]
    fn hints_require_a_relevant_change_and_yield_to_a_known_cause() {
        let mut history = History::default();
        let first = || event(1, &[("TEST_TOKEN", "private-first")]);
        let next = || event(2, &[("TEST_TOKEN", "private-second")]);
        assert!(history.explain(first(), true).is_none());
        assert!(history.explain(first(), true).is_none());
        let hint = history.explain(next(), true).unwrap();
        assert!(hint.contains("--test-env TEST_TOKEN=VALUE"), "{hint}");
        assert!(!hint.contains("private"));
        assert_eq!(
            history.explain(first(), false).unwrap(),
            "environment changed (TEST_TOKEN)"
        );
        let mut edit = next();
        edit.cause = Some("src/lib.rs changed".into());
        assert_eq!(history.explain(edit, true).unwrap(), "src/lib.rs changed");
        let script = |recipe, jobs| Event {
            key: 2,
            kind: Kind::Script,
            ..event(recipe, &[("NUM_JOBS", jobs)])
        };
        assert!(history.explain(script(3, "1"), false).is_none());
        let hint = history.explain(script(4, "2"), false).unwrap();
        assert!(hint.contains("NUM_JOBS") && hint.contains("-j"), "{hint}");
    }

    #[test]
    fn export_hint_requires_public_cargo_json_and_a_change_of_view() {
        let mut previous = event(1, &[]).inputs;
        let mut now = event(2, &[]).inputs;
        now.cargo_json = true;
        assert!(now.difference(&previous, Kind::Compiler, false).is_none());
        previous.shared = true;
        let difference = |now: &Inputs| now.difference(&previous, Kind::Compiler, false).unwrap();
        assert!(difference(&now).contains("--export-executables"));
        now.cargo_json = false;
        assert_eq!(difference(&now), "build paths changed");
    }

    #[test]
    fn history_preserves_absences_and_never_writes_command_text_or_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history");
        let mut history = History::default();
        let first = || event(1, &[("TOKEN", "private-value"), ("bad\nname", "value")]);
        assert!(!serde_json::to_string(&first()).unwrap().contains("private"));
        history.explain(first(), false);
        history.explain(event(2, &[]), false);
        history.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("private") && !text.contains("bad"), "{text}");
        let mut loaded = History::load(&path).unwrap();
        assert_eq!(
            loaded.explain(first(), false).unwrap(),
            "environment changed (TOKEN)"
        );
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(History::load(&link).is_none());
        File::create(&path)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        assert!(History::load(&path).is_none());
        assert_eq!(line("a\r\nb\x1bc", 5), "a  b ");
    }
}
