//! A whole Cargo command as one result, and the service its compiler
//! wrappers talk to while it runs.
//!
//! `jato cargo build` first asks whether this exact build has been done before:
//! the same command, with every file Cargo and the compilers examined
//! unchanged. If so the target directory is filled in directly and Cargo
//! does not run. Otherwise Cargo runs under one observer. Each compiler
//! wrapper it starts asks this process, over a socket, to look its command
//! up or to record it, so the wrappers stay small and the observer can tell
//! one compiler's file accesses from another's.
use crate::cas::{OutputScope, SharedStamps, Store};
use crate::command::{self, Job, LookupCache, Outcome, Parts, Ran, Recorder, Request, Run, log};
use crate::managed::launch;
use crate::manifest::{Env, Manifest};
use crate::observe::{self, Report, Scopes};
use crate::own_tree::NewTarget;
use crate::roots::{Root, Roots, canonical_target};
use crate::sweep::After as SweepAfter;
use crate::target_lock::WorkspaceUse;
use crate::wire::{self, Reader, Writer};
use anyhow::{Context, Result, bail};
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Seek, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

const REQ_COMPILER: u8 = 0;
const REQ_TEST_ENV: u8 = 2;

const HIT: u8 = 0;
const RUN: u8 = 1;
const DECLINE: u8 = 2;
const CONTINUE: u8 = 3;
const SEED: u8 = 4;
const RUN_OWN: u8 = 5;
const UNSET: u8 = 6;

// A new tool call, shell depth or diagnostic destination should not force
// dev to recompile every dependency. Keep the original environment for
// Cargo, build scripts and live programs. Only the supervisor can tell
// which values Cargo passed through and which it supplied itself.
const LAUNCH_VARS: [&str; 4] = ["CODEX_TOOL_CALL_ID", "SHLVL", "JATO_LOG", "JATO_RECIPES"];

fn compiler_environment(env: &mut Env) -> u8 {
    let mut unset = 0;
    for (i, name) in LAUNCH_VARS.into_iter().enumerate() {
        let key = OsStr::new(name);
        if let Some(value) = env.get(key)
            && std::env::var_os(key).as_ref() == Some(value)
            && !crate::managed::environment::keyed(env, key, value)
        {
            env.remove(key);
            unset |= 1 << i;
        }
    }
    unset
}

mod identity;

fn os(bytes: &[u8]) -> OsString {
    OsString::from_vec(bytes.to_vec())
}

fn address(name: &OsStr) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name.as_bytes())
}

/// The runner starts after Cargo prepared the environment. Only the
/// supervisor knows which of these values came from the outer shell.
pub(crate) fn test_environment(
    env: &Env,
    explicit: bool,
) -> Result<(UnixStream, crate::test_history::Runtime)> {
    let socket = std::env::var_os("JATO_SESSION").context("no test supervisor")?;
    let mut stream = UnixStream::connect_addr(&address(&socket)?)?;
    anyhow::ensure!(wire::same_user(&stream), "different test supervisor");
    let mut w = Writer(vec![REQ_TEST_ENV]);
    w.number(std::process::id().into());
    wire::send(&mut stream, &w.0)?;
    let reply = wire::receive(&mut stream)?;
    let mut r = Reader(&reply);
    crate::managed::environment::receive(&mut r, env)?;
    let settings = crate::test_history::Runtime::receive(&mut r, explicit)?;
    Ok((stream, settings))
}

// ---- the wrapper's side ---------------------------------------------------

/// Hand a compiler command to the build's supervisor. None if there is no
/// supervisor to ask, in which case the caller handles the command alone.
pub fn ask(session: &OsStr, program: &OsStr, args: &[OsString], tool: bool) -> Result<Option<i32>> {
    let Ok(mut stream) = address(session).and_then(|addr| UnixStream::connect_addr(&addr)) else {
        return Ok(None);
    };
    if !wire::same_user(&stream) {
        return Ok(None);
    }
    let mut w = Writer(vec![REQ_COMPILER]);
    w.number(std::process::id().into());
    w.0.push(tool.into());
    w.0.push(command::descriptor_spare().into());
    w.bytes(std::env::current_dir()?.as_os_str().as_bytes());
    w.bytes(program.as_bytes());
    w.number(args.len() as u64);
    for arg in args {
        w.bytes(arg.as_bytes());
    }
    let vars: Vec<_> = command::own_environment().collect();
    w.number(vars.len() as u64);
    for (name, value) in &vars {
        w.bytes(name.as_bytes());
        w.bytes(value.as_bytes());
    }
    if wire::send(&mut stream, &w.0).is_err() {
        return Ok(None);
    }
    let Ok(reply) = wire::receive(&mut stream) else {
        return Ok(None);
    };
    let mut r = Reader(&reply);
    let mut kind = r.byte()?;
    if kind == UNSET && crate::managed::active() {
        let unset = r.byte()?;
        kind = r.byte()?;
        identity::apply(&mut r, unset)?;
        // A macro can read any variable. Remove exactly what the supervisor
        // removed from the request, including on a retry of the compiler.
        for (i, name) in LAUNCH_VARS.into_iter().enumerate() {
            if unset & (1 << i) != 0 {
                // SAFETY: the wrapper is still single-threaded here.
                unsafe { std::env::remove_var(name) };
            }
        }
    }
    match kind {
        HIT => {
            let code = r.number()? as i32;
            io::stdout().write_all(r.bytes()?)?;
            io::stderr().write_all(r.bytes()?)?;
            Ok(Some(code))
        }
        RUN => {
            let mut argv = Vec::new();
            for _ in 0..r.count()? {
                argv.push(os(r.bytes()?));
            }
            let slot = r.byte()?;
            let place = place(slot)?;
            let held = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_real = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_mp = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let state_dir = if r.0.is_empty() {
                None
            } else {
                r.optional()?.map(|dir| PathBuf::from(os(dir)))
            };
            let hide = if r.0.is_empty() { 0 } else { r.byte()? };
            let mounted = mount_real.as_deref().zip(mount_mp.as_deref());
            let waited = place.as_ref().map_or(0, |p| p.waited.as_millis() as u64);
            let mut hidden = None;
            let mut said = false;
            let cwd = std::env::current_dir()?;
            let shown = mount_mp.as_deref().map(crate::mount::work_mountpoint);
            let work = shown.as_deref().map(|at| (cwd.as_path(), at));
            if let Some(hide) =
                mounted.and_then(|(real, mp)| command::Hide::of(hide, real, mp, work))
            {
                said = hide.said;
                // The supervisor saw what the compiler examined, and it
                // looks at what the compiler wrote: what this process
                // reads is taken for Cargo's own reading.
                let (mut asking, mut telling) = (&stream, &stream);
                let far = command::Elsewhere {
                    knows: &mut |pid, line| {
                        wire::send(&mut asking, &[3])?;
                        wire::send(&mut asking, &[&pid.to_le_bytes(), line].concat())?;
                        Ok(command::Knows::heard(&wire::receive(&mut asking)?))
                    },
                    again: &mut |artifacts, said| {
                        wire::send(&mut telling, &[2])?;
                        wire::send(&mut telling, artifacts)?;
                        let mut answer = wire::receive(&mut telling)?;
                        if answer == [ASKS_WHAT_IT_SAID] {
                            // What it made is kept with what it said
                            // before it is taken away.
                            wire::send(&mut telling, &said())?;
                            answer = wire::receive(&mut telling)?;
                        }
                        Ok(answer == [1])
                    },
                };
                match command::run_piped_hidden(
                    &argv,
                    None,
                    held.as_deref(),
                    false,
                    place.as_ref(),
                    state_dir.as_deref(),
                    hide,
                    &cwd,
                    Some(far),
                ) {
                    Ok(command::Piped::Done(done)) => hidden = Some(done.0),
                    Ok(command::Piped::Again { told: true, .. }) => (),
                    Ok(command::Piped::Again { named, why, .. }) => {
                        // The supervisor forgets what it saw of that run
                        // and watches the next one from its start. It
                        // says why, too: what this process writes is
                        // taken for the build's.
                        wire::send(&mut stream, &[named.into()])?;
                        wire::send(&mut stream, why.as_bytes())?;
                        wire::receive(&mut stream)?;
                    }
                    Err(_) => return Ok(None),
                }
            }
            let kept = hidden.is_some();
            let probe_mount = !tool && slot == 0 && mounted.is_some();
            let lib_path_mount = !tool && hide == command::HIDE_LIB_PATH && mounted.is_some();
            // The supervisor is already watching this process's children.
            let ran = if let Some(ran) = hidden {
                ran
            } else if (tool || probe_mount || lib_path_mount)
                && let Some((real, mp)) = mounted
            {
                let (mut ran, _, overflowed) = match command::run_piped_buffered_with_state(
                    &argv,
                    None,
                    (real, mp),
                    false,
                    place.as_ref(),
                    state_dir.as_deref(),
                ) {
                    Ok(done) => done,
                    Err(_) => return Ok(None),
                };
                let wrapper_retry = overflowed
                    || (probe_mount && command::output_names_mp(&ran, mp))
                    || (lib_path_mount && !ran.success);
                wire::send(&mut stream, &[TOOL_CHECK])?;
                wire::send(&mut stream, &[u8::from(wrapper_retry)])?;
                let reply = wire::receive(&mut stream)?;
                if reply == [0] {
                    command::emit_demounted(&mut ran, Some((real, mp)))?;
                    ran
                } else if reply.first() == Some(&1) {
                    let mut rr = Reader(&reply[1..]);
                    let mut retry = Vec::new();
                    for _ in 0..rr.count()? {
                        retry.push(os(rr.bytes()?));
                    }
                    let unmounted_state = state_dir.as_deref().map(|s| {
                        s.strip_prefix(mp)
                            .map_or_else(|_| s.to_owned(), |rel| real.join(rel))
                    });
                    command::run_piped_with_state(
                        &retry,
                        None,
                        None,
                        None,
                        false,
                        place.as_ref(),
                        unmounted_state.as_deref(),
                    )?
                    .0
                } else if reply == [2] {
                    command::run_piped_with_state(
                        &argv,
                        None,
                        held.as_deref(),
                        mounted,
                        false,
                        place.as_ref(),
                        state_dir.as_deref(),
                    )?
                    .0
                } else {
                    return Ok(None);
                }
            } else {
                match command::run_piped_with_state(
                    &argv,
                    None,
                    held.as_deref(),
                    mounted,
                    crate::managed::active(),
                    place.as_ref(),
                    state_dir.as_deref(),
                ) {
                    Ok((ran, _)) => ran,
                    // That command line needs the directory/mount it could not be
                    // started with. Cargo's own does not.
                    Err(_) if held.is_some() || mounted.is_some() => return Ok(None),
                    Err(e) => return Err(e),
                }
            };
            drop(place);
            let mut w = Writer(Vec::new());
            w.number(ran.code as u32 as u64);
            w.0.push(ran.success.into());
            w.optional(ran.stdout.as_deref());
            w.optional(ran.stderr.as_deref());
            w.number(ran.millis);
            w.number(waited);
            // Only a process that says so kept the target directory from
            // its compiler: one of another version of Jato does not know
            // it was asked to. Nor does one know to give the compiler a
            // variable that names the place the directory is shown at.
            if kept {
                w.0.push(if said { command::KEPT_AND_SAID } else { 1 });
            }
            // The supervisor decides when the compiler can return.
            // Metadata must be captured before Cargo can replace it.
            if wire::send(&mut stream, &w.0).is_ok() {
                let _ = wire::receive(&mut stream);
            }
            Ok(Some(ran.code))
        }
        CONTINUE => {
            let mut argv = Vec::new();
            for _ in 0..r.count()? {
                argv.push(os(r.bytes()?));
            }
            let place = place(r.byte()?)?;
            let held = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_real = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_mp = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mounted = mount_real.as_deref().zip(mount_mp.as_deref());
            drop(stream);
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..]).env_remove("JATO_SESSION");
            let setup = if let Some((real, mp)) = mounted {
                match crate::mount::enter_for_exec(real, mp) {
                    Ok(()) => true,
                    Err(e) => {
                        log(
                            &program.to_string_lossy(),
                            format_args!("target mount skipped: {e}"),
                        );
                        false
                    }
                }
            } else if let Some(dir) = &held {
                command::hold(&mut cmd, dir).is_ok()
            } else {
                true
            };
            if !setup {
                cmd = Command::new(program);
                cmd.args(args).env_remove("JATO_SESSION");
            }
            crate::jobs::Place::attach(place.as_ref(), &mut cmd);
            command::passthrough(cmd).map(Some)
        }
        SEED => {
            let mut argv = Vec::new();
            for _ in 0..r.count()? {
                argv.push(os(r.bytes()?));
            }
            let place = place(r.byte()?)?;
            let held = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_real = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_mp = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mounted = mount_real.as_deref().zip(mount_mp.as_deref());
            let waited = place.as_ref().map_or(0, |p| p.waited.as_millis() as u64);
            let mut cmd = Command::new(&argv[0]);
            cmd.args(&argv[1..]).env_remove("JATO_SESSION");
            crate::jobs::Place::attach(place.as_ref(), &mut cmd);
            let setup = if let Some((real, mp)) = mounted {
                crate::mount::attach(&mut cmd, real, mp).is_ok()
            } else if let Some(dir) = &held {
                command::hold(&mut cmd, dir).is_ok()
            } else {
                true
            };
            if !setup {
                drop(stream);
                let mut fallback = Command::new(program);
                fallback.args(args).env_remove("JATO_SESSION");
                crate::jobs::Place::attach(place.as_ref(), &mut fallback);
                return command::passthrough(fallback).map(Some);
            }
            let status = match cmd.status() {
                Ok(status) => status,
                Err(e) if mounted.is_some() || held.is_some() => {
                    log(
                        &program.to_string_lossy(),
                        format_args!("target mount skipped: {e}"),
                    );
                    let mut fallback = Command::new(program);
                    fallback.args(args).env_remove("JATO_SESSION");
                    crate::jobs::Place::attach(place.as_ref(), &mut fallback);
                    fallback.status().context("starting the compiler")?
                }
                Err(e) => return Err(e).context("starting the compiler"),
            };
            drop(place);
            let mut w = Writer(Vec::new());
            w.0.push(status.success().into());
            w.number(waited);
            if wire::send(&mut stream, &w.0).is_ok() {
                // The supervisor closes the stream once Cargo can read
                // the dependency file, before saving incremental state.
                let _ = wire::receive(&mut stream);
            }
            Ok(Some(command::exit_code(status)))
        }
        RUN_OWN => {
            let mut argv = Vec::new();
            for _ in 0..r.count()? {
                argv.push(os(r.bytes()?));
            }
            let slot = r.byte()?;
            let place = place(slot)?;
            let held = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_real = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mount_mp = r.optional()?.map(|dir| PathBuf::from(os(dir)));
            let mounted = mount_real.as_deref().zip(mount_mp.as_deref());
            let async_ok = r.byte()? != 0;
            let store_dir = PathBuf::from(os(r.bytes()?));
            let mut ignore = Vec::new();
            for _ in 0..r.count()? {
                ignore.push(PathBuf::from(os(r.bytes()?)));
            }
            let mut unlisted = Vec::new();
            for _ in 0..r.count()? {
                unlisted.push(PathBuf::from(os(r.bytes()?)));
            }
            unlisted.sort_unstable();
            let state = r.optional()?.map(|p| PathBuf::from(os(p)));
            // A target directory with two names takes more than a byte to
            // say, and is not one that can be hidden.
            let (roots, hide) = if r.0.len() == 1 {
                (Roots::default(), r.byte()?)
            } else {
                (Roots::read_target_alias(&mut r)?, 0)
            };
            // What a compiler made of the same sources in another
            // checkout, to compare with what this one makes before
            // anybody hears of it: said only to a process that runs this
            // Jato, as everything about hiding is.
            let proof = if hide & command::PROOF_FOLLOWS != 0 {
                Some(command::Made::heard(&wire::receive(&mut stream)?)?)
            } else {
                None
            };
            let config = observe::Config {
                roots,
                fast: observe::fast_library(&store_dir),
                ignore,
                unlisted,
                state,
                programs_in: None,
                predecessors: None,
                recheck: None,
                vouched: Default::default(),
                mount: mounted.map(|(real, mp)| (mp.to_owned(), real.to_owned())),
                // Said with the command line it is for.
                shown: None,
            };
            let waited = place.as_ref().map_or(0, |p| p.waited.as_millis() as u64);
            // How it went: as asked, again where the target directory is,
            // and again because its output named the mountpoint.
            let mut went = 0u8;
            let mut why = String::new();
            let mut hidden = None;
            let mut tried = false;
            let cwd = std::env::current_dir()?;
            let shown = mount_mp.as_deref().map(crate::mount::work_mountpoint);
            let work = shown.as_deref().map(|at| (cwd.as_path(), at));
            let mut said = false;
            if let Some(mut hide) =
                mounted.and_then(|(real, mp)| command::Hide::of(hide, real, mp, work))
            {
                hide.proof = proof.as_deref();
                tried = true;
                said = hide.said;
                match command::run_piped_hidden(
                    &argv,
                    Some(config.clone()),
                    held.as_deref(),
                    true,
                    place.as_ref(),
                    None,
                    hide,
                    &cwd,
                    None,
                ) {
                    Ok(command::Piped::Done(done)) => hidden = Some(Ok(*done)),
                    Ok(command::Piped::Again {
                        named,
                        why: said,
                        first,
                        ..
                    }) => {
                        if let Some(first) = first {
                            // Whoever keeps the record keeps what it made
                            // before it is taken away for the next run.
                            let (ran, report) = *first;
                            let mut w = Writer(ran.said());
                            w.bytes(said.as_bytes());
                            report.encode(&mut w);
                            let _ = wire::send(&mut stream, &[FIRST_RUN])
                                .and_then(|()| wire::send(&mut stream, &w.0))
                                .and_then(|()| wire::receive(&mut stream));
                            if let Some((real, _)) = mounted {
                                command::clear_made(&report, real);
                            }
                        }
                        went = 1 + u8::from(named);
                        why = said;
                    }
                    Err(e) => hidden = Some(Err(e)),
                }
            }
            let (ran, mut report) = match hidden.unwrap_or_else(|| {
                let probe_mount = !tool && slot == 0 && mounted.is_some();
                let lib_path_mount = !tool && hide == command::HIDE_LIB_PATH && mounted.is_some();
                if (tool || probe_mount)
                    && let Some((real, mp)) = mounted
                {
                    let (mut ran, report, overflowed) = command::run_piped_buffered(
                        &argv,
                        Some(config.clone()),
                        (real, mp),
                        true,
                        place.as_ref(),
                    )?;
                    let retry_why = if overflowed {
                        Some("output exceeded mount capture buffer".to_owned())
                    } else if probe_mount && command::output_names_mp(&ran, mp) {
                        Some(format!(
                            "probe output named the target mountpoint {}",
                            mp.display()
                        ))
                    } else {
                        command::tool_needs_unmount(&report, real, mp)
                    };
                    if let Some(why) = retry_why {
                        log(
                            &program.to_string_lossy(),
                            format_args!(
                                "retrying {} unmounted: {why}",
                                if tool { "tool" } else { "probe" }
                            ),
                        );
                        command::clear_made(&report, real);
                        let mut retry_cfg = config;
                        retry_cfg.mount = None;
                        let retry_argv = if tool {
                            command::unmounted_tool_argv(&argv, real, mp)
                        } else {
                            argv.clone()
                        };
                        command::run_piped_config(
                            &retry_argv,
                            Some(retry_cfg),
                            None,
                            None,
                            true,
                            place.as_ref(),
                        )
                    } else {
                        command::emit_demounted(&mut ran, Some((real, mp)))?;
                        Ok((ran, report))
                    }
                } else if lib_path_mount && let Some((real, mp)) = mounted {
                    let (mut ran, report, overflowed) = command::run_piped_buffered(
                        &argv,
                        Some(config.clone()),
                        (real, mp),
                        true,
                        place.as_ref(),
                    )?;
                    if let Some((unmount, why)) = command::rustc_lib_path_retry(
                        &report,
                        real,
                        mp,
                        None,
                        &cwd,
                        &argv,
                        overflowed || !ran.success,
                    ) {
                        log(
                            &program.to_string_lossy(),
                            format_args!("retrying with original LD_LIBRARY_PATH: {why}"),
                        );
                        command::clear_made(&report, real);
                        if unmount {
                            let mut retry_cfg = config;
                            retry_cfg.mount = None;
                            let retry_argv = command::unmounted_rustc_argv(&argv, real, mp);
                            command::run_piped_config(
                                &retry_argv,
                                Some(retry_cfg),
                                None,
                                None,
                                true,
                                place.as_ref(),
                            )
                        } else {
                            command::run_piped_config(
                                &argv,
                                Some(config),
                                held.as_deref(),
                                mounted,
                                true,
                                place.as_ref(),
                            )
                        }
                    } else {
                        command::emit_demounted(&mut ran, Some((real, mp)))?;
                        Ok((ran, report))
                    }
                } else {
                    command::run_piped_config(
                        &argv,
                        Some(config),
                        held.as_deref(),
                        mounted,
                        true,
                        place.as_ref(),
                    )
                }
            }) {
                Ok(done) => done,
                Err(e) => {
                    log(
                        &program.to_string_lossy(),
                        format_args!("not observed: {e:#}"),
                    );
                    drop(stream);
                    let mut fallback = Command::new(program);
                    fallback.args(args).env_remove("JATO_SESSION");
                    crate::jobs::Place::attach(place.as_ref(), &mut fallback);
                    return command::passthrough(fallback).map(Some);
                }
            };
            drop(place);
            if async_ok && ran.success && report.incomplete.is_none() && !report.network {
                for (path, access) in &mut report.paths {
                    if access.kind.missing()
                        && !access.written
                        && !access.removed
                        && !access.created
                        && !access.appeared
                        && !access.same_miss(path, &std::fs::symlink_metadata(path))
                    {
                        access.appeared = true;
                    }
                }
                report.absent_verified = true;
            }
            let mut w = Writer(Vec::new());
            w.number(ran.code as u32 as u64);
            w.0.push(ran.success.into());
            w.optional(ran.stdout.as_deref());
            w.optional(ran.stderr.as_deref());
            w.number(ran.millis);
            w.number(waited);
            report.encode(&mut w);
            // How it went is said only where the question was asked, by a
            // supervisor that knows to read the answer.
            if tried {
                w.0.push(went);
                w.bytes(why.as_bytes());
                // And that the compiler was given a variable naming the
                // place its target directory is shown at.
                if said && went == 0 {
                    w.0.push(command::KEPT_AND_SAID);
                }
            }
            if wire::send(&mut stream, &w.0).is_ok() {
                let _ = wire::receive(&mut stream);
            }
            Ok(Some(ran.code))
        }
        _ => Ok(None),
    }
}

