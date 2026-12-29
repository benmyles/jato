//! Managed commands can use an exact result or run under Cargo. The normal
//! wrapper also supports portable recipes and partial builds.
//! None of those describe the complete invocation being admitted here.

use crate::command::{self, Job, Request, Scope, field};
use crate::managed::environment::{Policy, inherited_budget};
use crate::manifest;
use crate::observe::Stamp;
use crate::scan::{self, Digest};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(crate) fn exact_only() -> bool {
    crate::managed::active()
}

/// On a managed miss, Cargo sees a clean target. There is no partial
/// restore, even for a previous run of the same command in that target.
pub(crate) fn allow_start() -> bool {
    !exact_only() && std::env::var_os("JATO_NEAR").is_none_or(|v| v != "0")
}

pub(crate) fn process_umask(status: &str) -> Option<u32> {
    let status = fs::read_to_string(status).ok()?;
    let mask = status.lines().find_map(|l| l.strip_prefix("Umask:"))?;
    u32::from_str_radix(mask.trim(), 8).ok()
}

/// A build script can change the mask before it starts another compiler.
/// Only the wrapper knows which mask the compiler will actually inherit.
#[cfg(target_os = "linux")]
pub(crate) fn same_umask(pid: u32) -> bool {
    process_umask(&format!("/proc/{pid}/status")) == Some(command::umask())
}

