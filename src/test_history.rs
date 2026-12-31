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

mod runtime;
pub(crate) use runtime::Runtime;

/// Only the local development runner consults this history.
pub(crate) const PRODUCER: &str = "test run";
const PASS: &[u8] = b"jato successful development test v2";

// Each normalized input has one byte in the pass detail. The bits select
// which metadata went into the digest that follows those bytes.
const REFERENT: u8 = 1;
const LINK: u8 = 2;

fn metadata_digest(roots: &Roots, inputs: &[Input], selected: &[u8]) -> Option<Digest> {
    if inputs.len() != selected.len() || selected.iter().any(|&b| b & !(REFERENT | LINK) != 0) {
        return None;
    }
    let mut hash = command::observed_hasher("jato dev test metadata v2");
    for (input, &marked) in inputs.iter().zip(selected) {
        if marked == 0 {
            continue;
        }
        let path = roots.join(input.root, &input.path)?;
        if marked & REFERENT != 0 {
            let meta = fs::metadata(&path).ok()?;
            hash_metadata(
                &mut hash,
                Stamp::of(&meta),
                meta.nlink(),
                observe::file_mode(&meta),
            );
        }
        if marked & LINK != 0 {
            let meta = fs::symlink_metadata(&path).ok()?;
            if !meta.file_type().is_symlink() {
                return None;
            }
            hash_metadata(
                &mut hash,
                Stamp::of(&meta),
                meta.nlink(),
                observe::file_mode(&meta),
            );
        }
    }
    Some(*hash.finalize().as_bytes())
}

fn hash_metadata(hash: &mut blake3::Hasher, stamp: Stamp, links: u64, mode: u16) {
    hash.update(&stamp.dev.to_le_bytes());
    hash.update(&stamp.ino.to_le_bytes());
    hash.update(&stamp.size.to_le_bytes());
    hash.update(&stamp.mtime.to_le_bytes());
    hash.update(&stamp.ctime.to_le_bytes());
    hash.update(&links.to_le_bytes());
    hash.update(&mode.to_le_bytes());
}

fn metadata_holds(roots: &Roots, pass: &Manifest, detail: &[u8]) -> bool {
    let Some(body) = detail.strip_prefix(PASS) else {
        return false;
    };
    let Some((selected, digest)) = body.split_at_checked(pass.inputs.len()) else {
        return false;
    };
    digest.len() == 32
        && metadata_digest(roots, &pass.inputs, selected).is_some_and(|now| now == digest)
}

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

pub(crate) fn owns_runner(path: &Path, value: &OsStr) -> bool {
    matches!(
        value.as_bytes().strip_prefix(path.as_os_str().as_bytes()),
        Some(b" __dev_test" | b" __dev_test_env")
    )
}

fn live_output(args: &[OsString]) -> bool {
    // The first separator starts the harness arguments. After the
    // harness's own separator even option-like words are test filters.
    args.split(|arg| arg == "--").take(2).flatten().any(|arg| {
        matches!(
            crate::cargo_option(arg).0,
            b"--list"
                | b"--nocapture"
                | b"--no-capture"
                | b"--show-output"
                | b"--format"
                | b"--report-time"
                | b"--ensure-time"
                | b"--help"
                | b"-h"
                | b"--doc"
        )
    })
}

