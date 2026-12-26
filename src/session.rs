//! A whole Cargo command as one result, and the service its compiler
//! wrappers talk to while it runs.
//!
//! `jato build` first asks whether this exact build has been done before:
//! the same command, with every file Cargo and the compilers examined
//! unchanged. If so the target directory is filled in directly and Cargo
//! does not run. Otherwise Cargo runs under one observer. Each compiler
//! wrapper it starts asks this process, over a socket, to look its command
//! up or to record it, so the wrappers stay small and the observer can tell
//! one compiler's file accesses from another's.
use crate::cas::{OutputScope, SharedStamps, Store};
use crate::command::{self, Job, LookupCache, Outcome, Parts, Ran, Recorder, Request, Run, log};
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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

const REQ_COMPILER: u8 = 0;

const HIT: u8 = 0;
const RUN: u8 = 1;
const DECLINE: u8 = 2;
const CONTINUE: u8 = 3;
const SEED: u8 = 4;
const RUN_OWN: u8 = 5;

fn os(bytes: &[u8]) -> OsString {
    OsString::from_vec(bytes.to_vec())
}

fn address(name: &OsStr) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(name.as_bytes())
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
    match r.byte()? {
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
                test_event_limit: None,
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

fn continue_compiler(mut stream: &UnixStream, job: &Job, argv: &[OsString]) -> io::Result<()> {
    let mut w = Writer(vec![CONTINUE]);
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
        fresh_incremental: Option<tempfile::TempDir>,
    },
}

struct Server {
    // Only for a prebuild of cargo run. A direct probe failure is
    // distinct from a crate that failed to compile or a nested Cargo.
    run_probe: Option<AtomicI32>,
    mode: Mode,
    record_check_plans: Option<Arc<crate::diag::PlanSelection>>,
    roots: Roots,
    /// The process Cargo was started in.
    cargo: u32,
    clippy: bool,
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
    /// Environment of the supervisor process (before Cargo injects per-crate vars),
    /// used to distinguish Cargo-injected runtime env (`cargo:rustc-env=`, `[env]`).
    parent_env: crate::manifest::Env,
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

