//! What a developer sees when Cargo asks Jato for a unit.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn project(source: &str) -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='sample'\nversion='0.1.0'\nedition='2021'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), source).unwrap();
    temp
}

fn dev(dir: &Path) -> Command {
    dev_with(dir, Path::new(env!("CARGO_BIN_EXE_jato")))
}

fn dev_with(dir: &Path, jato: &Path) -> Command {
    let mut cmd = Command::new(jato);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if (name.starts_with("JATO_") && !matches!(&*name, "JATO_STORAGE" | "JATO_NOTES"))
            || name.starts_with("CARGO_")
            || name.starts_with("RUSTC")
        {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(dir.join("project"))
        .env_remove("RUSTFLAGS")
        .env("CARGO", env!("CARGO"))
        .env("CARGO_HOME", dir.join("cargo"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("TMPDIR", dir)
        .env("JATO_CACHE_DIR", dir.join("cache"))
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .env("JATO_STAMPS_MB", "4")
        .env("JATO_KEEP_FOR", "0")
        .env("JATO_ATTIC", "0")
        .arg("dev");
    cmd
}

// A new inode at the same public name gives Cargo another leased wrapper.
// Supply a dev binary from before the observer handoff to test the upgrade
// as well as the normal replacement of a current binary.
#[test]
fn replacing_jato_keeps_live_compiler_records_and_sessions() {
    let lib = |value: u32| {
        format!(
            r#"
#[test] fn read() {{
    println!("wrapper={{:?}} value={value}", option_env!("RUSTC_WRAPPER"));
}}"#
        )
    };
    let temp = project(&lib(41));
    let root = temp.path();
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    let jato = home.join("jato");
    let install = |source: &Path| {
        let next = home.join("next");
        fs::copy(source, &next).unwrap();
        fs::rename(next, &jato).unwrap();
    };
    let test = || {
        let mut cmd = dev_with(root, &jato);
        if std::env::var_os("RUSTUP_HOME").is_none()
            && let Some(dir) = std::env::home_dir()
        {
            cmd.env("RUSTUP_HOME", dir.join(".rustup"));
        }
        let (stdout, stderr) = run(cmd.env("HOME", &home).env("JATO_LOG", "debug").args([
            "test",
            "--lib",
            "--",
            "--nocapture",
            "--test-threads=1",
        ]));
        let line = stdout
            .lines()
            .find_map(|s| s.split_once("wrapper="))
            .unwrap()
            .1
            .to_string();
        (line, stderr)
    };
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let earlier = std::env::var_os("JATO_TEST_DEV_EARLIER").map(PathBuf::from);
    install(earlier.as_deref().unwrap_or(current));
    let (before, _) = test();
    install(current);
    let (after, trace) = test();
    assert_eq!(before, after);
    assert!(
        trace.contains("[rustc] hit") && trace.contains("[sample] hit"),
        "{trace}"
    );
    fs::write(root.join("project/src/lib.rs"), lib(42)).unwrap();
    let (edit, trace) = test();
    assert_eq!(edit, before.replace("value=41", "value=42"));
    assert!(
        trace.contains("[sample] gave rustc the previous dev session"),
        "{trace}"
    );
}

fn run(cmd: &mut Command) -> (String, String) {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stdout.contains("] miss:"), "{stdout}");
    (stdout, stderr)
}

fn miss<'a>(stderr: &'a str, name: &str) -> &'a str {
    let prefix = format!("jato [{name}] miss: ");
    let mut reasons = stderr.lines().filter_map(|line| line.strip_prefix(&prefix));
    let reason = reasons.next().unwrap_or_else(|| panic!("{stderr}"));
    assert!(!reason.is_empty() && reasons.next().is_none(), "{stderr}");
    reason
}

#[test]
fn dev_explains_each_missed_compilation_once_and_keeps_cargo_stdout() {
    let temp = project(r#"pub const FIRST: &str = env!("SAMPLE_TOKEN");"#);
    let source = temp.path().join("project/src/lib.rs");
    let check = |token: &str| {
        let mut cmd = dev(temp.path());
        cmd.arg("check").env("SAMPLE_TOKEN", token);
        cmd
    };
    let old = "old-private-value";
    let new = "new-private-value";
    let (stdout, cold) = run(&mut check(old));
    assert!(stdout.is_empty(), "{stdout}");
    assert!(miss(&cold, "sample").contains("no matching"), "{cold}");
    let (_, repeat) = run(check(old).env("JATO_LOG", "debug"));
    assert!(repeat.contains("[sample] hit"), "{repeat}");
    assert!(!repeat.contains("[sample] miss:"), "{repeat}");

    fs::write(&source, r#"pub const LABEL: &str = env!("SAMPLE_TOKEN");"#).unwrap();
    let (_, edit) = run(&mut check(old));
    assert_eq!(miss(&edit, "sample"), "src/lib.rs changed", "{edit}");

    let (stdout, changed) = run(&mut check(new));
    assert!(stdout.is_empty(), "{stdout}");
    assert!(
        miss(&changed, "sample").contains("SAMPLE_TOKEN"),
        "{changed}"
    );
    assert!(
        !changed.contains(old) && !changed.contains(new),
        "{changed}"
    );

    fs::write(&source, "pub fn quiet() {}").unwrap();
    let (_, quiet) = run(check(new).arg("-q"));
    assert!(!quiet.contains("] miss:"), "{quiet}");

    fs::write(&source, "pub fn json() {}").unwrap();
    let (stdout, debug) = run(check(new)
        .env("JATO_LOG", "debug")
        .arg("--message-format=json"));
    assert!(miss(&debug, "sample").contains("src/lib.rs"), "{debug}");
    let messages: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        messages
            .iter()
            .any(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "sample"),
        "{stdout}"
    );
}

#[cfg(target_env = "gnu")]
#[test]
fn live_test_reports_script_and_native_misses_on_stderr() {
    let temp = project(r#"#[test] fn live() { println!("ran live"); }"#);
    let root = temp.path().join("project");
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, path::PathBuf, process::Command};
fn main() {
    let object = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("probe.o");
    assert!(Command::new("cc").args(["-c", "probe.c", "-o"]).arg(object).status().unwrap().success());
}"#,
    )
    .unwrap();
    fs::write(
        root.join("probe.c"),
        "#include \"value.h\"\nint value = VALUE;\n",
    )
    .unwrap();
    let header = root.join("value.h");
    let test = || run(dev(temp.path()).args(["test", "--lib", "--", "--nocapture"]));
    fs::write(&header, "#define VALUE 1\n").unwrap();
    let (stdout, cold) = test();
    assert!(stdout.contains("ran live"), "{stdout}");
    miss(&cold, "script:sample");
    miss(&cold, "cc probe.c");
    fs::write(header, "#define VALUE 2\n").unwrap();
    let (_, changed) = test();
    assert!(
        miss(&changed, "cc probe.c").contains("value.h"),
        "{changed}"
    );
}