/// The answer to a process that ran a compiler kept from its workspace,
/// in the place of whether the compiler has to run again: what it said is
/// to be handed over first. Asked only of a process that runs this Jato.
const ASKS_WHAT_IT_SAID: u8 = 2;

/// A mounted native tool finished and asks the supervisor whether it stayed
/// within its target mount and wrote no mountpoint path into its outputs.
const TOOL_CHECK: u8 = 4;

/// At the head of what a process that ran a compiler with an observer of
/// its own sends before its answer: the compiler made something else than
/// another checkout's, and what it said and what was seen of it follow,
/// to be kept before it runs again.
const FIRST_RUN: u8 = 0xf1;

/// A place among the machine's running compilers, for a command that is
/// one. `0` = none, `1` = normal, `2` = fast metadata lane, `3` = heavy link.
fn place(kind: u8) -> Result<Option<crate::jobs::Place>> {
    let priority = match kind {
        0 => return Ok(None),
        2 => crate::jobs::Priority::FastMetadata,
        3 => crate::jobs::Priority::HeavyLink,
        _ => crate::jobs::Priority::Normal,
    };
    Ok(Some(crate::jobs::take_with_priority(
        &crate::cas::cache_dir()?,
        priority,
    )?))
}

fn slot_kind(job: &command::Job) -> u8 {
    if !job.tool && !job.facts.compiles() {
        0
    } else if !job.tool && job.facts.metadata_only() {
        2
    } else if !job.tool && job.facts.heavy_link() {
        3
    } else {
        1
    }
}

fn continue_compiler(
    mut stream: &UnixStream,
    job: &Job,
    argv: &[OsString],
    launch: identity::Launch,
) -> io::Result<()> {
    let mut w = launch.prefix(CONTINUE);
    w.number(argv.len() as u64);
    for arg in argv {
        w.bytes(arg.as_bytes());
    }
    w.0.push(slot_kind(job));
    w.optional(job.held().map(|dir| dir.as_os_str().as_bytes()));
    let mounted = job.mounted();
    w.optional(mounted.map(|(real, _)| real.as_os_str().as_bytes()));
    w.optional(mounted.map(|(_, mp)| mp.as_os_str().as_bytes()));
    wire::send(&mut stream, &w.0)
}

// ---- the supervisor's side ------------------------------------------------

/// Cloning a newly linked program can wait for dirty pages. Find at most
/// one small executable among the compiler's surviving writes. Skip the
/// usual library outputs before opening any file or starting a thread.
fn linked_program<'a>(
    target: &Path,
    written: impl Iterator<Item = &'a Path>,
) -> Option<(std::fs::File, i64)> {
    use std::os::unix::fs::PermissionsExt;

    let mut files = written
        .filter(|path| {
            !matches!(
                path.extension().map(OsStr::as_bytes),
                Some(b"d" | b"o" | b"dwo" | b"rmeta" | b"rlib")
            ) && path.strip_prefix(target).is_ok_and(|rel| {
                !rel.components()
                    .any(|part| part.as_os_str() == "incremental")
            })
        })
        .take(8)
        .peekable();
    files.peek()?;
    let root = crate::target_cleanup::Target::open(target).ok()?;
    files.find_map(|path| {
        let file = root.open_predecessor(path).ok()?;
        let meta = file.metadata().ok()?;
        (meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
            && ((1 << 20)..=(16 << 20)).contains(&meta.len()))
        .then_some((file, meta.len() as i64))
    })
}

/// This hint can itself block. Overlap it with input checks after Cargo
/// gets its reply. Staging still verifies the bytes independently.
fn start_link_writeback(file: std::fs::File, len: i64) {
    use std::os::fd::AsRawFd;

    // SAFETY: the file stays open throughout this bounded request. No
    // correctness or durability decision relies on the hint succeeding.
    unsafe {
        libc::sync_file_range(file.as_raw_fd(), 0, len, libc::SYNC_FILE_RANGE_WRITE);
    }
}

struct UnitRun {
    cargo: bool,
    under: u16,
    script: Option<(u32, u16)>,
    before: u64,
}

enum Mode {
    Watched {
        scopes: Scopes,
        parts: Box<Mutex<Parts>>,
        in_place_edit: bool,
    },
    Unwatched {
        cargo_exe: Option<(u64, u64)>,
    },
}

struct Server {
    /// When Cargo is running tests live, each script has its own observer.
    /// Descendant native tools and compilers started by the same Cargo
    /// executable can use this listener.
    script_root: Option<u32>,
    mode: Mode,
    roots: Roots,
    sessions: Option<Arc<crate::managed::Sessions>>,
    /// The process Cargo was started in.
    cargo: u32,
    clippy: bool,
    run_elsewhere: bool,
    stores: Mutex<Vec<Store>>,
    shared: Arc<SharedStamps>,
    template: Store,
    stop: AtomicBool,
    recorders: Recorders,
    /// Library `.rlib` archives currently being compiled in-flight in this
    /// session, so pipelined downstream crates whose cached record depends on
    /// `.rlib` can wait for the archive instead of missing while it finishes.
    in_flight: InFlightRlibs,
    /// Nested compiler/tool manifests produced inside active build-script scopes,
    /// keyed by the build-script wrapper PID.
    script_children: Mutex<std::collections::HashMap<u32, crate::scripts_cache::ScriptChildren>>,
}

/// Compilers share one allowance for staged files waiting for the
/// index writer. Linked units also need a background worker for
/// hashing and compression.
struct Recorders {
    staged: AtomicUsize,
    /// Active workers and their limit while Cargo is running.
    workers: Mutex<(usize, usize)>,
    available: Condvar,
}

#[derive(Default)]
struct InFlightRlibs {
    active: Mutex<std::collections::HashMap<PathBuf, usize>>,
    changed: Condvar,
}

struct InFlightGuard<'a> {
    tracker: &'a InFlightRlibs,
    path: Option<PathBuf>,
}

impl InFlightRlibs {
    fn track(&self, path: Option<PathBuf>) -> InFlightGuard<'_> {
        if let Some(ref rel) = path {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            *active.entry(rel.clone()).or_insert(0) += 1;
        }
        InFlightGuard {
            tracker: self,
            path,
        }
    }

    fn snapshot(&self) -> std::collections::HashSet<PathBuf> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active.keys().cloned().collect()
    }

    fn wait_all(&self, paths: &[PathBuf]) -> std::time::Duration {
        let start = std::time::Instant::now();
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while paths.iter().any(|path| active.contains_key(path)) {
            active = self.changed.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        start.elapsed()
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(rel) = self.path.take() {
            let mut active = self
                .tracker
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(count) = active.get_mut(&rel) {
                *count -= 1;
                if *count == 0 {
                    active.remove(&rel);
                    self.tracker.changed.notify_all();
                }
            }
        }
    }
}

struct RecorderSlot<'a> {
    pool: &'a Recorders,
    pending: Option<StagedUnit<'a>>,
}

/// Let one batch of compilers proceed while publication waits. Individual
/// transactions may be smaller if the records reach the byte limit.
struct StagedUnit<'a>(&'a AtomicUsize);

impl<'a> StagedUnit<'a> {
    fn take(count: &'a AtomicUsize) -> Option<Self> {
        use Ordering::Relaxed;
        // This only counts permits. Each request retains its files,
        // observations and recipe lock until publication finishes.
        let mut n = count.load(Relaxed);
        while n < crate::cas::PUBLICATIONS_PER_BATCH {
            match count.compare_exchange_weak(n, n + 1, Relaxed, Relaxed) {
                Ok(_) => return Some(Self(count)),
                Err(now) => n = now,
            }
        }
        None
    }
}

impl Drop for StagedUnit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Recorder for RecorderSlot<'_> {
    fn staged(&mut self) {
        if self.pending.is_none()
            && let Some(slot) = StagedUnit::take(&self.pool.staged)
        {
            self.pending = Some(slot);
            self.pool.release();
        }
    }

    fn resume(&mut self) {
        // The staged files still count against the batch while we wait
        // for a worker to replace an evicted object.
        if self.pending.is_some() {
            self.pool.claim();
            self.pending = None;
        }
    }
}

impl Drop for RecorderSlot<'_> {
    fn drop(&mut self) {
        if self.pending.is_none() {
            self.pool.release();
        }
    }
}

impl Recorders {
    fn new() -> Self {
        let limit = (std::thread::available_parallelism().map_or(4, |n| n.get()) / 4).clamp(2, 8);
        Self {
            staged: AtomicUsize::new(0),
            workers: Mutex::new((0, limit)),
            available: Condvar::new(),
        }
    }

    fn acquire(&self) -> RecorderSlot<'_> {
        self.claim();
        RecorderSlot {
            pool: self,
            pending: None,
        }
    }

    fn release(&self) {
        let mut state = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        state.0 -= 1;
        self.available.notify_one();
    }

    fn claim(&self) {
        let mut state = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        while state.0 >= state.1 {
            state = self
                .available
                .wait(state)
                .unwrap_or_else(|e| e.into_inner());
        }
        state.0 += 1;
    }

    /// Expand background recording concurrency to all cores once Cargo exits.
    fn boost(&self) {
        let all = std::thread::available_parallelism()
            .map_or(16, |n| n.get())
            .max(16);
        let mut state = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        state.1 = all;
        self.available.notify_all();
    }
}

impl Server {
    fn store(&self) -> Store {
        let spare = self.stores.lock().unwrap_or_else(|e| e.into_inner()).pop();
        spare.unwrap_or_else(|| self.template.for_worker())
    }

    fn return_store(&self, store: Store) {
        self.stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(store);
    }

    fn unusable(&self, why: &str) {
        if let Mode::Watched { parts, .. } = &self.mode {
            let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
            parts.unusable.get_or_insert_with(|| why.to_owned());
        }
    }

    fn declined_unit(&self, job: &Job, cargo: bool, report: &observe::Report, why: &str) {
        if let Mode::Watched { parts, .. } = &self.mode {
            let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
            parts
                .unusable
                .get_or_insert_with(|| format!("{}: {why}", job.name()));
            if cargo && !job.tool && job.facts.compiles() {
                parts.declined_unit(&self.roots, report);
            }
        }
    }

    fn used(
        &self,
        from: &Roots,
        manifest: &crate::manifest::Manifest,
        part: command::Contributor<'_>,
        observed: Option<&Report>,
    ) {
        if let Mode::Watched { parts, .. } = &self.mode {
            let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
            let unit = part.cargo && part.under == 0 && !manifest.outputs.is_empty();
            parts.add(manifest, from, &self.roots, part);
            if unit && let Some(report) = observed {
                parts.compiler_directories(report, from, &self.roots);
            }
        }
    }

