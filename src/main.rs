mod admission;
mod agent_kit;
mod attic;
mod cas;
mod command;
mod dev;
mod elsewhere;
mod facts;
mod install_lock;
mod jobs;
mod kept;
mod managed;
mod manifest;
mod marker;
#[cfg(target_os = "linux")]
mod misses;
mod mount;
mod observe;
mod parallel;
mod plans;
mod remote;
mod retain;
mod roots;
mod scan;
#[cfg(target_os = "linux")]
mod scratch;
mod script_files;
#[cfg(target_os = "linux")]
mod scripts_cache;
mod settings;
mod sweep;
mod why;
#[cfg(not(target_os = "linux"))]
mod scripts_cache {
    use anyhow::Result;
    use std::ffi::OsString;
    pub fn runner(args: &[OsString]) -> Result<i32> {
        let Some((binary, rest)) = args.split_first() else {
            anyhow::bail!("missing build-script binary");
        };
        let mut cmd = std::process::Command::new(binary);
        cmd.args(rest).env("JATO_SCRIPT_DIRECT", "1");
        crate::command::passthrough(cmd)
    }
}
#[cfg(target_os = "linux")]
mod session;
#[cfg(not(target_os = "linux"))]
mod session {
    //! Whole builds are only recorded where commands can be observed.
    use anyhow::Result;
    use std::ffi::{OsStr, OsString};
    pub fn check_storage(_: &[OsString], _: bool) -> Result<bool> {
        anyhow::bail!("unavailable on this platform")
    }
    pub fn ask(_: &OsStr, _: &OsStr, _: &[OsString], _: bool) -> Result<Option<i32>> {
        Ok(None)
    }
    pub fn build(cmd: std::process::Command, _: &str) -> Result<i32> {
        crate::command::passthrough(cmd)
    }
    pub fn cargo_execution(cmd: std::process::Command) -> Result<i32> {
        crate::command::passthrough(cmd)
    }
    pub fn managed(
        mut cmd: std::process::Command,
        checkout: &crate::managed::Checkout,
        _: crate::managed::Reuse,
        _: std::sync::Arc<crate::managed::Sessions>,
    ) -> Result<i32> {
        checkout.attach(&mut cmd)?;
        Ok(crate::command::exit_code(cmd.status()?))
    }
}
mod incremental;
mod index;
mod leftovers;
mod mdbx;
mod ofd_lock;
mod own_tree;
mod split_debug;
mod stamps;
mod target_cleanup;
mod target_lock;
mod test_history;
mod toolchain;
mod tools;
mod wire;

use anyhow::{Context, Result, bail};
use cas::{Store, cache_dir};
use std::env;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

/// Opt-in compiler, build-seed and native-tool acceleration.
pub(crate) fn accelerated() -> bool {
    env::var_os("JATO_ACCELERATE").is_some_and(|v| v == "1")
}

const HELP: &str = "\
Jato caches Rust compilations across checkouts.

  jato dev   check|build|test|bench|run|clippy [CARGO_ARGUMENTS...]
  jato cargo check|build|test|bench|run|clippy [CARGO_ARGUMENTS...]
  jato install-agent-kit [--uninstall]

Use dev while editing. It favors compile speed, uses a private target in
each checkout and shares verified results. Bare jato dev means dev build.
On a dev action, --cargo-profile keeps Cargo's usual profile.
Dev cache keys ignore inherited shell variables by default, including for
test passes. Build, toolchain and test inputs still count. Storage limits,
progress settings and launcher metadata normally leave cache keys alone.
Use JATO_KEY_ENV=NAME,OTHER for variables your build or tests depend on.
The shared cache defaults to 25% of its filesystem, aiming to keep 25%
free with a 10 GiB minimum budget. JATO_MAX_SIZE sets a custom limit.
Dev checks which tools an inherited absolute PATH finds. Unrelated directory
changes can still hit. Use JATO_KEY_ENV=PATH if the PATH text itself matters,
or JATO_KEY_ENV=PATH,LANG,LC_ALL to keep all three settings literal.
On dev build, --export-executables DIR saves selected programs in a fresh
directory under DIR and prints a JSON list of their absolute paths.
On dev test --no-run, --export-executables DIR saves only test executables
and reports each target's name, kind and persistent absolute path.
Whole hits can export just the executables. Large dev restores can use
verified Btrfs snapshots. JATO_SUBVOLUME=0 disables new subvolumes.
Use cargo for the project's own profiles, target and Cargo settings.
Dev test skips previous passes with matching code, arguments and observed
inputs. Set JATO_CACHE_TESTS=0 to run dev tests without using or saving passes.
On dev test, repeat --test-env NAME=VALUE to set variables for the tests
and key only their passes. Use it before -- with the native test runner.
Cargo test runs every selected test. Programs and benchmarks run live.
For timing on an unchanged target, JATO_OBSERVE=compilers lets Cargo
decide freshness on live cargo test, bench and run. It keeps compiler
caching and leaves the tests and programs outside Jato's observer.
Without filesystem support for file cloning, both modes warn and run plain Cargo.
Use install-agent-kit to install or refresh the bundled agent skill.

  jato dev build -p parser
  jato dev test -p parser --lib
  jato dev run -- --version
  jato cargo clippy --all-targets -- -D warnings
  jato cargo build --release