    fn note_exec_target(&self, job: &Job, manifest: &crate::manifest::Manifest, cargo: bool) {
        if !cargo || !job.selected_by_caller {
            return;
        }
        if let Mode::Watched { parts, .. } = &self.mode
            && let Some(target) =
                crate::direct_exec::extract_target(job, manifest, &self.roots, &self.parent_env)
        {
            let mut parts = parts.lock().unwrap_or_else(|e| e.into_inner());
            parts.exec_targets.push(target);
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
        if let Some((pid, _)) = script {
            let mut map = self
                .script_children
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(children) = map.get_mut(&pid) {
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
        self.note_exec_target(job, manifest, cargo);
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
            Mode::Unwatched { cargo_exe, .. } => {
                parent == self.cargo
                    || cargo_exe.is_some_and(|exe| observe::running(parent) == Some(exe))
            }
        };
        cargo.then_some(parent)
    }

    fn accept(self: &Arc<Self>, listener: UnixListener) -> std::thread::JoinHandle<()> {
        let server = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::scope(|scope| {
                // While Cargo runs this process has time for the plans of
                // every build (`plans.rs`).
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
                let mut active: Vec<std::sync::Weak<UnixStream>> = Vec::new();
                for stream in listener.incoming().flatten() {
                    if server.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(peer) = wire::same_user_pid(&stream) else {
                        continue;
                    };
                    let stream = Arc::new(stream);
                    active.retain(|s| s.strong_count() != 0);
                    active.push(Arc::downgrade(&stream));
                    let server = &server;
                    scope.spawn(move || {
                        if let Err(e) = server.serve(&stream, peer) {
                            server.unusable(&format!("a compiler's request failed: {e:#}"));
                        }
                    });
                }
                for tender in [&attic, &leftovers, &room].into_iter().flatten() {
                    tender.thread().unpark();
                }
                // Cargo has exited. Release abandoned clients, then join even a
                // recorder queued behind a long index write before using its parts.
                for stream in active.into_iter().filter_map(|s| s.upgrade()) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            })
        })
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
            bind_plan: None,
            cwd,
            binary,
            args,
            env,
        };
        let label = crate::scripts_cache::script_label(&req);
        let mut store = self.store();
        let mut script_roots =
            crate::scripts_cache::script_roots(&req, self.roots.path(crate::roots::TARGET));
        // Cargo runs a local dependency's build script inside its
        // package, but invokes rustc from the workspace. Without an
        // explicit [workspace], or with a nested one, looking upwards
        // from that package can find a different root. Use the same
        // root for the observations, their binding and the compiler.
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
        let fetched = matches!((&self.roots.work, &script_roots.work), (Some(work), Some(package))
            if !package.resolved().starts_with(work.resolved())
            && crate::command::in_cargo_sources(package.resolved(), &req.env));
        let Some(binary_digest) = std::fs::metadata(&req.binary).ok().and_then(|meta| {
            store
                .digest_known(&req.binary, observe::Stamp::of(&meta))
                .ok()
        }) else {
            crate::scripts_cache::forget_plan_inputs(&req, &script_roots, &store);
            self.return_store(store);
            return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
        };
        // A fetched package's binding would be indexed under its own
        // directory, where the project's plans cannot look it up. Cargo
        // starts the program by its real name: where the target directory
        // is a link, only the session knows that this name is below it.
        let placed = [&script_roots, &self.roots].into_iter().find_map(|roots| {
            let (root, rel) = roots.split(&req.binary);
            (root == crate::roots::TARGET).then_some(rel)
        });
        if !fetched && let Some(rel) = placed {
            req.bind_plan = Some(crate::scripts_cache::script_program(rel, &binary_digest));
        }
        let recipe = crate::scripts_cache::script_recipe(&req, &script_roots, &binary_digest);
        let (under, before) = match &self.mode {
            Mode::Watched { scopes, .. } => (scopes.under_program(pid), scopes.events()),
            Mode::Unwatched { .. } => (0, 0),
        };
        if let Ok(Some((outcome, manifest))) =
            crate::scripts_cache::lookup(&req, &script_roots, &recipe, &mut store)
        {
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
        // Invalidate before the script can run, including a lookup error.
        crate::scripts_cache::forget_plan_inputs(&req, &script_roots, &store);
        store.count("script_miss", 1);
        let mut ignore = vec![store.dir.clone()];
        // Installing a new `jato` release atomically replaces `RUSTC_WRAPPER` on
        // disk. Ignoring our own executable prevents mid-build installs from
        // spoiling in-flight builds and keeps cached whole builds valid across
        // patch upgrades that share `EPOCH`.
        ignore.extend(crate::roots::own_jato_paths().iter().cloned());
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
                    .insert(pid, crate::scripts_cache::ScriptChildren::default());
                let obs = observe::Config {
                    roots: script_roots.clone(),
                    test_event_limit: None,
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
        let parent = if tool { None } else { self.cargo_parent(pid) };
        let cargo = parent.is_some();
        // A compiler a script invokes directly is part of that script.
        // It may see a temporary probe directory between creation and
        // removal. Its own manifest would mistake that intermediate state
        // for a prerequisite of the whole build. Keep one observation of
        // the complete sequence, with no separately replayable answer.
        if crate::managed::active() && !cargo {
            return wire::send(&mut stream, &[DECLINE]).map_err(Into::into);
        }
        let enclosing_script = match &self.mode {
            Mode::Watched { scopes, .. } if !cargo => scopes.enclosing_script(pid),
            _ => None,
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
            Job::unit(request, self.roots.path(crate::roots::TARGET))
        };
        job.selected_by_caller = parent.is_some_and(|pid| self.selected_by_caller(pid));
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
        if job.selected_by_caller {
            // Once Cargo selects a crate, a failed compilation is
            // always a build failure, even if rustc prints probe text.
            if let Some(probe) = &self.run_probe {
                if job.facts.compiles() || job.facts.has_emit {
                    probe.store(-1, Ordering::Relaxed);
                } else {
                    let _ = probe.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed);
                }
            }
            job.record_check_plan.clone_from(&self.record_check_plans);
        }
        let mut store = self.store();
        // Cargo opens RUSTC_WRAPPER again for each compiler. An install can
        // replace it while this supervisor is still running. Only ask our
        // own executable to set up a namespace the observer can recognize.
        // A different wrapper can compile using the unmounted target path.
        if observe::runs_this_jato(pid) {
            job.enable_mount(&store.dir);
        }
        // Cargo decides what to recompile. Give each incremental compilation
        // in the retry an empty directory, even when an earlier result or
        // saved session could be restored. The supervisor owns it until Cargo
        // exits. Leave the compiler's original state and the profile alone.
        // cargo-clippy may launch a different Cargo executable, so the
        // original Cargo PID and executable cannot identify these calls.
        if !tool
            && job.facts.compiles()
            && let Mode::Unwatched {
                fresh_incremental: Some(root),
                ..
            } = &self.mode
            && let Some(at) = job.facts.incremental_at
        {
            let path = tempfile::tempdir_in(root.path())?.keep();
            let arg = &mut job.request.args[at];
            let bytes = arg.as_bytes();
            let prefix =
                memchr::memmem::find(bytes, b"incremental=").context("incremental option")?;
            let mut fresh = OsString::from_vec(bytes[..prefix + b"incremental=".len()].to_vec());
            fresh.push(path);
            *arg = fresh;
            log(job.name(), "retrying with fresh incremental state");
            self.return_store(store);
            return continue_compiler(stream, &job, &job.argv()).map_err(Into::into);
        }
        let recipe = job.recipe();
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
        let mut pending = async_cargo.then(Default::default);
        let mut checked = command::UnitLookup::default();
        if !job.tool && job.facts.compiles() {
            checked.in_flight = self.in_flight.snapshot();
        }
        let mut found =
            match command::reuse_unit(&job, &mut store, &recipe, &mut checked, pending.as_mut()) {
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
            found = match command::reuse_unit(
                &job,
                &mut store,
                &recipe,
                &mut checked,
                pending.as_mut(),
            ) {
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
            (lock, found) =
                command::before_running(&job, &mut store, &recipe, &mut checked, pending.as_mut());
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
            self.used_unit(&job, &manifest, run, None);
            let answer = || {
                let result = reply(stream, &outcome);
                drop(lock);
                result
            };
            // The server joins all requests before the last plan flush,
            // including a writer still queued when Cargo exited.
            let result = match pending {
                Some(plans) => self.shared.hit_plans.on_hit(&store, plans, answer),
                None => answer(),
            };
            self.return_store(store);
            return result.map_err(Into::into);
        }
        // Cargo may overwrite a metadata file as soon as its compiler
        // exits. Keep the wrapper alive until observation and staging
        // finish. Only a direct compilation can get this early reply.
        let finish = |mut stream: &UnixStream,
                      store: &mut Store,
                      lock: &mut _,
                      ran: &Ran,
                      report: &Report| {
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
            (recorded, sent)
        };
        match &self.mode {
            Mode::Watched {
                scopes,
                in_place_edit,
                ..
            } => {
                // Cargo distinguishes exit 143 from SIGTERM. When a
                // workspace driver is in front of rustc, leave a missed
                // query in the build's own observation and exec the driver
                // in the wrapper process, so Cargo sees the real status.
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
                    return continue_compiler(stream, &job, &job.argv()).map_err(Into::into);
                }
                // Inside a build that is recorded whole, every compilation is.
                command::choose(&job, &mut store, &recipe, true, *in_place_edit);
                let argv = job.argv();
                let mut w = Writer(vec![RUN]);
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
                            if let Some((script_pid, _)) = enclosing_script {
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
                    Run::Continued if watch.is_none() => {
                        log(job.name(), "left to rustc, unwatched and unrecorded");
                        store.count("continued", 1);
                        drop(lock);
                        let _ = continue_compiler(stream, &job, &argv);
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
                        let mut w = Writer(vec![SEED]);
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
                        let mut w = Writer(vec![RUN_OWN]);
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
fn may_configure_target(request: &Request) -> bool {
    if request
        .args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a.as_bytes().starts_with(b"--config"))
    {
        return true;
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
        for name in ["config", "config.toml"] {
            match std::fs::read(dir.join(name))
                .map(|bytes| crate::settings::to_look_through(&dir, bytes))
            {
                Ok((bytes, more))
                    if more
                        || [b"target-dir".as_slice(), b"\\"]
                            .iter()
                            .any(|key| memchr::memmem::find(&bytes, key).is_some()) =>
                {
                    return true;
                }
                Ok(_) => (),
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => (),
                Err(_) => return true,
            }
        }
    }
    false
}

struct CargoDirs {
    work: Option<PathBuf>,
    target: Option<PathBuf>,
}

impl CargoDirs {
    fn roots(&self) -> Roots {
        Roots {
            work: self.work.as_deref().and_then(Root::new),
            target: self.target.as_deref().and_then(Root::target),
        }
    }
}

/// Resolve the target before checking its cache or acquiring its build lock.
fn locate(request: &Request) -> Result<(CargoDirs, Vec<usize>)> {
    let args = &request.args;
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut target = None;
    let mut manifest = None;
    let mut i = 0;
    while i < end {
        let arg = args[i].as_bytes();
        for (flag, slot) in [
            (&b"--target-dir"[..], &mut target),
            (&b"--manifest-path"[..], &mut manifest),
        ] {
            if arg == flag && i + 1 < end {
                *slot = Some((PathBuf::from(&args[i + 1]), vec![i, i + 1]));
            } else if let Some(value) = arg.strip_prefix(flag).and_then(|v| v.strip_prefix(b"=")) {
                *slot = Some((PathBuf::from(OsStr::from_bytes(value)), vec![i]));
            }
        }
        i += 1;
    }
    let (target, skipped) = target.map_or((None, Vec::new()), |(path, at)| (Some(path), at));
    let short_env = request.env.get(OsStr::new("CARGO_TARGET_DIR"));
    let changes_cwd = args[..end].iter().any(|a| a.as_bytes().starts_with(b"-C"));
    let (work, target) = if changes_cwd
        || (target.is_none() && short_env.is_none() && may_configure_target(request))
    {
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
        }
        let location: Location = serde_json::from_slice(&out.stdout)?;
        (
            Some(location.workspace_root),
            Some(location.target_directory),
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
        (work, target)
    };
    Ok((CargoDirs { work, target }, skipped))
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

/// Cargo omits build script warnings, warning summaries and executable
/// lists in quiet mode. They are separate from the compiler diagnostics
/// that even a quiet build must print. Keep the files on a hit, but ask
/// Cargo to supply the transcript if it cannot be replayed in this mode.
pub(crate) fn can_replay(job: &Job, stderr: &[u8]) -> bool {
    replay_display(job, stderr).is_some()
}

fn replay_display(job: &Job, stderr: &[u8]) -> Option<CargoDisplay> {
    let display = cargo_display(job)?;
    // A pipe may have received a plain warning which the next terminal
    // expects in colour. The spans cannot be styled from the printed
    // text alone. Reuse the files and let Cargo show the diagnostic.
    if display.colour
        && stderr
            .split(|b| *b == b'\n')
            .any(|line| line.starts_with(b"warning:"))
    {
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

/// An immediate launch bypasses Cargo's usual replay of fresh
/// diagnostics. It has its own progress and executable announcements.
pub(crate) fn launch_diagnostics(stderr: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if stderr.is_empty() {
        return out;
    }
    for line in stderr.split_inclusive(|b| *b == b'\n') {
        let (shown, kind) = shown(line);
        if kind != Line::Other {
            continue;
        }
        let shown = shown.strip_prefix(b"\x1b[K").unwrap_or(shown);
        let plain = unstyled(shown);
        if plain.starts_with(b" ")
            && plain.trim_ascii_start().starts_with(b"Executable ")
            && plain.trim_ascii_end().ends_with(b")")
            && memchr::memmem::find(&plain, b" (").is_some()
        {
            continue;
        }
        // Keep Cargo's rendered text until the launch destination is known.
        out.extend_from_slice(shown);
    }
    out
}

/// Cargo can also report a cached query failure without asking the
/// wrapper again. Recognize only the first error at the start of a
/// build, from this wrapper and before any compilation or script.
fn run_query_exit(
    job: &Job,
    report: &Report,
    attempted: bool,
    stderr: &[u8],
) -> Option<(i32, usize)> {
    if report.incomplete.is_some() || !report.programs.is_empty() {
        return None;
    }
    if !attempted {
        let cache = job
            .roots
            .path(crate::roots::TARGET)?
            .join(".rustc_info.json");
        let access = report.paths.get(&cache)?;
        if !access.own_read || access.others {
            return None;
        }
    }
    let wrapper = job.request.env.get(OsStr::new("RUSTC_WRAPPER"))?;
    // A manifest warning belongs before the blank line Cargo run
    // puts ahead of the error. Do not search inside a different error.
    let mut offset = 0;
    for line in stderr.split_inclusive(|&c| c == b'\n') {
        let text = unstyled(line);
        if !text.trim_ascii().is_empty() && !text.starts_with(b"warning: ") {
            break;
        }
        offset += line.len();
    }
    let raw = unstyled(&stderr[offset..]);
    let mut lines = raw.split(|&c| c == b'\n').map(<[u8]>::trim_ascii_end);
    let first = lines.next()?.strip_prefix(b"error: ")?;
    let (line, info) =
        if first == b"failed to run `rustc` to learn about target-specific information" {
            if !lines.next()?.is_empty() || lines.next()? != b"Caused by:" {
                return None;
            }
            (lines.next()?.strip_prefix(b"  ")?, true)
        } else {
            (first, false)
        };
    let line = line
        .strip_prefix(b"process didn't exit successfully: `")?
        .strip_prefix(wrapper.as_bytes())?
        .strip_prefix(b" ")?;
    let split = memchr::memmem::find(line, b"` (exit status: ")?;
    let (query, code) = line.split_at(split);
    if query.contains(&b'`') || query.contains(&0) {
        return None;
    }
    if info {
        if memchr::memmem::find(query, b" - --crate-name ___ --print=file-names ").is_none()
            || memchr::memmem::find(query, b" --emit").is_some()
        {
            return None;
        }
    } else if !query.ends_with(b" -vV") {
        return None;
    }
    let code = code.strip_prefix(b"` (exit status: ")?.strip_suffix(b")")?;
    if code.is_empty() || !code.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let code = std::str::from_utf8(code).ok()?.parse::<u8>().ok()?;
    (code != 0).then_some((i32::from(code), offset))
}

#[derive(Clone, Copy)]
pub(crate) struct CargoDisplay {
    pub(crate) quiet: bool,
    pub(crate) colour: bool,
}

impl CargoDisplay {
    pub(crate) fn render(self, text: &[u8]) -> Cow<'_, [u8]> {
        if self.colour {
            Cow::Borrowed(text)
        } else {
            unstyled(text)
        }
    }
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
    requested_display(&job.request.cwd, &job.request.args, None, |name| {
        job.request.env.get(OsStr::new(name)).cloned()
    })
}

fn requested_display(
    cwd: &Path,
    args: &[OsString],
    mut cli: Option<bool>,
    env: impl Fn(&str) -> Option<OsString>,
) -> Option<CargoDisplay> {
    let mut colour = None;
    let mut settings = Terminal::default();
    let mut args = args.iter();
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
        if arg.to_str().is_some_and(|s| crate::VALUED.contains(&s)) {
            args.next();
        }
    }
    settings.resolve(cwd, cli, colour, env)
}

/// Terminal settings have independent precedence. Leave verbose output
/// and conflicting defaults to Cargo, which may reject a launch.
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

/// The direct parsers also recognize quiet flags in the prefix.
pub(crate) fn direct_display(cwd: &Path, args: &[OsString], quiet: bool) -> Option<CargoDisplay> {
    requested_display(cwd, args, quiet.then_some(true), |name| {
        std::env::var_os(name)
    })
}

/// During a prebuild show progress immediately. Keep everything else
/// for a failure, since only a successful build has a second command
/// that can print the diagnostics itself.
struct ProgressOnly<W, D> {
    to: W,
    deferred: D,
    line: Vec<u8>,
    long_line: bool,
}

impl<W: Write, D: Write> ProgressOnly<W, D> {
    fn finish(mut self) -> io::Result<()> {
        // Cargo or a custom subcommand can leave the last line open.
        self.deferred.write_all(&self.line)
    }
}

impl<W: Write, D: Write> Write for ProgressOnly<W, D> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            // A single diagnostic can exceed the entire cache capture
            // limit. Bound the line we hold for recognizing progress.
            if self.long_line || self.line.len() + part.len() > 64 << 10 {
                self.deferred.write_all(&self.line)?;
                self.line.clear();
                self.deferred.write_all(part)?;
                self.long_line = !part.ends_with(b"\n");
                continue;
            }
            self.line.extend_from_slice(part);
            if !self.line.ends_with(b"\n") {
                break;
            }
            let (text, kind) = shown(&self.line);
            if kind == Line::Progress {
                // Without what erases a progress bar drawn before it.
                let text = text.strip_prefix(b"\x1b[K").unwrap_or(text);
                self.to.write_all(text)?;
            } else {
                self.deferred.write_all(&self.line)?;
            }
            self.line.clear();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

/// A Cargo command made ready to be looked up.
struct Prepared {
    for_run: bool,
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

// Only the supervisor of a diagnostic fallback receives this request.
static LEARN: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();

#[cfg(target_os = "linux")]
pub(crate) fn request_plan_observations(names: &str) {
    if names.len() <= 16 * 1024
        && let Ok(packages) = serde_json::from_str::<std::collections::HashSet<String>>(names)
        && !packages.is_empty()
        && std::env::var_os("JATO_EARLY_RECHECK").is_none_or(|v| v != "0")
    {
        let _ = LEARN.set(packages);
    }
}

fn learn_plans(target: Option<&LockedTarget>) -> bool {
    LEARN.get().is_some()
        && target
            .is_some_and(|lock| !lock.unmarked && !command::target_dir_is_empty(&lock.canonical))
}

fn prepare(cmd: &Command, name: &str) -> Result<Option<Prepared>> {
    if std::env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0") {
        return Ok(None);
    }
    prepare_session(cmd, name, false)
}

fn prepare_session(
    cmd: &Command,
    name: &str,
    only_if_verification_required: bool,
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
    let request = Request {
        program: cmd.get_program().to_owned(),
        args: cmd.get_args().map(OsStr::to_owned).collect(),
        cwd: std::env::current_dir()?,
        env,
        spare: false,
    };
    let (dirs, skipped) = match locate(&request) {
        Ok(location) => location,
        Err(e) => {
            log(name, format_args!("leaving the target to Cargo: {e:#}"));
            return Ok(None);
        }
    };
    let roots = dirs.roots();
    // Without whole builds the usual route is a direct exec into Cargo.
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
    // of the build, wherever the option stands. How much Cargo says about
    // its progress is not: none of that is repeated for a restored build.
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
        } else if arg == "-q" || arg == "--quiet" {
            skipped.push(i);
        }
    }
    let mut job = Job::build(request, name, roots, salt);
    job.facts.skipped = skipped;
    let mut store = match Store::open() {
        Ok(store) => store,
        Err(e) => {
            log(name, format_args!("no cache: {e:#}"));
            return Ok(None);
        }
    };
    crate::scratch::maintain(&mut store, false, true);
    let recipe = job.recipe();
    Ok(Some(Prepared {
        for_run: false,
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
    _guard: crate::ofd_lock::OfdLock,
    _writers: crate::index::TargetWriters,
    canonical: PathBuf,
    unmarked: bool,
    owner: Option<[u8; 32]>,
    counting: std::cell::Cell<Option<crate::sweep::Counting>>,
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
/// `target/` directory so simultaneous `jato build` calls never race restoring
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
        _guard: lock,
        _writers: crate::index::TargetWriters::begin(),
        canonical,
        unmarked,
        owner,
        counting: Default::default(),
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
fn report_continuation_miss(
    name: &str,
    entry: &'static str,
    miss: &command::ContinuationMiss,
    delegate: bool,
) {
    let (decision, action) = if delegate {
        ("delegated the populated target to Cargo", "delegate")
    } else {
        ("verifying the populated target", "verify")
    };
    let reason = miss.reason;
    let detail = format!(
        "action={action} entry={entry} stage={}{}",
        miss.stage, miss.fields
    );
    let line = format!("{decision} ({reason}) {detail}");
    crate::why::build_event(name, &line);
    if delegate && entry == "build" {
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
) -> Result<()> {
    // Cargo reports each artifact it did not have to rebuild.
    let fresh =
        String::from_utf8_lossy(&outcome.stdout).replace("\"fresh\":false", "\"fresh\":true");
    io::stdout().write_all(fresh.as_bytes())?;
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

pub(crate) fn managed(
    mut cmd: Command,
    checkout: &crate::managed::Checkout,
    reuse: crate::managed::Reuse,
) -> Result<i32> {
    use crate::managed::Reuse;
    checkout.attach(&mut cmd);
    if reuse == Reuse::Live {
        return live_cargo(cmd);
    }
    let begun = Instant::now();
    let Some(mut prepared) = prepare_session(&cmd, "cargo", false)? else {
        return live_cargo(cmd);
    };
    let lock = lock_target_as(
        &mut prepared,
        "cargo",
        begun,
        Some(&checkout.physical_target()),
    )?;
    let Some(target) = lock.as_ref().filter(|t| !t.unmarked) else {
        return live_cargo(cmd);
    };
    anyhow::ensure!(
        target.canonical == checkout.target(),
        "Cargo resolved a different managed target"
    );
    if reuse == Reuse::Compilers {
        // Cargo owns test and program execution. Its compiler invocations
        // can still be answered by their complete individual manifests.
        return supervise_unwatched(cmd, prepared.job, prepared.store, Some(target), None);
    }
    let Prepared {
        job, store, recipe, ..
    } = &mut prepared;
    // A miss at any stage, including a missing CAS object, gets the same
    // empty target as the first invocation. Never borrow parts of another
    // command or ask Cargo to trust a restored timestamp on an edit.
    let mut lookup = LookupCache::new(&job.roots);
    match command::reuse_cached(job, store, recipe, &mut lookup) {
        Ok(Some((outcome, manifest))) => {
            if let Some(display) = replay_display(job, &outcome.stderr) {
                let found = Instant::now();
                display_build(job, &outcome, &manifest, display, begun)?;
                finish_hit(job, store, Some(target), begun, found);
                return Ok(outcome.code);
            }
        }
        Ok(None) => (),
        Err(e) => log("managed", format_args!("snapshot declined: {e:#}")),
    }
    checkout.reset()?;
    crate::why::build_event("managed", "Cargo is planning in an empty private target");
    match supervise_once(cmd, prepared, "cargo", begun, true, None, Some(target))? {
        Supervised::Ran(code, _) => Ok(code),
        Supervised::Unwatched(mut cmd) => {
            checkout.reset()?;
            checkout.attach(&mut cmd);
            live_cargo(cmd)
        }
        Supervised::Doubted(_) => bail!("could not verify a build from an empty target"),
    }
}

/// Run a Cargo command that only builds, or fill in what it would build.
pub fn build(cmd: Command, name: &str) -> Result<i32> {
    let begun = Instant::now();
    // Collect script and nested compiler observations for diagnostic plans
    // even when whole-build reuse is disabled.
    let disabled = std::env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0");
    let (units_only, only_verify) = if disabled {
        let args: Vec<_> = cmd.get_args().map(OsStr::to_owned).collect();
        match crate::subcommand(&args).map(|(_, sub)| sub) {
            Some("build" | "b") => (true, false),
            Some("check" | "c" | "clippy") => (false, false),
            _ => (false, true),
        }
    } else {
        (false, false)
    };
    let Some(mut prepared) = prepare_session(&cmd, name, only_verify)? else {
        return command::passthrough(cmd);
    };
    let target_lock = lock_target(&mut prepared, name, begun)?;
    // Record compiler plans in the parent even when Cargo itself is
    // unwatched. Cargo can change the wrapper's library search list.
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
        && !learn_plans(target_lock.as_ref())
    {
        return supervise_unwatched(
            cmd,
            prepared.job,
            prepared.store,
            target_lock.as_ref(),
            None,
        );
    }
    if disabled
        || target_lock.as_ref().is_some_and(|t| t.unmarked)
        || learn_plans(target_lock.as_ref())
    {
        // Do not replay the check whose compiler observations we need.
        // Preserve already verified dependencies on a wider selection.
        let start = if !disabled && learn_plans(target_lock.as_ref()) {
            command::diagnostic_start(&prepared.job, &mut prepared.store)
        } else {
            None
        };
        return match supervise(
            cmd,
            prepared,
            name,
            begun,
            true,
            start,
            target_lock.as_ref(),
        )? {
            Supervised::Ran(code, _) => Ok(code),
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
            display_build(job, &outcome, &manifest, display, begun)?;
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
                    true,
                    Some(start),
                    target_lock.as_ref(),
                )? {
                    Supervised::Ran(code, _) => Ok(code),
                    Supervised::Unwatched(cmd) => {
                        drop(target_lock);
                        command::passthrough(cmd)
                    }
                    Supervised::Doubted(_) => bail!("a build from nothing cannot be in doubt"),
                };
            }
            // The unobserved path cannot tell that Cargo is about to
            // reuse an unlinted dependency as a primary package.
            Err(miss)
                if job.clippy_no_deps()
                    || crate::why::is_diagnostic()
                    || !command::leave_to_cargo(miss.reason) =>
            {
                report_continuation_miss(name, "build", &miss, false);
            }
            Err(miss) => {
                report_continuation_miss(name, "build", &miss, true);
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
        true,
        Some(&mut cache),
        target_lock.as_ref(),
    )? {
        Supervised::Ran(code, _) => Ok(code),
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
    /// The recorder threads have exited. Report their wait separately
    /// from publishing the remaining plans and joining an index sync.
    fn finish_recorders(&mut self, server: &Server) {
        self.mark("join_recorders");
        #[cfg(target_os = "linux")]
        server.shared.hit_plans.flush(&server.template);
        if let Some(plans) = &server.record_check_plans {
            plans.report(self.name);
        }
        self.mark("flush_plans");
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

/// Re-run a failed diagnostic selection under Cargo's normal locks, with
/// a private incremental directory for the compilers Cargo starts again.
pub fn retry_diagnostic(cmd: Command, parent: &std::path::Path) -> Result<i32> {
    let begun = Instant::now();
    let mut prepared =
        prepare_session(&cmd, "cargo", false)?.context("cannot isolate incremental state")?;
    let target_lock = lock_target(&mut prepared, "cargo", begun)?;
    let scratch = tempfile::tempdir_in(parent)?;
    supervise_unwatched(
        cmd,
        prepared.job,
        prepared.store,
        target_lock.as_ref(),
        Some(scratch),
    )
}

/// Run Cargo completely unwatched (for a target that is already mostly built)
/// while serving compiler wrappers through a lightweight in-process supervisor
/// that pools stores, deduplicates large-file hashing across concurrent crates,
/// and runs unit recording asynchronously behind a bounded worker pool.
fn supervise_unwatched(
    mut cmd: Command,
    job: Job,
    mut store: Store,
    target_lock: Option<&LockedTarget>,
    fresh_incremental: Option<tempfile::TempDir>,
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
    // When only compiler caching is requested, keep the stand-ins
    // in PATH. Watching the script on its own strips them to avoid
    // a nested observer, so the native compilers could never hit.
    if (fresh_incremental.is_some()
        || std::env::var_os("JATO_WHOLE_BUILDS").is_none_or(|v| v != "0"))
        && let Some(target) = job.roots.path(crate::roots::TARGET)
    {
        crate::scripts_cache::offer(&mut cmd, &store.dir, target);
    }
    let tokens = crate::jobs::offer(&mut cmd, &store.dir);
    let new_target = job
        .roots
        .path(crate::roots::TARGET)
        .and_then(NewTarget::make);
    let cargo_started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => {
            crate::jobs::withdraw(&mut cmd, tokens);
            crate::scripts_cache::withdraw(&mut cmd);
            cmd.env_remove("JATO_SESSION");
            drop(store);
            return if crate::managed::active() {
                live_cargo(cmd)
            } else {
                command::passthrough(cmd)
            };
        }
    };
    let pid = child.id();
    let cargo_exe = observe::running(pid);
    let shared = Arc::new(SharedStamps::for_cargo());
    store.set_shared_stamps(shared.clone());
    let server = Arc::new(Server {
        run_probe: None,
        clippy: matches!(crate::subcommand(&job.request.args), Some((_, "clippy"))),
        record_check_plans: crate::diag::PlanSelection::for_command(&job.request.args, &job.roots),
        mode: Mode::Unwatched {
            cargo_exe,
            fresh_incremental,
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
        parent_env: command::own_environment().collect(),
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
    whole: bool,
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
    if target_lock.is_some() && start.is_none() && !learn_plans(target_lock) {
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
    supervise(cmd, prepared, name, begun, whole, start, target_lock)
}

/// If Cargo relied on an unverified unit, its marker has been invalidated
/// under the profile lock. Keep the target lock and give Cargo one more
/// pass, without a starting build. Compiler-only checks need this too.
fn supervise(
    cmd: Command,
    prepared: Prepared,
    name: &str,
    begun: Instant,
    whole: bool,
    start: Option<command::Start>,
    target_lock: Option<&LockedTarget>,
) -> Result<Supervised> {
    let for_run = prepared.for_run;
    let verify_scripts = prepared.verified_markers.is_some();
    let mixed = prepared.job.mixed_target.is_some();
    let result = supervise_once(cmd, prepared, name, begun, whole, start, target_lock)?;
    let Supervised::Doubted(again) = result else {
        return Ok(result);
    };
    let mut prepared = prepare_session(&again, name, false)?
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
    prepared.for_run = for_run;
    if verify_scripts {
        prepared.verified_markers =
            command::verified_script_markers(&prepared.job, &mut prepared.store, &prepared.recipe);
    }
    supervise_once(again, prepared, name, begun, whole, None, target_lock)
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

/// Result of preparing a build ahead of `jato run` / `jato test` / `jato bench`.
pub enum ReadyOutcome {
    /// Verification build failed; propagate this non-zero exit status directly.
    Exit(i32),
    /// Build is ready (restored or freshly built); carries optional direct-exec
    /// metadata when the build was verified and unambiguous artifacts were found.
    Ready(Option<crate::direct_exec::ReadyExec>),
}

/// Lock-free fast path for `jato run` / `jato r`: when a recorded successful
/// build for this recipe (shared with `-q` and `--quiet`)
/// still holds for every observed input right now AND the resolved executable
/// (plus any shared libraries / non-TARGET outputs) already matches on disk,
/// launch it immediately via `direct_exec` without acquiring `locks/targets.lock`
/// or touching `target/`. Any miss, edit, missing/stale binary, or transient
/// `ETXTBSY`/`ENOENT` on `exec` returns `Ok(None)` so the caller falls back
/// cleanly to the normal locked `session::ready()` path.
pub fn try_run_fresh(
    args: &[OsString],
    at: usize,
    cmd: &Command,
    index: &mut crate::cas::CommandIndex,
) -> Result<Option<i32>> {
    if std::env::var_os("JATO_RECIPES").is_some() || !crate::direct_exec::can_run_binary(args, at)?
    {
        return Ok(None);
    }
    let begun = Instant::now();

    let Some(Prepared {
        job,
        mut store,
        recipe,
        ..
    }) = prepare(cmd, "cargo")?
    else {
        return Ok(None);
    };
    if job.roots.path(crate::roots::TARGET).is_none_or(|target| {
        WorkspaceUse::probe(
            job.roots.path(crate::roots::WORK),
            &canonical_target(target),
        ) == WorkspaceUse::Mixed
    }) {
        return Ok(None);
    }
    let found = command::verify_live_run(&job, &mut store, &recipe, |ready| {
        let resolved = crate::direct_exec::resolve_binary(args, at, ready, None).ok()??;
        Some((resolved.target.exe_rel.clone(), resolved))
    })?;
    if let Some((resolved, cost_ms)) = found {
        log(
            "run",
            format_args!(
                "verified live binary {} without target lock in {} ms",
                resolved.exe_path.display(),
                begun.elapsed().as_millis()
            ),
        );
        store.count("build_hit", 1);
        store.count("saved_ms", cost_ms);
        store.count("direct_exec", 1);
        drop(store);
        index.release();
        if let Some(code) = crate::direct_exec::exec_resolved_binary(&resolved, true)? {
            return Ok(Some(code));
        }
        // Transient ETXTBSY / ENOENT during concurrent replacement: fall
        // back to the locked `session::ready()` path.
        return Ok(None);
    }
    index.retain(&store);
    Ok(None)
}

/// Get the build done that a command needs before it runs what was built:
pub enum Dispatch<'a> {
    Run {
        args: &'a [OsString],
        at: usize,
        live_started: Instant,
    },
    Test {
        verify_fallback: bool,
    },
    Bench,
}

/// `cmd` is that command cut down to its build. A recorded build is filled
/// in without a word. One that has to be made is made here, where it can be
/// recorded as a whole, showing only what is being compiled; the command
/// itself then runs the verified executable directly when unambiguous, or
/// falls back to Cargo.
pub fn ready(
    cmd: Command,
    index: &mut crate::cas::CommandIndex,
    dispatch: Dispatch<'_>,
) -> Result<ReadyOutcome> {
    let name = "cargo";
    let verify_fallback = matches!(
        dispatch,
        Dispatch::Test {
            verify_fallback: true
        }
    );
    let begun = Instant::now();
    let disabled = std::env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0");
    let Some(mut prepared) = prepare_session(&cmd, name, disabled && !verify_fallback)? else {
        if verify_fallback {
            bail!("could not verify the selected test dependencies");
        }
        return Ok(ReadyOutcome::Ready(None));
    };
    prepared.for_run = matches!(dispatch, Dispatch::Run { .. });
    if !disabled {
        index.retain(&prepared.store);
    }
    let target_lock = lock_target(&mut prepared, name, begun)?;
    let escaped = target_lock.as_ref().is_some_and(|t| t.unmarked);
    if disabled || escaped {
        let must_verify = escaped || prepared.job.verify_target_units();
        return match supervise(
            cmd,
            prepared,
            name,
            begun,
            false,
            None,
            target_lock.as_ref(),
        )? {
            Supervised::Ran(0, exec) => Ok(ReadyOutcome::Ready(exec)),
            Supervised::Unwatched(_) if must_verify => {
                bail!("could not observe Cargo to verify the prepared build")
            }
            Supervised::Unwatched(_) => Ok(ReadyOutcome::Ready(None)),
            Supervised::Ran(code, _) => Ok(ReadyOutcome::Exit(code)),
            Supervised::Doubted(_) => bail!("Cargo could not verify the prepared artifacts"),
        };
    }
    let Prepared {
        job, store, recipe, ..
    } = &mut prepared;
    let mut cache = LookupCache::new(&job.roots);
    match command::reuse_cached(job, store, recipe, &mut cache) {
        Ok(Some((outcome, manifest))) => {
            let lookup_done = Instant::now();
            let ready_exec = if outcome.code == 0 && can_replay(job, &outcome.stderr) {
                crate::direct_exec::load(store, &manifest, &job.roots, &outcome.stderr)
            } else {
                None
            };
            finish_hit(job, store, target_lock.as_ref(), begun, lookup_done);
            return Ok(ReadyOutcome::Ready(ready_exec));
        }
        Ok(None) => (),
        Err(e) => log(name, format_args!("lookup failed: {e:#}")),
    }
    if let Dispatch::Run {
        args,
        at,
        live_started,
    } = dispatch
        && target_lock.as_ref().is_some_and(|t| t.owner.is_none())
        && !job.verify_target_units()
        && crate::direct_test::run::eligible(args, at)
    {
        match crate::direct_test::run::edit(
            args,
            at,
            job,
            store,
            recipe,
            &mut cache,
            live_started..begun,
        ) {
            Ok(Some((binary, _profiles))) => {
                // Keep both the target and Cargo profile locks until exec.
                // Their descriptors close before the program starts.
                store.count("direct_exec", 1);
                drop(prepared);
                index.release();
                crate::direct_exec::exec_resolved_binary(&binary, false)?;
                unreachable!("exec either replaces this process or fails")
            }
            Ok(None) => return Ok(ReadyOutcome::Exit(101)),
            Err(reason) => {
                let detail = format!("deferring to Cargo: {reason:#}");
                log("direct-run", &detail);
                // A parse error may include lines from the person's settings.
                if let Some(line) = detail.lines().next() {
                    crate::why::build_event("direct-run", line);
                }
            }
        }
    }
    let start = if !job.verify_target_units()
        && command::mostly_built_cached(job, store, recipe, Some(&mut cache))
    {
        match continue_build(job, store, recipe, &mut cache) {
            Ok(start) => Some(start),
            Err(miss) if command::leave_to_cargo(miss.reason) => {
                report_continuation_miss(name, "ready", &miss, true);
                return Ok(ReadyOutcome::Ready(None));
            }
            Err(miss) => {
                report_continuation_miss(name, "ready", &miss, false);
                None
            }
        }
    } else {
        None
    };
    let result = if let Some(start) = start {
        supervise(
            cmd,
            prepared,
            name,
            begun,
            false,
            Some(start),
            target_lock.as_ref(),
        )
    } else {
        make(
            cmd,
            prepared,
            name,
            begun,
            false,
            Some(&mut cache),
            target_lock.as_ref(),
        )
    }?;
    let outcome = match result {
        Supervised::Doubted(_) => bail!("Cargo could not verify the prepared artifacts"),
        Supervised::Unwatched(_) => bail!("could not observe Cargo to verify the prepared build"),
        Supervised::Ran(0, exec) => ReadyOutcome::Ready(exec),
        Supervised::Ran(code, _) => ReadyOutcome::Exit(code),
    };
    // Whoever stopped the build did not mean for the command to start.
    if STOPPED.load(Ordering::Acquire) {
        std::process::exit(130);
    }
    Ok(outcome)
}

/// Set when this process was asked to stop while a build it supervises ran.
static STOPPED: AtomicBool = AtomicBool::new(false);

/// The Cargo a stop of this process is passed on to: the one it supervises
/// now, 0 while none runs. A build can start Cargo more than once in one
/// process (a doubted build runs it again), and `ctrlc` takes one handler a
/// process, so the handler reads the process here each time it is called.
static CARGO: Mutex<i32> = Mutex::new(0);

/// Until dropped, a stop of this process is passed on to the Cargo named.
struct PassedStops;

impl Drop for PassedStops {
    fn drop(&mut self) {
        *CARGO.lock().unwrap_or_else(|e| e.into_inner()) = 0;
    }
}

/// Pass a stop of this process (SIGINT, SIGTERM, SIGHUP) on to `cargo`, which
/// it has just started, as SIGTERM.
fn pass_stops_to(cargo: u32) -> PassedStops {
    {
        let mut now = CARGO.lock().unwrap_or_else(|e| e.into_inner());
        *now = cargo as i32;
        // A stop that came while no Cargo ran, between a doubted build's two
        // runs, was passed on to nobody.
        if STOPPED.load(Ordering::Acquire) {
            unsafe { libc::kill(*now, libc::SIGTERM) };
        }
    }
    static HANDLER: std::sync::Once = std::sync::Once::new();
    HANDLER.call_once(|| {
        let _ = ctrlc::set_handler(|| {
            STOPPED.store(true, Ordering::Release);
            // Held across the signal: `wait_for` takes it before Cargo's
            // process id is given back, so the id is still Cargo's here.
            let cargo = CARGO.lock().unwrap_or_else(|e| e.into_inner());
            if *cargo > 0 {
                unsafe { libc::kill(*cargo, libc::SIGTERM) };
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
    /// To the end, with this exit status and optional direct-exec metadata.
    Ran(i32, Option<crate::direct_exec::ReadyExec>),
    /// It could not be watched and has not been started.
    Unwatched(Command),
    /// Cargo called it done without making again what had to be. What it
    /// started from has been taken out of the target directory.
    Doubted(Command),
}

/// Run Cargo under one observer and record the build as a whole. With
/// `whole` unset only Cargo's progress is shown, and what it printed is
/// kept for the record alone. `start` is an earlier build whose files have
/// been put in place for this one to start from.
fn supervise_once(
    mut cmd: Command,
    prepared: Prepared,
    name: &str,
    begun: Instant,
    whole: bool,
    start: Option<command::Start>,
    target_lock: Option<&LockedTarget>,
) -> Result<Supervised> {
    let Prepared {
        job,
        mut store,
        recipe,
        dirs,
        verified_markers,
        for_run,
    } = prepared;
    let terminal_out = io::stderr().is_terminal();
    let escaped = target_lock.is_some_and(|t| t.unmarked);
    let learning = learn_plans(target_lock);
    let record_build = !escaped && !std::env::var_os("JATO_WHOLE_BUILDS").is_some_and(|v| v == "0");
    if record_build {
        store.count(job.counter("miss"), 1);
    }

    // No other process can use this name, and it needs no cleaning up.
    let socket = format!(
        "jato-{}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let listener = UnixListener::bind_addr(&address(OsStr::new(&socket))?)?;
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
    // A diagnostic fallback must verify even fresh Cargo inputs.
    // A backdated change can otherwise pass whenever the observer
    // has no whole-build record, including with early checks disabled.
    let verify_units = escaped
        || learning
        || record_build
        || job.verify_target_units()
        || crate::why::is_diagnostic();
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
        test_event_limit: None,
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
        recheck: if learning && let Some(names) = LEARN.get() {
            crate::why::build_event(
                name,
                &format!("learning diagnostic plans for {} package(s)", names.len()),
            );
            Some(observe::Recheck::Plans {
                names,
                clippy: matches!(crate::subcommand(&job.request.args), Some((_, "clippy"))),
                verified: command::shared_guards(start.as_ref(), job.clippy_no_deps()),
            })
        } else if early && let Some(paths) = &verified_markers {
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
    if let Some(target) = job.roots.path(crate::roots::TARGET) {
        crate::scripts_cache::offer(&mut cmd, &store.dir, target);
    }
    // And the tokens for this build's own compilers, kept in the cache
    // directory until Cargo has gone.
    let tokens = crate::jobs::offer(&mut cmd, &store.dir);
    // Discarded passes cannot publish stale JSON. A failed prebuild
    // must also show the complete output even when it cannot be cached.
    // Spill only large streams to private, automatically removed files.
    const MEMORY: u64 = 64 << 10;
    let spool = || tempfile::spooled_tempfile_in(MEMORY as usize, &store.dir);
    let mut pending = (!whole || verify_units).then(spool);
    let mut diagnostics = spool();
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
    let mut prior_exec = start
        .as_ref()
        .and_then(|s| s.prior_launch(&store, &job.roots));
    let server = Arc::new(Server {
        run_probe: for_run.then(|| AtomicI32::new(0)),
        clippy: matches!(crate::subcommand(&job.request.args), Some((_, "clippy"))),
        record_check_plans: crate::diag::PlanSelection::for_command(&job.request.args, &job.roots),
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
        parent_env: command::own_environment().collect(),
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
        let copy_out = scope.spawn(|| match spool {
            Some(file) => capture.tee(out, file),
            None => capture.tee(out, io::stdout()),
        });
        let (stderr, streamed) = if whole {
            capture.tee(from, io::stderr())
        } else {
            let mut progress = ProgressOnly {
                to: io::stderr(),
                deferred: &mut diagnostics,
                line: Vec::new(),
                long_line: false,
            };
            let (stderr, streamed) = capture.tee(from, &mut progress);
            (stderr, streamed.and_then(|()| progress.finish()))
        };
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
    if (whole || !ran.success)
        && let Some(file) = &mut pending
    {
        file.rewind()?;
        io::copy(file, &mut io::stdout())?;
    }
    // Cargo run propagates an early compiler query failure, unlike
    // Cargo build. A compilation failure keeps the normal build status.
    let run_exit = if let Some(probe) = &server.run_probe
        && status.code() == Some(101)
    {
        let stage = probe.load(Ordering::Relaxed);
        ran.stderr
            .as_deref()
            .filter(|_| stage >= 0)
            .and_then(|stderr| run_query_exit(&job, &report, stage > 0, stderr))
    } else {
        None
    };
    if !whole && !ran.success {
        diagnostics.rewind()?;
        if let Some((_, offset)) = run_exit {
            if !cargo_display(&job).is_some_and(|d| d.quiet) {
                let stderr = ran.stderr.as_deref().expect("recognized query error");
                let mut dest = io::stderr().lock();
                dest.write_all(&stderr[..offset])?;
                dest.write_all(b"\n")?;
                dest.write_all(&stderr[offset..])?;
            }
        } else {
            io::copy(&mut diagnostics, &mut io::stderr())?;
        }
    }
    // A successful run prebuild may do its own launch. Keep exactly
    // what ProgressOnly withheld, including warnings, the progress row
    // before Finished and its erase sequence. If it spilled, leave the
    // announcement to Cargo. Never put this tail in a launch record.
    let run_tail = if for_run
        && ran.success
        && !whole
        && !job.request.args.iter().any(|a| a == "-q" || a == "--quiet")
        && cargo_display(&job).is_some_and(|display| !display.quiet)
    {
        let mut bytes = Vec::new();
        if matches!(diagnostics.stream_position()?, 1..=MEMORY) {
            diagnostics.rewind()?;
            io::copy(&mut diagnostics, &mut bytes)?;
        }
        Some(bytes)
    } else {
        None
    };
    drop(diagnostics);
    drop(pending);
    after.mark("verify");
    // Flush all pooled compiler stores before recording the whole build so
    // their learned stamps and counters are committed and visible.
    after.flush_stores(&server);
    // Compiler scopes have their own write reports. A new executable
    // may lack a launch record, for example if its native paths became
    // ambiguous. Its predecessor can no longer supply the runtime values.
    if parts.unusable.is_some() {
        prior_exec = None;
    } else if let Some(prior) = &mut prior_exec {
        prior.targets.retain(|t| !parts.wrote_target(&t.exe_rel));
    }
    // Without a complete diagnostic stream only Cargo can launch the
    // program and report the build's warnings.
    parts.ready_exec = if ran.success
        && !overlapped
        && let Some(stderr) = ran.stderr.as_deref()
    {
        crate::direct_exec::finalize(
            &job.roots,
            prior_exec,
            std::mem::take(&mut parts.exec_targets),
            &report,
            stderr,
        )
    } else {
        None
    };
    after.mark("prepare_exec");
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
    let mut ready_exec = parts.ready_exec.take();
    if let (Some(exec), Some(tail)) = (&mut ready_exec, run_tail) {
        exec.diagnostics = tail.into();
        exec.run_tail = true;
    }
    drop(parts);
    // Verification and publication are complete. The sweep takes its own
    // nonblocking profile locks. Holding ours would make every profile
    // look busy even when there is no other Cargo using it.
    drop(cargo_locks);
    after.finish(target_lock, &mut store);
    Ok(Supervised::Ran(
        run_exit.map_or(ran.code, |(code, _)| code),
        ready_exec,
    ))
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
    fn prebuild_progress_handles_long_split_and_unterminated_lines() {
        let mut progress = Vec::new();
        let mut held = Vec::new();
        let mut output = ProgressOnly {
            to: &mut progress,
            deferred: &mut held,
            line: Vec::new(),
            long_line: false,
        };
        let error = vec![b'x'; 256 << 10];
        output.write_all(b"   Compil").unwrap();
        output.write_all(b"ing app\nerror: ").unwrap();
        for chunk in error.chunks(1500) {
            output.write_all(chunk).unwrap();
            assert!(output.line.len() <= 64 << 10);
        }
        output
            .write_all(b"   Checking embedded\n    Checking lib\nlast")
            .unwrap();
        output.finish().unwrap();
        assert_eq!(progress, b"   Compiling app\n    Checking lib\n");
        let mut want = b"error: ".to_vec();
        want.extend(error);
        want.extend_from_slice(b"   Checking embedded\nlast");
        assert!(held == want);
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
        let (dirs, skipped) = locate(&request(&["build"], &[])).unwrap();
        assert_eq!(dirs.work.as_deref(), Some(root.as_path()));
        assert_eq!(dirs.target.as_deref(), Some(root.join("target").as_path()));
        assert!(skipped.is_empty());
        let (dirs, _) = locate(&request(
            &["build"],
            &[("CARGO_TARGET_DIR", "/elsewhere/t")],
        ))
        .unwrap();
        assert_eq!(dirs.target.as_deref(), Some(Path::new("/elsewhere/t")));
        let (dirs, skipped) = locate(&request(
            &["build", "--target-dir", "out", "--", "--target-dir", "x"],
            &[("CARGO_TARGET_DIR", "/elsewhere/t")],
        ))
        .unwrap();
        assert_eq!(
            dirs.target.as_deref(),
            Some(root.join("crates/a/out").as_path())
        );
        assert_eq!(skipped, [1, 2]);
        let (dirs, skipped) = locate(&request(&["build", "--target-dir=/abs/out"], &[])).unwrap();
        assert_eq!(dirs.target.as_deref(), Some(Path::new("/abs/out")));
        assert_eq!(skipped, [1]);
        let (dirs, _) = locate(&request(
            &["build"],
            &[("CARGO_TARGET_DIR", "/elsewhere/t/")],
        ))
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