    fn used_unit(
        &self,
        job: &Job,
        manifest: &crate::manifest::Manifest,
        run: UnitRun,
        observed: Option<&Report>,
    ) {
        let UnitRun {
            cargo,
            under,
            script,
            before,
        } = run;
        if cargo
            && self.script_root.is_some()
            && !self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&0)
                .is_some_and(|children| children.answered(manifest, observed.is_none()))
        {
            return;
        }
        // A record that answered was made somewhere, and says of a file
        // or a directory what others might do with it there. A build and
        // a build script take it in beside what their other parts found
        // here, and are compared bit for bit afterwards.
        let here = (observed.is_none()
            && (script.is_some() || matches!(self.mode, Mode::Watched { .. })))
        .then(|| manifest.with_the_modes_here(&job.roots))
        .flatten();
        let manifest = here.as_ref().unwrap_or(manifest);
        let window = match &self.mode {
            Mode::Watched { scopes, .. } if before != 0 => observe::ToolWindow {
                before,
                // The next compiler can list these outputs as soon as
                // Cargo gets its reply, while recording is still underway.
                // For a hit, the reply has yet to be sent.
                after: match (observed, script) {
                    (Some(report), _) if cargo => report.events,
                    (_, Some((pid, _))) => scopes.end_tool(
                        pid,
                        before,
                        manifest
                            .outputs
                            .iter()
                            .filter_map(|o| job.roots.join(o.root, &o.path)),
                    ),
                    _ => scopes.events(),
                },
            },
            _ => Default::default(),
        };
        let reads = command::ChildReads::capture(
            job,
            manifest,
            observed.filter(|_| !cargo && (under != 0 || script.is_some())),
        );
        if cargo && self.script_root.is_some() {
            if let Some(children) = self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&0)
            {
                children
                    .parts
                    .push((manifest.clone(), job.roots.clone(), window, reads));
            }
            // Only this script can use the record. There is no second
            // whole-build plan to construct in the script supervisor.
            return;
        }
        if let Some((pid, _)) = script {
            let mut map = self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(children) = map.get_mut(&pid) {
                children.reused += usize::from(observed.is_none());
                children
                    .parts
                    .push((manifest.clone(), job.roots.clone(), window, reads.clone()));
            }
        }
        let omitted = job.take_omitted_outputs();
        if !omitted.is_empty()
            && let Mode::Watched { parts, .. } = &self.mode
        {
            let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
            parts.note_unstored_objects(omitted);
        }
        self.used(
            &job.roots,
            manifest,
            command::Contributor {
                name: job.name(),
                cargo,
                under,
                window,
                child: Some(&reads),
                // Cargo runs the compiler of a package that is no part
                // of the workspace's own tree in the package's directory.
                outside: (job.facts.source.as_deref())
                    .is_some_and(|source| source.starts_with(&job.request.cwd)),
                described: job.facts.metadata_only(),
                package: (job.request.env.get(OsStr::new("CARGO_MANIFEST_DIR"))).map(Path::new),
            },
            observed,
        );
    }

    /// An inner Cargo may execute the same program as the outer Cargo.
    /// Keep its compiler observations for the build, but never label them
    /// with the caller's selection. cargo-clippy starts its own Cargo as
    /// a direct child of the command we launched.
    fn selected_by_caller(&self, parent: u32) -> bool {
        parent == self.cargo || (self.clippy && observe::parent(parent) == Some(self.cargo))
    }

    fn cargo_parent(&self, pid: u32) -> Option<u32> {
        let parent = observe::parent(pid)?;
        let cargo = match &self.mode {
            Mode::Watched { scopes, .. } => parent == self.cargo || scopes.own_program(parent),
            Mode::Unwatched { cargo_exe } => {
                parent == self.cargo
                    || cargo_exe.is_some_and(|exe| observe::running(parent) == Some(exe))
            }
        };
        cargo.then_some(parent)
    }

    // Cargo starts a unit test runner directly. For a doctest the same
    // runner is started by the toolchain's rustdoc under the outer Cargo.
    fn test_parent(&self, pid: u32) -> bool {
        if self
            .cargo_parent(pid)
            .is_some_and(|p| self.selected_by_caller(p))
        {
            return true;
        }
        use std::os::unix::fs::MetadataExt;
        let Some(doc) = observe::parent(pid) else {
            return false;
        };
        observe::parent(doc) == Some(self.cargo)
            && std::fs::read_link(format!("/proc/{}/exe", self.cargo))
                .and_then(|path| path.with_file_name("rustdoc").metadata())
                .is_ok_and(|meta| observe::running(doc) == Some((meta.dev(), meta.ino())))
    }

    fn accept(self: &Arc<Self>, listener: UnixListener) -> std::thread::JoinHandle<()> {
        let server = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::scope(|scope| {
                // Retire obsolete entries while Cargo runs.
                let tender = &server;
                let _ = std::thread::Builder::new()
                    .name("jato-plans".into())
                    .spawn_scoped(scope, move || {
                        let store = tender.store();
                        store.tend_plans_until(&tender.stop);
                        tender.return_store(store);
                    });
                let room = std::thread::Builder::new()
                    .name("jato-room".into())
                    .spawn_scoped(scope, move || tender.template.make_room_until(&tender.stop));
                let attic = std::thread::Builder::new()
                    .name("jato-attic".into())
                    .spawn_scoped(scope, move || {
                        let mut store = tender.store();
                        crate::attic::tend_until(&mut store, &tender.stop);
                        tender.return_store(store);
                    });
                let _ = std::thread::Builder::new()
                    .name("jato-retired".into())
                    .spawn_scoped(scope, move || {
                        crate::sweep::drain_retired(&tender.template, &tender.stop);
                    });
                let leftovers = std::thread::Builder::new()
                    .name("jato-leftovers".into())
                    .spawn_scoped(scope, move || {
                        // Somebody else's build may be at work in the target
                        // directory of a build that runs inside another.
                        let target = tender.roots.path(crate::roots::TARGET);
                        if let Some(target) = target
                            && std::env::var_os("JATO_SESSION").is_none()
                        {
                            let mut store = tender.store();
                            let stop = &tender.stop;
                            crate::leftovers::tend_until(&mut store, target, tender.cargo, stop);
                            tender.return_store(store);
                        }
                    });
                server.connections(listener, scope);
                for tender in [&attic, &leftovers, &room].into_iter().flatten() {
                    tender.thread().unpark();
                }
            })
        })
    }

    fn connections<'scope>(
        &'scope self,
        listener: UnixListener,
        scope: &'scope std::thread::Scope<'scope, '_>,
    ) {
        let mut active: Vec<std::sync::Weak<UnixStream>> = Vec::new();
        for stream in listener.incoming().flatten() {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let Some(peer) = wire::same_user_pid(&stream) else {
                continue;
            };
            let stream = Arc::new(stream);
            active.retain(|s| s.strong_count() != 0);
            active.push(Arc::downgrade(&stream));
            let server = self;
            scope.spawn(move || {
                if let Err(e) = server.serve(&stream, peer) {
                    server.unusable(&format!("a compiler's request failed: {e:#}"));
                }
            });
        }
        // The command has exited. Release abandoned clients, then join even a
        // recorder queued behind a long index write before using its parts.
        for stream in active.into_iter().filter_map(|s| s.upgrade()) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Serve one wrapper request (compiler/tool or build script) from its
    /// request to its last message.
    fn serve(&self, mut stream: &UnixStream, peer: u32) -> Result<()> {
        let message = wire::receive(&mut stream)?;
        let mut r = Reader(&message);
        let kind = r.byte()?;
        anyhow::ensure!(
            r.number()? == u64::from(peer),
            "wrapper PID differs from its socket peer"
        );
        match kind {
            REQ_COMPILER => self.serve_compiler(stream, r, peer),
            REQ_TEST_ENV
                if crate::managed::active()
                    && observe::runs_this_jato(peer)
                    && self.test_parent(peer) =>
            {
                let mut w = Writer(Vec::new());
                crate::managed::environment::send(&mut w);
                crate::test_history::Runtime::send(&mut w);
                wire::send(&mut stream, &w.0)?;
                if wire::receive(&mut stream).is_ok_and(|reply| reply == [HIT]) {
                    crate::misses::reused();
                }
                Ok(())
            }
            crate::scripts_cache::REQ_SCRIPT => self.serve_script(stream, r, peer),
            _ => wire::send(&mut stream, &[DECLINE]).map_err(Into::into),
        }
    }

    fn serve_script(&self, mut stream: &UnixStream, mut r: Reader<'_>, pid: u32) -> Result<()> {
        let cwd = PathBuf::from(os(r.bytes()?));
        let binary = PathBuf::from(os(r.bytes()?));
        let mut args = Vec::new();
        for _ in 0..r.count()? {
            args.push(os(r.bytes()?));
        }
        let mut env = Env::new();
        for _ in 0..r.count()? {
            let name = os(r.bytes()?);
            env.insert(name, os(r.bytes()?));
        }
        let mut req = crate::scripts_cache::ScriptRequest {
            cwd,
            binary,
            args,
            env,
        };
        let mut build_env = launch::Changes::default();
        let mut aliases = Vec::new();
        if crate::managed::active() {
            let Some(target) = self.roots.path(crate::roots::TARGET) else {
                return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
            };
            if self.script_root.is_some()
                || !self
                    .cargo_parent(pid)
                    .is_some_and(|p| self.selected_by_caller(p))
                || !crate::admission::same_umask(pid)
                || !observe::runs_this_jato(pid)
                || !crate::scripts_cache::managed_paths(&req, target)
            {
                return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
            }
            // Make the runner's tool links in this process. Otherwise the
            // first build after installation writes outside its target.
            if let Some(image) = crate::install_lock::image()
                && let Some(dir) = req.env.get(OsStr::new(crate::tools::DIRECTORY))
            {
                let Some(links) =
                    crate::tools::script_aliases(&self.template.dir, Path::new(dir), image)
                else {
                    return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
                };
                aliases = links;
            }
            if matches!(self.mode, Mode::Unwatched { .. }) {
                build_env = launch::for_child(&mut req.env, true);
                let mut hash = blake3::Hasher::new_derive_key("jato private script session v1");
                command::field(&mut hash, req.binary.as_os_str().as_bytes());
                command::field(&mut hash, req.env[OsStr::new("OUT_DIR")].as_bytes());
                if let Some(sessions) = &self.sessions {
                    command::field(&mut hash, sessions.location().as_os_str().as_bytes());
                }
                req.env.insert(
                    "JATO_SESSION".into(),
                    format!("jato-{}", hash.finalize().to_hex()).into(),
                );
            }
        }
        let label = crate::scripts_cache::script_label(&req);
        let mut store = self.store();
        let mut script_roots =
            crate::scripts_cache::script_roots(&req, self.roots.path(crate::roots::TARGET));
        // Cargo runs a local dependency's build script inside its
        // package, but invokes rustc from the workspace. Without an
        // explicit [workspace], or with a nested one, looking upwards
        // from that package can find a different root. Use the same
        // root for the observations and the compiler.
        if let (Some(work), Some(package)) = (&self.roots.work, &script_roots.work)
            && package.resolved() != work.resolved()
            && package.resolved().starts_with(work.resolved())
            && req.cwd.starts_with(work.resolved())
            && self
                .cargo_parent(pid)
                .is_some_and(|pid| self.selected_by_caller(pid))
        {
            script_roots.work = Some(work.clone());
        }
        let Some(binary_digest) = std::fs::metadata(&req.binary).ok().and_then(|meta| {
            store
                .digest_known(&req.binary, observe::Stamp::of(&meta))
                .ok()
        }) else {
            self.return_store(store);
            return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
        };
        let recipe = crate::scripts_cache::script_recipe(&req, &script_roots, &binary_digest);
        let (under, before) = match &self.mode {
            Mode::Watched { scopes, .. } => (scopes.under_program(pid), scopes.events()),
            Mode::Unwatched { .. } => (0, 0),
        };
        let mut cause = None;
        let found =
            crate::scripts_cache::lookup(&req, &script_roots, &recipe, &mut store, &mut cause);
        let found = match found {
            Ok(None) if crate::managed::active() => crate::scripts_cache::upgrade(
                &req,
                &script_roots,
                &binary_digest,
                &recipe,
                &mut store,
                &mut cause,
            ),
            result => result,
        };
        if let Ok(Some((outcome, manifest))) = found {
            crate::misses::reused();
            if let Mode::Watched { scopes, .. } = &self.mode {
                self.used(
                    &script_roots,
                    &manifest,
                    command::Contributor {
                        name: &crate::scripts_cache::script_label(&req),
                        child: None,
                        cargo: false,
                        under,
                        window: observe::ToolWindow {
                            before,
                            after: scopes.events(),
                        },
                        outside: false,
                        described: false,
                        package: None,
                    },
                    None,
                );
                scopes.finish_script_process(pid);
            }
            self.return_store(store);
            let mut w = Writer(vec![HIT]);
            w.number(outcome.code as u32 as u64);
            w.bytes(&outcome.stdout);
            w.bytes(&outcome.stderr);
            return wire::send(&mut stream, &w.0).map_err(Into::into);
        }
        crate::misses::script(&req, &recipe, &binary_digest, cause.as_deref());
        store.count("script_miss", 1);
        let mut ignore = vec![store.dir.clone()];
        // Installing a new `jato` release atomically replaces `RUSTC_WRAPPER` on
        // disk. Ignoring our own executable prevents mid-build installs from
        // spoiling in-flight builds and keeps cached whole builds valid across
        // patch upgrades that share `EPOCH`.
        ignore.extend(crate::roots::own_jato_paths().iter().cloned());
        ignore.extend(aliases);
        ignore.extend(
            crate::jobs::TOLD_IN
                .iter()
                .filter_map(|name| req.env.get(OsStr::new(name)))
                .filter_map(|said| crate::jobs::named_pipe(said)),
        );
        match &self.mode {
            Mode::Watched { scopes, parts, .. } => {
                self.script_children
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(pid, crate::scripts_cache::ScriptChildren::of(&req));
                let obs = observe::Config {
                    roots: script_roots.clone(),
                    fast: observe::fast_library(&store.dir),
                    ignore,
                    unlisted: Vec::new(),
                    state: None,
                    programs_in: None,
                    vouched: Default::default(),
                    mount: None,
                    shown: None,
                    predecessors: None,
                    recheck: None,
                };
                scopes.begin_script(pid, obs, under);
                let done =
                    wire::send(&mut stream, &[RUN]).and_then(|()| wire::receive(&mut stream));
                let report = scopes.end(pid).unwrap_or_default();
                let children = self
                    .script_children
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&pid)
                    .unwrap_or_default();
                let Ok(done) = done else {
                    scopes.absorb(report, under);
                    self.unusable("a build script was interrupted");
                    self.return_store(store);
                    return Ok(());
                };
                let mut r = Reader(&done);
                let ran = Ran {
                    code: r.number()? as i32,
                    success: r.byte()? != 0,
                    stdout: r.optional()?.map(<[u8]>::to_vec),
                    stderr: r.optional()?.map(<[u8]>::to_vec),
                    millis: r.number()?,
                };
                if ran.success {
                    match crate::scripts_cache::record(
                        &req,
                        &script_roots,
                        &recipe,
                        &ran,
                        &report,
                        &children,
                        &mut store,
                    ) {
                        Ok(record) if !record.outputs.is_empty() => parts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remember_script_objects(&record, &script_roots, &self.roots),
                        Ok(_) => (),
                        Err(why) => {
                            store.count("script_uncacheable", 1);
                            log(&label, format_args!("not stored: {why}"));
                        }
                    }
                }
                scopes.absorb(report, under);
                let _ = wire::send(&mut stream, &[0]);
            }
            Mode::Unwatched { .. } if crate::managed::active() => {
                let mut w = Writer(vec![crate::scripts_cache::RUN_MANAGED]);
                w.bytes(store.dir.as_os_str().as_bytes());
                w.bytes(
                    self.roots
                        .path(crate::roots::TARGET)
                        .unwrap()
                        .as_os_str()
                        .as_bytes(),
                );
                w.optional(
                    script_roots
                        .path(crate::roots::WORK)
                        .map(|p| p.as_os_str().as_bytes()),
                );
                w.bytes(req.env[OsStr::new("JATO_SESSION")].as_bytes());
                build_env.send(&mut w);
                w.0.extend_from_slice(&recipe);
                crate::managed::environment::send(&mut w);
                w.optional(
                    self.sessions
                        .as_ref()
                        .map(|s| s.location().as_os_str().as_bytes()),
                );
                wire::send(&mut stream, &w.0)?;
                while let Ok(done) = wire::receive(&mut stream) {
                    if let Some(data) = done.strip_prefix(&[2]) {
                        crate::misses::receive(data);
                        continue;
                    }
                    let mut r = Reader(&done);
                    let stored = r.byte()? != 0;
                    let message = String::from_utf8_lossy(r.bytes()?);
                    if let Some(sessions) = &self.sessions
                        && let Some(updates) = r.optional()?
                    {
                        sessions.merge(updates);
                    }
                    if stored {
                        log(&label, format_args!("stored: {message}"));
                    } else {
                        store.count("script_uncacheable", 1);
                        log(&label, format_args!("not stored: {message}"));
                    }
                    break;
                }
            }
            Mode::Unwatched { .. } => {
                let mut w = Writer(vec![RUN_OWN]);
                w.bytes(store.dir.as_os_str().as_bytes());
                w.number(ignore.len() as u64);
                for p in &ignore {
                    w.bytes(p.as_os_str().as_bytes());
                }
                script_roots.write_target_alias(&mut w);
                let done = wire::send(&mut stream, &w.0).and_then(|()| wire::receive(&mut stream));
                let Ok(done) = done else {
                    self.return_store(store);
                    return Ok(());
                };
                let mut r = Reader(&done);
                let ran = Ran {
                    code: r.number()? as i32,
                    success: r.byte()? != 0,
                    stdout: r.optional()?.map(<[u8]>::to_vec),
                    stderr: r.optional()?.map(<[u8]>::to_vec),
                    millis: r.number()?,
                };
                let report = Report::decode(&mut r)?;
                if ran.success
                    && let Err(why) = crate::scripts_cache::record(
                        &req,
                        &script_roots,
                        &recipe,
                        &ran,
                        &report,
                        &crate::scripts_cache::ScriptChildren::default(),
                        &mut store,
                    )
                {
                    store.count("script_uncacheable", 1);
                    log(&label, format_args!("not stored: {why}"));
                }
                let _ = wire::send(&mut stream, &[0]);
            }
        }
        self.return_store(store);
        Ok(())
    }

    fn serve_compiler(&self, mut stream: &UnixStream, mut r: Reader<'_>, pid: u32) -> Result<()> {
        let tool = r.byte()? != 0;
        let spare = r.byte()? != 0;
        let cwd = PathBuf::from(os(r.bytes()?));
        let program = os(r.bytes()?);
        let mut args = Vec::new();
        for _ in 0..r.count()? {
            args.push(os(r.bytes()?));
        }
        let mut env = Env::new();
        for _ in 0..r.count()? {
            let name = os(r.bytes()?);
            env.insert(name, os(r.bytes()?));
        }
        if crate::managed::active() {
            if !crate::admission::same_umask(pid)
                || !observe::runs_this_jato(pid)
                || env.get(OsStr::new("JATO_MANAGED")).is_none_or(|v| v != "1")
            {
                return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
            }
            env.remove(OsStr::new("JATO_SESSION"));
            // When only compilers are watched, spawn_supervised installs
            // these settings at compiler launch. Under a watched Cargo
            // they have already been applied. Key the actual environment
            // in both cases without marking live tests as observed.
            if matches!(self.mode, Mode::Unwatched { .. }) {
                env.insert("JATO_OBSERVED".into(), "1".into());
                env.remove(OsStr::new("JATO_STATE_DIR"));
            }
        }
        // What a compiler starts is part of that compiler's work, and is
        // already being recorded as such. A build-script scope still allows
        // nested C compilers/assemblers to cache individually.
        if let Mode::Watched { scopes, .. } = &self.mode
            && tool
            && scopes.inside_compiler(pid)
        {
            return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
        }
        let parent = if tool {
            None
        } else if let Some(root) = self.script_root {
            // The observer's leader here is the script. Admit only a
            // descendant whose immediate parent is the same Cargo binary
            // which launched the script. A direct rustc probe stays part
            // of the script and cannot produce a separate answer.
            observe::parent(pid).filter(|&parent| {
                let Some(cargo) = observe::running(self.cargo) else {
                    return false;
                };
                if observe::running(parent) != Some(cargo) {
                    return false;
                }
                let mut here = parent;
                for _ in 0..64 {
                    if here == root {
                        return true;
                    }
                    let Some(p) = observe::parent(here) else {
                        return false;
                    };
                    here = p;
                }
                false
            })
        } else {
            self.cargo_parent(pid)
        };
        let cargo = parent.is_some();
        // A compiler a script invokes directly is part of that script.
        // It may see a temporary probe directory between creation and
        // removal. Its own manifest would mistake that intermediate state
        // for a prerequisite of the whole build. Keep one observation of
        // the complete sequence, with no separately replayable answer.
        let enclosing_script = match &self.mode {
            Mode::Watched { scopes, .. } if !cargo => scopes.enclosing_script(pid).or_else(|| {
                let root = self.script_root?;
                let mut ancestor = pid;
                for _ in 0..64 {
                    ancestor = observe::parent(ancestor)?;
                    if ancestor == root {
                        return Some((0, 0));
                    }
                }
                None
            }),
            _ => None,
        };
        if crate::managed::active() && !(cargo || tool && enclosing_script.is_some()) {
            return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
        }
        let unset = if crate::managed::active() {
            compiler_environment(&mut env)
        } else {
            0
        };
        let selected = parent.is_some_and(|pid| self.selected_by_caller(pid));
        let build_env = if selected {
            launch::for_child(&mut env, false)
        } else {
            launch::Changes::default()
        };
        // The build script in whose doing a compiler was started that is
        // none of Cargo's own.
        let under = match (&self.mode, enclosing_script) {
            (_, Some((_, u))) => u,
            (Mode::Watched { scopes, .. }, None) if !cargo => scopes.under_program(pid),
            _ => 0,
        };
        let mut before = match &self.mode {
            Mode::Watched { scopes, .. } => scopes.events(),
            _ => 0,
        };
        let request = Request {
            program,
            args,
            cwd,
            env,
            spare: spare && !tool,
        };
        let mut job = if tool {
            Job::tool(request, self.roots.path(crate::roots::TARGET))
        } else {
            Job::compiler(
                request,
                self.roots.path(crate::roots::TARGET),
                self.run_elsewhere,
            )
        };
        // Only consider the settings Cargo handed to this script. An
        // override by the script or its helpers is always a literal input.
        if tool
            && crate::managed::active()
            && let Some((script, _)) = enclosing_script
            && self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&script)
                .is_some_and(|s| s.inherited(&job.request.env))
        {
            job.native_prefix = Some(Box::default());
        }
        job.selected_by_caller = selected;
        let mut inherited_tools = false;
        if cargo && self.script_root.is_some() {
            if job.facts.compiles()
                && !job.facts.hint.as_deref().is_some_and(|out| {
                    self.roots.path(crate::roots::TARGET).is_some_and(|t| {
                        out.starts_with(t) && out.canonicalize().is_ok_and(|p| p == out)
                    })
                })
            {
                return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
            }
            if let Some(children) = self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&0)
            {
                inherited_tools = children.inherited_tools(&job.request.env);
                children.starting(&job);
            }
        }
        let original_args = job.request.args.len();
        if crate::managed::active() && !tool {
            crate::scripts_cache::managed_link(&mut job, &self.template.dir);
        }
        let linked_script = job.request.args.len() != original_args;
        // A compilation under a script's Cargo goes to the whole build
        // alone, even on a hit or a failure the script uses as an answer.
        // Tell the script before replying. A linked unit can finish
        // recording after the script has already exited.
        if cargo
            && !job.selected_by_caller
            && let Some(source) = &job.facts.source
            && let Mode::Watched { scopes, .. } = &self.mode
            && let Some((script, _)) = scopes.enclosing_script(pid)
            && let Some(children) = self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&script)
        {
            children
                .separate_compilation
                .get_or_insert_with(|| source.clone());
        }
        let mut store = self.store();
        // Cargo opens RUSTC_WRAPPER again for each compiler. An install can
        // replace it while this supervisor is still running. Only ask our
        // own executable to set up a namespace the observer can recognize.
        // A different wrapper can compile using the unmounted target path.
        if observe::runs_this_jato(pid) {
            job.enable_mount(&store.dir);
        }
        let mut launch =
            identity::Launch::for_job(&mut job, &store, unset, build_env, inherited_tools);
        let recipe = launch.recipe(&mut job, &store);
        job.settle_hidden(&store, &recipe);
        let reply = |mut stream: &UnixStream, outcome: &Outcome| {
            let mut w = Writer(vec![HIT]);
            w.number(outcome.code as u32 as u64);
            w.bytes(&outcome.stdout);
            w.bytes(&outcome.stderr);
            wire::send(&mut stream, &w.0)
        };
        let async_cargo = cargo
            && !job.tool
            && job.facts.compiles()
            && std::env::var_os("JATO_ASYNC_RECORD").is_none_or(|v| v != "0");
        let mut checked = command::UnitLookup::default();
        if !job.tool && job.facts.compiles() {
            checked.in_flight = self.in_flight.snapshot();
        }
        let mut found = match command::reuse_unit(&job, &mut store, &recipe, &mut checked) {
            Ok(found) => found,
            Err(e) => {
                log(job.name(), format_args!("lookup failed: {e:#}"));
                None
            }
        };
        if found.is_none() && !checked.wait_rlibs.is_empty() {
            let wait_for = std::mem::take(&mut checked.wait_rlibs);
            // Release the pooled store before blocking so we hold no reader
            // transaction, singleflight lock, or compute slot while waiting.
            self.return_store(store);
            let waited = self.in_flight.wait_all(&wait_for);
            store = self.store();
            store.count("pipelined_rlib_waits", 1);
            if waited.as_millis() > 0 {
                store.count("pipelined_rlib_wait_ms", waited.as_millis() as u64);
            }
            if let Mode::Watched { scopes, .. } = &self.mode {
                before = scopes.events();
            }
            checked = command::UnitLookup::default();
            found = match command::reuse_unit(&job, &mut store, &recipe, &mut checked) {
                Ok(found) => {
                    if found.is_some() {
                        store.count("pipelined_rlib_hits", 1);
                        log(
                            job.name(),
                            format_args!(
                                "hit after waiting {} ms for in-flight library archive",
                                waited.as_millis()
                            ),
                        );
                    }
                    found
                }
                Err(e) => {
                    log(job.name(), format_args!("lookup failed: {e:#}"));
                    None
                }
            };
        }
        let mut lock = None;
        if found.is_none() {
            (lock, found) = command::before_running(&job, &mut store, &recipe, &mut checked);
            if found.is_none() {
                job.settle_proof(checked.take_proof());
                job.settle_primary_proof(checked.take_primary_proof());
                job.settle_said_proof(checked.take_said_proof());
            }
        }
        let run = UnitRun {
            cargo,
            under,
            script: enclosing_script,
            before,
        };
        if let Some((outcome, manifest)) = found {
            if let Some(sessions) = &self.sessions {
                crate::misses::reused();
                sessions.hit(&job, &recipe);
            }
            self.used_unit(&job, &manifest, run, None);
            let result = reply(stream, &outcome);
            drop(lock);
            self.return_store(store);
            return result.map_err(Into::into);
        }
        // All retries, remote pulls and waits for concurrent publications
        // have finished. Only the wrapper that must run reports a miss.
        if linked_script
            && checked.miss.is_none()
            && identity::previously_uninstrumented(&mut job, &store)
        {
            checked.miss = Some("new build-script link input for native caching".into());
        }
        crate::misses::unit(&job, &recipe, checked.miss.as_deref());
        // Cargo distinguishes exit 143 from SIGTERM. A workspace
        // driver's query must report its own status to Cargo even when
        // the only observation is of individual compilations.
        if !self.clippy
            && job.selected_by_caller
            && !job.facts.compiles()
            && !job.facts.has_emit
            && (!Path::new(&job.request.program).ends_with("rustc")
                || job
                    .request
                    .args
                    .first()
                    .is_some_and(|a| !a.as_bytes().starts_with(b"-")))
        {
            job.disable_mount();
            self.return_store(store);
            return continue_compiler(stream, &job, &job.argv(), launch).map_err(Into::into);
        }
        if let Some(sessions) = &self.sessions {
            sessions.give(&job, &recipe);
        }
        // Only the outer Cargo's compilations decide whether it could
        // start its tests. A script can use a failed probe as an answer.
        let compilation = self
            .sessions
            .as_deref()
            .filter(|_| selected && !tool && job.facts.compiles());
        // Cargo may overwrite a metadata file as soon as its compiler
        // exits. Keep the wrapper alive until observation and staging
        // finish. Only a direct compilation can get this early reply.
        let finish = |mut stream: &UnixStream,
                      store: &mut Store,
                      lock: &mut _,
                      ran: &Ran,
                      report: &Report| {
            if !ran.success
                && let Some(sessions) = compilation
            {
                sessions.compiler_failed();
            }
            let mut sent = None;
            let mut reply = || {
                if let Some(slot) = StagedUnit::take(&self.recorders.staged) {
                    let _ = wire::send(&mut stream, &[0]);
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    sent = Some(slot);
                    log(job.name(), "metadata captured before index publication");
                }
            };
            let recording = if async_cargo && job.selected_by_caller && job.facts.metadata_only() {
                command::Recording::Metadata(lock, &mut reply)
            } else {
                command::Recording::Unit(lock)
            };
            let recorded = command::finish(&job, store, &recipe, ran, report, recording);
            if recorded.is_ok()
                && let Some(sessions) = &self.sessions
            {
                sessions.keep(&job, &recipe, &report.state);
            }
            (recorded, sent)
        };
        match &self.mode {
            Mode::Watched {
                scopes,
                in_place_edit,
                ..
            } => {
                // Inside a build that is recorded whole, every compilation is.
                command::choose(&job, &mut store, &recipe, true, *in_place_edit);
                let argv = job.argv();
                let mut w = launch.prefix(RUN);
                w.number(argv.len() as u64);
                for arg in &argv {
                    w.bytes(arg.as_bytes());
                }
                // Whether to wait for a processor before running it (and which lane).
                w.0.push(slot_kind(&job));
                // And the directory to start it with on a descriptor, if any.
                w.optional(job.held().map(|dir| dir.as_os_str().as_bytes()));
                let mounted = job.mounted();
                w.optional(mounted.map(|(real, _)| real.as_os_str().as_bytes()));
                w.optional(mounted.map(|(_, mp)| mp.as_os_str().as_bytes()));
                let effective_state = if observe::fast_library(&store.dir).is_some() {
                    job.facts.incremental.as_ref().map(|inc| {
                        if let Some((real, mp)) = mounted
                            && let Ok(rel) = inc.strip_prefix(real)
                        {
                            mp.join(rel)
                        } else {
                            inc.clone()
                        }
                    })
                } else {
                    None
                };
                w.optional(effective_state.as_deref().map(|p| p.as_os_str().as_bytes()));
                if job.hide_byte() != 0 {
                    w.0.push(job.hide_byte());
                }
                store.count(job.counter("miss"), 1);
                let scope = if job.tool {
                    OutputScope::Tool
                } else {
                    OutputScope::Compiler
                };
                let in_flight = self.in_flight.track(job.expected_rlib());
                scopes.begin(pid, job.observer(&store), scope);
                let mut done =
                    wire::send(&mut stream, &w.0).and_then(|()| wire::receive(&mut stream));
                let mut seen = None;
                // The compiler was not told where its target directory is,
                // and nobody has heard of what it made of that. Where its
                // output shows that it went by the name it was given, or
                // it went looking above the mountpoint, it runs again as
                // Cargo would have run it. What the first run examined is
                // no part of the second.
                while let Ok([asked]) = done.as_deref() {
                    let asked = *asked;
                    if asked == 3 {
                        // The compiler has written its dep-info, and every
                        // macro has run. What this process reads of its
                        // sources nobody takes for the build's reading.
                        let said = wire::receive(&mut stream).unwrap_or_default();
                        let knows = match (job.hide(), said.split_first_chunk::<4>()) {
                            (Some(hide), Some((child, line))) => {
                                let child = u32::from_le_bytes(*child);
                                // A number from a process that counts its
                                // processes another way names another one.
                                let ours = std::fs::read_to_string(format!("/proc/{child}/status"))
                                    .is_ok_and(|status| {
                                        status.lines().any(|line| {
                                            line.strip_prefix("PPid:").is_some_and(|parent| {
                                                parent.trim().parse() == Ok(pid)
                                            })
                                        })
                                    });
                                match serde_json::from_slice::<serde_json::Value>(line) {
                                    Ok(message) if ours => command::knows_mount(
                                        child,
                                        &message,
                                        &job.request.cwd,
                                        hide,
                                        job.facts.partial_remap_scope,
                                    ),
                                    _ => command::Knows::Name(
                                        "its compiler could not be looked at".to_owned(),
                                    ),
                                }
                            }
                            _ => command::Knows::Name(
                                "its compiler could not be looked at".to_owned(),
                            ),
                        };
                        done = wire::send(&mut stream, &knows.said())
                            .and_then(|()| wire::receive(&mut stream));
                        continue;
                    }
                    if asked == TOOL_CHECK {
                        let over = wire::receive(&mut stream).unwrap_or_default();
                        let wrapper_retry = over.first().copied().unwrap_or(1) != 0;
                        let first = scopes.end(pid).unwrap_or_default();
                        let retry_action: Option<(bool, String)> =
                            if job.tool || !job.facts.compiles() {
                                let why = if wrapper_retry {
                                    Some(if job.tool {
                                        "output exceeded mount capture buffer".to_owned()
                                    } else {
                                        "probe output named mountpoint or exceeded capture buffer"
                                            .to_owned()
                                    })
                                } else if let Some((real, mp)) = job.mounted() {
                                    command::tool_needs_unmount(&first, real, mp)
                                } else {
                                    None
                                };
                                why.map(|w| (true, w))
                            } else if let Some((real, mp)) = job.mounted() {
                                command::rustc_lib_path_retry(
                                    &first,
                                    real,
                                    mp,
                                    job.roots.path(crate::roots::WORK),
                                    &job.request.cwd,
                                    &argv,
                                    wrapper_retry,
                                )
                            } else {
                                None
                            };
                        if let Some((unmount, why)) = retry_action {
                            log(
                                job.name(),
                                format_args!(
                                    "retrying {}: {why}",
                                    if unmount {
                                        if job.tool {
                                            "tool unmounted"
                                        } else if !job.facts.compiles() {
                                            "probe unmounted"
                                        } else {
                                            "unmounted"
                                        }
                                    } else {
                                        "with original LD_LIBRARY_PATH"
                                    }
                                ),
                            );
                            if let Some((real, _)) = job.mounted() {
                                command::clear_made(&first, real);
                            }
                            let reply = if unmount {
                                job.disable_mount();
                                let retry = job.argv();
                                let mut reply = Writer(vec![1]);
                                reply.number(retry.len() as u64);
                                for arg in &retry {
                                    reply.bytes(arg.as_bytes());
                                }
                                reply.0
                            } else {
                                vec![2]
                            };
                            scopes.begin(pid, job.observer(&store), scope);
                            done = wire::send(&mut stream, &reply)
                                .and_then(|()| wire::receive(&mut stream));
                        } else {
                            seen = Some(first);
                            done = wire::send(&mut stream, &[0])
                                .and_then(|()| wire::receive(&mut stream));
                        }
                        break;
                    }
                    let first = scopes.end(pid).unwrap_or_default();
                    let cleared = |first: &Report| {
                        if let Some((real, _)) = job.mounted() {
                            command::clear_made(first, real);
                        }
                    };
                    let answer = match asked {
                        2 => {
                            let artifacts = wire::receive(&mut stream).unwrap_or_default();
                            let left = first.incomplete.as_deref().and_then(observe::left_how);
                            let turned = if let Some(left) = left {
                                Some(command::Turned::Named(left.to_owned()))
                            } else {
                                job.hide().and_then(|hide| {
                                    command::wrote_mount(&artifacts, &job.request.cwd, hide)
                                })
                            };
                            // A compiler that made something else than
                            // another checkout's, and nothing else against
                            // it: what it made is kept before it goes, to
                            // compare its next run with. The process that
                            // ran it says what it said.
                            let mut first = first;
                            if turned.as_ref().is_some_and(command::Turned::differs)
                                && job.hide().is_some_and(|hide| hide.twice)
                                && let Ok(said) = wire::send(&mut stream, &[ASKS_WHAT_IT_SAID])
                                    .and_then(|()| wire::receive(&mut stream))
                                && let Ok(ran) = command::Ran::heard(&mut Reader(&said))
                            {
                                command::first_look(&job, &mut store, &recipe, &ran, &mut first);
                            }
                            let why = turned.map(command::Turned::why);
                            match why {
                                None => {
                                    if let Some(hide) = job.hide()
                                        && let Err(why) = command::adopt(&store, hide, &mut first)
                                    {
                                        log(
                                            job.name(),
                                            format_args!(
                                                "what another checkout's compiler made is not put in the place of what this one made: {why}"
                                            ),
                                        );
                                    }
                                    seen = Some(first);
                                    0
                                }
                                Some(why) => {
                                    cleared(&first);
                                    job.went_real(&store, &recipe, true, &why);
                                    if command::restate_own_state(&job, &store) {
                                        store.count("state_restated", 1);
                                    }
                                    1
                                }
                            }
                        }
                        named => {
                            let why = wire::receive(&mut stream).unwrap_or_default();
                            let why = String::from_utf8_lossy(&why);
                            cleared(&first);
                            job.went_real(&store, &recipe, named != 0, &why);
                            if command::restate_own_state(&job, &store) {
                                store.count("state_restated", 1);
                            }
                            0
                        }
                    };
                    if seen.is_none() {
                        scopes.begin(pid, job.observer(&store), scope);
                    }
                    done = wire::send(&mut stream, &[answer])
                        .and_then(|()| wire::receive(&mut stream));
                    if seen.is_some() {
                        break;
                    }
                }
                let mut report = seen.or_else(|| scopes.end(pid)).unwrap_or_default();
                let Ok(done) = done else {
                    // The wrapper went away mid-compilation: the build was stopped.
                    self.unusable("a compiler was interrupted");
                    self.return_store(store);
                    return Ok(());
                };
                let mut r = Reader(&done);
                let ran = Ran {
                    code: r.number()? as i32,
                    success: r.byte()? != 0,
                    stdout: r.optional()?.map(<[u8]>::to_vec),
                    stderr: r.optional()?.map(<[u8]>::to_vec),
                    millis: r.number()?,
                };
                command::waited(
                    &job,
                    &mut store,
                    std::time::Duration::from_millis(r.number()?),
                );
                if job.hidden() {
                    match r.0 {
                        [command::KEPT_AND_SAID] => (),
                        [1] => job.left_unsaid(),
                        _ => job.stay_real(),
                    }
                }
                // For a successful rustc compilation started by Cargo itself
                // (not by a build script probe, which may delete its temp
                // output directory right after rustc exits), release Cargo
                // immediately so downstream crates start with zero
                // critical-path wait while we hash, stage, and commit the unit
                // in the background. The supervisor joins recorders before
                // publishing the whole build.
                job.name_dep_outputs(&ran, &mut report);
                job.keep_in_few_pieces(&ran, &report);
                let async_record = async_cargo
                    && ran.success
                    && job.facts.emits_link
                    && report.incomplete.is_none()
                    && !report.network;
                if async_record {
                    // Verify every absent path right at compiler exit before
                    // waking Cargo, so files created by subsequently scheduled
                    // crates cannot cause spurious "appeared while it ran"
                    // rejections while this unit stages in the background.
                    for (path, access) in &mut report.paths {
                        if access.kind.missing()
                            && !access.written
                            && !access.removed
                            && !access.created
                            && !access.appeared
                            && !access.same_miss(path, &std::fs::symlink_metadata(path))
                        {
                            access.appeared = true;
                        }
                    }
                    report.absent_verified = true;
                    let _ = wire::send(&mut stream, &[0]);
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    drop(in_flight);
                    let mut slot = self.recorders.acquire();
                    let result = std::thread::scope(|scope| {
                        if store.supports_clones()
                            && let Some(target) = job.roots.path(crate::roots::TARGET)
                        {
                            let written = report.paths.iter().filter_map(|(path, access)| {
                                (access.written && !access.removed).then_some(path.as_path())
                            });
                            if let Some((file, len)) = linked_program(target, written) {
                                let _ = std::thread::Builder::new()
                                    .spawn_scoped(scope, move || start_link_writeback(file, len));
                            }
                        }
                        command::finish(
                            &job,
                            &mut store,
                            &recipe,
                            &ran,
                            &report,
                            command::Recording::Linked(&mut lock, &mut slot),
                        )
                    });
                    let recorded = match result {
                        Ok(manifest) => {
                            self.used_unit(&job, &manifest, run, Some(&report));
                            Some((report, manifest))
                        }
                        Err(why) => {
                            self.declined_unit(&job, cargo, &report, &why);
                            None
                        }
                    };
                    drop(lock);
                    if let Some((report, manifest)) = recorded
                        && job.facts.incremental.is_some()
                    {
                        slot.resume();
                        let left = command::Left::Seen(&report.state, &manifest);
                        command::keep_state(&job, &mut store, &recipe, left, Some(ran.millis));
                    }
                } else {
                    let (recorded, sent) = finish(stream, &mut store, &mut lock, &ran, &report);
                    let recorded = match recorded {
                        Ok(manifest) => {
                            self.used_unit(&job, &manifest, run, Some(&report));
                            Some((report, manifest))
                        }
                        // A build goes on after a command that failed where
                        // the failure was an answer: a build script asking
                        // whether something compiles. And a build script's
                        // compiler whose result cannot be kept did what it
                        // did all the same. Either way it was the build's
                        // doing, as it would have been without a record of
                        // its own.
                        Err(_) if job.tool || !ran.success => {
                            if let Some((script_pid, _)) =
                                enclosing_script.filter(|(pid, _)| *pid != 0)
                            {
                                scopes.absorb_into(script_pid, report);
                            } else {
                                scopes.absorb(report, under);
                            }
                            None
                        }
                        // A Rust compilation that worked but cannot be
                        // reused leaves nothing to say what it depended on.
                        Err(why) => {
                            self.declined_unit(&job, cargo, &report, &why);
                            None
                        }
                    };
                    drop(lock);
                    drop(in_flight);
                    if sent.is_none() {
                        let _ = wire::send(&mut stream, &[0]);
                    }
                    // Cargo has its answer and goes on. What the compiler
                    // saved for a next time is kept meanwhile.
                    if let Some((report, manifest)) = recorded {
                        let _slot = self.recorders.acquire();
                        let left = command::Left::Seen(&report.state, &manifest);
                        command::keep_state(&job, &mut store, &recipe, left, Some(ran.millis));
                    }
                }
            }
            Mode::Unwatched { .. } => {
                let run = command::choose(&job, &mut store, &recipe, false, false);
                let (run, argv, mut watch) = job.compiler_invocation(run);
                let compiles = slot_kind(&job);
                let held = job.held().map(|dir| dir.as_os_str().as_bytes());
                let mounted = job.mounted();
                let mount_real = mounted.map(|(real, _)| real.as_os_str().as_bytes());
                let mount_mp = mounted.map(|(_, mp)| mp.as_os_str().as_bytes());
                match run {
                    Run::Continued if watch.is_none() && compilation.is_none() => {
                        log(job.name(), "left to rustc, unwatched and unrecorded");
                        store.count("continued", 1);
                        drop(lock);
                        let _ = continue_compiler(stream, &job, &argv, launch);
                    }
                    Run::Seeding | Run::Continued => {
                        if run == Run::Continued {
                            drop(lock.take());
                            log(job.name(), "left to rustc, unwatched and unrecorded");
                        } else {
                            log(
                                job.name(),
                                "left to rustc, unwatched and unrecorded; the state it saves is kept",
                            );
                        }
                        store.count("continued", 1);
                        let since = std::time::SystemTime::now();
                        let run_started = std::time::Instant::now();
                        let mut w = launch.prefix(SEED);
                        w.number(argv.len() as u64);
                        for arg in &argv {
                            w.bytes(arg.as_bytes());
                        }
                        w.0.push(compiles);
                        w.optional(held);
                        w.optional(mount_real);
                        w.optional(mount_mp);
                        let in_flight = self.in_flight.track(job.expected_rlib());
                        let done =
                            wire::send(&mut stream, &w.0).and_then(|()| wire::receive(&mut stream));
                        drop(in_flight);
                        if let Ok(msg) = &done
                            && let Some(status @ (0 | 1)) = msg.first().copied()
                        {
                            if status == 0
                                && let Some(sessions) = compilation
                            {
                                sessions.compiler_failed();
                            }
                            job.finish_dep_outputs(watch.as_mut(), status == 1);
                        }
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        // Closing the inotify queue can wait for readers.
                        // Cargo can already use the finished file.
                        drop(watch);
                        if let Ok(done) = done {
                            let mut r = Reader(&done);
                            let success = r.byte().unwrap_or(0) != 0;
                            let mut waited_ms = 0u64;
                            if let Ok(w_ms) = r.number() {
                                waited_ms = w_ms;
                                command::waited(
                                    &job,
                                    &mut store,
                                    std::time::Duration::from_millis(w_ms),
                                );
                            }
                            if success && run == Run::Seeding {
                                let compile_ms = run_started
                                    .elapsed()
                                    .as_millis()
                                    .saturating_sub(u128::from(waited_ms))
                                    as u64;
                                let _slot = self.recorders.acquire();
                                command::keep_state(
                                    &job,
                                    &mut store,
                                    &recipe,
                                    command::Left::Since(since),
                                    Some(compile_ms),
                                );
                            }
                        }
                        drop(lock);
                    }
                    Run::Recorded => {
                        store.count(job.counter("miss"), 1);
                        let async_ok = async_cargo && job.facts.emits_link;
                        let obs = job.observer(&store);
                        let mut w = launch.prefix(RUN_OWN);
                        w.number(argv.len() as u64);
                        for arg in &argv {
                            w.bytes(arg.as_bytes());
                        }
                        w.0.push(compiles);
                        w.optional(held);
                        w.optional(mount_real);
                        w.optional(mount_mp);
                        w.0.push(async_ok.into());
                        w.bytes(store.dir.as_os_str().as_bytes());
                        w.number(obs.ignore.len() as u64);
                        for p in &obs.ignore {
                            w.bytes(p.as_os_str().as_bytes());
                        }
                        w.number(obs.unlisted.len() as u64);
                        for p in &obs.unlisted {
                            w.bytes(p.as_os_str().as_bytes());
                        }
                        w.optional(obs.state.as_deref().map(|p| p.as_os_str().as_bytes()));
                        let said = w.0.len();
                        obs.roots.write_target_alias(&mut w);
                        let mut proof = None;
                        match job.hide_byte() {
                            0 => (),
                            hide if w.0.len() == said => {
                                proof = job.proof_said();
                                let follows = proof.as_ref().map_or(0, |_| command::PROOF_FOLLOWS);
                                w.0.push(hide | follows);
                            }
                            _ => job.stay_real(),
                        }
                        // Cargo can start a downstream library as soon as
                        // this wrapper relays the metadata notification.
                        // Keep the archive pending through any compiler retry.
                        let in_flight = self.in_flight.track(job.expected_rlib());
                        let done = wire::send(&mut stream, &w.0)
                            .and_then(|()| match &proof {
                                Some(proof) => wire::send(&mut stream, proof),
                                None => Ok(()),
                            })
                            .and_then(|()| wire::receive(&mut stream));
                        let Ok(mut done) = done else {
                            drop(lock);
                            self.return_store(store);
                            return Ok(());
                        };
                        // The compiler made something else than another
                        // checkout's: what it made is still there, and is
                        // kept before the process takes it away and runs
                        // the compiler where its workspace is. The state
                        // it saved is that compiler's to start from.
                        let mut kept_first = false;
                        while done == [FIRST_RUN] {
                            let next = wire::receive(&mut stream).and_then(|said| {
                                let mut r = Reader(&said);
                                if let Ok(ran) = Ran::heard(&mut r)
                                    && let Ok(why) = r.bytes().map(<[u8]>::to_vec)
                                    && let Ok(mut first) = Report::decode(&mut r)
                                    && !kept_first
                                {
                                    kept_first = true;
                                    command::first_look(
                                        &job, &mut store, &recipe, &ran, &mut first,
                                    );
                                    job.went_real(
                                        &store,
                                        &recipe,
                                        true,
                                        &String::from_utf8_lossy(&why),
                                    );
                                    if command::restate_own_state(&job, &store) {
                                        store.count("state_restated", 1);
                                    }
                                }
                                wire::send(&mut stream, &[1])?;
                                wire::receive(&mut stream)
                            });
                            let Ok(next) = next else {
                                drop(lock);
                                self.return_store(store);
                                return Ok(());
                            };
                            done = next;
                        }
                        drop(in_flight);
                        let mut r = Reader(&done);
                        let ran = Ran::heard(&mut r)?;
                        let waited_ms = r.number()?;
                        let mut report = Report::decode(&mut r)?;
                        if r.0.is_empty() {
                            // Nobody says the directory was kept from the
                            // compiler.
                            job.stay_real();
                        } else if let went @ 1.. = r.byte()? {
                            let why = String::from_utf8_lossy(r.bytes()?).into_owned();
                            if !kept_first {
                                job.went_real(&store, &recipe, went == 2, &why);
                            }
                        } else if r.bytes().is_err() || r.0 != [command::KEPT_AND_SAID] {
                            // Nor that it was given the variable.
                            job.left_unsaid();
                        }
                        job.name_dep_outputs(&ran, &mut report);
                        job.keep_in_few_pieces(&ran, &report);
                        command::waited(
                            &job,
                            &mut store,
                            std::time::Duration::from_millis(waited_ms),
                        );
                        if async_ok
                            && ran.success
                            && report.incomplete.is_none()
                            && !report.network
                            && report.absent_verified
                        {
                            let _ = wire::send(&mut stream, &[0]);
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            let mut slot = self.recorders.acquire();
                            let recorded = command::finish(
                                &job,
                                &mut store,
                                &recipe,
                                &ran,
                                &report,
                                command::Recording::Linked(&mut lock, &mut slot),
                            );
                            drop(lock);
                            if let Ok(manifest) = recorded
                                && job.facts.incremental.is_some()
                            {
                                slot.resume();
                                command::keep_state(
                                    &job,
                                    &mut store,
                                    &recipe,
                                    command::Left::Seen(&report.state, &manifest),
                                    Some(ran.millis),
                                );
                            }
                        } else {
                            let (recorded, sent) =
                                finish(stream, &mut store, &mut lock, &ran, &report);
                            drop(lock);
                            if sent.is_none() {
                                let _ = wire::send(&mut stream, &[0]);
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                            }
                            if let Ok(manifest) = recorded {
                                let _slot = self.recorders.acquire();
                                command::keep_state(
                                    &job,
                                    &mut store,
                                    &recipe,
                                    command::Left::Seen(&report.state, &manifest),
                                    Some(ran.millis),
                                );
                            }
                        }
                    }
                }
            }
        }
        self.return_store(store);
        Ok(())
    }
}

