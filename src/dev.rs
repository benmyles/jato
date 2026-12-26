//! Cargo owns profile selection and output layout. These settings apply to
//! development builds explicitly requested through `jato dev`.
use std::ffi::OsString;
use std::process::Command;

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

fn fast_profile(args: &[OsString]) -> bool {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    !explicit_profile(&args[..end])
}

pub fn args(cmd: &mut Command, args: &[OsString]) {
    if !fast_profile(args) {
        cmd.args(args);
        return;
    }
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    // Put options after the action. A Cargo extension such as Clippy
    // receives only the arguments following its own name.
    cmd.arg(&args[0]);
    for setting in PROFILE {
        cmd.args(["--config", setting]);
    }
    if crate::managed::active() {
        // A private build starts empty. Saving incremental state here
        // costs time and space and no later invocation can use it.
        cmd.args(["--config", "profile.jato-dev.incremental=false"]);
    }
    cmd.args(&args[1..end]);
    cmd.args(["--profile", "jato-dev"]);
    cmd.args(&args[end..]);
}