";

const MIGRATION: &str = concat!(
    "The command API has changed in Jato ",
    env!("CARGO_PKG_VERSION"),
    ". Re-read the Jato skill and documentation and update any tooling, workflows or scripts that invoke Jato."
);

/// Programs that stand in for a compiler in order to cache or distribute
/// its work.
pub(crate) const LAUNCHERS: &[&str] = &[
    "kache",
    "ccache",
    "sccache",
    "buildcache",
    "distcc",
    "icecc",
];

/// Whether `entry` is a link to such a program under another name.
fn stands_in(entry: &Path) -> bool {
    entry.is_symlink()
        && std::fs::canonicalize(entry).is_ok_and(|real| {
            real.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| LAUNCHERS.contains(&name))
        })
}

/// The tool that a variable names for Cargo, which hands it on to build
/// scripts: the compiler or rustdoc.
fn rust_tool(variable: &str) -> Option<(&'static str, &'static str)> {
    match variable {
        "RUSTC" | "CARGO_BUILD_RUSTC" => Some(("RUSTC", "rustc")),
        "RUSTDOC" | "CARGO_BUILD_RUSTDOC" => Some(("RUSTDOC", "rustdoc")),
        _ => None,
    }
}

/// PATH without the directories that hold nothing but links to such a
/// program under compilers' names. None if there are none.
///
/// A compiler started through one of them does its work behind another
/// cache, where it cannot be watched, so nothing that links could be
/// recorded. The compilers themselves are further along PATH.
fn without_launchers(path: &OsStr) -> Option<OsString> {
    let stand_ins = |dir: &Path| {
        // Looked at closely only if one of the usual names is such a link.
        ["cc", "gcc", "c++", "clang", "rustc", "cargo"]
            .iter()
            .any(|name| stands_in(&dir.join(name)))
            && std::fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().all(|entry| {
                    entry.file_name().as_encoded_bytes().starts_with(b".")
                        || stands_in(&entry.path())
                })
            })
    };
    let dirs: Vec<_> = env::split_paths(path).collect();
    let kept: Vec<_> = dirs.iter().filter(|dir| !stand_ins(dir)).collect();
    (kept.len() < dirs.len())
        .then(|| env::join_paths(kept).ok())
        .flatten()
}

/// Whether `name` is one of the variables build scripts take a C or C++
/// compiler from: CC, CXX, and those with HOST_ or TARGET_ before or a
/// target after.
fn names_c_compiler(name: &str) -> bool {
    let name = name
        .strip_prefix("HOST_")
        .or_else(|| name.strip_prefix("TARGET_"))
        .unwrap_or(name);
    ["CC", "CXX"].iter().any(|base| {
        name.strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
    })
}

/// The compiler in a setting like `kache cc`: what follows the launcher.
fn behind_launcher(value: &str) -> Option<&str> {
    let (first, rest) = value.trim().split_once(char::is_whitespace)?;
    let program = Path::new(first).file_name()?.to_str()?;
    (LAUNCHERS.contains(&program) && !rest.trim().is_empty()).then(|| rest.trim())
}

/// Settings that would start a C compiler, the Rust compiler or rustdoc
/// through a launcher, each with the value to use instead: the tool alone.
///
/// A C compiler is named behind its launcher, as in `kache cc`, in the
/// environment or in an `[env]` table of Cargo's configuration, which Cargo
/// applies to build scripts where the environment says nothing. rustc and
/// rustdoc are named by a path that is a link to the launcher, in the
/// environment or under `[build]`, and Cargo tells build scripts where they
/// are. Only the plainest form of a configuration entry is recognized:
/// `name = "value"`.
fn past_launchers(cwd: &Path) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    // What something nearer has already settled, whatever it said.
    let mut settled: Vec<String> = Vec::new();
    for (name, value) in env::vars_os() {
        let (Some(name), Some(value)) = (name.to_str(), value.to_str()) else {
            continue;
        };
        if names_c_compiler(name) {
            settled.push(name.to_owned());
            if let Some(compiler) = behind_launcher(value) {
                found.push((name.to_owned(), compiler.to_owned()));
            }
        }
    }
    // The short name wins over Cargo's own name for the same setting.
    for names in [
        ["RUSTC", "CARGO_BUILD_RUSTC"],
        ["RUSTDOC", "CARGO_BUILD_RUSTDOC"],
    ] {
        let Some(value) = names.iter().find_map(env::var_os) else {
            continue;
        };
        let (variable, tool) = rust_tool(names[0]).expect("named above");
        settled.push(variable.to_owned());
        if stands_in(Path::new(&value)) {
            found.push((variable.to_owned(), tool.to_owned()));
        }
    }
    // Nearest first, as Cargo ranks them; its own home directory last.
    for dir in cargo_config_dirs(cwd) {
        let Ok(Some((_, text))) = read_cargo_config(&dir) else {
            continue;
        };
        // Cargo interprets paths relative to the parent of .cargo.
        let base = dir.parent().unwrap_or(cwd);
        let mut table = "";
        for line in text.lines().map(str::trim) {
            if let Some(header) = line.strip_prefix('[') {
                table = header.split(']').next().unwrap_or_default().trim();
                continue;
            }
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            let value = value.split_once(" #").map_or(value, |(v, _)| v.trim());
            let Some(value) = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .filter(|v| !v.contains(['"', '\\']))
            else {
                continue;
            };
            let (variable, instead) = match table {
                "env" if names_c_compiler(name) => (name, behind_launcher(value)),
                "build" if matches!(name, "rustc" | "rustdoc") => {
                    let (variable, tool) = rust_tool(&name.to_uppercase()).expect("one of the two");
                    // A bare name is looked up along PATH, where the
                    // launchers' directories have been left out.
                    let direct = value.contains('/') && stands_in(&base.join(value));
                    (variable, direct.then_some(tool))
                }
                _ => continue,
            };
            if settled.iter().any(|known| known == variable) {
                continue;
            }
            settled.push(variable.to_owned());
            if let Some(instead) = instead {
                found.push((variable.to_owned(), instead.to_owned()));
            }
        }
    }
    found
}

