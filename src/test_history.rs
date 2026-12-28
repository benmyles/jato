//! Incremental test selection for development. Cargo is the only process
//! that decides which executables to launch. A compiler hit says nothing
//! about whether this invocation of the resulting program ever passed.
use crate::cas::Store;
use crate::command::{self, field, log};
use crate::manifest::{Env, Here, Input, Manifest, State, path_dirs};
use crate::observe::{self, Kind, Report, Stamp};
use crate::roots::Roots;
use crate::scan::Digest;
use anyhow::{Context, Result, ensure};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

/// Only the local development runner consults this history.
pub(crate) const PRODUCER: &str = "test run";
const PASS: &[u8] = b"jato successful development test v1";

// Check the caller before Cargo applies [env], and the runner afterwards.
// Either can require a live run, even if the other sets a different value.
fn disabled() -> bool {
    env::var_os("JATO_CACHE_TESTS").is_some_and(|v| v == "0")
}

pub(crate) fn runner_name() -> String {
    let target = env!("JATO_BUILD_TARGET")
        .replace(['-', '.'], "_")
        .to_ascii_uppercase();
    format!("CARGO_TARGET_{target}_RUNNER")
}

/// Leave Cargo's runners, cross-target settings and custom configurations
/// alone. A target runner receives precisely the test binary and arguments
/// Cargo would have executed, including filters after the separator.
pub(crate) fn offer(cmd: &mut Command, args: &[OsString], program: &Path) {
    if !cfg!(target_os = "linux")
        || disabled()
        || !observe::available()
        || args.iter().any(|arg| {
            matches!(
                arg.as_bytes().split(|b| *b == b'=').next(),
                Some(
                    b"--list"
                        | b"--nocapture"
                        | b"--no-capture"
                        | b"--show-output"
                        | b"--help"
                        | b"-h"
                        | b"--target"
                        | b"--config"
                        | b"--doc"
                )
            )
        })
        || env::vars_os().any(|(k, _)| {
            let name = k.as_bytes();
            matches!(
                name,
                b"CARGO_BUILD_TARGET" | b"RUSTDOC" | b"CARGO_BUILD_RUSTDOC"
            ) || (name.starts_with(b"CARGO_TARGET_") && name.ends_with(b"_RUNNER"))
        })
    {
        return;
    }
    let Ok(cwd) = env::current_dir() else { return };
    for dir in crate::cargo_config_dirs(&cwd) {
        match crate::read_cargo_config(&dir) {
            Ok(None) => (),
            Ok(Some((_, text))) => {
                let Ok(table) = text.parse::<toml::Table>() else {
                    return;
                };
                if table.contains_key("include")
                    || table
                        .get("build")
                        .is_some_and(|t| t.get("target").is_some() || t.get("rustdoc").is_some())
                    || table
                        .get("target")
                        .and_then(|v| v.as_table())
                        .is_some_and(|targets| targets.values().any(|s| s.get("runner").is_some()))
                {
                    return;
                }
            }
            Err(_) => return,
        }
    }
    // Cargo splits a runner in the environment on whitespace.
    let Some(program) = program
        .to_str()
        .filter(|p| !p.contains(char::is_whitespace))
    else {
        return;
    };
    cmd.env(runner_name(), format!("{program} __dev_test"));
}

struct Invocation {
    key: Digest,
    environment: Env,
    cwd: PathBuf,
    executable: PathBuf,
    stamp: Stamp,
    #[cfg(target_os = "linux")]
    supervisor: Option<std::os::unix::net::UnixStream>,
}

impl Invocation {
    fn new(store: &mut Store, program: &OsStr, args: &[OsString], runner: &str) -> Result<Self> {
        let cwd = env::current_dir()?;
        let executable = cwd.join(program);
        let meta = fs::metadata(&executable)?;
        ensure!(
            meta.is_file() && crate::manifest::executable(&executable),
            "test program unavailable"
        );
        let stamp = Stamp::of(&meta);
        let bytes = store.digest_known(&executable, stamp)?;
        let environment: Env = env::vars_os()
            .filter(|(k, _)| k != "JATO_SESSION" && k != runner)
            .collect();
        #[cfg(target_os = "linux")]
        let supervisor = crate::session::test_environment(&environment).ok();
        let mut h = command::observed_hasher("jato dev test selection v1");
        field(&mut h, command::DEV_EPOCH);
        h.update(&bytes);
        h.update(&meta.mode().to_le_bytes());
        h.update(&command::umask().to_le_bytes());
        field(&mut h, cwd.as_os_str().as_bytes());
        field(&mut h, program.as_bytes());
        h.update(&(args.len() as u64).to_le_bytes());
        for arg in args {
            field(&mut h, arg.as_bytes());
        }
        for (name, value) in crate::managed::environment::inputs(&environment) {
            field(&mut h, name.as_bytes());
            field(&mut h, value.as_bytes());
        }
        Ok(Self {
            key: *h.finalize().as_bytes(),
            environment,
            cwd,
            executable,
            stamp,
            #[cfg(target_os = "linux")]
            supervisor,
        })
    }

    fn unchanged(&self) -> bool {
        fs::metadata(&self.executable).is_ok_and(|m| Stamp::of(&m) == self.stamp)
    }