/// Do not replace an existing runner or guess which target Cargo will use.
fn native_runner(args: &[OsString]) -> bool {
    if args.iter().take_while(|arg| *arg != "--").any(|arg| {
        matches!(
            crate::cargo_option(arg).0,
            b"--target" | b"--config" | b"-C"
        )
    }) || env::vars_os().any(|(k, _)| {
        let name = k.as_bytes();
        matches!(
            name,
            b"CARGO_BUILD_TARGET" | b"RUSTDOC" | b"CARGO_BUILD_RUSTDOC"
        ) || (name.starts_with(b"CARGO_TARGET_") && name.ends_with(b"_RUNNER"))
    }) {
        return false;
    }
    let Ok(cwd) = env::current_dir() else {
        return false;
    };
    for dir in crate::cargo_config_dirs(&cwd) {
        match crate::read_cargo_config(&dir) {
            Ok(None) => (),
            Ok(Some((_, text))) => {
                let Ok(table) = text.parse::<toml::Table>() else {
                    return false;
                };
                if table
                    .get("env")
                    .and_then(|v| v.as_table())
                    .is_some_and(|vars| vars.contains_key(&runner_name()))
                    || table.contains_key("include")
                    || table
                        .get("build")
                        .is_some_and(|t| t.get("target").is_some() || t.get("rustdoc").is_some())
                    || table
                        .get("target")
                        .and_then(|v| v.as_table())
                        .is_some_and(|targets| targets.values().any(|s| s.get("runner").is_some()))
                {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    true
}

/// Cargo still starts the tests. A test with explicit runtime settings
/// needs the runner even when history is off or output is uncaptured.
pub(crate) fn offer(
    cmd: &mut Command,
    args: &[OsString],
    program: &Path,
    runtime: Option<Runtime>,
) -> Result<()> {
    if runtime.is_none()
        && (!cfg!(target_os = "linux")
            || disabled()
            || !observe::available()
            || live_output(args)
            || !native_runner(args))
    {
        return Ok(());
    }
    // Cargo splits a runner in the environment on whitespace.
    let Some(program) = program
        .to_str()
        .filter(|p| !p.contains(char::is_whitespace))
    else {
        ensure!(
            runtime.is_none(),
            "--test-env needs a Jato executable path without whitespace"
        );
        return Ok(());
    };
    let action = if let Some(runtime) = runtime {
        runtime.register()?;
        "__dev_test_env"
    } else {
        "__dev_test"
    };
    cmd.env(runner_name(), format!("{program} {action}"));
    Ok(())
}

struct Invocation {
    key: Digest,
    environment: Env,
    cwd: PathBuf,
    executable: PathBuf,
    stamp: Stamp,
}

impl Invocation {
    fn new(
        store: &mut Store,
        program: &OsStr,
        args: &[OsString],
        mut environment: Env,
        settings: &Runtime,
    ) -> Result<Self> {
        let cwd = env::current_dir()?;
        let executable = cwd.join(program);
        let meta = fs::metadata(&executable)?;
        ensure!(
            meta.is_file() && crate::manifest::executable(&executable),
            "test program unavailable"
        );
        let stamp = Stamp::of(&meta);
        let bytes = store.digest_known(&executable, stamp)?;
        // Leave all existing pass keys intact. Explicit runtime settings
        // get their own domain, even when a value equals the ambient one.
        let mut h = command::observed_hasher(if settings.vars.is_empty() {
            "jato dev test selection v1"
        } else {
            "jato dev test selection with runtime settings v1"
        });
        field(
            &mut h,
            crate::managed::environment::Policy::Project.epoch(&environment),
        );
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
            if !settings.vars.contains_key(name) {
                field(&mut h, name.as_bytes());
                field(&mut h, value.as_bytes());
            }
        }
        if !settings.vars.is_empty() {
            field(&mut h, b"");
            for (name, value) in &settings.vars {
                field(&mut h, name.as_bytes());
                field(&mut h, value.as_bytes());
                environment.insert(name.clone(), value.clone());
            }
        }
        Ok(Self {
            key: *h.finalize().as_bytes(),
            environment,
            cwd,
            executable,
            stamp,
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
                    && store
                        .verified_detail(&candidate, &pass)
                        .is_some_and(|(bytes, _)| metadata_holds(&roots, &pass, &bytes))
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
        let mut metadata = std::collections::HashMap::new();
        let dirs = path_dirs(&self.cwd, &self.environment);
        pass.record_searches(&roots, &dirs, &report, []);
        let links = report.test_links;
        let loader_dirs = report.test_loader_dirs;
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
            // The invocation covers execution alone. An explicit probe or
            // open can also see that this generation has a new file.
            if path == self.executable && !access.probed && !access.opened_for_read {
                continue;
            }
            let (root, rel) = roots.split(&path);
            // Once a file is open the test can query its descriptor
            // without making another observation by name.
            let loader_only = access.kind == Kind::Dir
                && access.listing.is_none()
                && !access.read
                && loader_dirs.contains(&path);
            if access.read || (access.probed && !access.link_only && !loader_only) {
                let referent = if matches!(access.kind, Kind::File | Kind::Dir) {
                    Some((
                        access.stamp.context("missing test metadata")?,
                        access.links,
                        access.mode,
                    ))
                } else {
                    None
                };
                let link = links.get(&path).copied();
                if referent.is_some() || link.is_some() {
                    metadata.insert(path.clone(), (referent, link));
                }
            }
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
        pass.normalize();
        let mut selected = Vec::with_capacity(pass.inputs.len());
        let mut hash = command::observed_hasher("jato dev test metadata v2");
        for input in &pass.inputs {
            let mut flags = 0;
            if let Some(&(referent, link)) = metadata.get(&input.path) {
                if let Some((stamp, count, mode)) = referent {
                    flags |= REFERENT;
                    hash_metadata(&mut hash, stamp, count, mode);
                }
                if let Some((stamp, count, mode)) = link {
                    flags |= LINK;
                    hash_metadata(&mut hash, stamp, count, mode);
                }
            }
            selected.push(flags);
        }
        let digest = *hash.finalize().as_bytes();
        ensure!(
            metadata_digest(&roots, &pass.inputs, &selected) == Some(digest),
            "test metadata changed while recording"
        );
        let mut detail = PASS.to_vec();
        detail.extend_from_slice(&selected);
        detail.extend_from_slice(&digest);
        pass.detail = *blake3::hash(&detail).as_bytes();
        store.commit(PRODUCER, &self.key, &pass, &detail, elapsed, &mut [])?;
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
    let cargo = crate::tool_is_parent("cargo");
    if !cargo && !crate::tool_is_parent("rustdoc") {
        return crate::invalid(words);
    }
    let explicit = words[0] == "__dev_test_env";
    let environment: Env = env::vars_os()
        .filter(|(k, _)| k != "JATO_SESSION" && k != runner.as_str())
        .collect();
    #[cfg(target_os = "linux")]
    let (supervisor, settings) = if explicit || cargo && !disabled() {
        match crate::session::test_environment(&environment, explicit) {
            Ok((s, settings)) => (Some(s), settings),
            Err(e) if explicit => return Err(e.context("receiving --test-env settings")),
            Err(_) => (None, Runtime::default()),
        }
    } else {
        (None, Runtime::default())
    };
    #[cfg(not(target_os = "linux"))]
    let settings = {
        ensure!(!explicit, "--test-env requires a native test runner");
        Runtime::default()
    };
    let fresh = || {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_remove(&runner)
            .env_remove("JATO_SESSION");
        // With a runner, rustdoc omits the path its merged harness needs
        // to start each example separately. An exit(0) could end them all.
        let path = Path::new(program);
        if !cargo
            && path.file_name() == Some(OsStr::new("rust_out"))
            && path.with_file_name("doctest_runner_2024.rs").is_file()
        {
            cmd.env("RUSTDOC_DOCTEST_BIN_PATH", program);
        }
        cmd.envs(&settings.vars);
        cmd
    };
    // libtest treats any value other than "0" as a request for live output.
    // Explicit runtime settings override the environment Cargo supplied.
    let setting = |name: &str| {
        settings
            .vars
            .get(OsStr::new(name))
            .or_else(|| environment.get(OsStr::new(name)))
    };
    let nocapture = setting("RUST_TEST_NOCAPTURE").is_some_and(|value| value != "0");
    let has_arg = |name: &[u8]| {
        args.iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| crate::cargo_option(arg).0 == name)
    };
    let shuffle = has_arg(b"--shuffle") || setting("RUST_TEST_SHUFFLE").is_some_and(|v| v != "0");
    // A fixed seed repeats the same order and remains eligible for a pass.
    let seeded = has_arg(b"--shuffle-seed") || setting("RUST_TEST_SHUFFLE_SEED").is_some();
    // Check --bench on the executable's arguments. Cargo's own --bench
    // selects a target and does not request benchmark measurements.
    if !cargo
        || disabled()
        || settings.live
        || nocapture
        || has_arg(b"--bench")
        || (shuffle && !seeded)
    {
        return command::passthrough(fresh());
    }
    let Ok(mut store) = Store::open() else {
        return command::passthrough(fresh());
    };
    let Ok(test) = Invocation::new(&mut store, program, args, environment, &settings) else {
        return command::passthrough(fresh());
    };
    let passed = test.passed(&mut store).unwrap_or(false);
    #[cfg(target_os = "linux")]
    if let Some(mut supervisor) = supervisor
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