fn main() {
    // Capture this executable's path(s) eagerly before any concurrent install
    // can unlink/replace it on disk (which appends " (deleted)" to /proc/self/exe).
    let _ = roots::startup_jato_paths();
    // The directory in which compilers' names lead to this program is for
    // build scripts. Whatever this process looks up or starts finds the
    // programs themselves.
    let stand_ins = env::var_os(tools::DIRECTORY);
    let raw_path = env::var_os("PATH");
    let is_script = env::args_os().nth(1).is_some_and(|a| a == "__script");
    if !is_script && let (Some(stand_ins), Some(path)) = (&stand_ins, &raw_path) {
        // Nothing else is running yet in this process.
        unsafe { env::set_var("PATH", tools::without(path, stand_ins)) };
    }
    let invoked = env::args_os().next();
    if let Some(name) = invoked.as_deref().and_then(tools::invoked_as) {
        let args: Vec<_> = env::args_os().skip(1).collect();
        let path = env::var_os("PATH").unwrap_or_default();
        let program = stand_ins
            .as_deref()
            .zip(raw_path.as_deref())
            .and_then(|(dir, raw)| tools::after(raw, dir))
            .and_then(|tail| tools::find(name, &tail))
            .or_else(|| tools::find(name, &path));
        let code = match program {
            Some(program) => reported(command::stand_in(&program, &args)).unwrap_or_else(|e| {
                eprintln!("jato: {name}: {e:#}");
                1
            }),
            None => {
                eprintln!("jato: {name}: not found on PATH");
                127
            }
        };
        std::process::exit(code);
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|a| a == "dev" || a == "cargo")
    {
        // A public command selects its own policy even if called from an
        // earlier private build. Only child wrappers inherit that policy.
        unsafe { env::remove_var("JATO_MANAGED") };
    } else {
        configure_path();
        if managed::active() {
            configure_managed();
        }
    }
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("jato: {e:#}");
            std::process::exit(1);
        }
    }
}

fn configure_path() {
    // Once per build: what this process starts inherits the result.
    if env::var_os("JATO_PATH").is_none() && env::var_os("JATO_DISABLE").is_none_or(|v| v != "1") {
        if let Some(path) = env::var_os("PATH")
            && let Some(cleaned) = without_launchers(&path)
        {
            // Nothing else is running yet in this process.
            unsafe { env::set_var("PATH", cleaned) };
        }
        unsafe { env::set_var("JATO_PATH", "1") };
    }
}

// Called by the CLI dispatcher before any worker threads start.
fn configure_managed() {
    unsafe {
        env::set_var("JATO_MANAGED", "1");
        env::set_var("JATO_NOTES", "0");
        env::set_var("JATO_JOBSERVER", "0");
        env::set_var("JATO_MOUNT", "0");
        env::set_var("JATO_SAVED_STATE", "0");
        env::set_var("JATO_ASYNC_RECORD", "0");
    }
}