/// Fast path for the usual workspace target. Cargo resolves settings that
/// might move it, including config includes, quoted keys and CLI overrides.
fn may_configure_output(request: &Request, target_known: bool, cli_only: bool) -> Result<bool> {
    let moves_output = |s: &str| {
        s.contains("build-dir")
            || (!target_known && s.contains("target-dir"))
            || s.contains("include")
            || s.contains('\\')
    };
    let mut metadata = false;
    let mut args = request.args.iter().take_while(|s| *s != "--");
    while let Some(arg) = args.next() {
        let value = if arg == "--config" {
            args.next().map(OsString::as_os_str)
        } else {
            arg.as_bytes()
                .strip_prefix(b"--config=")
                .map(OsStr::from_bytes)
        };
        let Some(value) = value else { continue };
        if let Ok(file) = request.cwd.join(value).metadata() {
            // Calling metadata on a FIFO could consume its only message.
            anyhow::ensure!(
                file.is_file(),
                "Cargo must read its own configuration stream"
            );
            metadata = true;
        } else {
            metadata |= value.to_str().is_none_or(moves_output);
        }
    }
    if metadata || cli_only {
        return Ok(metadata);
    }
    let home = request
        .env
        .get(OsStr::new("CARGO_HOME"))
        .map(|p| request.cwd.join(p))
        .or_else(|| {
            request
                .env
                .get(OsStr::new("HOME"))
                .map(|p| Path::new(p).join(".cargo"))
        });
    let dirs = request
        .cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(home);
    for dir in dirs {
        if let Some((_, text)) = crate::settings::read(&dir)?
            && moves_output(&text)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct CargoDirs {
    work: Option<PathBuf>,
    target: Option<PathBuf>,
    build: Option<PathBuf>,
}

impl CargoDirs {
    fn roots(&self) -> Roots {
        Roots {
            work: self.work.as_deref().and_then(Root::new),
            target: self.target.as_deref().and_then(Root::target),
        }
    }
}

/// Use the same location rules as the build. A private dev target lives
/// beside the cache and ignores Cargo's configured target directory.
pub(crate) fn check_storage(args: &[OsString], dev: bool) -> Result<bool> {
    let cache = crate::cache_dir()?;
    let mut request = Request::current(&crate::cargo_program()?.0, args)?;
    if dev {
        let parent = cache
            .parent()
            .context("the cache needs a parent directory")?;
        request.env.insert("CARGO_TARGET_DIR".into(), parent.into());
        request
            .env
            .insert("CARGO_BUILD_BUILD_DIR".into(), parent.into());
    }
    let Ok((dirs, _)) = locate(&request, dev) else {
        // Only a failed filesystem check warrants a cloning warning.
        // Let Cargo report configuration and manifest errors itself.
        crate::cas::require_clones([cache.as_path(), &request.cwd])?;
        return Ok(false);
    };
    let workspace = dirs.work.as_deref().unwrap_or(&request.cwd);
    crate::cas::require_clones(
        [cache.as_path(), workspace]
            .into_iter()
            .chain(dirs.target.as_deref())
            .chain(dirs.build.as_deref()),
    )?;
    Ok(true)
}

/// Resolve the target before checking its cache or acquiring its build lock.
fn locate(request: &Request, private_target: bool) -> Result<(CargoDirs, Vec<usize>)> {
    let args = &request.args;
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut target = None;
    let mut manifest = None;
    let mut options = args[..end].iter().enumerate();
    while let Some((i, arg)) = options.next() {
        let (flag, inline) = crate::cargo_option(arg);
        let slot = match flag {
            b"--target-dir" => &mut target,
            b"--manifest-path" => &mut manifest,
            _ => continue,
        };
        if let Some(value) = inline {
            *slot = Some((PathBuf::from(value), vec![i]));
        } else if let Some((j, value)) = options.next() {
            *slot = Some((PathBuf::from(value), vec![i, j]));
        }
    }
    let (target, skipped) = target.map_or((None, Vec::new()), |(path, at)| (Some(path), at));
    let short_env = request.env.get(OsStr::new("CARGO_TARGET_DIR"));
    let changes_cwd = args[..end].iter().any(|a| a.as_bytes().starts_with(b"-C"));
    let target_known = target.is_some() || short_env.is_some();
    // A managed command pins both directories to the same known path.
    // Its command-line build.build-dir needs no metadata subprocess.
    let managed = private_target || crate::managed::active();
    let build_env = if managed {
        short_env
    } else {
        request.env.get(OsStr::new("CARGO_BUILD_BUILD_DIR"))
    };
    // Even with both paths set, --config can override the build directory.
    // Let Cargo expand templates and tell us if it supports build-dir at all.
    let cli_only = target_known && build_env.is_some();
    let configured =
        !managed && (may_configure_output(request, target_known, cli_only)? || build_env.is_some());
    // An embedded manifest is its own workspace. Cargo also chooses a
    // separate default target for it, even inside an ordinary package.
    let script = manifest
        .as_ref()
        .is_some_and(|(path, _)| path.extension().is_some_and(|ext| ext == "rs"));
    let (work, target, build) = if changes_cwd || configured || script {
        let mut cmd = Command::new(&request.program);
        cmd.current_dir(&request.cwd).env_clear().envs(&request.env);
        // Metadata has no --target-dir. Cargo gives its short environment
        // spelling the same precedence and resolves it from the effective cwd.
        if let Some(path) = target {
            cmd.env("CARGO_TARGET_DIR", path);
        }
        let (mut cmd, _) = crate::cargo_metadata(cmd, args)?;
        let out = cmd.output()?;
        anyhow::ensure!(
            out.status.success(),
            "cargo metadata could not locate the target directory"
        );
        #[derive(serde::Deserialize)]
        struct Location {
            workspace_root: PathBuf,
            target_directory: PathBuf,
            build_directory: Option<PathBuf>,
        }
        let location: Location = serde_json::from_slice(&out.stdout)?;
        (
            Some(location.workspace_root),
            Some(location.target_directory),
            if managed {
                build_env.map(|p| request.cwd.join(p))
            } else {
                location.build_directory
            },
        )
    } else {
        let start = match &manifest {
            Some((path, _)) => request.cwd.join(path).parent().map(Path::to_owned),
            None => Some(request.cwd.clone()),
        };
        let work = start.as_deref().and_then(crate::roots::workspace_above);
        let target = target
            .as_deref()
            .or_else(|| short_env.map(Path::new))
            .or_else(|| {
                request
                    .env
                    .get(OsStr::new("CARGO_BUILD_TARGET_DIR"))
                    .map(Path::new)
            })
            .map(|p| request.cwd.join(p).components().collect::<PathBuf>())
            .or_else(|| work.as_ref().map(|w| w.join("target")));
        (work, target, build_env.map(|p| request.cwd.join(p)))
    };
    Ok((
        CargoDirs {
            work,
            target,
            build,
        },
        skipped,
    ))
}

pub(crate) fn terminal_size() -> Option<libc::winsize> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &raw mut size) } != 0 {
        return None;
    }
    Some(size)
}

