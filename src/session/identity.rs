//! Cargo must keep invoking its own leased copy of Jato throughout a build.
//! The name of that private copy need not change compiler inputs on every
//! install. Apply all managed launch changes on both sides of exec.
use super::{Job, Reader, Store, UNSET, Writer};
use crate::{command, install_lock, test_history};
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
        if job.tool {
            return launch;
        }
        static CHOSEN: OnceLock<Option<Previous>> = OnceLock::new();
        let can_supply = !env.contains_key(OsStr::new(&name))
            && !command::declares_env_name(env, name.as_bytes());
        let Some(previous) = CHOSEN.get_or_init(|| choose(job, store, can_supply)) else {
            return launch;
        };
        launch.previous = Some(previous);
        let env = &mut job.request.env;
        env.insert(WRAPPER_KEY.into(), previous.path.as_os_str().to_owned());
        if can_supply && previous.runner {
            env.insert(name.into(), runner(&previous.path));
            launch.flags |= RUNNER;
        }
        if previous.scripts_off
            && !env.contains_key(OsStr::new(SCRIPTS))
            && !command::declares_env_name(env, SCRIPTS.as_bytes())
        {
            env.insert(SCRIPTS.into(), "0".into());
            launch.flags |= SCRIPTS_OFF;
        }
        if previous.scripts_off {
            job.earlier_live = earlier(job);
        }
        launch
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
fn earlier(job: &mut Job) -> Option<crate::scan::Digest> {
    let key = OsStr::new(OBSERVED);
    if job.request.env.get(key).is_none_or(|v| v != "1")
        || std::env::var_os(key).is_some()
        || command::declares_env_name(&job.request.env, OBSERVED.as_bytes())
    {
        return None;
    }
    let (key, value) = job.request.env.remove_entry(key)?;
    let old = job.literal_recipe();
    job.request.env.insert(key, value);
    old
}

/// Explain the one-time relink only when the index actually contains
/// the compiler request with the previous link arguments. This probe
/// never supplies the script or authorizes a compiler hit.
pub(super) fn previously_uninstrumented(job: &mut Job, store: &Store) -> bool {
    let Some(input) = job.request.args.pop() else {
        return false;
    };
    let known = |key| store.candidates(&key).is_ok_and(|v| !v.is_empty());
    let seen = job.literal_recipe().is_some_and(known)
        || job.earlier_live.is_some() && earlier(job).is_some_and(known);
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

// Select one literal launch environment for the build. The first compiler
// request supplies a cheap index probe, never evidence for an actual hit.
// Only existing, leased names for this same public installation qualify.
// No helper is launched by discovering another executable on disk.
fn choose(job: &mut Job, store: &Store, can_supply: bool) -> Option<Previous> {
    let present = |key| store.candidates(&key).is_ok_and(|v| !v.is_empty());
    if present(job.recipe())
        || job
            .previous_env_recipes()
            .into_iter()
            .flatten()
            .any(present)
    {
        return None;
    }
    let original = job.request.env.clone();
    let images = install_lock::previous_images();
    let mut selected = None;
    'choices: for scripts_off in [true, false] {
        if scripts_off
            && (original
                .get(OsStr::new(SCRIPTS))
                .is_some_and(|value| value != "0")
                || command::declares_env_name(&original, SCRIPTS.as_bytes()))
        {
            continue;
        }
        for path in &images {
            // Test capture belongs to the test runner. Earlier compilers
            // could see its name. Prefer the environment that also works
            // for live tests and builds, regardless of today's selection.
            for use_runner in [false, true] {
                if use_runner && !can_supply {
                    continue;
                }
                job.request.env.clone_from(&original);
                job.request
                    .env
                    .insert(WRAPPER_KEY.into(), path.as_os_str().to_owned());
                if use_runner {
                    job.request
                        .env
                        .insert(test_history::runner_name().into(), runner(path));
                }
                if scripts_off {
                    job.request.env.insert(SCRIPTS.into(), "0".into());
                }
                if (present(job.recipe())
                    || job
                        .previous_env_recipes()
                        .into_iter()
                        .flatten()
                        .any(present)
                    || scripts_off && earlier(job).is_some_and(present))
                    && let Some(lease) = install_lock::hold_previous(path)
                {
                    selected = Some(Previous {
                        path: path.clone(),
                        stand_ins: None,
                        _lease: lease,
                        scripts_off,
                        runner: use_runner,
                    });
                    break 'choices;
                }
            }
        }
    }
    job.request.env = original;
    selected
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
