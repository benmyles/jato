//! Cargo's saved compiler answers go by the executable's location,
//! length and dates. A compiler or driver can be rewritten in place
//! without changing any of those. Have Cargo ask through the wrapper,
//! where the program itself is an observed input of every answer.

use crate::command;
use crate::manifest::{Env, path_dirs, which};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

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