#[derive(Clone, Copy, Default)]
struct CargoOptions {
    dev: bool,
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether `candidate` refers to `jato` itself (by filename, canonical target,
/// or inode), which must never be executed recursively as `cargo`.
fn is_jato_binary(candidate: &OsStr, path_env: Option<&OsStr>, own_exe: Option<&Path>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let p = Path::new(candidate);
    if p.file_name() == Some(OsStr::new("jato")) {
        return true;
    }
    let own_canon = own_exe.and_then(|e| std::fs::canonicalize(e).ok());
    let own_id = own_exe
        .and_then(|e| std::fs::metadata(e).ok())
        .map(|m| (m.dev(), m.ino()));
    let matches_self = |target: &Path| -> bool {
        if target.file_name() == Some(OsStr::new("jato")) {
            return true;
        }
        if let Ok(canon) = std::fs::canonicalize(target) {
            if canon.file_name() == Some(OsStr::new("jato")) {
                return true;
            }
            if own_canon.as_deref() == Some(canon.as_path()) {
                return true;
            }
        }
        if own_id.is_some()
            && let Ok(meta) = std::fs::metadata(target)
            && Some((meta.dev(), meta.ino())) == own_id
        {
            return true;
        }
        false
    };
    if p.components().count() > 1 {
        return matches_self(p);
    }
    if let Some(path_env) = path_env {
        for dir in env::split_paths(path_env) {
            let full = dir.join(p);
            if is_executable_file(&full) {
                return matches_self(&full);
            }
        }
    }
    false
}

/// Resolve the real `cargo` binary to invoke, guarding against `CARGO` (or a
/// `cargo` shim on `PATH`) pointing back to `jato`. For example, a shell script
/// running under `cargo watch` (which exports `CARGO`) that does
/// `CARGO=$(command -v jato)` re-exports `CARGO=/.../jato` to `jato`; without
/// this guard `jato` would exec itself under seccomp in an infinite loop.
///
/// Returns `(program, should_unset_cargo_env)`. Keeps the bare name `"cargo"`
/// whenever the first `cargo` on `PATH` is not `jato` so whole-build recipes
/// stay identical whether `CARGO` was unset or poisoned.
fn resolve_cargo(
    cargo_env: Option<&OsStr>,
    path_env: Option<&OsStr>,
    own_exe: Option<&Path>,
) -> Result<(OsString, bool)> {
    let mut poisoned = false;
    if let Some(cargo) = cargo_env
        && !cargo.is_empty()
    {
        if !is_jato_binary(cargo, path_env, own_exe) {
            return Ok((cargo.to_owned(), false));
        }
        poisoned = true;
    }
    if let Some(path_env) = path_env {
        let mut saw_first = false;
        for dir in env::split_paths(path_env) {
            let candidate = dir.join("cargo");
            if !is_executable_file(&candidate) {
                continue;
            }
            if !is_jato_binary(candidate.as_os_str(), None, own_exe) {
                // First `cargo` on PATH is real: use `"cargo"` to match normal recipes.
                let program = if !saw_first {
                    OsString::from("cargo")
                } else {
                    candidate.into_os_string()
                };
                return Ok((program, poisoned));
            }
            saw_first = true;
        }
        if saw_first || poisoned {
            bail!("CARGO resolves to jato and no real `cargo` executable was found on PATH");
        }
    } else if poisoned {
        bail!("CARGO points to jato and PATH is unset");
    }
    Ok((OsString::from("cargo"), false))
}

pub(crate) fn cargo_program() -> Result<(OsString, bool)> {
    let cargo_env = env::var_os("CARGO");
    let path_env = env::var_os("PATH");
    let own = install_lock::executable().ok();
    resolve_cargo(cargo_env.as_deref(), path_env.as_deref(), own.as_deref())
}

fn read_cargo_config(dir: &Path) -> Result<Option<(&'static str, String)>> {
    settings::read(dir)
}

fn cargo_config_dirs(cwd: &Path) -> impl Iterator<Item = std::path::PathBuf> + '_ {
    let home = env::var_os("CARGO_HOME")
        .filter(|p| !p.is_empty())
        .map(|p| cwd.join(p))
        .or_else(|| env::var_os("HOME").map(|p| Path::new(&p).join(".cargo")));
    cwd.ancestors().map(|dir| dir.join(".cargo")).chain(home)
}

// A user driver can reject a build or change what rustc sees. Only
// replace a known cache or this executable. A driver named "jato" in a
// package need not be us.
fn custom_wrapper(value: &OsStr, base: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    if value.is_empty()
        || Path::new(value)
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| LAUNCHERS.contains(&name))
    {
        return false;
    }
    let path = if value.as_bytes().contains(&b'/') {
        base.join(value)
    } else {
        let Some(path) = env::var_os("PATH").and_then(|paths| {
            env::split_paths(&paths)
                .map(|dir| dir.join(value))
                .find(|p| is_executable_file(p))
        }) else {
            return true;
        };
        path
    };
    if roots::own_jato_paths().contains(&path) {
        return false;
    }
    let identity = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino()));
    !matches!(
        (install_lock::executable().and_then(|p| identity(&p)), identity(&path)),
        (Ok(own), Ok(driver)) if own == driver
    )
}

// None asks the next configuration location. An explicit empty value
// shadows lower-priority settings. Includes and ambiguities need Cargo.
fn config_wrapper(config: &toml::Table, base: &Path) -> Option<bool> {
    if config.contains_key("include") {
        return Some(true);
    }
    let wrapper = config.get("build")?.get("rustc-wrapper")?;
    Some(
        wrapper
            .as_str()
            .is_none_or(|s| custom_wrapper(s.as_ref(), base)),
    )
}

fn wrapper_setting(text: &str, base: &Path) -> Option<bool> {
    if !text.contains("rustc-wrapper") && !text.contains("include") && !text.contains('\\') {
        return None;
    }
    match text.parse::<toml::Table>() {
        Ok(config) => config_wrapper(&config, base),
        Err(_) => Some(true),
    }
}

fn wrapper_override(args: &[OsString], cwd: &Path) -> Option<bool> {
    use std::os::unix::ffi::OsStrExt;
    let mut args = args.iter().take_while(|arg| *arg != "--");
    let mut cli = None;
    while let Some(arg) = args.next() {
        let value = if arg == "--config" {
            args.next().and_then(|v| v.to_str())
        } else if let Some(raw) = arg.as_bytes().strip_prefix(b"--config=") {
            std::str::from_utf8(raw).ok()
        } else if arg.as_bytes().starts_with(b"-C") {
            // Cargo may discover a different chain of config files.
            return Some(true);
        } else {
            continue;
        };
        let Some(value) = value else {
            return Some(true);
        };
        if !value.contains('=') || cwd.join(value).try_exists().unwrap_or(true) {
            // A command-line config file may be a pipe.
            return Some(true);
        }
        cli = wrapper_setting(value, cwd).or(cli);
    }
    if let Some(value) = env::var_os("RUSTC_WRAPPER") {
        return Some(custom_wrapper(&value, cwd));
    }
    cli.or_else(|| env::var_os("CARGO_BUILD_RUSTC_WRAPPER").map(|v| custom_wrapper(&v, cwd)))
}