/// A terminal pair for a child's diagnostics, so Cargo behaves as it does
/// when run directly: colours, progress and a width for the compiler.
fn terminal() -> Option<(OwnedFd, OwnedFd)> {
    let size = terminal_size()?;
    let (mut master, mut slave) = (0, 0);
    let made = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            &raw const size,
        )
    };
    if made != 0 {
        return None;
    }
    unsafe {
        for fd in [master, slave] {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        // Pass bytes through as they are: no newline translation on the
        // way to the real terminal, which does its own.
        let mut mode: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave, &raw mut mode) == 0 {
            mode.c_oflag &= !libc::OPOST;
            libc::tcsetattr(slave, libc::TCSANOW, &raw const mode);
        }
        Some((OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)))
    }
}

/// Words Cargo starts a line with to say what it is doing.
const PROGRESS: &[&str] = &[
    "Compiling",
    "Checking",
    "Building",
    "Running",
    "Fresh",
    "Documenting",
    "Blocking",
    "Locking",
    "Downloading",
    "Downloaded",
    "Adding",
    "Updating",
    "Dirty",
];

/// What kind of line Cargo printed.
#[derive(PartialEq)]
enum Line {
    Progress,
    Finished,
    Other,
}

/// Text without what sets its colour and weight on a terminal, and
/// without what makes part of it a link there.
pub(crate) fn unstyled(text: &[u8]) -> Cow<'_, [u8]> {
    if memchr::memchr(0x1b, text).is_none() {
        return Cow::Borrowed(text);
    }
    let mut plain = Vec::with_capacity(text.len());
    let mut bytes = text.iter().copied().peekable();
    while let Some(b) = bytes.next() {
        if b == 0x1b && bytes.peek() == Some(&b'[') {
            for c in bytes.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if b == 0x1b && bytes.peek() == Some(&b']') {
            // Up to a bell, or to an escape and a backslash.
            while let Some(c) = bytes.next() {
                if c == 0x07 || (c == 0x1b && bytes.next_if_eq(&b'\\').is_some()) {
                    break;
                }
            }
        } else {
            plain.push(b);
        }
    }
    Cow::Owned(plain)
}

/// What a terminal would show of a line, which is the text after the last
/// return to the start of the line, and what kind of line it is.
fn shown(line: &[u8]) -> (&[u8], Line) {
    let shown = line.rsplit(|b| *b == b'\r').find(|part| part.len() > 1);
    let shown = shown.unwrap_or(line);
    if !matches!(shown.first(), Some(b' ' | 0x1b)) {
        return (shown, Line::Other);
    }
    let plain = unstyled(shown);
    let text = String::from_utf8_lossy(&plain);
    let word = text.trim_start().split(' ').next().unwrap_or_default();
    let kind = if !text.starts_with(' ') {
        Line::Other
    } else if PROGRESS.contains(&word) {
        Line::Progress
    } else if word == "Finished" {
        Line::Finished
    } else {
        Line::Other
    };
    (shown, kind)
}

/// Whether `path` ends with `suffix` on a path-component boundary.
pub(crate) fn path_ends_with_components(path: &Path, suffix: &Path) -> bool {
    let mut p_rev = path.components().rev();
    let mut matched = false;
    for sc in suffix.components().rev() {
        matched = true;
        if p_rev.next() != Some(sc) {
            return false;
        }
    }
    matched
}

/// Format a `TARGET`-relative path the same way Cargo displays `Executable ...`
/// paths on stderr: relative to `cwd` when `target` is under `cwd`, otherwise
/// full `target.join(rel)`.
fn format_target_rel(target: &Path, cwd: &Path, rel: &Path) -> PathBuf {
    if let Ok(prefix) = target.strip_prefix(cwd) {
        return if prefix.as_os_str().is_empty() {
            rel.to_path_buf()
        } else {
            prefix.join(rel)
        };
    }
    if let Ok(canon_cwd) = std::fs::canonicalize(cwd) {
        let canon_tgt = canonical_target(target);
        if let Ok(prefix) = canon_tgt.strip_prefix(&canon_cwd) {
            return if prefix.as_os_str().is_empty() {
                rel.to_path_buf()
            } else {
                prefix.join(rel)
            };
        }
    }
    target.join(rel)
}

/// Resolve the `TARGET`-relative output path behind a Cargo
/// `Executable <label> (<raw_path>)` stderr line from either the restoring
/// run's target prefix (already unmarked by `Roots::unmark`) or the restored
/// `Manifest`'s recorded `TARGET` outputs.
fn resolve_replayed_target_rel(
    raw_path: &Path,
    target: &Path,
    manifest: &Manifest,
) -> Option<PathBuf> {
    if raw_path.is_absolute() {
        if let Ok(rel) = raw_path.strip_prefix(target)
            && !rel.as_os_str().is_empty()
        {
            return Some(rel.to_path_buf());
        }
        let canon_tgt = canonical_target(target);
        if let Ok(rel) = raw_path.strip_prefix(&canon_tgt)
            && !rel.as_os_str().is_empty()
        {
            return Some(rel.to_path_buf());
        }
    }
    let mut best: Option<(&Path, usize, usize, bool)> = None;
    for out in &manifest.outputs {
        if out.root != crate::roots::TARGET {
            continue;
        }
        let comps = out.path.components().count();
        if comps == 0 || (comps < 2 && raw_path != out.path) {
            continue;
        }
        if !path_ends_with_components(raw_path, &out.path) {
            continue;
        }
        let key = (comps, out.path.as_os_str().len(), (out.mode & 0o111) != 0);
        if best.is_none_or(|(_, bc, bl, be)| key > (bc, bl, be)) {
            best = Some((out.path.as_path(), key.0, key.1, key.2));
        }
    }
    if let Some((rel, _, _, _)) = best {
        return Some(rel.to_path_buf());
    }
    if raw_path.is_relative()
        && let Ok(rest) = raw_path.strip_prefix("target")
        && !rest.as_os_str().is_empty()
        && target.join(rest).is_file()
    {
        return Some(rest.to_path_buf());
    }
    None
}

/// Rewrite Cargo's `  Executable <label> (<path>)` line on a whole-build
/// restore so `<path>` points into the restoring run's `target` directory
/// (relative to `cwd` when inside `cwd`, else absolute), preserving ANSI
/// styling on `Executable` when present.
fn rewrite_executable_line(
    line: &[u8],
    target: &Path,
    cwd: &Path,
    manifest: &Manifest,
) -> Option<Vec<u8>> {
    let mut body_len = line.len();
    if body_len > 0 && line[body_len - 1] == b'\n' {
        body_len -= 1;
        if body_len > 0 && line[body_len - 1] == b'\r' {
            body_len -= 1;
        }
    }
    let body = &line[..body_len];
    let eol = &line[body_len..];
    let plain_body = unstyled(body);
    let trimmed = plain_body.trim_ascii_start();
    if !trimmed.starts_with(b"Executable ") || !trimmed.ends_with(b")") {
        return None;
    }
    let open = memchr::memmem::rfind(body, b" (")?;
    let close = body.iter().rposition(|&b| b == b')')?;
    if close <= open + 2 {
        return None;
    }
    let raw_inner = unstyled(&body[open + 2..close]);
    let raw_path = Path::new(OsStr::from_bytes(&raw_inner));
    let rel = resolve_replayed_target_rel(raw_path, target, manifest)?;
    let shown = format_target_rel(target, cwd, &rel);
    let shown_bytes = shown.as_os_str().as_bytes();
    let mut out = Vec::with_capacity(body.len() + shown_bytes.len() + eol.len());
    out.extend_from_slice(&body[..open + 2]);
    out.extend_from_slice(shown_bytes);
    out.extend_from_slice(&body[close..]);
    out.extend_from_slice(eol);
    Some(out)
}

/// Cargo styles these labels on a terminal. A short rustc warning starts
/// with its location, even when Cargo read it from an earlier compilation
/// that used a different message format.
fn plain_label(line: &[u8]) -> bool {
    if line.starts_with(b"warning:") || (line.starts_with(b"  Executable ") && line.ends_with(b")"))
    {
        return true;
    }
    let Some(at) = memchr::memmem::find(line, b": warning: ") else {
        return false;
    };
    let mut location = line[..at].rsplitn(3, |b| *b == b':');
    let number = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
    location.next().is_some_and(number)
        && location.next().is_some_and(number)
        && location.next().is_some_and(|name| !name.is_empty())
}

/// Cargo omits build script warnings, warning summaries and executable
/// lists in quiet mode. They are separate from the compiler diagnostics
/// that even a quiet build must print. Keep the files on a hit, but ask
/// Cargo to supply the transcript if it cannot be replayed in this mode.
fn replay_display(job: &Job, stderr: &[u8]) -> Option<CargoDisplay> {
    let display = cargo_display(job)?;
    // A pipe may have received plain text which the next terminal expects
    // in colour. Reuse the files and let Cargo supply the missing styling.
    if display.colour && stderr.split(|b| *b == b'\n').any(plain_label) {
        return None;
    }
    // The completion line distinguishes a regular successful Cargo
    // transcript. A quiet one may be empty even with script warnings.
    let regular = stderr.rsplit(|b| *b == b'\n').any(|line| {
        memchr::memmem::find(line, b"Finished").is_some() && shown(line).1 == Line::Finished
    });
    if !display.quiet {
        return regular.then_some(display);
    }
    (!regular
        || stderr
            .split_inclusive(|b| *b == b'\n')
            .all(|line| shown(line).1 != Line::Other))
    .then_some(display)
}

/// What Cargo would print for a build in which nothing had to be done,
/// taken from what it printed when everything was. Lines that report
/// progress go; diagnostics and the summary stay, with the time it took
/// this time. Apply the caller's colour setting to the summary even
/// where the build was recorded without a terminal. When `target_ctx` is provided, Cargo `Executable ... (<path>)`
/// lines are rewritten to the restoring run's target directory and `cwd`.
#[cfg(test)]
fn replayed(recorded: &[u8], elapsed: f64, quiet: bool, colour: bool) -> Vec<u8> {
    replayed_for(recorded, elapsed, quiet, colour, None)
}

fn replayed_for(
    recorded: &[u8],
    elapsed: f64,
    quiet: bool,
    colour: bool,
    target_ctx: Option<(&Path, &Path, &Manifest)>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(recorded.len());
    for line in recorded.split_inclusive(|b| *b == b'\n') {
        let (shown, kind) = shown(line);
        // Without what erased a progress bar that is not drawn this time.
        let shown = shown.strip_prefix(b"\x1b[K").unwrap_or(shown);
        match kind {
            Line::Progress => (),
            Line::Finished => {
                if !quiet && let Some(at) = memchr::memmem::rfind(shown, b" in ") {
                    let plain = unstyled(&shown[..at]);
                    let said = plain.trim_ascii_start();
                    let said = said.strip_prefix(b"Finished").unwrap_or(said);
                    out.extend_from_slice(if colour {
                        b"\x1b[1m\x1b[92m    Finished\x1b[0m"
                    } else {
                        b"    Finished"
                    });
                    out.extend_from_slice(said);
                    out.extend_from_slice(format!(" in {elapsed:.2}s\n").as_bytes());
                }
            }
            Line::Other => {
                let rendered = if colour {
                    Cow::Borrowed(shown)
                } else {
                    unstyled(shown)
                };
                if let Some((target, cwd, manifest)) = target_ctx
                    && let Some(rewritten) =
                        rewrite_executable_line(&rendered, target, cwd, manifest)
                {
                    out.extend_from_slice(&rewritten);
                } else {
                    out.extend_from_slice(&rendered);
                }
            }
        }
    }
    out
}

struct CargoDisplay {
    quiet: bool,
    colour: bool,
}

#[derive(Clone, Copy)]
enum Colour {
    Always,
    Never,
    Auto,
}

impl Colour {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    fn enabled(self, env: impl Fn(&str) -> Option<OsString>) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => {
                let set = |name| env(name).is_some_and(|v| !v.is_empty());
                if set("NO_COLOR") {
                    return false;
                }
                if set("CLICOLOR_FORCE") {
                    return true;
                }
                if !io::stderr().is_terminal() {
                    return false;
                }
                match env("CLICOLOR") {
                    Some(v) if v == "0" => false,
                    Some(v) if !v.is_empty() => true,
                    _ => env("TERM").is_some_and(|term| term != "dumb") || env("CI").is_some(),
                }
            }
        }
    }
}

fn cargo_display(job: &Job) -> Option<CargoDisplay> {
    let env = |name: &str| job.request.env.get(OsStr::new(name)).cloned();
    let mut cli = None;
    let mut colour = None;
    let mut settings = Terminal::default();
    let mut args = job.request.args.iter();
    while let Some(arg) = args.next() {
        let bytes = arg.as_bytes();
        if bytes == b"--" {
            break;
        }
        if bytes == b"--color" {
            colour = Some(Colour::parse(args.next()?.to_str()?)?);
            continue;
        }
        if let Some(value) = bytes.strip_prefix(b"--color=") {
            colour = Some(Colour::parse(std::str::from_utf8(value).ok()?)?);
            continue;
        }
        let setting = if bytes == b"--config" {
            args.next().and_then(|v| v.to_str())
        } else {
            arg.to_str().and_then(|s| s.strip_prefix("--config="))
        };
        if let Some(text) = setting {
            let table = text.parse::<toml::Table>().ok()?;
            let update = Terminal::from_table(&table)?;
            settings = update.or(settings);
            continue;
        }
        if bytes == b"--quiet" {
            cli = Some(true);
        }
        if bytes == b"--verbose" {
            cli = Some(false);
        }
        if let Some(flags) = bytes.strip_prefix(b"-") {
            for &c in flags {
                match c {
                    b'q' => cli = Some(true),
                    b'v' => cli = Some(false),
                    b'r' => (),
                    _ => break,
                }
            }
        }
        if crate::takes_value(arg) {
            args.next();
        }
    }
    settings.resolve(&job.request.cwd, cli, colour, env)
}

/// Terminal settings have independent precedence. Leave verbose output
/// and conflicting defaults to Cargo.
#[derive(Default)]
struct Terminal {
    quiet: Option<bool>,
    verbose: Option<bool>,
    colour: Option<Colour>,
}

impl Terminal {
    fn from_table(table: &toml::Table) -> Option<Self> {
        let Some(term) = table.get("term") else {
            return Some(Self::default());
        };
        let term = term.as_table()?;
        let flag = |name: &str| match term.get(name) {
            Some(value) => value.as_bool().map(Some),
            None => Some(None),
        };
        Some(Self {
            quiet: flag("quiet")?,
            verbose: flag("verbose")?,
            colour: match term.get("color") {
                Some(v) => Some(Colour::parse(v.as_str()?)?),
                None => None,
            },
        })
    }

    fn or(self, other: Self) -> Self {
        Self {
            quiet: self.quiet.or(other.quiet),
            verbose: self.verbose.or(other.verbose),
            colour: self.colour.or(other.colour),
        }
    }

    fn resolve(
        self,
        cwd: &Path,
        cli: Option<bool>,
        colour: Option<Colour>,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Option<CargoDisplay> {
        let flag = |name| match env(name) {
            Some(v) => v.to_str()?.parse::<bool>().ok().map(Some),
            None => Some(None),
        };
        let mut settings = self.or(Self {
            quiet: flag("CARGO_TERM_QUIET")?,
            verbose: flag("CARGO_TERM_VERBOSE")?,
            colour: match (colour, env("CARGO_TERM_COLOR")) {
                (None, Some(v)) => Some(Colour::parse(v.to_str()?)?),
                _ => None,
            },
        });
        if cli == Some(false) {
            return None;
        }
        settings.colour = colour.or(settings.colour);
        for dir in crate::cargo_config_dirs(cwd) {
            if settings.colour.is_some()
                && (cli.is_some() || (settings.quiet.is_some() && settings.verbose.is_some()))
            {
                break;
            }
            if let Some((_, text)) = crate::read_cargo_config(&dir).ok()? {
                let table = text.parse::<toml::Table>().ok()?;
                settings = settings.or(Self::from_table(&table)?);
            }
        }
        if cli.is_none() && settings.verbose.unwrap_or(false) {
            return None;
        }
        Some(CargoDisplay {
            quiet: cli.or(settings.quiet).unwrap_or(false),
            colour: settings.colour.unwrap_or(Colour::Auto).enabled(env),
        })
    }
}

/// A Cargo command made ready to be looked up.
struct Prepared {
    verified_markers: Option<std::collections::HashSet<PathBuf>>,
    dirs: CargoDirs,
    job: Job,
    store: Store,
    recipe: crate::scan::Digest,
}

impl Prepared {
    fn require_shared_target_checks(&mut self) {
        self.job.mixed_target = Some(self.recipe);
        self.recipe = self.job.recipe();
    }
}

fn prepare_session(
    cmd: &Command,
    name: &str,
    only_if_verification_required: bool,
    dev_launch: Option<&mut launch::Plan>,
) -> Result<Option<Prepared>> {
    command::started();
    if std::env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        || std::env::var_os("JATO_SESSION").is_some()
        || !observe::available()
    {
        return Ok(None);
    }
    let mut env: Env = command::own_environment().collect();
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => env.insert(name.to_owned(), value.to_owned()),
            None => env.remove(name),
        };
    }
    let mut request = Request {
        program: cmd.get_program().to_owned(),
        args: cmd.get_args().map(OsStr::to_owned).collect(),
        cwd: std::env::current_dir()?,
        env,
        spare: false,
    };
    let (dirs, skipped) = match locate(&request, false) {
        Ok(location) => location,
        Err(e) => {
            log(name, format_args!("leaving the target to Cargo: {e:#}"));
            return Ok(None);
        }
    };
    // We can only verify or replace Cargo's freshness markers under the
    // target lock. The compiler wrapper still handles individual requests.
    if let (Some(target), Some(build)) = (&dirs.target, &dirs.build)
        && target != build
        && (!build.starts_with(target)
            || !canonical_target(build).starts_with(canonical_target(target)))
    {
        log(
            name,
            "leaving freshness in a separate build directory to Cargo",
        );
        return Ok(None);
    }
    let roots = dirs.roots();
    // Without whole builds Cargo can normally run without observation.
    // A shared target still needs freshness checks. Register the first
    // use of a new external target so it can take the usual route later.
    // Escaped targets and targets with old unverified executables need
    // their fingerprints checked even in the original workspace.
    if only_if_verification_required
        && !command::declares_env(&request.env)
        && !crate::toolchain::verify_units(&request)
        && (dirs.target.is_none() || roots.target.is_some())
        && !dirs.target.as_deref().is_some_and(|target| {
            let dir = canonical_target(target);
            if command::legacy_target(&dir) {
                return true;
            }
            match WorkspaceUse::probe(dirs.work.as_deref(), &dir) {
                WorkspaceUse::Mixed => true,
                WorkspaceUse::Same => false,
                WorkspaceUse::New(_) => dirs.work.as_ref().is_some_and(|w| !dir.starts_with(w)),
            }
        })
    {
        return Ok(None);
    }
    // Where a build is shown is no part of which build it is. Cargo has
    // the compilers colour their diagnostics whether or not it will show
    // them in colour, and shows those of a crate it finds up to date as
    // they were laid out when the crate was compiled, however wide the
    // terminal was then.
    let mut salt = Vec::new();
    // Whether the command stops before running what it built is a property
    // of the build, wherever the option stands. Keep all verbosity flags
    // literal. Collapsing them can hide an invalid combination from Cargo.
    let end = request
        .args
        .iter()
        .position(|a| a == "--")
        .unwrap_or(request.args.len());
    let mut skipped = skipped;
    for (i, arg) in request.args[..end].iter().enumerate() {
        if arg == "--no-run" {
            salt.push(b'n');
            skipped.push(i);
        }
    }
    let mut store = match Store::open() {
        Ok(store) => store,
        Err(e) => {
            log(name, format_args!("no cache: {e:#}"));
            return Ok(None);
        }
    };
    if let Some(plan) = dev_launch {
        plan.select(&store, &mut request.env);
    }
    let mut job = Job::build(request, name, roots, salt);
    job.facts.skipped = skipped;
    crate::scratch::maintain(&mut store, false, true);
    let recipe = job.recipe();
    Ok(Some(Prepared {
        verified_markers: None,
        dirs,
        job,
        store,
        recipe,
    }))
}

