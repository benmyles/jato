//! Cargo's saved compiler answers go by the executable's location,
//! length and dates. A compiler or driver can be rewritten in place
//! without changing any of those. Have Cargo ask through the wrapper,
//! where the program itself is an observed input of every answer.

use crate::command;
use crate::manifest::{Env, path_dirs, which};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

/// Rustup can install the requested toolchain before its Cargo proxy
/// becomes Cargo. Local distributions can do this with no network access.
/// A subsequent build cannot stand in for an installation or roll one back.
pub(crate) fn installation_path(path: &Path) -> bool {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    static HOMES: OnceLock<Vec<PathBuf>> = OnceLock::new();
    let homes = HOMES.get_or_init(|| {
        let home = std::env::var_os("RUSTUP_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|dir| dir.join(".rustup")));
        let Some(home) = home.and_then(|dir| std::path::absolute(dir).ok()) else {
            return Vec::new();
        };
        let real = crate::roots::canonical_target(&home);
        if real == home {
            vec![home]
        } else {
            vec![home, real]
        }
    });
    homes.iter().any(|home| {
        path.strip_prefix(home)
            .is_ok_and(|rest| rest.starts_with("toolchains") || rest.starts_with("update-hashes"))
    })
}

fn configured(env: &Env, args: &[OsString], cwd: &Path) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    // A toolchain's rustc can be named explicitly, e.g. the pinned
    // nightly. Keep its environment the same as under Cargo alone.
    let dirs = path_dirs(cwd, env);
    let own = |program: &OsStr, base: &Path| {
        if program.as_encoded_bytes().contains(&b'/') {
            command::is_toolchains_own(&base.join(program))
        } else {
            which(program, &dirs).is_some_and(|path| command::is_toolchains_own(&path))
        }
    };
    !own(OsStr::new("rustc"), cwd) || crate::settings::custom_compiler(env, args, cwd, own)
}

/// Leave any existing .rustc_info.json where a build script can read
/// it. Cargo itself must not take the answers of an earlier compiler.
pub(crate) fn prepare(cmd: &mut Command, args: &[OsString], cwd: &Path) {
    let mut env: Env = command::own_environment().collect();
    for (key, value) in cmd.get_envs() {
        if let Some(value) = value {
            env.insert(key.to_owned(), value.to_owned());
        } else {
            env.remove(key);
        }
    }
    if configured(&env, args, cwd) {
        cmd.env("CARGO_CACHE_RUSTC_INFO", "0");
    }
}

/// In a build without a whole record there is no earlier observation
/// against which to check the selected compiler. An unchanged version
/// string can otherwise leave Cargo's own freshness markers satisfied.
pub(crate) fn verify_units(request: &command::Request) -> bool {
    let disabled = |name: &str| request.env.get(OsStr::new(name)).is_some_and(|v| v == "0");
    disabled("JATO_WHOLE_BUILDS")
        && disabled("CARGO_CACHE_RUSTC_INFO")
        && configured(&request.env, &request.args, &request.cwd)
}