fn caller_wraps_rustc(args: &[OsString], cwd: &Path) -> bool {
    wrapper_override(args, cwd)
        .or_else(|| {
            cargo_config_dirs(cwd).find_map(|dir| match read_cargo_config(&dir) {
                Ok(Some((_, text))) => wrapper_setting(&text, dir.parent().unwrap_or(cwd)),
                Ok(None) => None,
                Err(_) => Some(true),
            })
        })
        .unwrap_or(false)
}

fn native_cargo(args: &[OsString], options: CargoOptions) -> Result<Command> {
    let (cargo_exe, unset_cargo) = cargo_program()?;
    let mut cmd = Command::new(cargo_exe);
    if unset_cargo {
        cmd.env_remove("CARGO");
    }
    if options.dev {
        dev::args(&mut cmd, args);
    } else {
        cmd.args(args);
    }
    Ok(cmd)
}

fn cargo_command(args: &[OsString], options: CargoOptions, build_only: bool) -> Result<Command> {
    let mut cmd = native_cargo(args, options)?;
    cmd.env("RUSTC_WRAPPER", install_lock::executable()?);
    why::pass(&mut cmd);
    cmd.env("JATO_BUILD_GROUP", std::process::id().to_string());
    if env::var_os("JATO_CACHE_DIR").is_some() {
        cmd.env("JATO_CACHE_DIR", cache_dir()?);
    }
    // A tool started through another cache does its work where it cannot
    // be watched, and the build could not be recorded.
    if env::var_os("JATO_DISABLE").is_none_or(|v| v != "1") {
        let cwd = env::current_dir()?;
        for (name, tool) in past_launchers(&cwd) {
            cmd.env(name, tool);
        }
        // The C compilers and assemblers that build scripts start ask for
        // their results too, by way of a directory at the head of PATH in
        // which their names lead back here. Live programs inherit Cargo's
        // PATH, so offer them only when Cargo will not execute a target.
        if build_only && let Ok(cache) = cache_dir() {
            tools::offer(&mut cmd, &cache);
        }
        toolchain::prepare(&mut cmd, args, &cwd);
    }
    Ok(cmd)
}

/// Carry location-changing options over to Cargo metadata. The program's
/// own arguments following a second `--` belong to the invoked program.
fn cargo_metadata(
    mut cmd: Command,
    job: &[OsString],
) -> Result<(std::process::Command, Vec<std::path::PathBuf>)> {
    use std::os::unix::ffi::OsStrExt;
    if let Some(toolchain) = job.first().filter(|s| s.as_bytes().starts_with(b"+")) {
        cmd.arg(toolchain);
    }
    let mut excluded = Vec::new();
    let mut manifests = Vec::new();
    let mut args = job.iter().take_while(|a| *a != "--");
    while let Some(arg) = args.next() {
        let (option, inline) = cargo_option(arg);
        match option {
            b"--manifest-path" | b"--config" | b"--target-dir" | b"-Z" | b"-C" => {
                let value = inline
                    .or_else(|| args.next().map(OsString::as_os_str))
                    .context("missing Cargo option value")?;
                if option == b"--target-dir" {
                    excluded.push(std::path::absolute(value)?);
                } else if option == b"--manifest-path" {
                    manifests.push(value);
                } else {
                    cmd.arg(OsStr::from_bytes(option)).arg(value);
                }
            }
            b"--offline" | b"--locked" | b"--frozen" => {
                cmd.arg(arg);
            }
            _ if option.starts_with(b"-Z") || option.starts_with(b"-C") => {
                cmd.arg(arg);
            }
            _ => (),
        }
    }
    // A missing toolchain must be installed by the visible command.
    // A failed metadata probe already falls back to that command.
    cmd.env("RUSTUP_AUTO_INSTALL", "0")
        .args(["metadata", "--format-version", "1", "--no-deps"]);
    for manifest in manifests {
        cmd.arg("--manifest-path").arg(manifest);
    }
    Ok((cmd, excluded))
}

/// The Cargo subcommand among `args`, and where it stands.
fn subcommand(args: &[OsString]) -> Option<(usize, &str)> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut i = 0;
    while i < end {
        match args[i].to_str() {
            Some("--config" | "--color" | "-Z" | "-C" | "--explain") => i += 1,
            Some(word) if word.starts_with('-') || word.starts_with('+') => (),
            Some(word) => return Some((i, word)),
            None => return None,
        }
        i += 1;
    }
    None
}