/// Cargo can build in paths which cannot be safely marked in cached text.
/// Keep the locked location for target accounting independently of replay.
struct LockedTarget {
    exported: Option<std::fs::File>,
    _guard: crate::ofd_lock::OfdLock,
    _writers: crate::index::TargetWriters,
    canonical: PathBuf,
    unmarked: bool,
    owner: Option<[u8; 32]>,
    counting: std::cell::Cell<Option<crate::sweep::Counting>>,
    sessions: Option<Arc<crate::managed::Sessions>>,
}

impl Drop for LockedTarget {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            WorkspaceUse::note_owner(&self.canonical, owner);
        }
    }
}

fn sweep_root(target: &Path, unmarked: bool) -> Option<&Path> {
    target.parent()?;
    // Only extend automatic tracking to directories Cargo has marked.
    // A command may have failed before creating the requested target.
    if unmarked
        && !std::fs::symlink_metadata(target.join("CACHEDIR.TAG")).is_ok_and(|meta| meta.is_file())
    {
        return None;
    }
    Some(target)
}

impl LockedTarget {
    fn count_sessions(&self, store: &Store) {
        self.counting.set(
            sweep_root(&self.canonical, self.unmarked)
                .and_then(|target| crate::sweep::Counting::start(target, store)),
        );
    }

    fn sweep_usage(
        &self,
        store: &mut Store,
        after: SweepAfter,
    ) -> Option<crate::cas::TargetUsage<'_>> {
        let target = sweep_root(&self.canonical, self.unmarked)?;
        crate::sweep::maybe_sweep_target(target, store, after, self.counting.take())
    }
}

/// Serialize concurrent whole-build operations targeting the exact same
/// `target/` directory so simultaneous `jato cargo build` calls never race restoring
/// or unlinking files in place, and the second immediately hits the cache
/// entry the first just recorded.
///
/// Skipped when already nested inside an active `JATO_SESSION` (e.g. a build
/// script invoking `jato`) to prevent self-deadlock.
fn lock_target(
    prepared: &mut Prepared,
    name: &str,
    begun: Instant,
) -> Result<Option<LockedTarget>> {
    lock_target_as(prepared, name, begun, None)
}

fn lock_target_as(
    prepared: &mut Prepared,
    name: &str,
    begun: Instant,
    physical: Option<&Path>,
) -> Result<Option<LockedTarget>> {
    if std::env::var_os("JATO_SESSION").is_some() {
        return Ok(None);
    }
    // Cargo may use paths that cannot be relocated in recorded output.
    // Those are still real, shared targets for locking and reporting.
    let Some(target) = prepared.dirs.target.as_deref() else {
        return Ok(None);
    };
    let canonical = canonical_target(target);
    let store = &mut prepared.store;
    let job = &prepared.job;
    // Two private namespaces can have the same spelling of a target.
    // They must not wait for each other, nor share a writer lease.
    let identity = physical.unwrap_or(&canonical);
    let offset =
        crate::ofd_lock::key_offset("jato target lock v1", identity.as_os_str().as_bytes());
    let dir = store.dir.clone();
    let before_lock = Instant::now();
    let lease = crate::ofd_lock::OfdLock::lock_with_wait_hook(&dir, "targets", offset, || {
        store.flush();
        log(
            name,
            "waiting for another jato build in this target directory",
        );
    });
    let lock_time = before_lock.elapsed();
    // The key was computed before admission. A caller may have replaced
    // a target link while this process waited for its former destination.
    anyhow::ensure!(
        job.roots
            .target
            .as_ref()
            .is_none_or(|r| r.resolved() == canonical)
            && (!matches!(lease, Ok((_, true))) || canonical_target(target) == canonical),
        "target directory changed while locking {}. Run the command again",
        target.display(),
    );
    let state = match &lease {
        Ok((_, true)) => "contended",
        Ok((_, false)) => "uncontended",
        Err(_) => "unavailable",
    };
    let command = crate::subcommand(&job.request.args).map_or(name, |(_, sub)| sub);
    crate::why::begin_target(
        &dir,
        identity,
        prepared.dirs.work.as_deref().unwrap_or(&job.request.cwd),
        command,
    );
    crate::why::build_event(
        name,
        &format!(
            "build setup_ms={} target_lock_ms={} target_lock={state}",
            before_lock.duration_since(begun).as_millis(),
            lock_time.as_millis()
        ),
    );
    let unmarked = job.roots.path(crate::roots::TARGET).is_none();
    let (lock, _) = match lease {
        Ok(lease) => lease,
        Err(e)
            if unmarked
                || job.verify_target_units()
                || (prepared.dirs.work.is_some()
                    && WorkspaceUse::probe(prepared.dirs.work.as_deref(), &canonical)
                        == WorkspaceUse::Mixed) =>
        {
            return Err(e).context("cannot lock the target to verify Cargo freshness");
        }
        Err(_) => return Ok(None),
    };
    if unmarked {
        crate::why::build_event(
            name,
            "checking Cargo freshness in a target whose path cannot be relocated",
        );
    }
    let owner = if prepared.dirs.work.is_some() {
        match WorkspaceUse::probe(prepared.dirs.work.as_deref(), &canonical) {
            WorkspaceUse::New(id) => Some(id),
            WorkspaceUse::Same => None,
            WorkspaceUse::Mixed => {
                if let Err(e) = WorkspaceUse::mark_mixed(&canonical) {
                    log(name, format_args!("cannot mark shared target: {e}"));
                }
                crate::why::build_event(
                    name,
                    "checking Cargo freshness in a target shared between workspaces or declared environments",
                );
                prepared.require_shared_target_checks();
                None
            }
        }
    } else {
        None
    };
    Ok(Some(LockedTarget {
        exported: None,
        _guard: lock,
        _writers: crate::index::TargetWriters::begin(),
        canonical,
        unmarked,
        owner,
        counting: Default::default(),
        sessions: None,
    }))
}

fn continue_build(
    job: &Job,
    store: &mut Store,
    recipe: &crate::scan::Digest,
    cache: &mut LookupCache,
) -> std::result::Result<command::Start, command::ContinuationMiss> {
    match command::continue_from_cached(job, store, recipe, Some(cache)) {
        Err(miss)
            if matches!(
                miss.reason,
                "left_to_cargo_no_prior"
                    | "left_to_cargo_evicted"
                    | "left_to_cargo_unreadable"
                    | "left_to_cargo_no_parts"
            ) =>
        {
            command::rest_on(job, store, recipe).ok_or(miss)
        }
        result => result,
    }
}

// The last failed candidate can still be rescued by rest_on. Report
// only the caller's decision, independently of delegation counters.
fn report_continuation_miss(name: &str, miss: &command::ContinuationMiss, delegate: bool) {
    let (decision, action) = if delegate {
        ("delegated the populated target to Cargo", "delegate")
    } else {
        ("verifying the populated target", "verify")
    };
    let reason = miss.reason;
    let detail = format!(
        "action={action} entry=build stage={}{}",
        miss.stage, miss.fields
    );
    let line = format!("{decision} ({reason}) {detail}");
    crate::why::build_event(name, &line);
    if delegate {
        log(
            name,
            format_args!(
                "the target is already built ({reason}): leaving this build to Cargo {detail}"
            ),
        );
    } else {
        log(name, line);
    }
}

fn finish_hit(
    job: &Job,
    store: &mut Store,
    target_lock: Option<&LockedTarget>,
    begun: Instant,
    lookup_done: Instant,
) {
    let replied = Instant::now();
    let usage = target_lock.and_then(|target| target.sweep_usage(store, SweepAfter::Hit));
    let swept = Instant::now();
    let busy = store.settle_build(usage);
    let finished = Instant::now();
    crate::why::build_event(
        job.name(),
        &format!(
            "whole-build completion total_ms={} after_lookup_ms={} reply_ms={} sweep_ms={} settle_ms={} maintenance_busy={busy}",
            finished.duration_since(begun).as_millis(),
            finished.duration_since(lookup_done).as_millis(),
            replied.duration_since(lookup_done).as_millis(),
            swept.duration_since(replied).as_millis(),
            finished.duration_since(swept).as_millis(),
        ),
    );
}

fn display_build(
    job: &Job,
    outcome: &Outcome,
    manifest: &Manifest,
    display: CargoDisplay,
    begun: Instant,
    output: Option<&std::fs::File>,
) -> Result<()> {
    // Cargo reports each artifact it did not have to rebuild.
    let fresh =
        String::from_utf8_lossy(&outcome.stdout).replace("\"fresh\":false", "\"fresh\":true");
    match output {
        Some(mut file) => file.write_all(fresh.as_bytes())?,
        None => io::stdout().write_all(fresh.as_bytes())?,
    }
    let elapsed = begun.elapsed().as_secs_f64();
    let target_ctx = job
        .roots
        .path(crate::roots::TARGET)
        .map(|target| (target, job.request.cwd.as_path(), manifest));
    io::stderr().write_all(&replayed_for(
        &outcome.stderr,
        elapsed,
        display.quiet,
        display.colour,
        target_ctx,
    ))?;
    Ok(())
}

/// Managed execution cannot exec over the process holding the
/// transaction. Wait even when running without an observer.
fn live_cargo(mut cmd: Command) -> Result<i32> {
    let mut child = cmd.spawn().context("starting managed Cargo")?;
    let stops = pass_stops_to(child.id());
    Ok(command::exit_code(wait_for(&mut child, stops)?))
}

/// Live tests need to be free to start their own observer. Watch only
/// the script and split out native tools using that same listener, just
/// as we split them out under a watched Cargo. Linux will not attach a
/// second listener to a tool that is already under observation.
pub(crate) fn managed_script(
    req: &crate::scripts_cache::ScriptRequest,
    roots: &Roots,
    directory: &Path,
    recipe: &crate::scan::Digest,
    sessions: Option<Arc<crate::managed::Sessions>>,
) -> Result<Option<(i32, Result<String, String>)>> {
    let socket = &req.env[OsStr::new("JATO_SESSION")];
    let mut cmd = Command::new(&req.binary);
    cmd.args(&req.args).env_clear().envs(&req.env);
    let Ok(listener) = address(socket).and_then(|addr| UnixListener::bind_addr(&addr)) else {
        return Ok(None);
    };
    let Ok(mut store) = Store::open_at(directory.to_owned()) else {
        return Ok(None);
    };
    let mut ignore = vec![directory.to_owned()];
    ignore.extend(crate::roots::own_jato_paths().iter().cloned());
    let config = observe::Config {
        roots: roots.clone(),
        fast: None,
        ignore,
        unlisted: Vec::new(),
        state: None,
        programs_in: None,
        vouched: Default::default(),
        mount: None,
        shown: None,
        predecessors: None,
        recheck: None,
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let begun = Instant::now();
    let cargo = std::os::unix::process::parent_id();
    let Ok((child, session)) = observe::spawn_script(&mut cmd, config, socket.to_str(), cargo)
    else {
        return Ok(None);
    };
    drop(cmd);
    let shared = Arc::new(SharedStamps::for_cargo());
    store.set_shared_stamps(shared.clone());
    let server = Server {
        script_root: Some(child.id()),
        sessions,
        clippy: false,
        run_elsewhere: false,
        mode: Mode::Watched {
            scopes: session.scopes(),
            parts: Box::new(Mutex::new(Parts::starting_from(None))),
            in_place_edit: false,
        },
        roots: roots.clone(),
        cargo,
        stores: Mutex::new(Vec::new()),
        shared,
        template: store.for_worker(),
        stop: AtomicBool::new(false),
        recorders: Recorders::new(),
        in_flight: InFlightRlibs::default(),
        script_children: Mutex::new([(0, crate::scripts_cache::ScriptChildren::of(req))].into()),
    };
    let ran = std::thread::scope(|scope| {
        scope.spawn(|| server.connections(listener, scope));
        let result = crate::scripts_cache::wait_script(child, begun);
        server.stop.store(true, Ordering::Release);
        let _ = address(socket).and_then(|addr| UnixStream::connect_addr(&addr));
        result
    })?;
    let mut report = session.finish();
    server.shared.join_sync();
    Store::flush_pool(&mut server.stores.lock().unwrap());
    if let Mode::Watched { parts, .. } = server.mode
        && let Some(why) = parts.into_inner().unwrap().unusable
    {
        report.incomplete = Some(why);
    }
    let children = server
        .script_children
        .into_inner()
        .unwrap()
        .remove(&0)
        .unwrap();
    let result = crate::scripts_cache::record(
        req, roots, recipe, &ran, &report, &children, &mut store,
    )
    .map(|m| {
        let mut line = format!(
            "ran {} ms, {} inputs, {} outputs, reused {} of {} native commands",
            ran.millis,
            m.inputs.len(),
            m.outputs.len(),
            children.reused,
            children.parts.len().saturating_sub(children.nested)
        );
        if children.nested > 0 {
            line.push_str(&format!(
                ", reused {} of {} nested compiler requests",
                children.nested_hits, children.nested
            ));
        }
        line
    });
    store.flush();
    Ok(Some((ran.code, result)))
}

pub(crate) fn managed(
    mut cmd: Command,
    checkout: &mut crate::managed::Checkout,
    reuse: crate::managed::Reuse,
    sessions: Arc<crate::managed::Sessions>,
) -> Result<i32> {
    use crate::managed::Reuse;
    checkout.attach(&mut cmd)?;
    if reuse == Reuse::Live {
        return live_cargo(cmd);
    }
    let (shell, literal) = crate::managed::environment::start(
        &std::env::current_dir()?,
        &cmd.get_args().map(OsStr::to_owned).collect::<Vec<_>>(),
    );
    let begun = Instant::now();
    let mut launch = launch::Plan::new(reuse, literal);
    let Some(mut prepared) = prepare_session(&cmd, "cargo", false, Some(&mut launch))? else {
        return live_cargo(cmd);
    };
    let mut lock = lock_target_as(
        &mut prepared,
        "cargo",
        begun,
        Some(&checkout.physical_target()),
    )?;
    let Some(target) = lock.as_mut().filter(|t| !t.unmarked) else {
        return live_cargo(cmd);
    };
    anyhow::ensure!(
        target.canonical == checkout.target(),
        "Cargo resolved a different managed target"
    );
    launch.cargo.command(&mut cmd);
    target.sessions = Some(sessions);
    let quiet = cargo_display(&prepared.job).is_some_and(|d| d.quiet);
    let _shell = crate::misses::shell(&checkout.root, quiet, shell);
    target.exported = checkout
        .export
        .as_ref()
        .map(|e| e.messages.try_clone())
        .transpose()?;
    let reports = |job: &Job| {
        let (action, args) = crate::subcommand(&job.request.args)
            .map(|(i, name)| (name, &job.request.args[i + 1..]))
            .unwrap_or(("", &[]));
        let has = |key: &[u8]| {
            args.iter()
                .take_while(|a| *a != "--")
                .any(|a| crate::cargo_option(a).0 == key)
        };
        crate::misses::start(
            &checkout.root,
            quiet,
            action == "test",
            checkout.target() != checkout.physical_target(),
            (action == "build" || action == "test" && has(b"--no-run"))
                && checkout.export.is_none()
                && has(b"--message-format")
                && !has(b"--manifest-path"),
        )
    };
    if reuse == Reuse::Compilers {
        let _reports = reports(&prepared.job);
        // Cargo owns test and program execution. Its compiler invocations
        // can still be answered by their complete individual manifests.
        let live_test =
            crate::subcommand(&prepared.job.request.args).is_some_and(|(at, action)| {
                action == "test"
                    && !crate::builds_only(action, &prepared.job.request.args[at + 1..])
            });
        let status = supervise_unwatched(cmd, prepared.job, prepared.store, Some(target), None)?;
        if live_test
            && status == 101
            && STOPPED.load(Ordering::Acquire) == 0
            && let Some(sessions) = &target.sessions
            && let Err(error) = sessions.save_test_compilers()
        {
            log(
                "dev",
                format_args!("could not retain test compiler state: {error:#}"),
            );
        }
        return Ok(launch.finish(status));
    }
    let Prepared {
        job, store, recipe, ..
    } = &mut prepared;
    // A miss at any stage, including a missing CAS object, gets the same
    // empty target as the first invocation. Never borrow parts of another
    // command or ask Cargo to trust a restored timestamp on an edit.
    let mut lookup = LookupCache::new(&job.roots);
    let previous = checkout.root.join("previous/target");
    if let Some(export) = &checkout.export {
        lookup.export = Some((export.destination.clone(), previous));
    } else {
        lookup.previous = Some(previous);
    }
    match command::reuse_cached(job, store, recipe, &mut lookup) {
        Ok(Some((outcome, manifest))) => {
            if let Some(display) = replay_display(job, &outcome.stderr) {
                let found = Instant::now();
                display_build(
                    job,
                    &outcome,
                    &manifest,
                    display,
                    begun,
                    target.exported.as_ref(),
                )?;
                finish_hit(job, store, Some(target), begun, found);
                checkout.direct = lookup.direct.take();
                crate::misses::reused();
                return Ok(launch.finish(outcome.code));
            }
        }
        Ok(None) => (),
        Err(e) => log("managed", format_args!("snapshot declined: {e:#}")),
    }
    let _reports = reports(job);
    crate::misses::unit(job, recipe, lookup.miss.as_deref());
    checkout.reset()?;
    crate::why::build_event("managed", "Cargo is planning in an empty private target");
    match supervise_once(cmd, prepared, "cargo", begun, None, Some(target))? {
        Supervised::Ran(code) => Ok(launch.finish(code)),
        Supervised::Unwatched(mut cmd) => {
            checkout.reset()?;
            checkout.attach(&mut cmd)?;
            live_cargo(cmd)
        }
        Supervised::Doubted(_) => bail!("could not verify a build from an empty target"),
    }
}

/// Run a Cargo command that only builds, or fill in what it would build.
pub fn build(cmd: Command, name: &str) -> Result<i32> {
    let begun = Instant::now();
    let timed = crate::cargo_timings(cmd.get_args());
    let disabled = timed || std::env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0");
    let (units_only, only_verify) = if disabled && !timed {
        let args: Vec<_> = cmd.get_args().map(OsStr::to_owned).collect();
        match crate::subcommand(&args).map(|(_, sub)| sub) {
            Some("build" | "b") => (true, false),
            Some("check" | "c" | "clippy") => (false, false),
            _ => (false, true),
        }
    } else {
        (false, false)
    };
    let Some(mut prepared) = prepare_session(&cmd, name, only_verify, None)? else {
        return command::passthrough(cmd);
    };
    let target_lock = lock_target(&mut prepared, name, begun)?;
    // Keep watching a first build in an external target as before:
    // the observer can reuse scripts there and track nested compilers.
    let first_external = target_lock.as_ref().is_some_and(|target| {
        target.owner.is_some()
            && prepared
                .dirs
                .work
                .as_ref()
                .is_some_and(|work| !target.canonical.starts_with(work))
    });
    if units_only
        && !first_external
        // A first build has no freshness markers to verify, even with
        // a custom compiler. Check this under the target lock.
        && (!prepared.job.verify_target_units()
            || target_lock.as_ref().is_some_and(|lock| {
                command::target_dir_is_empty(&lock.canonical)
            }))
        && !target_lock.as_ref().is_some_and(|t| t.unmarked)
    {
        return supervise_unwatched(
            cmd,
            prepared.job,
            prepared.store,
            target_lock.as_ref(),
            None,
        );
    }
    if disabled || target_lock.as_ref().is_some_and(|t| t.unmarked) {
        return match supervise(cmd, prepared, name, begun, None, target_lock.as_ref())? {
            Supervised::Ran(code) => Ok(code),
            Supervised::Unwatched(cmd) => {
                drop(target_lock);
                command::passthrough(cmd)
            }
            Supervised::Doubted(_) => bail!("Cargo could not verify the build after a retry"),
        };
    }
    let Prepared {
        job, store, recipe, ..
    } = &mut prepared;
    let mut cache = LookupCache::new(&job.roots);
    match command::reuse_cached(job, store, recipe, &mut cache) {
        Ok(Some((outcome, manifest))) => {
            let lookup_done = Instant::now();
            let Some(display) = replay_display(job, &outcome.stderr) else {
                crate::why::build_event(name, "leaving changed diagnostic presentation to Cargo");
                return supervise_unwatched(
                    cmd,
                    prepared.job,
                    prepared.store,
                    target_lock.as_ref(),
                    None,
                );
            };
            display_build(job, &outcome, &manifest, display, begun, None)?;
            finish_hit(job, store, target_lock.as_ref(), begun, lookup_done);
            return Ok(outcome.code);
        }
        Ok(None) => (),
        Err(e) => log(name, format_args!("lookup failed: {e:#}")),
    }
    // On an edit, verify the files already in place before asking Cargo
    // to recompile. An unverified target can contain another build's
    // fingerprints even in the same workspace.
    if !job.verify_target_units()
        && command::mostly_built_cached(job, store, recipe, Some(&mut cache))
    {
        let continued = continue_build(job, store, recipe, &mut cache);
        match continued {
            Ok(start) => {
                return match supervise(
                    cmd,
                    prepared,
                    name,
                    begun,
                    Some(start),
                    target_lock.as_ref(),
                )? {
                    Supervised::Ran(code) => Ok(code),
                    Supervised::Unwatched(cmd) => {
                        drop(target_lock);
                        command::passthrough(cmd)
                    }
                    Supervised::Doubted(_) => bail!("a build from nothing cannot be in doubt"),
                };
            }
            // The unobserved path cannot tell that Cargo is about to
            // reuse an unlinted dependency as a primary package.
            Err(miss) if job.clippy_no_deps() || !command::leave_to_cargo(miss.reason) => {
                report_continuation_miss(name, &miss, false);
            }
            Err(miss) => {
                report_continuation_miss(name, &miss, true);
                store.count("build_left_to_cargo", 1);
                store.count(miss.reason, 1);
                store.settle();
                return supervise_unwatched(
                    cmd,
                    prepared.job,
                    prepared.store,
                    target_lock.as_ref(),
                    None,
                );
            }
        }
    }
    match make(
        cmd,
        prepared,
        name,
        begun,
        Some(&mut cache),
        target_lock.as_ref(),
    )? {
        Supervised::Ran(code) => Ok(code),
        Supervised::Unwatched(cmd) => {
            drop(target_lock);
            command::passthrough(cmd)
        }
        Supervised::Doubted(_) => bail!("a build from nothing cannot be in doubt"),
    }
}

/// Consecutive wall-clock phases, rather than the sum of overlapping
/// compiler workers. A failed or doubted pass gets its own line too.
struct AfterCargo<'a> {
    name: &'a str,
    start: Instant,
    last: Instant,
    phases: String,
}