    fn passed(&self, store: &mut Store) -> Result<bool> {
        let path = path_dirs(&self.cwd, &self.environment);
        let roots = Roots::default();
        let mut here = Here::new(&roots, &self.environment, &path, None, false);
        store.read(|store| {
            for candidate in store.candidates(&self.key)? {
                let Some(record) = store.record(&candidate) else {
                    continue;
                };
                let Ok(Some(pass)) = Manifest::decode_candidate(&record, &self.key, &candidate.key)
                else {
                    continue;
                };
                if pass.outputs.is_empty()
                    && pass.detail == *blake3::hash(PASS).as_bytes()
                    && store
                        .detail(&candidate)
                        .is_some_and(|(bytes, _)| bytes == PASS)
                    && pass.holds(&mut here, store).is_ok()
                    && self.unchanged()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    fn remember(&self, store: &mut Store, report: Report, elapsed: u64) -> Result<()> {
        if let Some(reason) = report.incomplete {
            anyhow::bail!(reason);
        }
        ensure!(
            !report.network && report.sockets.is_empty() && !report.survivors,
            "external service or surviving process"
        );
        ensure!(self.unchanged(), "test executable changed");
        // An exclusively created name that is gone at exit has only one
        // external condition, its initial absence. Keep that condition.
        // Files the test made below it after creation are internal to the
        // run. Never infer this from a directory name or a temp prefix.
        let transient: std::collections::HashMap<_, _> = report
            .paths
            .iter()
            .filter(|(path, a)| {
                a.kind == Kind::Absent
                    && a.created && a.exclusive_create && a.removed && a.made != 0
                    && !a.appeared && a.link.is_none() && a.origin.is_none()
                    && matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            })
            .map(|(path, a)| (path.clone(), a.made))
            .collect();
        let roots = Roots::default();
        let mut pass = Manifest::default();
        for (path, access) in report.paths {
            if path.ancestors().skip(1).any(|dir| {
                transient.get(dir).is_some_and(|&made| made < access.first)
                    && access.link.is_none()
                    && access
                        .origin
                        .as_ref()
                        .is_none_or(|origin| origin.starts_with(dir))
            }) {
                continue;
            }
            ensure!(
                transient.contains_key(&path)
                    || (!access.written && !access.created && !access.removed && !access.updated),
                "wrote {}",
                path.display()
            );
            if path == self.executable {
                continue;
            }
            let (root, rel) = roots.split(&path);
            let state = match access.kind {
                Kind::Absent | Kind::Failed(_)
                    if access.appeared
                        || !access.same_miss(&path, &fs::symlink_metadata(&path)) =>
                {
                    anyhow::bail!("lookup changed at {}", path.display())
                }
                Kind::Absent => State::Absent,
                Kind::Failed(cause) => State::Failed(cause),
                Kind::Dir => {
                    State::directory(access.listing.map(observe::listing_digest), access.mode)
                }
                Kind::File => {
                    let meta = fs::metadata(&path)?;
                    ensure!(
                        access.still_holds(&path, &meta, false),
                        "changed {}",
                        path.display()
                    );
                    State::observed_file(store, &path, Stamp::of(&meta), &roots, root, &access)?
                }
                Kind::Other => anyhow::bail!("special file {}", path.display()),
            };
            pass.inputs.push(Input {
                root,
                path: rel.to_owned(),
                state,
                link: access.link.map(|p| p.into_os_string().into_vec()),
            });
        }
        pass.detail = *blake3::hash(PASS).as_bytes();
        pass.normalize();
        store.commit(PRODUCER, &self.key, &pass, PASS, elapsed, &mut [])?;
        Ok(())
    }
}

pub(crate) fn run(words: &[OsString]) -> Result<i32> {
    let [_, program, args @ ..] = words else {
        return crate::invalid(words);
    };
    let runner = runner_name();
    if !crate::managed::active() || env::var_os(&runner).is_none() {
        return crate::invalid(words);
    }
    let fresh = || {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_remove(&runner)
            .env_remove("JATO_SESSION");
        cmd
    };
    // Cargo passes the target runner to rustdoc too. Its temporary test
    // programs run live, just as they do with an explicit --doc.
    if !crate::tool_is_parent("cargo") {
        return if crate::tool_is_parent("rustdoc") {
            command::passthrough(fresh())
        } else {
            crate::invalid(words)
        };
    }
    if disabled() {
        return command::passthrough(fresh());
    }
    let Ok(mut store) = Store::open() else {
        return command::passthrough(fresh());
    };
    let Ok(mut test) = Invocation::new(&mut store, program, args, &runner) else {
        return command::passthrough(fresh());
    };
    let passed = test.passed(&mut store).unwrap_or(false);
    #[cfg(target_os = "linux")]
    if let Some(mut supervisor) = test.supervisor.take()
        && passed
    {
        let _ = crate::wire::send(&mut supervisor, &[0]);
    }
    if passed {
        let name = test
            .executable
            .file_name()
            .unwrap_or(program)
            .to_string_lossy();
        eprintln!("jato: skipped {name} (previously passed)");
        return Ok(0);
    }
    let start = Instant::now();
    let Ok((mut child, observer)) = observe::spawn_test(&mut fresh(), observe::Config::default())
    else {
        return command::passthrough(fresh());
    };
    let status = child.wait().context("waiting for the test executable")?;
    let report = observer.finish();
    if status.success()
        && let Err(reason) = test.remember(&mut store, report, start.elapsed().as_millis() as u64)
    {
        log(
            "dev test",
            format_args!("running again next time: {reason:#}"),
        );
    }
    Ok(command::exit_code(status))
}