/// Inspect Cargo options without changing what the selected Cargo receives.
/// In a group like `-qp` the first option taking a value ends the group.
/// Everything left in that word is the value, even if it looks like flags.
fn cargo_option(arg: &OsStr) -> (&[u8], Option<&OsStr>) {
    use std::os::unix::ffi::OsStrExt;
    let bytes = arg.as_bytes();
    if let Some(mut flags) = bytes.strip_prefix(b"-")
        && !flags.starts_with(b"-")
    {
        while let [b'q' | b'v' | b'r', rest @ ..] = flags {
            flags = rest;
        }
        let name: &[u8] = match flags.first() {
            Some(b'm') => b"--manifest-path",
            Some(b'p') => b"--package",
            Some(b'j') => b"--jobs",
            Some(b'F') => b"--features",
            Some(b'Z') => b"-Z",
            Some(b'C') => b"-C",
            _ => return (bytes, None),
        };
        let rest = &flags[1..];
        let value =
            (!rest.is_empty()).then(|| OsStr::from_bytes(rest.strip_prefix(b"=").unwrap_or(rest)));
        return (name, value);
    }
    let mut fields = bytes.splitn(2, |&b| b == b'=');
    (
        fields.next().unwrap_or_default(),
        fields.next().map(OsStr::from_bytes),
    )
}

fn takes_value(arg: &OsStr) -> bool {
    matches!(
        cargo_option(arg),
        (
            b"--package"
                | b"--exclude"
                | b"--jobs"
                | b"--bin"
                | b"--example"
                | b"--test"
                | b"--bench"
                | b"--features"
                | b"--target"
                | b"--target-dir"
                | b"--artifact-dir"
                | b"--profile"
                | b"--manifest-path"
                | b"--lockfile-path"
                | b"--message-format"
                | b"--color"
                | b"--config"
                | b"-C"
                | b"-Z",
            None
        )
    )
}

fn say(text: &str) -> Result<i32> {
    use std::io::Write;
    match std::io::stdout().write_all(text.as_bytes()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(0),
    }
}

/// Cargo can ask about the compiler before it exports CARGO, including
/// through a workspace driver. Later, the selected Cargo and its sibling
/// rustdoc can each start a target runner. Check the actual executable.
fn tool_is_parent(tool: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let parent = format!("/proc/{}/exe", std::os::unix::process::parent_id());
    let Ok(parent) = std::fs::metadata(parent) else {
        return false;
    };
    let is_parent = |path: &Path| {
        path.metadata()
            .is_ok_and(|p| (p.dev(), p.ino()) == (parent.dev(), parent.ino()))
    };
    let cargo = env::var_os("CARGO")
        .map(std::path::PathBuf::from)
        .or_else(|| tools::find("cargo", &env::var_os("PATH")?));
    if cargo.as_deref().is_some_and(|path| {
        if tool == "cargo" {
            is_parent(path)
        } else {
            is_parent(&path.with_file_name(tool))
        }
    }) {
        return true;
    }
    // With rustup, PATH can still name the proxy during Cargo's target
    // probe. Check the actual Cargo selected by rustup by file identity.
    let (Some(home), Some(toolchain)) =
        (env::var_os("RUSTUP_HOME"), env::var_os("RUSTUP_TOOLCHAIN"))
    else {
        return false;
    };
    is_parent(
        &Path::new(&home)
            .join("toolchains")
            .join(toolchain)
            .join("bin")
            .join(tool),
    )
}

/// A path or a rustc flag alone must never turn an invalid command into a
/// request to launch a program.
fn compiler_invocation(driver: &OsStr) -> bool {
    if tool_is_parent("cargo") {
        return true;
    }
    // Build scripts may invoke the wrapper themselves. An exported
    // RUSTC_WRAPPER alone does not authorize an arbitrary subcommand.
    let compiler = Path::new(driver).file_name() == Some(OsStr::new("rustc"))
        || env::var_os("RUSTC").as_deref() == Some(driver)
        || env::var_os("RUSTC_WORKSPACE_WRAPPER").as_deref() == Some(driver);
    compiler
        && env::var_os("RUSTC_WRAPPER")
            .or_else(|| env::var_os("CARGO_BUILD_RUSTC_WRAPPER"))
            .filter(|s| !s.is_empty())
            .is_some_and(|s| {
                is_jato_binary(
                    &s,
                    env::var_os("PATH").as_deref(),
                    env::current_exe().ok().as_deref(),
                )
            })
}

/// Cargo run also accepts program arguments without an explicit separator.
/// From the first positional argument on, even a flag belongs to the app.
fn cargo_end(words: &[OsString]) -> usize {
    let run = words.first().is_some_and(|a| a == "run");
    let mut i = 1;
    while i < words.len() {
        let word = &words[i];
        if word == "--" || (run && (word == "-" || !word.as_encoded_bytes().starts_with(b"-"))) {
            return i;
        }
        if run && takes_value(word) && words.get(i + 1).is_some_and(|v| v != "--") {
            i += 1;
        }
        i += 1;
    }
    words.len()
}

fn invalid(args: &[OsString]) -> Result<i32> {
    let name = args
        .iter()
        .take(2)
        .map(|a| format!("{a:?}"))
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!("jato: invalid command {name}\n{MIGRATION}\n\n{HELP}");
    Ok(2)
}

/// The integration harness compares counters after invoking the real CLI.
/// Serialize child reports and publish a complete file for each observation.
fn test_report() -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = cache_dir()?;
    if !dir.is_dir() {
        return Ok(());
    }
    let lock = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("test-stats.lock"))?;
    lock.lock()?;
    let store = Store::open()?;
    let mut stats = serde_json::to_value(store.stats()?)?;
    stats["why"] = why::last().unwrap_or_default().into();
    if let Some(target) = env::var_os("CARGO_TARGET_DIR") {
        stats["target_why"] = why::for_target(&dir, Path::new(&target))
            .unwrap_or_default()
            .into();
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(&mut file, &stats)?;
    file.flush()?;
    file.persist(dir.join("test-stats.json"))?;
    Ok(())
}