impl AfterCargo<'_> {
    /// The recorder threads have exited. Time the index sync separately.
    fn finish_recorders(&mut self, server: &Server) {
        self.mark("join_recorders");
        server.shared.join_sync();
        self.mark("join_sync");
    }

    fn flush_stores(&mut self, server: &Server) {
        use std::fmt::Write;
        let mut stores =
            std::mem::take(&mut *server.stores.lock().unwrap_or_else(|e| e.into_inner()));
        let stats = Store::flush_pool(&mut stores);
        drop(stores);
        self.mark("flush_stores");
        let _ = write!(
            self.phases,
            " flush_pending={} flush_batches={} flush_wait_ms={} flush_failed_batches={}",
            stats.pending,
            stats.batches,
            stats.wait.as_millis(),
            stats.failed
        );
        if stats.skipped != 0 {
            let _ = write!(
                self.phases,
                " flush_skipped_recency_batches={}",
                stats.skipped
            );
        }
    }

    fn finish(&mut self, target_lock: Option<&LockedTarget>, store: &mut Store) {
        let usage = target_lock.and_then(|target| target.sweep_usage(store, SweepAfter::Cargo));
        self.mark("sweep");
        let busy = store.settle_build(usage);
        self.mark("settle");
        if busy {
            self.phases.push_str(" maintenance_busy=true");
        }
    }

    fn mark(&mut self, phase: &str) {
        use std::fmt::Write;
        let now = Instant::now();
        let _ = write!(
            self.phases,
            " {phase}_ms={}",
            now.duration_since(self.last).as_millis()
        );
        self.last = now;
    }
}

impl Drop for AfterCargo<'_> {
    fn drop(&mut self) {
        let message = format!(
            "after Cargo post_cargo_ms={}{}",
            self.start.elapsed().as_millis(),
            self.phases
        );
        crate::why::build_event(self.name, &message);
        log(self.name, message);
    }
}

fn note_cargo_exit(
    name: &str,
    cargo_started: Instant,
    status: std::process::ExitStatus,
) -> AfterCargo<'_> {
    let start = Instant::now();
    crate::why::build_event(
        name,
        &format!(
            "Cargo ran cargo_ms={} exit={}",
            start.duration_since(cargo_started).as_millis(),
            command::exit_code(status)
        ),
    );
    AfterCargo {
        name,
        start,
        last: start,
        phases: String::new(),
    }
}

/// Let Cargo execute the command once, with its original arguments and
/// streams. Only compiler invocations can be answered from the cache.
/// Cargo owns its profile locks. Keep no Jato target lock while running
/// user programs, which may themselves start another build.
pub(crate) fn cargo_execution(cmd: Command) -> Result<i32> {
    match prepare_session(&cmd, "cargo", false, None) {
        Ok(Some(prepared)) => {
            // The kernel listener follows Cargo through every exec. It
            // cannot be detached at the first test, and Cargo can still
            // start compilers later. Only an explicit request to rely on
            // Cargo's freshness decisions may omit the outer observer.
            // Keep the supervisor and each compiler's own observation.
            let target = if std::env::var_os("JATO_OBSERVE").is_some_and(|v| v == "compilers") {
                log(
                    "cargo",
                    "using Cargo freshness for live execution, observing compilers only",
                );
                None
            } else {
                prepared.dirs.target.as_deref()
            };
            supervise_unwatched(cmd, prepared.job, prepared.store, None, target)
        }
        Ok(None) => command::passthrough(cmd),
        Err(e) => {
            log("cargo", format_args!("leaving execution to Cargo: {e:#}"));
            command::passthrough(cmd)
        }
    }
}

/// Leave Cargo's streams intact. Its compiler wrappers use the supervisor
/// to share file digests and record compilations on a bounded worker pool.
fn supervise_unwatched(
    mut cmd: Command,
    mut job: Job,
    mut store: Store,
    target_lock: Option<&LockedTarget>,
    live_target: Option<&Path>,
) -> Result<i32> {
    let socket = format!(
        "jato-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let listener =
        match address(OsStr::new(&socket)).and_then(|addr| UnixListener::bind_addr(&addr)) {
            Ok(listener) => listener,
            Err(_) => {
                drop(store);
                return if crate::managed::active() {
                    live_cargo(cmd)
                } else {
                    command::passthrough(cmd)
                };
            }
        };
    cmd.env("JATO_SESSION", &socket);
    // Never inject the build-script preload library into a test or
    // program that Cargo will run. In compiler-only builds leave the
    // native tool wrappers on PATH.
    let scripts = job.roots.path(crate::roots::TARGET).filter(|_| {
        !crate::managed::active()
            && matches!(
                crate::subcommand(&job.request.args),
                Some((_, "build" | "b" | "check" | "c" | "clippy"))
            )
            && std::env::var_os("JATO_WHOLE_BUILDS").is_none_or(|v| v != "0")
    });
    if let Some(target) = scripts {
        crate::scripts_cache::offer(&mut cmd, &store.dir, target);
    }
    let tokens = crate::jobs::offer(&mut cmd, &store.dir);
    // The checkout already has its own tree. A second subvolume here
    // would prevent moving a completed session out of this generation.
    let new_target = job
        .roots
        .path(crate::roots::TARGET)
        .filter(|_| !crate::managed::active())
        .and_then(NewTarget::make);
    let cargo_started = Instant::now();
    // Cargo compiles from the workspace but runs the program where it was
    // invoked. There /proc/self/cwd in an absolute include's file!() would
    // name a different file. Select the real-path profile for warm Cargo
    // fingerprints too, without setting anything in the child's environment.
    let run_elsewhere = !crate::managed::active()
        && matches!(crate::subcommand(&job.request.args), Some((_, "run" | "r")))
        && job
            .roots
            .path(crate::roots::WORK)
            .is_some_and(|work| work != job.request.cwd)
        && !job.request.env.contains_key(OsStr::new("JATO_REMAP"));
    if run_elsewhere {
        job.request.env.insert("JATO_REMAP".into(), "0".into());
    }
    // A live invocation has exactly one chance to verify a warm target.
    // Asking Cargo to reconsider its fingerprints *before* it starts a
    // program keeps a backdated edit or a replaced compiler from silently
    // selecting a stale executable. No later retry can undo its effects.
    let (mut child, observation) = if let Some(target) = live_target {
        let canonical = canonical_target(target);
        crate::why::begin_target(
            &store.dir,
            &canonical,
            job.roots
                .path(crate::roots::WORK)
                .unwrap_or(&job.request.cwd),
            crate::subcommand(&job.request.args).map_or(job.name(), |(_, sub)| sub),
        );
        let unmarked = job.roots.path(crate::roots::TARGET).is_none();
        if unmarked {
            crate::why::build_event(
                job.name(),
                "checking Cargo freshness in a target whose path cannot be relocated",
            );
        }
        let paths = if unmarked || command::target_dir_is_empty(target) {
            Default::default()
        } else {
            command::verified_live_markers(&job, &mut store)
        };
        let mut ignore = vec![store.dir.clone()];
        ignore.extend(crate::roots::own_jato_paths().iter().cloned());
        ignore.extend(
            crate::jobs::TOLD_IN
                .iter()
                .filter_map(std::env::var_os)
                .filter_map(|said| crate::jobs::named_pipe(&said)),
        );
        let config = observe::Config {
            roots: job.roots.for_observation(target, &canonical),
            programs_in: Some(target.to_owned()),
            recheck: Some(observe::Recheck::Units(paths)),
            predecessors: Some(crate::cas::Predecessors::new(store.stamps())),
            ignore,
            ..Default::default()
        };
        let (child, observation) = observe::spawn_supervised(&mut cmd, config, Some(&socket))
            .context("checking the target before Cargo launches a program")?;
        (child, Some(observation))
    } else {
        match cmd.spawn() {
            Ok(child) => (child, None),
            Err(_) => {
                crate::jobs::withdraw(&mut cmd, tokens);
                if scripts.is_some() {
                    crate::scripts_cache::withdraw(&mut cmd);
                }
                cmd.env_remove("JATO_SESSION");
                drop(store);
                return if crate::managed::active() {
                    live_cargo(cmd)
                } else {
                    command::passthrough(cmd)
                };
            }
        }
    };
    let pid = child.id();
    let cargo_exe = observe::running(pid);
    let shared = Arc::new(SharedStamps::for_cargo());
    store.set_shared_stamps(shared.clone());
    let server = Arc::new(Server {
        script_root: None,
        sessions: target_lock.and_then(|t| t.sessions.clone()),
        clippy: matches!(crate::subcommand(&job.request.args), Some((_, "clippy"))),
        run_elsewhere,
        mode: match &observation {
            None => Mode::Unwatched { cargo_exe },
            Some(observer) => Mode::Watched {
                scopes: observer.scopes(),
                parts: Box::new(Mutex::new(Parts::starting_from(None))),
                in_place_edit: false,
            },
        },
        roots: job.roots.clone(),
        cargo: pid,
        stores: Mutex::new(Vec::new()),
        shared,
        template: store.for_worker(),
        stop: AtomicBool::new(false),
        recorders: Recorders::new(),
        in_flight: InFlightRlibs::default(),
        script_children: Mutex::new(std::collections::HashMap::new()),
    });
    let accept = server.accept(listener);
    let stops = pass_stops_to(pid);
    if let Some(target) = target_lock {
        target.count_sessions(&store);
    }
    let status = wait_for(&mut child, stops).context("waiting for Cargo")?;
    server.shared.cargo_exited();
    let mut after = note_cargo_exit(job.name(), cargo_started, status);
    drop(new_target);
    drop(tokens);
    server.stop.store(true, Ordering::Release);
    server.recorders.boost();
    if let Ok(addr) = address(OsStr::new(&socket)) {
        let _ = UnixStream::connect_addr(&addr);
    }
    accept
        .join()
        .map_err(|_| anyhow::anyhow!("a compiler request thread panicked"))?;
    after.finish_recorders(&server);
    if let Some(observer) = observation {
        let report = observer.finish();
        if status.success()
            && let Some(target) = job.roots.path(crate::roots::TARGET)
            && let Mode::Watched { parts, .. } = &server.mode
        {
            let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
            let profiles = crate::target_lock::Profiles::new(
                report
                    .paths
                    .keys()
                    .filter_map(|p| p.strip_prefix(target).ok())
                    .chain(parts.target_outputs()),
            );
            if let Ok(_locks) = profiles.lock_existing(target) {
                parts.verify_declined_outputs(&job.roots, false);
                command::note_live_files(&job, &mut store, &report, &parts);
            }
        }
    }
    after.flush_stores(&server);
    after.finish(target_lock, &mut store);
    Ok(command::exit_code(status))
}

/// Have Cargo make a build that is not recorded, under one observer. If
/// sources that differ only a little were built before, the build starts
/// from that one. Should Cargo then leave unmade what had to be made again,
/// everything put in place is taken away and the build is made from
/// nothing.
fn make(
    cmd: Command,
    mut prepared: Prepared,
    name: &str,
    begun: Instant,
    cache: Option<&mut LookupCache>,
    target_lock: Option<&LockedTarget>,
) -> Result<Supervised> {
    let Prepared {
        job,
        store,
        recipe,
        verified_markers,
        ..
    } = &mut prepared;
    let start = command::start_from_cached(job, store, recipe, cache)
        .or_else(|| command::rest_on(job, store, recipe))
        .or_else(|| command::seed_from(job, store, recipe));
    if target_lock.is_some() && start.is_none() {
        *verified_markers = command::verified_script_markers(job, store, recipe);
    }
    if target_lock.is_some() && (job.verify_target_units() || verified_markers.is_some()) {
        command::recheck_previous_selection(
            job,
            store,
            recipe,
            start.as_ref(),
            verified_markers.as_ref(),
        );
    }
    supervise(cmd, prepared, name, begun, start, target_lock)
}

/// If Cargo relied on an unverified unit, its marker has been invalidated
/// under the profile lock. Keep the target lock and give Cargo one more
/// pass, without a starting build. Compiler-only checks need this too.
fn supervise(
    cmd: Command,
    prepared: Prepared,
    name: &str,
    begun: Instant,
    start: Option<command::Start>,
    target_lock: Option<&LockedTarget>,
) -> Result<Supervised> {
    let verify_scripts = prepared.verified_markers.is_some();
    let mixed = prepared.job.mixed_target.is_some();
    let result = supervise_once(cmd, prepared, name, begun, start, target_lock)?;
    let Supervised::Doubted(again) = result else {
        return Ok(result);
    };
    let mut prepared = prepare_session(&again, name, false, None)?
        .context("cannot observe Cargo to verify the build again")?;
    if let Some(held) = target_lock {
        anyhow::ensure!(
            prepared
                .dirs
                .target
                .as_deref()
                .is_some_and(|dir| canonical_target(dir) == held.canonical),
            "Cargo's target changed before the verification retry"
        );
    }
    if mixed {
        prepared.require_shared_target_checks();
    }
    if verify_scripts {
        prepared.verified_markers =
            command::verified_script_markers(&prepared.job, &mut prepared.store, &prepared.recipe);
    }
    supervise_once(again, prepared, name, begun, None, target_lock)
}

/// The same command, to be started a second time.
fn copy_of(cmd: &Command) -> Command {
    let mut copy = Command::new(cmd.get_program());
    copy.args(cmd.get_args());
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => copy.env(name, value),
            None => copy.env_remove(name),
        };
    }
    if let Some(dir) = cmd.get_current_dir() {
        copy.current_dir(dir);
    }
    copy
}

/// Set when this process was asked to stop while a build it supervises ran.
static STOPPED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// The Cargo a stop of this process is passed on to: the one it supervises
/// now, 0 while none runs. A build can start Cargo more than once in one
/// process, so the handler reads the current process for each signal.
static CARGO: Mutex<i32> = Mutex::new(0);

/// Until dropped, a stop of this process is passed on to the Cargo named.
struct PassedStops;

impl Drop for PassedStops {
    fn drop(&mut self) {
        *CARGO.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    }
}

/// Pass a stop of this process (SIGINT, SIGTERM, SIGHUP) on to `cargo`, which
/// it has just started. Preserve the original signal and its exit status.
fn pass_stops_to(cargo: u32) -> PassedStops {
    {
        let mut now = CARGO.lock().unwrap_or_else(|e| e.into_inner());
        *now = cargo as i32;
        // A stop that came while no Cargo ran, between a doubted build's two
        // runs, was passed on to nobody.
        let signal = STOPPED.load(Ordering::Acquire);
        if signal != 0 {
            unsafe { libc::kill(*now, signal) };
        }
    }
    static HANDLER: std::sync::Once = std::sync::Once::new();
    HANDLER.call_once(|| {
        let Ok(mut signals) =
            signal_hook::iterator::Signals::new([libc::SIGINT, libc::SIGTERM, libc::SIGHUP])
        else {
            return;
        };
        std::thread::spawn(move || {
            for signal in signals.forever() {
                // wait_for keeps the pid allocated until the lock is released.
                let cargo = CARGO.lock().unwrap_or_else(|e| e.into_inner());
                STOPPED.store(signal, Ordering::Release);
                if *cargo > 0 {
                    unsafe { libc::kill(*cargo, signal) };
                }
            }
        });
    });
    PassedStops
}

/// Wait for Cargo to end. Stops are no longer passed on to it from before its
/// process id is given back: a stop that came later would go to whatever
/// process the system gave the id to next.
fn wait_for(
    cargo: &mut std::process::Child,
    stops: PassedStops,
) -> io::Result<std::process::ExitStatus> {
    // Wait for its end and leave it unreaped, so the id stays its own.
    let mut ended = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    while unsafe {
        libc::waitid(
            libc::P_PID,
            cargo.id() as libc::id_t,
            ended.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT,
        )
    } == -1
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
    drop(stops);
    cargo.wait()
}

/// How a build that was to be watched went.
enum Supervised {
    /// Cargo completed with this exit status.
    Ran(i32),
    /// It could not be watched and has not been started.
    Unwatched(Command),
    /// Cargo called it done without making again what had to be. What it
    /// started from has been taken out of the target directory.
    Doubted(Command),
}

