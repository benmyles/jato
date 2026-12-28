//! Cargo must keep invoking its own leased copy of Jato throughout a build.
//! The name of that private copy need not change compiler inputs on every
//! install. Apply all managed launch changes on both sides of exec.
use super::{Job, Reader, Store, UNSET, Writer};
use crate::{admission::Prefix, command, install_lock, manifest::Env, scan::Digest, test_history};
use anyhow::Result;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const WRAPPER: u8 = 16;
const RUNNER: u8 = 32;
const SCRIPTS_OFF: u8 = 64;
const STAND_INS: u8 = 128;
const WRAPPER_KEY: &str = "RUSTC_WRAPPER";
const SCRIPTS: &str = "JATO_CACHE_SCRIPTS";
const OBSERVED: &str = "JATO_OBSERVED";

struct Previous {
    path: PathBuf,
    _lease: File,
    stand_ins: Option<PathBuf>,
    scripts_off: bool,
    runner: bool,
}

pub(super) struct Launch {
    flags: u8,
    previous: Option<&'static Previous>,
    direct: bool,
    changes: crate::managed::launch::Changes,
}

fn runner(path: &Path) -> OsString {
    let mut value = path.as_os_str().to_owned();
    value.push(" __dev_test");
    value
}

impl Launch {
    pub(super) fn for_job(
        job: &mut Job,
        store: &Store,
        unset: u8,
        changes: crate::managed::launch::Changes,
        nested: bool,
    ) -> Self {
        let mut launch = Self {
            flags: unset,
            previous: None,
            direct: false,
            changes,
        };
        if !crate::managed::active() || !(job.selected_by_caller || job.tool || nested) {
            return launch;
        }
        // A live script supervisor was exec'd through the leased image.
        // The Cargo supervisor holds that lease for the entire run.
        let Ok(current) = install_lock::executable() else {
            return launch;
        };
        let env = &mut job.request.env;
        if job.tool
            && !command::declares_env_name(env, crate::tools::DIRECTORY.as_bytes())
            && env.remove(OsStr::new(crate::tools::DIRECTORY)).is_some()
        {
            launch.flags |= STAND_INS;
        }
        if env
            .get(OsStr::new(WRAPPER_KEY))
            .is_none_or(|v| v != current.as_os_str())
            || command::declares_env_name(env, WRAPPER_KEY.as_bytes())
        {
            return launch;
        }
        if nested {
            let tools = OsStr::new(crate::tools::DIRECTORY);
            if command::declares_env_name(env, tools.as_bytes()) {
                return launch;
            }
            let directory = env.remove(tools).map(PathBuf::from);
            if directory.is_some() {
                launch.flags |= STAND_INS;
            }
            env.remove(OsStr::new(WRAPPER_KEY));
            launch.flags |= WRAPPER;
            static EARLIER: OnceLock<Option<Previous>> = OnceLock::new();
            if let Some(previous) =
                EARLIER.get_or_init(|| choose_nested(job, store, &current, directory.as_deref()))
            {
                launch.previous = Some(previous);
                job.request
                    .env
                    .insert(WRAPPER_KEY.into(), previous.path.as_os_str().to_owned());
                if let Some(dir) = &previous.stand_ins {
                    job.request
                        .env
                        .insert(tools.to_owned(), dir.as_os_str().to_owned());
                }
            }
            return launch;
        }
        let name = test_history::runner_name();
        let ours = env
            .get(OsStr::new(&name))
            .is_some_and(|v| test_history::owns_runner(&current, v))
            && !command::declares_env_name(env, name.as_bytes());
        // A fresh checkout uses no installation-dependent compiler variables.
        // Variables set by a project or explicitly requested remain inputs.
        env.remove(OsStr::new(WRAPPER_KEY));
        launch.flags |= WRAPPER;
        if ours {
            env.remove(OsStr::new(&name));
            launch.flags |= RUNNER;
        }
        launch.direct = !job.tool;
        launch
    }

    pub(super) fn recipe(&mut self, job: &mut Job, store: &Store) -> Digest {
        if !self.direct {
            return job.compiler_recipe(store, None);
        }
        let Some(prefix) = job.exact_prefix(command::umask()) else {
            return job.compiler_recipe(store, None);
        };
        static CHOICES: OnceLock<Choices> = OnceLock::new();
        let choices = CHOICES.get_or_init(|| Choices {
            current: known(&mut job.request.env, store, &prefix, false),
            probe: (prefix.clone(), job.request.env.clone()),
            older: OnceLock::new(),
        });
        if let Some(previous) = choices.select(&mut job.request.env, store, &prefix) {
            self.previous = Some(previous);
            self.flags |= apply_launch(
                &mut job.request.env,
                &previous.path,
                previous.scripts_off,
                previous.runner,
            );
            if previous.scripts_off {
                job.earlier_live = earlier(&mut job.request.env, &prefix);
            }
        }
        job.compiler_recipe(store, Some(prefix))
    }