fn reported(result: Result<i32>) -> Result<i32> {
    if env::var_os("JATO_TEST_STATS").is_some_and(|v| v == "1")
        && env::var_os("JATO_BUILD_GROUP").is_none()
        && env::var_os("JATO_SESSION").is_none()
    {
        test_report()?;
    }
    result
}

fn run() -> Result<i32> {
    let mut args: Vec<_> = env::args_os().skip(1).collect();
    let Some(first) = args.first() else {
        return say(HELP);
    };
    let development = match first.to_str() {
        Some("--version" | "-V") if args.len() == 1 => {
            return say(concat!("jato ", env!("CARGO_PKG_VERSION"), "\n"));
        }
        Some("--help" | "-h" | "help") if args.len() == 1 => return say(HELP),
        Some("install-agent-kit") => {
            return match &args[1..] {
                [] => agent_kit::run(false),
                [flag] if flag == "--uninstall" => agent_kit::run(true),
                [flag] if flag == "--help" || flag == "-h" => say(agent_kit::HELP),
                _ => invalid(&args),
            };
        }
        Some("dev") => true,
        Some("cargo") => false,
        Some("__dev_test" | "__dev_test_env") => return test_history::run(&args),
        Some("__answer") if args.len() == 2 => {
            let fd = args[1].to_str().and_then(|s| s.parse().ok());
            return Ok(observe::answer(fd.context("bad descriptor")?));
        }
        Some("__script") if args.len() >= 2 => return scripts_cache::runner(&args[1..]),
        _ if compiler_invocation(first) => {
            return reported(command::wrap(first, &args[1..]));
        }
        _ => return invalid(&args),
    };
    if args.len() == 2 && (args[1] == "--help" || args[1] == "-h") {
        return say(HELP);
    }
    if development
        && args
            .get(1)
            .is_none_or(|a| a.as_encoded_bytes().starts_with(b"-"))
    {
        args.insert(1, "build".into());
    }
    let Some(name @ ("build" | "check" | "clippy" | "test" | "run" | "bench")) =
        args.get(1).and_then(|a| a.to_str())
    else {
        return invalid(&args);
    };
    let mut words = args[1..].to_vec();
    let mut end = cargo_end(&words);
    let tests = if words[..end]
        .iter()
        .any(|s| cargo_option(s).0 == b"--test-env")
    {
        if !development || name != "test" {
            bail!("--test-env is available on jato dev test");
        }
        let settings = test_history::Runtime::take(&mut words)?;
        end = cargo_end(&words);
        Some(settings)
    } else {
        None
    };
    let mut fast = development;
    if development {
        for i in (1..end).rev() {
            if words[i] == "--cargo-profile" {
                words.remove(i);
                end -= 1;
                fast = false;
            }
        }
    }
    if words[..end].iter().any(|a| a == "-h" || a == "--help") {
        return command::passthrough(native_cargo(&words, CargoOptions::default())?);
    }
    let export = if words[..end]
        .iter()
        .any(|a| cargo_option(a).0 == b"--export-executables")
    {
        if !development || !(name == "build" || name == "test" && builds_only(name, &words)) {
            bail!("--export-executables requires jato dev build or jato dev test --no-run");
        }
        let export = managed::Export::take(&mut words)?;
        end = cargo_end(&words);
        export
    } else {
        None
    };
    let ready = session::check_storage(&words[..end], development).unwrap_or_else(|e| {
        eprintln!("jato: warning: could not verify file cloning {e:#}. Running plain Cargo.");
        false
    });
    if !ready {
        if let Some(settings) = tests {
            settings.plain(&mut words)?;
        }
        if let Some(export) = export {
            let workspace = (name == "test")
                .then(|| managed::workspace(&words, false).ok())
                .flatten();
            return managed::Export::open(export, name, workspace)?.plain(&mut words);
        }
        return command::passthrough(native_cargo(&words, CargoOptions::default())?);
    }
    // Make the program boundary explicit for downstream Cargo option readers.
    if words.get(end).is_some_and(|a| a != "--") {
        words.insert(end, "--".into());
    }
    let words = &words[..];
    let options = CargoOptions { dev: fast };
    // Admission can re-exec the running image. Do that before setting
    // the private compiler environment or acquiring a checkout lock.
    install_lock::enter()?;
    configure_path();
    if development {
        let share = env::var_os("JATO_MOUNT").is_none_or(|v| v != "0");
        configure_managed();
        return reported(managed::development(words, options, share, export, tests));
    }
    if env::var_os("JATO_DISABLE").is_some_and(|v| v == "1")
        || caller_wraps_rustc(words, &env::current_dir()?)
    {
        return command::passthrough(native_cargo(words, options)?);
    }
    why::begin(name);
    let build_only = builds_only(name, words);
    let cmd = cargo_command(words, options, build_only)?;
    // A command that might execute user code always goes through Cargo.
    // Jato never guesses a test selection or constructs a second command.
    reported(if build_only {
        session::build(cmd, "cargo")
    } else {
        session::cargo_execution(cmd)
    })
}

