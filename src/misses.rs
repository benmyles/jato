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
use std::sync::{Mutex, OnceLock};

const MAX_UNITS: usize = 4096;
const MAX_BYTES: usize = 8 << 20;
const UNKNOWN: &str = "no matching record (cold or unknown)";

static SINK: OnceLock<Sink> = OnceLock::new();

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

#[derive(Serialize, Deserialize)]
struct Inputs {
    recipe: u64,
    args: u64,
    cwd: u64,
    program: u64,
    shared: bool,
    cargo_json: bool,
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
            let mut names = vars
                .keys()
                .chain(before.keys())
                .filter(|name| variable(name) && vars.get(*name) != before.get(*name))
                .collect::<Vec<_>>();
            names.sort_unstable();
            names.dedup();
            if names.iter().any(|name| name.as_str() == "NUM_JOBS") {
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
                    "{name} changed — if test-only, set it in the test runner"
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

impl History {
    fn load(path: &Path) -> Option<Self> {
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > MAX_BYTES as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let mut history: Self = serde_json::from_slice(&bytes).ok()?;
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
        let bytes = serde_json::to_vec(self).ok()?;
        if bytes.len() > MAX_BYTES {
            return None;
        }
        let mut file = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
        file.write_all(&bytes).ok()?;
        file.persist(path).ok()?;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(recipe: u8, env: &[(&str, &str)]) -> Event {
        let environment = env.iter().map(|&(k, v)| (k.into(), v.into())).collect();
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
    fn hints_require_a_relevant_change_and_yield_to_a_known_cause() {
        let mut history = History::default();
        let first = || event(1, &[("TEST_TOKEN", "private-first")]);
        let next = || event(2, &[("TEST_TOKEN", "private-second")]);
        assert!(history.explain(first(), true).is_none());
        assert!(history.explain(first(), true).is_none());
        let hint = history.explain(next(), true).unwrap();
        assert!(
            hint.contains("TEST_TOKEN") && hint.contains("test runner"),
            "{hint}"
        );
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