    pub(super) fn prefix(self, kind: u8) -> Writer {
        if self.flags == 0 && self.changes.empty() {
            return Writer(vec![kind]);
        }
        let mut w = Writer(vec![UNSET, self.flags, kind]);
        self.changes.send(&mut w);
        if self.flags & WRAPPER != 0 {
            w.optional(self.previous.map(|p| p.path.as_os_str().as_bytes()));
            if self.flags & STAND_INS != 0 && self.previous.is_some() {
                w.optional(
                    self.previous
                        .and_then(|p| p.stand_ins.as_deref())
                        .map(|p| p.as_os_str().as_bytes()),
                );
            }
            if self.flags & RUNNER != 0 {
                w.0.push(self.previous.is_some_and(|p| p.runner).into());
            }
        }
        w
    }
}

// Only the observer itself may account for the missing variable. On the
// old live path every recorded compiler started with this exact value.
fn earlier(env: &mut Env, prefix: &Prefix) -> Option<Digest> {
    let key = OsStr::new(OBSERVED);
    if env.get(key).is_none_or(|v| v != "1")
        || std::env::var_os(key).is_some()
        || command::declares_env_name(env, OBSERVED.as_bytes())
    {
        return None;
    }
    let (key, value) = env.remove_entry(key)?;
    let old = prefix.clone().literal(env);
    env.insert(key, value);
    Some(old)
}

/// Explain the one-time relink only when the index actually contains
/// the compiler request with the previous link arguments. This probe
/// never supplies the script or authorizes a compiler hit.
pub(super) fn previously_uninstrumented(job: &mut Job, store: &Store) -> bool {
    let Some(input) = job.request.args.pop() else {
        return false;
    };
    let seen = job.exact_prefix(command::umask()).is_some_and(|prefix| {
        present(store, prefix.clone().literal(&job.request.env))
            || job.earlier_live.is_some()
                && earlier(&mut job.request.env, &prefix).is_some_and(|key| present(store, key))
    });
    job.request.args.push(input);
    seen
}

// Before nested rustc had a stable environment, it inherited both
// private names. PATH has already been stripped by the wrapper. Keep
// the old *literal* launch for a matching installation and tool set.
// Cargo and the script continue to invoke the current Jato.
fn choose_nested(
    job: &mut Job,
    store: &Store,
    current: &Path,
    directory: Option<&Path>,
) -> Option<Previous> {
    let known = |job: &Job| {
        let present = |key| store.candidates(&key).is_ok_and(|c| !c.is_empty());
        present(job.recipe())
            || job
                .previous_env_recipes()
                .into_iter()
                .flatten()
                .any(present)
    };
    if known(job) {
        return None;
    }
    let mut stand_ins = None;
    let found = install_lock::previous_for_script(|path| {
        if let Some(directory) = directory {
            let Some(prior) = crate::tools::earlier_directory(directory, current, path) else {
                return false;
            };
            job.request
                .env
                .insert(crate::tools::DIRECTORY.into(), prior.as_os_str().to_owned());
            stand_ins = Some(prior);
        }
        job.request
            .env
            .insert(WRAPPER_KEY.into(), path.as_os_str().to_owned());
        known(job)
    });
    job.request.env.remove(OsStr::new(WRAPPER_KEY));
    job.request.env.remove(OsStr::new(crate::tools::DIRECTORY));
    let (path, _lease) = found?;
    Some(Previous {
        path,
        _lease,
        stand_ins,
        runner: false,
        scripts_off: false,
    })
}

fn present(store: &Store, key: Digest) -> bool {
    store.candidates(&key).is_ok_and(|v| !v.is_empty())
}

fn supply_runner(env: &Env) -> bool {
    let name = test_history::runner_name();
    !env.contains_key(OsStr::new(&name)) && !command::declares_env_name(env, name.as_bytes())
}

fn eligible(env: &Env, scripts_off: bool, with_runner: bool, can_supply: bool) -> bool {
    (!with_runner || can_supply)
        && (!scripts_off
            || (env.get(OsStr::new(SCRIPTS)).is_none_or(|v| v == "0")
                && !command::declares_env_name(env, SCRIPTS.as_bytes())))
}

fn apply_launch(env: &mut Env, path: &Path, scripts_off: bool, with_runner: bool) -> u8 {
    env.insert(WRAPPER_KEY.into(), path.as_os_str().to_owned());
    let mut flags = 0;
    if with_runner {
        env.insert(test_history::runner_name().into(), runner(path));
        flags |= RUNNER;
    }
    if scripts_off && !env.contains_key(OsStr::new(SCRIPTS)) {
        env.insert(SCRIPTS.into(), "0".into());
        flags |= SCRIPTS_OFF;
    }
    flags
}