fn cargo_timings(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> bool {
    args.into_iter()
        .take_while(|arg| arg.as_ref() != "--")
        .any(|arg| cargo_option(arg.as_ref()).0 == b"--timings")
}

fn builds_only(name: &str, args: &[OsString]) -> bool {
    match name {
        "build" | "check" | "clippy" => true,
        "test" | "bench" => args
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--no-run"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timings_only_counts_cargo_arguments() {
        assert!(cargo_timings(["build", "--timings"]));
        assert!(cargo_timings(["check", "--timings=html"]));
        assert!(!cargo_timings(["test", "--", "--timings"]));
        assert!(!cargo_timings(["build", "--timings-extra"]));
    }

    #[test]
    fn run_stops_at_the_first_program_argument() {
        for (args, end) in [
            ("run -qj 2 -vF extra -qp demo arg --release", 7),
            ("run -qj2 -vFextra -qp=demo arg --help", 4),
            ("run -qm=project/Cargo.toml - --cargo-profile", 2),
            ("run -m project/Cargo.toml -- -m other", 3),
            ("run -qpm -mproject/Cargo.toml --offline", 4),
            ("run -p -- --help", 2),
            ("run -p", 2),
        ] {
            let words = args
                .split_whitespace()
                .map(OsString::from)
                .collect::<Vec<_>>();
            assert_eq!(cargo_end(&words), end, "{args}");
        }
    }

    #[test]
    fn a_compiler_named_behind_a_launcher_is_named_alone() {
        assert_eq!(behind_launcher("kache cc"), Some("cc"));
        assert_eq!(
            behind_launcher("/usr/bin/ccache  gcc -m64"),
            Some("gcc -m64")
        );
        assert_eq!(behind_launcher("cc"), None);
        assert_eq!(behind_launcher("kache"), None);
        assert_eq!(behind_launcher("clang --target=x"), None);
        for name in [
            "CC",
            "CXX",
            "HOST_CC",
            "TARGET_CXX",
            "CC_x86_64-unknown-linux-gnu",
        ] {
            assert!(names_c_compiler(name), "{name}");
        }
        for name in ["CCACHE_DIR", "CXXFLAGS", "RUSTC", "HOST_CCX", "ACC"] {
            assert!(!names_c_compiler(name), "{name}");
        }
    }

    #[test]
    fn resolve_cargo_guards_against_recursive_jato_invocation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin_a = dir.path().join("bin-a");
        let bin_b = dir.path().join("bin-b");
        std::fs::create_dir_all(&bin_a).unwrap();
        std::fs::create_dir_all(&bin_b).unwrap();
        let fake_jato = bin_a.join("jato");
        let fake_cargo = bin_b.join("cargo");
        let symlink_to_jato = bin_a.join("my-wrapper");
        for file in [&fake_jato, &fake_cargo] {
            std::fs::write(file, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::os::unix::fs::symlink(&fake_jato, &symlink_to_jato).unwrap();
        let path_normal = env::join_paths([&bin_a, &bin_b]).unwrap();

        // Unset CARGO with real cargo first on PATH keeps bare "cargo".
        assert_eq!(
            resolve_cargo(None, Some(&path_normal), Some(&fake_jato)).unwrap(),
            (OsString::from("cargo"), false)
        );
        // Explicit custom non-jato CARGO is preserved untouched.
        assert_eq!(
            resolve_cargo(
                Some(fake_cargo.as_os_str()),
                Some(&path_normal),
                Some(&fake_jato)
            )
            .unwrap(),
            (fake_cargo.clone().into_os_string(), false)
        );
        // Poisoned CARGO pointing to jato (by path, bare name, or symlink) falls back to real cargo and unsets CARGO.
        for poisoned in [
            fake_jato.as_os_str(),
            OsStr::new("jato"),
            symlink_to_jato.as_os_str(),
            OsStr::new("my-wrapper"),
        ] {
            assert_eq!(
                resolve_cargo(Some(poisoned), Some(&path_normal), Some(&fake_jato)).unwrap(),
                (OsString::from("cargo"), true),
                "poisoned={poisoned:?}"
            );
        }
        // If `cargo` earlier on PATH is itself symlinked to jato, skip it and pick the real cargo further down PATH.
        let cargo_shim = bin_a.join("cargo");
        std::os::unix::fs::symlink(&fake_jato, &cargo_shim).unwrap();
        assert_eq!(
            resolve_cargo(None, Some(&path_normal), Some(&fake_jato)).unwrap(),
            (fake_cargo.clone().into_os_string(), false)
        );
        assert_eq!(
            resolve_cargo(
                Some(fake_jato.as_os_str()),
                Some(&path_normal),
                Some(&fake_jato)
            )
            .unwrap(),
            (fake_cargo.into_os_string(), true)
        );
        // When no real cargo exists anywhere on PATH, fail cleanly instead of self-exec looping.
        let path_only_jato = env::join_paths([&bin_a]).unwrap();
        assert!(
            resolve_cargo(
                Some(fake_jato.as_os_str()),
                Some(&path_only_jato),
                Some(&fake_jato)
            )
            .is_err()
        );
        assert!(resolve_cargo(None, Some(&path_only_jato), Some(&fake_jato)).is_err());
    }
}