/// Bind the program file as well as its name. In particular a wrapper can
/// be edited in place, with its length and modification time preserved.
/// Its interpreter and any other programs it runs are observed as usual.
pub(crate) fn executable(path: &Path) -> Option<Digest> {
    if !manifest::executable(path) {
        return None;
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let stamp = Stamp::of(&meta);
    let (contents, len, _) = scan::digest_open(&mut file, &[]).ok()?;
    let resolved = fs::canonicalize(path).ok()?;
    if len != stamp.size
        || Stamp::of(&file.metadata().ok()?) != stamp
        || Stamp::of(&fs::metadata(path).ok()?) != stamp
    {
        return None;
    }
    let mut hash = blake3::Hasher::new_derive_key("jato executable v1");
    field(&mut hash, path.as_os_str().as_bytes());
    field(&mut hash, resolved.as_os_str().as_bytes());
    command::hash_program_stamp(&mut hash, &meta);
    hash.update(&contents);
    Some(*hash.finalize().as_bytes())
}

fn program(request: &Request) -> Option<PathBuf> {
    if request.program.as_bytes().contains(&b'/') {
        return Some(request.cwd.join(&request.program));
    }
    let path = request.env.get(OsStr::new("PATH"))?;
    let dirs = std::env::split_paths(path)
        .map(|dir| request.cwd.join(dir))
        .collect::<Vec<_>>();
    manifest::which(&request.program, &dirs)
}

/// The environment is the last part of the key. Keep the verified
/// prefix during a dev build lookup so trying older wrapper paths
/// never requires reading the Cargo executable a second time.
#[derive(Clone)]
pub(crate) struct Prefix(blake3::Hasher);

impl Prefix {
    pub(crate) fn recipe(self, job: &Job) -> Digest {
        self.project(&job.request.env)
    }

    pub(crate) fn project(self, env: &manifest::Env) -> Digest {
        self.with_environment(env, None, Policy::Project)
    }

    pub(crate) fn earlier_units(self, env: &manifest::Env) -> [Option<Digest>; 4] {
        let path = crate::managed::environment::searches(env)
            .then(|| self.clone().with_environment(env, None, Policy::WithPath));
        let budget = inherited_budget(env).then(|| {
            self.clone()
                .with_environment(env, None, Policy::WithBudgets)
        });
        let controls = self
            .clone()
            .with_environment(env, None, Policy::WithControls);
        [path, Some(controls), budget, Some(self.literal(env))]
    }

    pub(crate) fn literal(self, env: &manifest::Env) -> Digest {
        self.with_environment(env, None, Policy::Literal)
    }

    fn with_environment(
        self,
        env: &manifest::Env,
        wrapper: Option<&OsStr>,
        policy: Policy,
    ) -> Digest {
        let mut hash = self.0;
        if policy == Policy::Literal {
            hash.update(&(env.len() as u64).to_le_bytes());
        } else {
            field(&mut hash, policy.epoch(env));
        }
        for (name, value) in policy.inputs(env) {
            field(&mut hash, name.as_bytes());
            if let Some(path) = wrapper
                && name == "RUSTC_WRAPPER"
            {
                field(&mut hash, path.as_bytes());
            } else {
                field(&mut hash, value.as_bytes());
            }
        }
        *hash.finalize().as_bytes()
    }

    /// Only Jato's own Cargo launcher may vary. The real request, including
    /// the environment checked against the manifest, stays unchanged. These
    /// keys can locate a snapshot, never start an earlier executable.
    #[cfg(target_os = "linux")]
    pub(crate) fn earlier_builds(&self, job: &Job) -> Vec<(PathBuf, Digest)> {
        let env = &job.request.env;
        let Some(current) = crate::install_lock::image() else {
            return Vec::new();
        };
        if job.scope != Scope::Build
            || env
                .get(OsStr::new("RUSTC_WRAPPER"))
                .is_none_or(|p| p != current)
            || command::declares_env_name(env, b"RUSTC_WRAPPER")
        {
            return Vec::new();
        }
        let mut earlier = Vec::new();
        let budget = inherited_budget(env);
        for path in crate::install_lock::previous_images() {
            let key = |policy| {
                self.clone()
                    .with_environment(env, Some(path.as_os_str()), policy)
            };
            earlier.push((path.clone(), key(Policy::Project)));
            if crate::managed::environment::searches(env) {
                earlier.push((path.clone(), key(Policy::WithPath)));
            }
            earlier.push((path.clone(), key(Policy::WithControls)));
            if budget {
                earlier.push((path.clone(), key(Policy::WithBudgets)));
            }
        }
        earlier
    }
}

pub(crate) fn prefix(job: &Job, epoch: &str, mask: u32, salt: &[u8], cpu: &[u8]) -> Option<Prefix> {
    let request = &job.request;
    let mut hash = blake3::Hasher::new_derive_key("jato managed command v1");
    field(&mut hash, epoch.as_bytes());
    hash.update(&[
        u8::from(job.scope == Scope::Build),
        u8::from(job.tool),
        u8::from(job.mixed_target.is_some()),
    ]);
    hash.update(&mask.to_le_bytes());
    field(&mut hash, salt);
    field(&mut hash, cpu);
    field(&mut hash, request.program.as_bytes());
    hash.update(&executable(&program(request)?)?);
    field(&mut hash, request.cwd.as_os_str().as_bytes());
    for root in [&job.roots.work, &job.roots.target] {
        hash.update(&[u8::from(root.is_some())]);
        if let Some(root) = root {
            field(&mut hash, root.path.as_os_str().as_bytes());
            field(&mut hash, root.resolved().as_os_str().as_bytes());
        }
    }
    // Preserve the checked identity for an alternate object lookup. Do
    // not reread the compiler executable to vary its output argument.
    if let Some(prefix) = &job.native_prefix {
        prefix.get_or_init(|| hash.clone());
    }
    hash.update(&(request.args.len() as u64).to_le_bytes());
    for arg in &request.args {
        field(&mut hash, arg.as_bytes());
    }
    Some(Prefix(hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roots::{Root, Roots};
    use std::ffi::OsString;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn command(root: &Path) -> Job {
        let file = root.join("driver");
        fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let request = Request {
            program: "driver".into(),
            args: vec!["--quiet".into()],
            cwd: root.into(),
            env: [(OsString::from("PATH"), root.as_os_str().to_owned())].into(),
            spare: false,
        };
        Job::build(request, "cargo", Roots::default(), vec![])
    }

    fn recipe(job: &Job, epoch: &str, mask: u32, salt: &[u8], cpu: &[u8]) -> Option<Digest> {
        Some(prefix(job, epoch, mask, salt, cpu)?.recipe(job))
    }

    fn key(job: &Job) -> Digest {
        recipe(job, "epoch", 0o022, &[], &[]).unwrap()
    }

    #[test]
    fn variables_added_to_the_launch_count_even_if_the_compiler_never_reports_them() {
        let temp = tempfile::tempdir().unwrap();
        let mut job = command(temp.path());
        for scope in [Scope::Unit, Scope::Build] {
            job.scope = scope;
            let initial = key(&job);
            for name in [
                "CUSTOM_MACRO_INPUT",
                "CARGO_PRIMARY_PACKAGE",
                "CARGO_SBOM_PATH",
                "CARGO_TARGET_DIR",
                "CLIPPY_ARGS",
                "LD_LIBRARY_PATH",
                "LD_PRELOAD",
                "RUSTUP_TOOLCHAIN_SOURCE",
                "JATO_USER_SETTING",
            ] {
                job.request.env.insert(name.into(), OsString::new());
                let empty = key(&job);
                assert_ne!(empty, initial, "{name}");
                let set = |job: &mut Job, bytes| {
                    job.request
                        .env
                        .insert(name.into(), OsStr::from_bytes(bytes).into());
                    key(job)
                };
                assert_ne!(empty, set(&mut job, b"1"), "{name}");
                assert_ne!(set(&mut job, b"\xfe"), set(&mut job, b"\xff"), "{name}");
                job.request.env.remove(OsStr::new(name));
                assert_eq!(key(&job), initial, "{name}");
            }
        }
    }

    #[test]
    fn exact_recipes_bind_scope_location_arguments_and_mask() {
        let temp = tempfile::tempdir().unwrap();
        let mut job = command(temp.path());
        job.facts.skipped.push(0);
        let build = key(&job);
        assert_ne!(recipe(&job, "epoch", 0o077, &[], &[]), Some(build));
        assert_ne!(recipe(&job, "earlier", 0o022, &[], &[]), Some(build));
        job.request.args[0] = "-q".into();
        assert_ne!(key(&job), build);
        job.request.args[0] = "--quiet".into();
        job.scope = Scope::Unit;
        let unit = key(&job);
        assert_ne!(unit, build);
        job.request.cwd.push("subdir");
        assert_ne!(key(&job), unit);
        job.request.cwd.pop();
        job.roots.target = Root::target(Path::new("/one"));
        let one = key(&job);
        job.roots.target = Root::target(Path::new("/two"));
        assert_ne!(key(&job), one);
    }

    #[test]
    fn a_program_rewritten_in_place_needs_a_new_recipe() {
        let temp = tempfile::tempdir().unwrap();
        let job = command(temp.path());
        let path = temp.path().join("driver");
        let first = key(&job);
        let old = path.metadata().unwrap();
        fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(old.modified().unwrap())
            .unwrap();
        let new = path.metadata().unwrap();
        assert_eq!(old.ino(), new.ino());
        assert_eq!(old.len(), new.len());
        assert_eq!(old.modified().unwrap(), new.modified().unwrap());
        assert_ne!(key(&job), first);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(recipe(&job, "epoch", 0o022, &[], &[]).is_none());
        fs::remove_file(path).unwrap();
        assert!(recipe(&job, "epoch", 0o022, &[], &[]).is_none());
    }
}