// Vary only the environment suffix. The program, flags, mask and roots
// are identical for these index probes. The actual lookup independently
// verifies the executable and every input under the chosen launch.
fn known(env: &mut Env, store: &Store, prefix: &Prefix, scripts_off: bool) -> bool {
    present(store, prefix.clone().project(env))
        || prefix
            .clone()
            .earlier_units(env)
            .into_iter()
            .flatten()
            .any(|k| present(store, k))
        || scripts_off && earlier(env, prefix).is_some_and(|k| present(store, k))
}

// Keep the first probe's environment in this supervisor only. If the
// current cache is warm, no earlier images need to be opened at all.
struct Choices {
    current: bool,
    probe: (Prefix, Env),
    older: OnceLock<Vec<Previous>>,
}

impl Choices {
    fn find(&self, store: &Store) -> Vec<Previous> {
        let (prefix, original) = &self.probe;
        let env = &mut original.clone();
        let mut older = Vec::new();
        let can_supply = supply_runner(env);
        let images = install_lock::compiler_images();
        for scripts_off in [true, false] {
            for path in &images {
                for with_runner in [false, true] {
                    if eligible(env, scripts_off, with_runner, can_supply)
                        && has_launch(env, store, prefix, path, scripts_off, with_runner)
                        && let Some(lease) = install_lock::hold_previous(path)
                    {
                        older.push(Previous {
                            path: path.clone(),
                            _lease: lease,
                            stand_ins: None,
                            scripts_off,
                            runner: with_runner,
                        });
                        if older.len() == 8 {
                            return older;
                        }
                    }
                }
            }
        }
        older
    }

    // A partially warmed installation can have a current probe but no
    // current dependency results. Prefer current records where they exist.
    // With only one known launch, keep the original fast path on edits.
    fn select(&self, env: &mut Env, store: &Store, prefix: &Prefix) -> Option<&Previous> {
        if self.current && known(env, store, prefix, false) {
            return None;
        }
        let older = self.older.get_or_init(|| self.find(store));
        if older.is_empty() {
            return None;
        }
        let can_supply = supply_runner(env);
        let mut preferred = None;
        for old in older {
            if !eligible(env, old.scripts_off, old.runner, can_supply) {
                continue;
            }
            if !self.current && preferred.is_none() {
                preferred = Some(old);
            }
            if (!self.current && older.len() == 1)
                || has_launch(env, store, prefix, &old.path, old.scripts_off, old.runner)
            {
                return Some(old);
            }
        }
        preferred
    }
}

// Only the supervisor's own variables were removed. Put them back for
// the index probe, then undo exactly those insertions before selecting
// the environment that goes to both the real lookup and the wrapper.
fn has_launch(
    env: &mut Env,
    store: &Store,
    prefix: &Prefix,
    path: &Path,
    scripts_off: bool,
    with_runner: bool,
) -> bool {
    let flags = apply_launch(env, path, scripts_off, with_runner);
    let found = known(env, store, prefix, scripts_off);
    env.remove(OsStr::new(WRAPPER_KEY));
    if flags & RUNNER != 0 {
        env.remove(OsStr::new(&test_history::runner_name()));
    }
    if flags & SCRIPTS_OFF != 0 {
        env.remove(OsStr::new(SCRIPTS));
    }
    found
}

pub(super) fn apply(r: &mut Reader<'_>, flags: u8) -> Result<()> {
    // SAFETY: the managed wrapper hasn't started any threads.
    unsafe { crate::managed::launch::Changes::read(r)?.apply_to_wrapper() };
    if flags & STAND_INS != 0 {
        // SAFETY: PATH already excludes the stand-ins and the wrapper
        // hasn't started any threads.
        unsafe { std::env::remove_var(crate::tools::DIRECTORY) };
    }
    if flags & WRAPPER != 0 {
        let previous = r
            .optional()?
            .map(|v| PathBuf::from(OsString::from_vec(v.to_vec())));
        let stand_ins = if previous.is_some() && flags & STAND_INS != 0 {
            r.optional()?
        } else {
            None
        };
        let with_runner = flags & RUNNER != 0 && r.byte()? != 0;
        // SAFETY: the wrapper has not started any threads. The same verified
        // supervisor that supplies argv selected these compiler settings.
        unsafe {
            if let Some(path) = &previous {
                std::env::set_var(WRAPPER_KEY, path);
                if let Some(dir) = stand_ins {
                    std::env::set_var(crate::tools::DIRECTORY, OsStr::from_bytes(dir));
                }
            } else {
                std::env::remove_var(WRAPPER_KEY);
            }
            if flags & RUNNER != 0 {
                if let Some(path) = previous.as_ref().filter(|_| with_runner) {
                    std::env::set_var(test_history::runner_name(), runner(path));
                } else {
                    std::env::remove_var(test_history::runner_name());
                }
            }
            if flags & SCRIPTS_OFF != 0 {
                std::env::set_var(SCRIPTS, "0");
            }
        }
    }
    Ok(())
}
