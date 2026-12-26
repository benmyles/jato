//! Cargo owns profile selection and output layout. These settings apply to
//! development builds explicitly requested through `jato dev`.
use std::ffi::OsString;
use std::process::Command;

pub const HELP: &str = "\
Usage
  jato dev [--cargo-profile] [build|run|test|check|clippy] [CARGO_ARGUMENTS...]
  jato dev watch [WATCH_OPTIONS...]
  jato dev path     Print this checkout's private target directory
  jato dev clean    Remove its files and keep cached compilations

With no action, build the workspace's default members. The jato-dev Cargo
profile inherits dev, sets optimization level 0 for the workspace and
dependencies, disables LTO and uses 16 codegen units. Workspace crates keep
line tables in unpacked split debug files. Dependencies omit debug info.
Use the same command in every worktree. Each has a private target. Jato
shares matching results and runs programs and tests live. Use --cargo-profile
for Cargo's default profile for this action, or --profile NAME or --release
for a specific profile. Explicit profiles and --target-dir use Cargo's layout.

Examples
  jato dev
  jato dev run -p cli -- --version
  jato dev test --workspace
  jato dev --cargo-profile test -p parser
";

const PROFILE: [&str; 9] = [
    "profile.jato-dev.inherits=\"dev\"",
    "profile.jato-dev.opt-level=0",
    "profile.jato-dev.package.\"*\".opt-level=0",
    "profile.jato-dev.build-override.opt-level=0",
    "profile.jato-dev.lto=\"off\"",
    "profile.jato-dev.codegen-units=16",
    "profile.jato-dev.debug=\"line-tables-only\"",
    "profile.jato-dev.split-debuginfo=\"unpacked\"",
    "profile.jato-dev.package.\"*\".debug=\"none\"",
];

pub(crate) fn default_build(args: &[OsString]) -> Option<Vec<OsString>> {
    if args
        .first()
        .is_some_and(|a| !a.as_encoded_bytes().starts_with(b"-") || a == "--version" || a == "-V")
    {
        return None;
    }
    let mut build = vec![OsString::from("build")];
    build.extend_from_slice(args);
    Some(build)
}

fn explicit_profile(args: &[OsString]) -> bool {
    args.iter().any(|a| {
        a == "--release"
            || a == "--profile"
            || a.as_encoded_bytes().starts_with(b"--profile=")
            || a.to_str()
                .and_then(|s| s.strip_prefix('-'))
                .is_some_and(|s| s.trim_start_matches(['q', 'v']).starts_with('r'))
    })
}

/// An explicit output directory or profile keeps Cargo's normal layout.
/// A dev build never changes policy because another worktree appeared.
pub(crate) fn isolated(args: &[OsString]) -> bool {
    if args.len() == 1 && (args[0] == "path" || args[0] == "clean") {
        return true;
    }
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let flags = &args[..end];
    crate::subcommand(flags).is_some_and(|(_, verb)| crate::managed::supports(verb))
        && !explicit_profile(flags)
        && !flags.iter().any(|a| {
            matches!(
                a.as_encoded_bytes().split(|b| *b == b'=').next(),
                Some(b"--target-dir" | b"--artifact-dir" | b"--out-dir" | b"-C")
            )
        })
}

pub fn args(cmd: &mut Command, args: &[OsString]) {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut words = args[..end].iter();
    let verb = loop {
        let Some(word) = words.next() else { break None };
        match word.to_str() {
            Some("--config" | "--color" | "-Z" | "-C") => {
                words.next();
            }
            Some(s) if s.starts_with('-') || s.starts_with('+') => (),
            other => break other,
        }
    };
    if explicit_profile(&args[..end])
        || !matches!(
            verb,
            Some(
                "build"
                    | "b"
                    | "check"
                    | "c"
                    | "run"
                    | "r"
                    | "test"
                    | "t"
                    | "clippy"
                    | "rustc"
                    | "doc"
                    | "d"
                    | "rustdoc"
                    | "clean"
                    | "bench"
            )
        )
    {
        cmd.args(args);
        return;
    }
    let prefix = usize::from(
        args.first()
            .is_some_and(|a| a.as_encoded_bytes().starts_with(b"+")),
    );
    cmd.args(&args[..prefix]);
    for setting in PROFILE {
        cmd.args(["--config", setting]);
    }
    if crate::managed::active() {
        // A private build starts empty. Saving incremental state here
        // costs time and space and no later invocation can use it.
        cmd.args(["--config", "profile.jato-dev.incremental=false"]);
    }
    cmd.args(&args[prefix..end]);
    cmd.args(["--profile", "jato-dev"]);
    cmd.args(&args[end..]);
}