/// Observe the whole build. A starting build has already had its
/// verified files put in place.
fn supervise_once(
    mut cmd: Command,
    prepared: Prepared,
    name: &str,
    begun: Instant,
    start: Option<command::Start>,
    target_lock: Option<&LockedTarget>,
) -> Result<Supervised> {
    let Prepared {
        job,
        mut store,
        recipe,
        dirs,
        verified_markers,
    } = prepared;
    let terminal_out = io::stderr().is_terminal();
    let escaped = target_lock.is_some_and(|t| t.unmarked);
    let timed = crate::cargo_timings(&job.request.args);
    let record_build =
        !escaped && !timed && !std::env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0");
    if record_build {
        store.count(job.counter("miss"), 1);
    }

    // A managed checkout holds its own lock. Give its scripts the same
    // transport name on each invocation, including after a selection
    // change. An occupied name always gets a separate, fresh listener.
    let private = target_lock
        .and_then(|t| t.sessions.as_ref())
        .and_then(|sessions| {
            let key = blake3::hash(sessions.location().as_os_str().as_bytes());
            let socket = format!("jato-dev-{key}");
            let listener = UnixListener::bind_addr(&address(OsStr::new(&socket)).ok()?).ok()?;
            Some((socket, listener))
        });
    let (socket, listener) = if let Some(pair) = private {
        pair
    } else {
        let socket = format!(
            "jato-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let listener = UnixListener::bind_addr(&address(OsStr::new(&socket))?)?;
        (socket, listener)
    };
    let mut fallback = copy_of(&cmd);
    cmd.env("JATO_SESSION", &socket);
    cmd.stdout(Stdio::piped());
    let pty = terminal_out.then(terminal).flatten();
    let master = match pty {
        Some((master, slave)) => {
            cmd.stderr(Stdio::from(slave));
            Some(master)
        }
        None => {
            cmd.stderr(Stdio::piped());
            None
        }
    };
    let mut ignore = vec![store.dir.clone()];
    // Installing a new `jato` release atomically replaces `RUSTC_WRAPPER` on
    // disk. Ignoring our own executable prevents mid-build installs from
    // spoiling in-flight builds and keeps cached whole builds valid across
    // patch upgrades that share `EPOCH`.
    ignore.extend(crate::roots::own_jato_paths().iter().cloned());
    // Tokens that whoever started this build shares with it.
    ignore.extend(
        crate::jobs::TOLD_IN
            .iter()
            .filter_map(std::env::var_os)
            .filter_map(|said| crate::jobs::named_pipe(&said)),
    );
    let verify_units = escaped || record_build || timed || job.verify_target_units();
    let verified_build = if job.test_build() {
        "test build"
    } else {
        "build"
    };
    // Check the spelling Cargo uses, even when it cannot be relocated.
    // The canonical path identifies the lock and directory descriptors.
    let cargo_target = job
        .roots
        .path(crate::roots::TARGET)
        .or_else(|| target_lock.and(dirs.target.as_deref()));
    let verify_existing =
        verify_units && cargo_target.is_some_and(|dir| !command::target_dir_is_empty(dir));
    let can_recheck = verify_existing && target_lock.is_some();
    let early = can_recheck && std::env::var_os("JATO_EARLY_RECHECK").is_none_or(|v| v != "0");
    let predecessors = crate::cas::Predecessors::new(store.stamps());
    let config = observe::Config {
        roots: match (cargo_target, target_lock) {
            (Some(target), Some(lock)) if escaped => {
                job.roots.for_observation(target, &lock.canonical)
            }
            _ => job.roots.clone(),
        },
        fast: observe::fast_library(&store.dir),
        ignore,
        unlisted: Vec::new(),
        state: None,
        // The build scripts Cargo runs are told apart, each with what it
        // and everything it starts examines and writes.
        programs_in: cargo_target.map(Path::to_owned),
        vouched: command::nested_guards(start.as_ref()),
        mount: None,
        shown: None,
        predecessors: Some(predecessors.clone()),
        recheck: if early && let Some(paths) = &verified_markers {
            Some(observe::Recheck::Units(paths.clone()))
        } else if can_recheck
            && (escaped
                || job.mixed_target.is_some()
                || job.declares_env()
                || (early && !job.test_build()))
        {
            let units = command::shared_guards(start.as_ref(), job.clippy_no_deps());
            if job.clippy_no_deps()
                || matches!(crate::subcommand(&job.request.args), Some((_, "clippy")))
            {
                Some(observe::Recheck::ClippyUnits(units))
            } else {
                Some(observe::Recheck::Units(units.paths))
            }
        } else if job.clippy_no_deps() && target_lock.is_some() {
            Some(observe::Recheck::Clippy(command::clippy_guards(
                start.as_ref(),
            )))
        } else if early {
            Some(observe::Recheck::Units(command::selection_guards(
                start.as_ref(),
            )))
        } else {
            None
        },
    };
    if !crate::managed::active()
        && let Some(target) = job.roots.path(crate::roots::TARGET)
    {
        crate::scripts_cache::offer(&mut cmd, &store.dir, target);
    }
    // And the tokens for this build's own compilers, kept in the cache
    // directory until Cargo has gone.
    let tokens = crate::jobs::offer(&mut cmd, &store.dir);
    // A verification retry must not publish stale JSON. Spill large
    // streams to a private file until Cargo’s outputs are verified.
    let exported = target_lock.and_then(|t| t.exported.as_ref());
    let mut pending = (verify_units && exported.is_none())
        .then(|| tempfile::spooled_tempfile_in(64 << 10, &store.dir));
    // The managed generation already isolates this build. Pre-creating
    // the tag here would make a later read of it a pre-build input.
    let new_target = cargo_target
        .filter(|_| !crate::managed::active())
        .and_then(NewTarget::make);
    let cargo_started = Instant::now();
    let (mut child, session) = match observe::spawn_supervised(&mut cmd, config, Some(&socket)) {
        Ok(started) => started,
        Err(e) if verify_existing => {
            return Err(e).with_context(|| {
                format!("could not observe Cargo to verify the existing {verified_build}")
            });
        }
        Err(e) => {
            crate::why::build_event(
                name,
                &format!("delegated to Cargo after observation failed ({e:#})"),
            );
            log(name, format_args!("not observed: {e:#}"));
            drop(tokens);
            fallback
                .env_remove("JATO_SESSION")
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            return Ok(Supervised::Unwatched(fallback));
        }
    };
    // The command holds the other end of the terminal pair. Keeping a copy
    // here would hide its closing.
    let child_err = child.stderr.take();
    drop(cmd);
    let shared = Arc::new(SharedStamps::for_cargo());
    store.set_shared_stamps(shared.clone());
    let in_place_edit = start.as_ref().is_some_and(|s| s.in_place);
    let server = Arc::new(Server {
        script_root: None,
        sessions: target_lock.and_then(|t| t.sessions.clone()),
        clippy: matches!(crate::subcommand(&job.request.args), Some((_, "clippy"))),
        run_elsewhere: false,
        mode: Mode::Watched {
            scopes: session.scopes(),
            parts: Box::new(Mutex::new(Parts::starting_from(start))),
            in_place_edit,
        },
        roots: job.roots.clone(),
        cargo: child.id(),
        stores: Mutex::new(Vec::new()),
        shared,
        template: store.for_worker(),
        stop: AtomicBool::new(false),
        recorders: Recorders::new(),
        in_flight: InFlightRlibs::default(),
        script_children: Mutex::new(std::collections::HashMap::new()),
    });
    let accept = server.accept(listener);
    // Stopping this process alone would leave the compilers waiting for
    // answers to their system calls. Pass the signal on and wait.
    let stops = pass_stops_to(child.id());
    if let Some(target) = target_lock {
        target.count_sessions(&store);
    }
    let out = child.stdout.take().unwrap();
    let from: Box<dyn io::Read> = match (master, child_err) {
        (Some(master), _) => Box::new(std::fs::File::from(master)),
        (None, Some(err)) => Box::new(err),
        (None, None) => bail!("the command's output could not be read"),
    };
    let capture = command::Capture::default();
    let (stdout, stderr, streamed) = std::thread::scope(|scope| {
        let spool = pending.as_mut();
        let copy_out = scope.spawn(|| match (spool, exported) {
            (Some(file), _) => capture.tee(out, file),
            (None, Some(file)) => capture.tee(out, file),
            (None, None) => capture.tee(out, io::stdout()),
        });
        let (stderr, streamed) = capture.tee(from, io::stderr());
        let (stdout, streamed_out) = copy_out
            .join()
            .unwrap_or((None, Err(io::Error::other("output thread failed"))));
        (stdout, stderr, streamed.and(streamed_out))
    });
    if streamed.is_err() {
        let _ = child.kill();
    }
    let status = wait_for(&mut child, stops).context("waiting for Cargo")?;
    server.shared.cargo_exited();
    let mut after = note_cargo_exit(name, cargo_started, status);
    drop(new_target);
    drop(tokens);
    server.stop.store(true, Ordering::Release);
    server.recorders.boost();
    let _ = UnixStream::connect_addr(&address(OsStr::new(&socket))?);
    accept
        .join()
        .map_err(|_| anyhow::anyhow!("a compiler request thread panicked"))?;
    after.finish_recorders(&server);
    let report = session.finish();
    after.mark("observer");
    if let Some(line) = predecessors.output_metrics() {
        crate::why::build_event(name, &line);
        log(name, line);
    }
    let ran = Ran {
        code: command::exit_code(status),
        success: status.success(),
        stdout,
        stderr,
        millis: begun.elapsed().as_millis() as u64,
    };
    let Mode::Watched { parts, .. } = &server.mode else {
        unreachable!();
    };
    let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
    log(
        name,
        format_args!(
            "ran, with {} file accesses of its own, {} of {} calls told of by the programs themselves",
            report.paths.len(),
            report.noted,
            report.events
        ),
    );
    let mut overlapped = false;
    let cargo_locks = if let Some(target) = cargo_target {
        let profiles = crate::target_lock::Profiles::new(
            report
                .paths
                .keys()
                .filter_map(|p| p.strip_prefix(target).ok())
                .chain(parts.target_outputs())
                .chain(
                    parts
                        .start
                        .iter()
                        .flat_map(|s| s.manifest.outputs.iter())
                        .filter(|out| out.root == crate::roots::TARGET)
                        .map(|out| out.path.as_path()),
                ),
        );
        loop {
            match profiles.lock(target) {
                Ok(locks) => break locks,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !overlapped {
                        log(
                            name,
                            "another Cargo acquired the target before verification; waiting for it",
                        );
                        overlapped = true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => return Err(e).context("protecting Cargo's target for verification"),
            }
        }
    } else {
        crate::target_lock::CargoLocks::default()
    };
    after.mark("profile_lock");
    parts.verify_declined_outputs(&job.roots, overlapped);
    // Cargo runs a compiler again when what it wrote is missing. Nothing
    // else stands between a changed source and what was built from the
    // unchanged one, so it is checked that Cargo did.
    let unmade = parts
        .start
        .as_ref()
        .filter(|_| ran.success)
        .and_then(|start| {
            start
                .unmade(&job.roots, &report, &parts)
                .map(|path| ("remake", path))
                .or_else(|| start.unrun(&job.roots, &report).map(|path| ("rerun", path)))
                .or_else(|| {
                    // Exercise the missing output path in integration tests.
                    std::env::var_os("JATO_TEST_DOUBT").map(|p| ("remake", PathBuf::from(p)))
                })
        });
    if let Some((action, path)) = unmade {
        let reason = format!(
            "Cargo did not {action} {}. Discarding the starting build so Cargo runs once more",
            path.display()
        );
        crate::why::build_event(name, &reason);
        command::tell(name, &reason);
        after.mark("verify");
        if let Some(start) = &parts.start {
            use std::fmt::Write;
            let (files, workers) = start.undo(&job.roots, &report, &parts);
            after.mark("undo");
            let _ = write!(after.phases, " undo_files={files} undo_workers={workers}");
        }
        drop(parts);
        after.flush_stores(&server);
        store.count("build_doubted", 1);
        store.settle();
        return Ok(Supervised::Doubted(fallback));
    }
    if ran.success
        && verify_existing
        && let Some(why) = &report.incomplete
    {
        bail!("could not verify the existing {verified_build}: {why}");
    }
    if verify_units
        && ran.success
        && let Some(target) = cargo_target
        && command::recheck_target_units(
            &job,
            &report,
            parts.start.as_ref().filter(|_| !overlapped),
            target,
            verified_markers.as_ref().filter(|_| !overlapped),
        )?
    {
        after.mark("verify");
        after.flush_stores(&server);
        store.count(
            if job.test_build() {
                "test_build_rechecked"
            } else {
                "build_doubted"
            },
            1,
        );
        store.settle();
        return Ok(Supervised::Doubted(fallback));
    }
    streamed.context("handling Cargo output")?;
    if let Some(file) = &mut pending {
        file.rewind()?;
        io::copy(file, &mut io::stdout())?;
    }
    drop(pending);
    after.mark("verify");
    // Flush all pooled compiler stores before recording the whole build so
    // their learned stamps and counters are committed and visible.
    after.flush_stores(&server);
    if overlapped {
        let reason = "another Cargo acquired the target before this build could be recorded";
        store.note_unrecorded(reason);
        crate::why::build_event(name, reason);
        log(name, reason);
    } else if let Some(markers) = verified_markers {
        let reason = format!(
            "Cargo checked its settings with {} verified fingerprints in place",
            markers.len()
        );
        store.note_unrecorded(&reason);
        crate::why::build_event(name, &reason);
        log(name, reason);
    } else if record_build {
        let _ = command::finish(
            &job,
            &mut store,
            &recipe,
            &ran,
            &report,
            command::Recording::Build(&parts),
        );
    }
    if let Some(line) = predecessors.updates.metrics() {
        crate::why::build_event(name, &line);
        log(name, line);
    }
    after.mark("publish_build");
    drop(parts);
    // Verification and publication are complete. The sweep takes its own
    // nonblocking profile locks. Holding ours would make every profile
    // look busy even when there is no other Cargo using it.
    drop(cargo_locks);
    after.finish(target_lock, &mut store);
    Ok(Supervised::Ran(ran.code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_early_count_is_limited_to_the_same_targets_as_the_sweep() {
        assert!(sweep_root(Path::new("/"), false).is_none());
        let root = tempfile::tempdir().unwrap();
        let target = root.path();
        assert_eq!(sweep_root(target, false), Some(target));
        assert!(sweep_root(target, true).is_none());
        std::fs::write(target.join("CACHEDIR.TAG"), "").unwrap();
        assert_eq!(sweep_root(target, true), Some(target));
    }

    #[test]
    fn staged_units_are_bounded_even_when_publication_stalls() {
        let pending = AtomicUsize::new(0);
        let mut batch: Vec<_> = (0..crate::cas::PUBLICATIONS_PER_BATCH)
            .map(|_| StagedUnit::take(&pending).unwrap())
            .collect();
        assert!(StagedUnit::take(&pending).is_none());
        drop(batch.pop());
        let last = StagedUnit::take(&pending).unwrap();
        assert!(StagedUnit::take(&pending).is_none());
        drop((last, batch));
        assert_eq!(pending.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn staged_units_share_room_and_reclaim_the_worker_before_restaging() {
        let pool = Recorders::new();
        let counts = || {
            let active = pool.workers.lock().unwrap().0;
            (active, pool.staged.load(Ordering::Relaxed))
        };
        let limit = crate::cas::PUBLICATIONS_PER_BATCH;
        let mut checks: Vec<_> = (0..limit)
            .map(|_| StagedUnit::take(&pool.staged).unwrap())
            .collect();
        let mut linked = pool.acquire();
        // A full batch of metadata keeps this worker on its original permit.
        linked.staged();
        assert_eq!(counts(), (1, limit));
        drop(checks.pop());
        linked.staged();
        assert_eq!(counts(), (0, limit));
        assert!(StagedUnit::take(&pool.staged).is_none());
        let other = pool.acquire();
        linked.resume();
        assert_eq!(counts(), (2, limit - 1));
        linked.resume();
        assert_eq!(counts(), (2, limit - 1));
        linked.staged();
        drop(linked);
        assert_eq!(counts(), (1, limit - 1));
        drop((other, checks));
        assert_eq!(counts(), (0, 0));
    }

    #[test]
    fn linked_program_writeback_is_bounded_and_never_follows_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let deps = target.join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let candidate = |path: &Path| linked_program(&target, std::iter::once(path));
        let path = deps.join("app");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(1 << 20).unwrap();
        assert!(candidate(&path).is_none());
        file.set_permissions(std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(candidate(&path).unwrap().1, 1 << 20);
        let (fd, len) = candidate(&path).unwrap();
        start_link_writeback(fd, len);
        let private = target.join("debug/incremental");
        std::fs::create_dir_all(&private).unwrap();
        for skip in [
            private.join("app"),
            deps.join("libapp.rlib"),
            dir.path().join("sibling"),
        ] {
            std::fs::hard_link(&path, &skip).unwrap();
            assert!(candidate(&skip).is_none());
        }
        assert_eq!(file.metadata().unwrap().len(), 1 << 20);
        symlink(&deps, target.join("alias")).unwrap();
        symlink(&path, deps.join("link")).unwrap();
        assert!(candidate(&deps.join("link")).is_none());
        assert!(candidate(&target.join("alias/app")).is_none());
        assert!(candidate(&deps).is_none());
        for size in [(1 << 20) - 1, (16 << 20) + 1] {
            file.set_len(size).unwrap();
            assert!(candidate(&path).is_none());
        }
    }

    #[test]
    fn a_restored_build_reads_like_one_with_nothing_to_do() {
        let recorded = [
            "\x1b[1m\x1b[92m   Compiling\x1b[0m leaf v0.1.0 (/w/leaf)\n",
            "    Building [>   ] 0/2: leaf\r\x1b[Kwarning: unused variable: `x`\n",
            " --> leaf/src/lib.rs:1:5\n",
            "\n",
            "warning: `leaf` (lib) generated 1 warning\n",
            "    Building [=====>   ] 1/2: app\r\x1b[K   Compiling app v0.1.0 (/w)\n",
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 12.50s\n",
        ]
        .concat();
        let text = String::from_utf8(replayed(recorded.as_bytes(), 0.031, false, false)).unwrap();
        let expected = [
            "warning: unused variable: `x`\n",
            " --> leaf/src/lib.rs:1:5\n",
            "\n",
            "warning: `leaf` (lib) generated 1 warning\n",
            "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.03s\n",
        ];
        assert_eq!(text, expected.concat());
        let quiet = String::from_utf8(replayed(recorded.as_bytes(), 0.031, true, false)).unwrap();
        assert_eq!(quiet, expected[..expected.len() - 1].concat());
        // Text that merely starts with such a word is a diagnostic.
        assert_eq!(
            replayed(b"Running out of ideas\n", 1.0, false, false),
            b"Running out of ideas\n"
        );
        // The summary is styled for where it is shown now, whichever way
        // it was recorded.
        let plain = b"    Finished `dev` profile [unoptimized] target(s) in 3.00s\n";
        let styled =
            b"\x1b[1m\x1b[92m    Finished\x1b[0m `dev` profile [unoptimized] target(s) in 3.00s\n";
        for recorded in [&plain[..], &styled[..]] {
            assert_eq!(
                replayed(recorded, 0.5, false, false),
                b"    Finished `dev` profile [unoptimized] target(s) in 0.50s\n"
            );
            assert_eq!(
                replayed(recorded, 0.5, false, true),
                b"\x1b[1m\x1b[92m    Finished\x1b[0m `dev` profile [unoptimized] target(s) in 0.50s\n"
            );
        }
        // A diagnostic recorded on a terminal, shown where there is none.
        let warning = b"\x1b[1m\x1b[33mwarning\x1b[0m: unused, see \x1b]8;;https://example.invalid\x1b\\E0001\x1b]8;;\x1b\\\n";
        assert_eq!(replayed(warning, 1.0, false, true), warning);
        assert_eq!(
            replayed(warning, 1.0, false, false),
            b"warning: unused, see E0001\n"
        );
    }

    #[test]
    fn the_target_directory_comes_from_the_command_or_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("crates/a")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['crates/*']\n",
        )
        .unwrap();
        std::fs::write(root.join("crates/a/Cargo.toml"), "[package]\nname='a'\n").unwrap();
        let request = |args: &[&str], env: &[(&str, &str)]| Request {
            program: "cargo".into(),
            args: args.iter().map(OsString::from).collect(),
            cwd: root.join("crates/a"),
            env: env
                .iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect(),
            spare: false,
        };
        let (dirs, skipped) = locate(&request(&["build"], &[]), false).unwrap();
        assert_eq!(dirs.work.as_deref(), Some(root.as_path()));
        assert_eq!(dirs.target.as_deref(), Some(root.join("target").as_path()));
        assert!(skipped.is_empty());
        let (dirs, _) = locate(
            &request(&["build"], &[("CARGO_TARGET_DIR", "/elsewhere/t")]),
            false,
        )
        .unwrap();
        assert_eq!(dirs.target.as_deref(), Some(Path::new("/elsewhere/t")));
        let (dirs, skipped) = locate(
            &request(
                &["build", "--target-dir", "out", "--", "--target-dir", "x"],
                &[("CARGO_TARGET_DIR", "/elsewhere/t")],
            ),
            false,
        )
        .unwrap();
        assert_eq!(
            dirs.target.as_deref(),
            Some(root.join("crates/a/out").as_path())
        );
        assert_eq!(skipped, [1, 2]);
        let (dirs, skipped) =
            locate(&request(&["build", "--target-dir=/abs/out"], &[]), false).unwrap();
        assert_eq!(dirs.target.as_deref(), Some(Path::new("/abs/out")));
        assert_eq!(skipped, [1]);
        let (dirs, _) = locate(
            &request(&["build"], &[("CARGO_TARGET_DIR", "/elsewhere/t/")]),
            false,
        )
        .unwrap();
        assert_eq!(dirs.target.as_deref(), Some(Path::new("/elsewhere/t")));
    }

    #[test]
    fn replayed_rewrites_executable_paths_for_restoring_target_and_cwd() {
        let mut manifest = Manifest::default();
        manifest.outputs.push(crate::manifest::Output {
            root: crate::roots::TARGET,
            path: PathBuf::from(
                "debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec",
            ),
            digest: [0u8; 32],
            size: 1024,
            mode: 0o755,
            encoding: crate::manifest::Encoding::Raw,
        });

        let recorded_rel = concat!(
            "\x1b[1m\x1b[92m    Finished\x1b[0m `test` profile [unoptimized + debuginfo] target(s) in 23.38s\n",
            "\x1b[1m\x1b[92m  Executable\x1b[0m tests/bdd.rs (target/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n",
            "warning: unrelated (parenthesized)\n",
        );

        // 1. Recorded under default `target/`, restored into out-of-tree `CARGO_TARGET_DIR` (plain & coloured).
        let ext_target = Path::new("/var/tmp/shiftup-neon/builder30/jato-replay-diag");
        let ws = Path::new("/home/ben/src/shiftup-v2-b30");
        let plain = String::from_utf8(replayed_for(
            recorded_rel.as_bytes(),
            1.25,
            false,
            false,
            Some((ext_target, ws, &manifest)),
        ))
        .unwrap();
        assert_eq!(
            plain,
            concat!(
                "    Finished `test` profile [unoptimized + debuginfo] target(s) in 1.25s\n",
                "  Executable tests/bdd.rs (/var/tmp/shiftup-neon/builder30/jato-replay-diag/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n",
                "warning: unrelated (parenthesized)\n",
            )
        );
        let styled = String::from_utf8(replayed_for(
            recorded_rel.as_bytes(),
            1.25,
            false,
            true,
            Some((ext_target, ws, &manifest)),
        ))
        .unwrap();
        assert!(
            styled.contains("\x1b[1m\x1b[92m  Executable\x1b[0m tests/bdd.rs (/var/tmp/shiftup-neon/builder30/jato-replay-diag/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n"),
            "ANSI styling on Executable must be preserved:\n{styled:?}"
        );

        // 2. Recorded under out-of-tree target (unmarked to `/ws/target/...`), restored into default `target/` from `cwd = ws`.
        let default_target = Path::new("/home/ben/src/shiftup-v2-b30/target");
        let recorded_abs = "  Executable tests/bdd.rs (/home/ben/src/shiftup-v2-b30/target/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n";
        let restored_default = String::from_utf8(replayed_for(
            recorded_abs.as_bytes(),
            0.50,
            false,
            false,
            Some((default_target, ws, &manifest)),
        ))
        .unwrap();
        assert_eq!(
            restored_default,
            "  Executable tests/bdd.rs (target/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n"
        );

        // 3. Restored from a workspace subdirectory (`cwd = ws/crates/shiftup-bdd`) into default `ws/target`: Cargo prints absolute path.
        let sub_cwd = Path::new("/home/ben/src/shiftup-v2-b30/crates/shiftup-bdd");
        let restored_sub = String::from_utf8(replayed_for(
            recorded_rel.as_bytes(),
            0.50,
            false,
            false,
            Some((default_target, sub_cwd, &manifest)),
        ))
        .unwrap();
        assert!(
            restored_sub.contains("  Executable tests/bdd.rs (/home/ben/src/shiftup-v2-b30/target/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n"),
            "sub_cwd must print absolute path:\n{restored_sub}"
        );

        // 4. Recorded under in-tree `alt-target/...`, restored into another in-tree `custom/out/...`.
        let recorded_alt = "  Executable tests/bdd.rs (alt-target/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n";
        let custom_in_tree = Path::new("/home/ben/src/shiftup-v2-b30/custom/out");
        let restored_custom = String::from_utf8(replayed_for(
            recorded_alt.as_bytes(),
            0.50,
            false,
            false,
            Some((custom_in_tree, ws, &manifest)),
        ))
        .unwrap();
        assert_eq!(
            restored_custom,
            "  Executable tests/bdd.rs (custom/out/debug/build/shiftup-bdd/67f4a04e5ac073ec/out/bdd-67f4a04e5ac073ec)\n"
        );
    }

    #[test]
    fn in_flight_rlibs_tracks_refcounts_and_wakes_waiters_on_drop() {
        let tracker = Arc::new(InFlightRlibs::default());
        let rel = PathBuf::from("debug/build/base/1111/out/libbase-1111.rlib");
        let g1 = tracker.track(Some(rel.clone()));
        let g2 = tracker.track(Some(rel.clone()));
        assert!(tracker.snapshot().contains(&rel));

        let done = Arc::new(AtomicBool::new(false));
        let t_tracker = Arc::clone(&tracker);
        let t_rel = rel.clone();
        let t_done = Arc::clone(&done);
        let waiter = std::thread::spawn(move || {
            let _ = t_tracker.wait_all(&[t_rel]);
            t_done.store(true, Ordering::SeqCst);
        });

        drop(g1);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !done.load(Ordering::SeqCst),
            "second refcount must keep waiter blocked"
        );
        drop(g2);
        waiter.join().unwrap();
        assert!(done.load(Ordering::SeqCst));
        assert!(tracker.snapshot().is_empty());
    }
}
