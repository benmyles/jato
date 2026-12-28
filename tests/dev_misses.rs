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

fn replace(root: &Path, source: &Path) {
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let next = home.join("next");
    fs::copy(source, &next).unwrap();
    fs::rename(next, home.join("jato")).unwrap();
}

fn installed(root: &Path) -> Command {
    let home = root.join("home");
    let mut cmd = dev_with(root, &home.join("jato"));
    if std::env::var_os("RUSTUP_HOME").is_none()
        && let Some(dir) = std::env::home_dir()
    {
        cmd.env("RUSTUP_HOME", dir.join(".rustup"));
    }
    cmd.env("HOME", home).env("JATO_LOG", "debug");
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
    let test = |capture: bool, launcher: &str| {
        let mut cmd = installed(root);
        cmd.env("_", launcher);
        cmd.args(["test", "--lib", "--"]);
        if !capture {
            cmd.arg("--nocapture");
        }
        let (stdout, stderr) = run(cmd.arg("--test-threads=1"));
        if capture {
            return (String::new(), stderr);
        }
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
    replace(root, earlier.as_deref().unwrap_or(current));
    let (before, _) = test(false, "initial");
    replace(root, current);
    let (_, captured) = test(true, "initial");
    assert!(
        captured.contains("[rustc] hit")
            && captured.contains("[sample] hit")
            && !captured.contains("[rustc] miss:"),
        "{captured}"
    );
    let (after, trace) = test(false, "indirect");
    assert_eq!(before, after);
    assert!(
        trace.contains("[rustc] hit") && trace.contains("[sample] hit"),
        "{trace}"
    );
    fs::write(root.join("project/src/lib.rs"), lib(42)).unwrap();
    let (edit, trace) = test(false, "initial");
    assert_eq!(edit, before.replace("value=41", "value=42"));
    assert!(
        trace.contains("[sample] gave rustc the previous dev session"),
        "{trace}"
    );
    // A result for the edit under the current recipe must not hide a
    // still-valid result for the original input under an older encoding.
    fs::write(root.join("project/src/lib.rs"), lib(41)).unwrap();
    let (original, trace) = test(false, "initial");
    assert_eq!(original, before);
    assert!(trace.contains("[sample] hit"), "{trace}");
}

#[test]
fn replacing_jato_rechecks_the_whole_compile_only_test_build() {
    let temp = project(r#"#[test] fn read() { assert!(!env!("GENERATED").is_empty()); }"#);
    let root = temp.path();
    let flag = root.join("project/flag");
    fs::write(&flag, "plain").unwrap();
    fs::write(
        root.join("project/build.rs"),
        r#"fn main() {
    let mut value = std::fs::read_to_string("flag").unwrap();
    if value == "watch" {
        println!("cargo:rerun-if-env-changed=RUSTC_WRAPPER");
        value = std::env::var("RUSTC_WRAPPER").unwrap();
    }
    println!("cargo:rustc-env=GENERATED={value}");
}"#,
    )
    .unwrap();
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let earlier = std::env::var_os("JATO_TEST_BUILD_EARLIER").map(PathBuf::from);
    // Create Cargo's home and lockfile before the measured build.
    run(Command::new(env!("CARGO"))
        .current_dir(root.join("project"))
        .env("CARGO_HOME", root.join("cargo"))
        .env("CARGO_TARGET_DIR", root.join("target"))
        .args(["generate-lockfile", "--offline"]));
    let build = || {
        run(installed(root).env("JATO_WHOLE_BUILDS", "1").args([
            "test",
            "--locked",
            "--no-run",
            "--workspace",
            "--tests",
        ]))
        .1
    };
    replace(root, earlier.as_deref().unwrap_or(current));
    let first = build();
    assert!(first.contains("[cargo] stored"), "{first}");
    replace(root, current);
    let restored = build();
    assert!(
        restored.contains("[cargo] hit") && !restored.contains("[rustc]"),
        "{restored}"
    );

    // The script read this file without naming it in a rerun directive.
    fs::write(&flag, "watch").unwrap();
    let edit = build();
    assert!(miss(&edit, "cargo").contains("flag"), "{edit}");
    assert!(edit.contains("[cargo] stored"), "{edit}");
    replace(root, current);
    let watched = build();
    assert!(
        miss(&watched, "cargo").contains("RUSTC_WRAPPER"),
        "{watched}"
    );
    assert!(watched.contains("[sample] miss:"), "{watched}");
}

#[cfg(target_env = "gnu")]
#[test]
fn replacing_jato_rechecks_and_keeps_build_script_outputs() {
    let temp = project(
        r#"#[test] fn read() { println!("generated {}",include_str!(concat!(env!("OUT_DIR"),"/made"))); }"#,
    );
    let root = temp.path();
    let input = root.join("project/input");
    fs::write(&input, "first").unwrap();
    fs::write(
        root.join("project/build.rs"),
        r#"use std::{env,fs,path::PathBuf};
fn main() {
    println!("cargo:rerun-if-env-changed=PROJECT_SETTING");
    let out=PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let text=fs::read_to_string("input").unwrap()+&env::var("PROJECT_SETTING").unwrap();
    fs::write(out.join("made"),text).unwrap();
}"#,
    )
    .unwrap();
    let test = |id: &str, setting: &str, expected: &str| {
        let (stdout, stderr) = run(installed(root)
            .env("CODEX_TOOL_CALL_ID", id)
            .env("PROJECT_SETTING", setting)
            .args(["test", "--lib", "--", "--nocapture"]));
        assert!(
            stdout.contains(&format!("generated {expected}")),
            "{stdout}"
        );
        stderr
    };
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let earlier = std::env::var_os("JATO_TEST_SCRIPT_EARLIER").map(PathBuf::from);
    replace(root, earlier.as_deref().unwrap_or(current));
    let first = test("same", "a", "firsta");
    assert!(first.contains("[script:sample] stored"), "{first}");
    replace(root, current);
    for call in ["same", "next"] {
        let trace = test(call, "a", "firsta");
        assert!(trace.contains("[script:sample] hit"), "{trace}");
        assert!(!trace.contains("[script:sample] miss:"), "{trace}");
    }
    fs::write(&input, "other").unwrap();
    assert!(miss(&test("same", "a", "othera"), "script:sample").contains("input changed"));
    assert!(miss(&test("same", "b", "otherb"), "script:sample").contains("PROJECT_SETTING"));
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
    // SAMPLE_TOKEN is an explicit input even though rustc never reads it.
    let temp = project("pub fn first() {}");
    let source = temp.path().join("project/src/lib.rs");
    let check = |token: &str| {
        let mut cmd = dev(temp.path());
        cmd.arg("check")
            .env("JATO_KEY_ENV", "SAMPLE_TOKEN")
            .env("SAMPLE_TOKEN", token);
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

    fs::write(&source, "pub fn edited() {}").unwrap();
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

fn invocation(dir: &Path, id: &str) -> Command {
    let mut cmd = dev(dir);
    cmd.env("CODEX_TOOL_CALL_ID", id)
        .env("INVOCATION_ID", id)
        .env("SHELL_SCRATCH_LABEL", id);
    cmd
}

#[test]
fn dev_reuses_compilers_across_shells_but_checks_env_macro_inputs() {
    let temp = project(r#"pub const LABEL: &str = env!("BUILD_LABEL");"#);
    let check = |id: &str, label: &str| {
        run(invocation(temp.path(), id)
            .env("JATO_LOG", "debug")
            .env("BUILD_LABEL", label)
            .arg("check"))
        .1
    };
    check("one", "before");
    let repeat = check("two", "before");
    let warnings = repeat
        .lines()
        .filter(|s| s.contains("warning:") && s.contains("cache hit"))
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "{repeat}");
    for key in [
        "CODEX_TOOL_CALL_ID",
        "INVOCATION_ID",
        "SHELL_SCRATCH_LABEL",
        "JATO_KEY_ENV=",
    ] {
        assert!(warnings[0].contains(key), "{repeat}");
    }
    assert!(!warnings[0].contains("two"));
    assert!(
        repeat.contains("[sample] hit") && repeat.contains("[rustc] hit"),
        "{repeat}"
    );
    for name in ["sample", "rustc", "___"] {
        assert!(!repeat.contains(&format!("[{name}] miss:")), "{repeat}");
    }
    let changed = check("two", "after");
    assert!(
        miss(&changed, "sample").contains("BUILD_LABEL"),
        "{changed}"
    );
    assert!(!changed.contains("[sample] hit"), "{changed}");
}

#[test]
fn test_history_setting_keeps_example_probes_and_compile_only_builds() {
    let temp = project("pub fn answer()->usize{42}");
    let root = temp.path();
    fs::create_dir(root.join("project/examples")).unwrap();
    fs::write(
        root.join("project/examples/guide.rs"),
        r#"fn main(){print!("{}",sample::answer())}"#,
    )
    .unwrap();
    let (out, _) = run(invocation(root, "guide")
        .env("JATO_WHOLE_BUILDS", "1")
        .args(["run", "-q", "--example", "guide"]));
    assert_eq!(out, "42");
    let tests = |id| {
        let mut cmd = invocation(root, id);
        cmd.env("JATO_LOG", "debug")
            .env("JATO_WHOLE_BUILDS", "1")
            .args(["test", "--locked", "--no-run", "--workspace", "--tests"]);
        cmd
    };
    let (_, trace) = run(tests("tests").env("JATO_CACHE_TESTS", "0"));
    assert!(
        trace.contains("[rustc] hit")
            && !trace.contains("[rustc] miss:")
            && !trace.contains("[___] miss:"),
        "{trace}"
    );
    let (_, repeat) = run(&mut tests("repeat"));
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
}

#[cfg(target_env = "gnu")]
#[test]
fn a_build_script_can_compile_differently_as_a_dependency() {
    let temp = project(r#"#[test] fn role() { println!("observed {}",leaf::ROLE); }"#);
    let root = temp.path();
    let dir = root.join("project");
    let manifest = dir.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("[workspace]\nmembers=['leaf']\n[dependencies]\nleaf={path='leaf'}\n");
    fs::write(manifest, text).unwrap();
    fs::create_dir_all(dir.join("leaf/src")).unwrap();
    fs::write(
        dir.join("leaf/Cargo.toml"),
        "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        dir.join("leaf/build.rs"),
        r#"fn main() {
    let role = if option_env!("CARGO_PRIMARY_PACKAGE").is_some() {"primary"} else {"dependency"};
    println!("cargo:rustc-env=ROLE={role}");
}"#,
    )
    .unwrap();
    fs::write(
        dir.join("leaf/src/lib.rs"),
        r#"pub const ROLE: &str = env!("ROLE");"#,
    )
    .unwrap();
    let check = |primary: bool| {
        let mut cmd = installed(root);
        cmd.args(["test", "-p", "sample"]);
        if primary {
            cmd.args(["-p", "leaf"]);
        }
        let (out, trace) = run(cmd.args(["--lib", "--", "--nocapture"]));
        let role = if primary { "primary" } else { "dependency" };
        assert!(out.contains(&format!("observed {role}")), "{out}");
        trace
    };
    let earlier = std::env::var_os("JATO_TEST_DEV_EARLIER");
    if let Some(path) = &earlier {
        replace(root, Path::new(path));
        check(true);
        check(false);
    }
    replace(root, Path::new(env!("CARGO_BIN_EXE_jato")));
    for primary in [true, false] {
        let trace = check(primary);
        let reason = miss(&trace, "build_script_build");
        if earlier.is_some() {
            assert!(reason.contains("new build-script link input"), "{trace}");
            // Each old test linked a different leaf archive. Once the
            // first hit is promoted, the second old result must remain
            // reachable even though that new record exists.
            assert!(trace.contains("[sample] hit"), "{trace}");
        } else if !primary {
            assert!(reason.contains("CARGO_PRIMARY_PACKAGE"), "{trace}");
        }
    }
    for primary in [false, true] {
        let trace = check(primary);
        assert!(trace.contains("[build_script_build] hit"), "{trace}");
        assert!(trace.contains("[script:leaf] hit"), "{trace}");
    }
}

#[cfg(target_env = "gnu")]
#[test]
fn live_test_reports_script_and_native_misses_on_stderr() {
    let temp =
        project(r#"#[test] fn live() { println!("ran live {}", env!("COMPILED_SETTING")); }"#);
    let root = temp.path().join("project");
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-env-changed=PROJECT_SETTING");
    println!("cargo:rustc-env=COMPILED_SETTING={}", env::var("PROJECT_SETTING").unwrap());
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
    let test = |id: &str, setting: &str| {
        let mut cmd = invocation(temp.path(), id);
        cmd.env("PROJECT_SETTING", setting)
            .args(["test", "--lib", "--", "--nocapture"]);
        cmd
    };
    fs::write(&header, "#define VALUE 1\n").unwrap();
    let (stdout, cold) = run(&mut test("one", "first"));
    assert!(stdout.contains("ran live first"), "{stdout}");
    miss(&cold, "script:sample");
    miss(&cold, "cc probe.c");
    let (_, repeat) = run(test("two", "first").env("JATO_LOG", "debug"));
    assert!(repeat.contains("[script:sample] hit"), "{repeat}");
    assert!(!repeat.contains("[cc probe.c] miss:"), "{repeat}");
    let (stdout, setting) = run(test("two", "second").env("JATO_LOG", "debug"));
    assert!(stdout.contains("ran live second"), "{stdout}");
    assert!(
        miss(&setting, "script:sample").contains("PROJECT_SETTING"),
        "{setting}"
    );
    assert!(
        setting.contains("reused 1 of 1 native commands"),
        "{setting}"
    );
    fs::write(header, "#define VALUE 2\n").unwrap();
    let (_, changed) = run(&mut test("two", "second"));
    assert!(
        miss(&changed, "cc probe.c").contains("value.h"),
        "{changed}"
    );
}
