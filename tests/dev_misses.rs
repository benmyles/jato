//! What a developer sees when Cargo asks Jato for a unit.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod support;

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
    let earlier = std::env::var_os("JATO_TEST_DEV_EARLIER")
        .or_else(|| std::env::var_os("JATO_TEST_CONTROLS_EARLIER"))
        .map(PathBuf::from);
    replace(root, earlier.as_deref().unwrap_or(current));
    let (before, _) = test(false, "initial");
    let images = root.join("home/.local/state/jato/images");
    let legacy = std::env::var_os("JATO_TEST_DEV_EARLIER").map(|_| {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};
        // The original compiler still sees its leased wrapper name.
        // Populate later installation slots without building or copying
        // any additional tools. No old image is executed during lookup.
        let original = fs::read_dir(&images)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        for _ in 0..12 {
            let file = images.join("placeholder");
            fs::write(&file, "unused").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
            let m = file.metadata().unwrap();
            let dir = images.join(format!("{:x}-{:x}", m.dev(), m.ino()));
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            fs::rename(file, dir.join("jato")).unwrap();
            fs::write(dir.join("lease"), "").unwrap();
            symlink(root.join("home/jato"), dir.join("source")).unwrap();
        }
        original
    });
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
    if let Some(original) = legacy {
        // An interrupted rewarm can leave just the first probes under
        // today's spelling. Use a different target to warm those probes
        // while the old lease is unavailable. Then make it eligible again.
        let away = root.join("away");
        fs::rename(&original, &away).unwrap();
        fs::write(root.join("project/src/main.rs"), "fn main() {}").unwrap();
        let (_, partial) =
            run(installed(root).args(["test", "--bin", "sample", "--", "--nocapture"]));
        assert!(partial.contains("[rustc] miss:"), "{partial}");
        fs::rename(away, original).unwrap();
        let (again, recovered) = test(false, "initial");
        assert_eq!(again, before);
        assert!(
            recovered.contains("[rustc] hit")
                && recovered.contains("[sample] hit")
                && !recovered.contains("] miss:"),
            "{recovered}"
        );
    }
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
    let build = |resized| {
        let mut cmd = installed(root);
        if resized {
            cmd.env("JATO_MAX_SIZE", "200GiB");
        }
        run(cmd.env("JATO_WHOLE_BUILDS", "1").args([
            "test",
            "--locked",
            "--no-run",
            "--workspace",
            "--tests",
        ]))
        .1
    };
    replace(root, earlier.as_deref().unwrap_or(current));
    let first = build(false);
    assert!(first.contains("[cargo] stored"), "{first}");
    replace(root, current);
    let restored = build(true);
    assert!(
        restored.contains("[cargo] hit") && !restored.contains("[rustc]"),
        "{restored}"
    );
    assert!(!restored.contains("JATO_ASYNC_RECORD"), "{restored}");

    // The script read this file without naming it in a rerun directive.
    fs::write(&flag, "watch").unwrap();
    let edit = build(true);
    assert!(miss(&edit, "cargo").contains("flag"), "{edit}");
    assert!(edit.contains("[cargo] stored"), "{edit}");
    replace(root, current);
    let watched = build(true);
    assert!(
        miss(&watched, "cargo").contains("RUSTC_WRAPPER"),
        "{watched}"
    );
    assert!(watched.contains("[sample] miss:"), "{watched}");
}

#[cfg(target_env = "gnu")]
#[test]
fn a_compiler_named_by_cargo_keeps_the_first_script_build_reusable() {
    if !Path::new("/usr/bin/cc").is_file() {
        return;
    }
    let temp = project("#[test] fn check() {}");
    let root = temp.path();
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    std::os::unix::fs::symlink("/usr/bin/cc", tools.join("vendor-cc")).unwrap();
    let path = std::env::join_paths(
        std::iter::once(tools).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    fs::create_dir(root.join("project/.cargo")).unwrap();
    fs::write(
        root.join("project/.cargo/config.toml"),
        "[env]\nCC={value='vendor-cc',force=true}\n",
    )
    .unwrap();
    fs::write(
        root.join("project/build.rs"),
        r#"use std::{env, process::Command};
fn main() {
    let name = env::var_os("CC").unwrap();
    let cc = env::split_paths(&env::var_os("PATH").unwrap()).map(|dir| dir.join(&name))
        .find(|p| p.is_file()).unwrap().canonicalize().unwrap();
    assert_eq!(cc.file_name().unwrap(), name);
    assert!(Command::new(cc).arg("--version").status().unwrap().success());
}"#,
    )
    .unwrap();
    run(Command::new(env!("CARGO"))
        .current_dir(root.join("project"))
        .env("CARGO_HOME", root.join("cargo"))
        .args(["generate-lockfile", "--offline"]));
    for expected in ["[cargo] stored", "[cargo] hit"] {
        replace(root, Path::new(env!("CARGO_BIN_EXE_jato")));
        let (_, trace) = run(installed(root)
            .env_remove("CC")
            .env("PATH", &path)
            .env("JATO_ACCELERATE", "1")
            .env("JATO_WHOLE_BUILDS", "1")
            .args(["test", "--no-run", "--locked", "--workspace", "--tests"]));
        assert!(trace.contains(expected), "{trace}");
    }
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
    let out = support::output(cmd);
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
fn dev_storage_budgets_preserve_compilers_scripts_and_whole_builds() {
    let temp = project(r#"#[test] fn works() { assert_eq!(env!("ANSWER"), "42"); }"#);
    let dir = temp.path();
    fs::write(
        dir.join("project/build.rs"),
        r#"fn main() { println!("cargo:rustc-env=ANSWER=42"); }"#,
    )
    .unwrap();
    let test = |size: &str, reserve: &str, whole: bool| {
        let mut cmd = installed(dir);
        cmd.env("JATO_MAX_SIZE", size)
            .env("JATO_MIN_FREE", reserve)
            .args(["test", "--cargo-profile", "--lib"]);
        if whole {
            cmd.env("JATO_WHOLE_BUILDS", "1").arg("--no-run");
        } else {
            cmd.env("JATO_CACHE_TESTS", "0");
        }
        run(&mut cmd).1
    };
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let earlier = std::env::var_os("JATO_TEST_BUDGET_EARLIER").map(PathBuf::from);
    replace(dir, earlier.as_deref().unwrap_or(current));
    test("256GiB", "1MiB", false);
    let first = test("256GiB", "1MiB", true);
    assert!(first.contains("[cargo] stored"), "{first}");
    if earlier.is_some() {
        replace(dir, current);
        let restored = test("256GiB", "1MiB", true);
        assert!(restored.contains("[cargo] hit"), "{restored}");
        let live = test("256GiB", "1MiB", false);
        assert!(!live.contains("] miss:"), "{live}");
    }
    for (size, reserve) in [("512GiB", "1MiB"), ("512GiB", "2MiB")] {
        let trace = test(size, reserve, false);
        assert!(
            trace.contains("[sample] hit") && !trace.contains("] miss:"),
            "{trace}"
        );
        #[cfg(target_env = "gnu")]
        assert!(trace.contains("[script:sample] hit"), "{trace}");
    }
    // A previous installation's whole build may have the old budget in
    // its key. Verify a new whole result across a second limit change.
    let first = test("512GiB", "2MiB", true);
    if earlier.is_none() {
        assert!(first.contains("[cargo] hit"), "{first}");
    }
    let repeat = test("256GiB", "2MiB", true);
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
}

#[test]
fn declared_storage_settings_remain_inputs() {
    let temp = project(r#"pub const SIZE: &str = env!("JATO_MAX_SIZE");"#);
    let dir = temp.path();
    fs::write(
        dir.join("project/build.rs"),
        r#"fn main() { println!("cargo:rerun-if-env-changed=JATO_MIN_FREE"); }"#,
    )
    .unwrap();
    let check = |size: &str, reserve: &str| {
        let mut cmd = dev(dir);
        cmd.env("JATO_MAX_SIZE", size)
            .env("JATO_MIN_FREE", reserve)
            .env("JATO_LOG", "debug")
            .arg("check");
        cmd
    };
    run(&mut check("1GiB", "1MiB"));
    let (_, changed) = run(&mut check("2GiB", "1MiB"));
    assert!(
        miss(&changed, "sample").contains("JATO_MAX_SIZE"),
        "{changed}"
    );
    #[cfg(target_env = "gnu")]
    {
        let (_, watched) = run(&mut check("2GiB", "2MiB"));
        assert!(
            miss(&watched, "script:sample").contains("JATO_MIN_FREE"),
            "{watched}"
        );
    }
    run(check("2GiB", "1MiB").env("JATO_KEY_ENV", "JATO_MIN_FREE"));
    let (_, explicit) = run(check("2GiB", "2MiB").env("JATO_KEY_ENV", "JATO_MIN_FREE"));
    assert!(
        miss(&explicit, "sample").contains("JATO_MIN_FREE"),
        "{explicit}"
    );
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
    let (_, resized) = run(tests("repeat")
        .env("JATO_MAX_SIZE", "200GiB")
        .env("JATO_MIN_FREE", "4GiB")
        .env("JATO_STORAGE", "packed")
        .env("JATO_JOBS", "2")
        .env("CARGO_CACHE_RUSTC_INFO", "0")
        .env("CARGO_TERM_PROGRESS_WIDTH", "79")
        .env("CARGO_NET_RETRY", "2")
        .env("RUSTUP_TOOLCHAIN_SOURCE", "override"));
    assert!(resized.contains("[cargo] hit"), "{resized}");
}

#[test]
fn a_project_can_depend_on_the_cache_budget() {
    let temp = project(r#"pub const LIMIT: Option<&str> = option_env!("JATO_MAX_SIZE");"#);
    let root = temp.path();
    let check = |size: &str| {
        let mut cmd = dev(root);
        cmd.env("JATO_MAX_SIZE", size)
            .env("JATO_LOG", "debug")
            .arg("check");
        cmd
    };
    run(&mut check("100GiB"));
    let (_, changed) = run(&mut check("200GiB"));
    assert!(
        miss(&changed, "sample").contains("JATO_MAX_SIZE"),
        "{changed}"
    );
    assert!(changed.contains("[rustc] hit"), "{changed}");

    // Without a macro or a project declaration, resizing the store
    // preserves the unit.
    fs::write(root.join("project/src/lib.rs"), "pub fn f() {}").unwrap();
    run(&mut check("200GiB"));
    let (_, warm) = run(&mut check("100GiB"));
    assert!(warm.contains("[sample] hit"), "{warm}");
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
    let controls = std::env::var_os("JATO_TEST_CONTROLS_EARLIER");
    if let Some(path) = earlier.as_ref().or(controls.as_ref()) {
        replace(root, Path::new(path));
        check(true);
        check(false);
    }
    replace(root, Path::new(env!("CARGO_BIN_EXE_jato")));
    for primary in [true, false] {
        let trace = check(primary);
        if earlier.is_none() && controls.is_some() {
            // The newer baseline already links the script observer. Both
            // roles must upgrade without a relink or a script rerun.
            for name in ["build_script_build", "script:leaf", "leaf", "sample"] {
                assert!(trace.contains(&format!("[{name}] hit")), "{trace}");
                assert!(!trace.contains(&format!("[{name}] miss:")), "{trace}");
            }
            continue;
        }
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
fn external_directory_changes_refresh_script_results_without_printing_private_names() {
    let temp = project(r#"#[test] fn check() { println!("count {}", env!("COUNT")); }"#);
    let root = temp.path();
    let lib = root.join("private-sdk/private-lib");
    fs::create_dir_all(&lib).unwrap();
    fs::write(
        root.join("project/build.rs"),
        r#"fn main() {
    let lib = std::path::PathBuf::from(std::env::var_os("LIBCLANG_PATH").unwrap());
    let count = std::fs::read_dir(&lib).unwrap().count()
        + std::fs::read_dir(lib.parent().unwrap()).unwrap().count();
    println!("cargo:rustc-env=COUNT={count}");
}"#,
    )
    .unwrap();
    let check = |count| {
        let (out, log) = run(dev(root)
            .env("LIBCLANG_PATH", &lib)
            .env("JATO_LOG", "debug")
            .args(["test", "--lib", "--", "--nocapture"]));
        assert!(out.contains(&format!("count {count}")), "{out}");
        log
    };
    check(1);
    assert!(check(1).contains("[script:sample] hit"));
    for (count, dir, location) in [
        (2, lib.as_path(), "LIBCLANG_PATH"),
        (3, lib.parent().unwrap(), "parent of LIBCLANG_PATH"),
    ] {
        fs::write(dir.join("private-name"), "").unwrap();
        let log = check(count);
        assert_eq!(
            miss(&log, "script:sample"),
            format!("external input directory entries changed ({location})")
        );
    }
    // Contents and timestamps alone don't change the observed listing.
    fs::write(lib.join("private-name"), "changed").unwrap();
    assert!(check(3).contains("[script:sample] hit"));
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
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(temp.path().join(id))
            .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()));
        cmd.env("PATH", std::env::join_paths(dirs).unwrap());
        cmd.env("PROJECT_SETTING", setting)
            .args(["test", "--lib", "--", "--nocapture"]);
        cmd
    };
    fs::write(&header, "#define VALUE 1\n").unwrap();
    let (stdout, cold) = run(&mut test("one", "first"));
    assert!(stdout.contains("ran live first"), "{stdout}");
    miss(&cold, "script:sample");
    miss(&cold, "cc probe.c");
    let (_, repeat) = run(test("two", "first")
        .env("JATO_MAX_SIZE", "200GiB")
        .env("JATO_MEMORY", "64MiB")
        .env("JATO_WHOLE_BUILDS", "1")
        .env("CARGO_HTTP_TIMEOUT", "15")
        .env("RUST_RECURSION_COUNT", "1")
        .env("JATO_LOG", "debug"));
    for name in ["rustc", "build_script_build", "script:sample", "sample"] {
        assert!(repeat.contains(&format!("[{name}] hit")), "{repeat}");
        assert!(!repeat.contains(&format!("[{name}] miss:")), "{repeat}");
    }
    assert!(!repeat.contains("[cc probe.c] miss:"), "{repeat}");
    // Rerun the script for a real project change. The new cache budget
    // should still let it reuse the unchanged native compilation.
    let (stdout, setting) = run(test("two", "second")
        .env("JATO_MAX_SIZE", "150GiB")
        .env("JATO_LOG", "debug"));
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

#[cfg(target_env = "gnu")]
#[test]
fn equivalent_launchers_reuse_compilers_and_scripts_but_preserve_live_settings() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project(
        r#"
#[test]
fn show() {
    let build = env!("PATH").contains("/left:");
    let runtime = std::env::var("PATH").unwrap();
    let first = |s: &str| s.find("/left:").unwrap() < s.find("/right:").unwrap();
    assert!(build);
    println!("compiler={} {} {}",first(env!("PATH")),env!("LANG"),option_env!("LC_ALL").unwrap_or("-"));
    println!("script={}",env!("SCRIPT_READ"));
    println!("runtime={} {} {}",first(&runtime),std::env::var("LANG").unwrap(),std::env::var("LC_ALL").unwrap_or("-".into()));
}"#,
    );
    let root = temp.path();
    fs::write(
        root.join("project/build.rs"),
        r#"
fn main() {
    let path=std::env::var("PATH").unwrap();
    let first=path.find("/left:").unwrap() < path.find("/right:").unwrap();
    let tool=std::process::Command::new("fixture-choice").output().unwrap();
    assert!(tool.status.success());
    let text=std::fs::read_to_string("input").unwrap();
    println!("cargo:rustc-env=SCRIPT_READ={} {} {} {} {}",first,std::env::var("LANG").unwrap(),
        std::env::var("LC_ALL").unwrap_or("-".into()),String::from_utf8(tool.stdout).unwrap(),text);
}"#,
    )
    .unwrap();
    let input = root.join("project/input");
    fs::write(&input, "one").unwrap();
    let left = root.join("left");
    let right = root.join("right");
    fs::create_dir(&left).unwrap();
    fs::create_dir(&right).unwrap();
    let helper = |dir: &Path, text: &str| {
        let file = dir.join("fixture-choice");
        fs::write(&file, format!("#!/bin/sh\nprintf {text}\n")).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    };
    helper(&left, "original");
    let test = |alternate: bool, literal: bool| {
        let mut cmd = installed(root);
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"LC_") {
                cmd.env_remove(name);
            }
        }
        cmd.env("LANGUAGE", "fr_FR:fr").env("LC_CTYPE", "C.UTF-8");
        let mut dirs = if alternate {
            cmd.env("LANG", "C.UTF-8");
            vec![right.clone(), left.clone()]
        } else {
            cmd.env("LANG", "fr_FR.UTF-8").env("LC_ALL", "C.UTF-8");
            vec![left.clone(), right.clone(), left.clone()]
        };
        dirs.extend(
            std::env::split_paths(&std::env::var_os("PATH").unwrap()).filter(|d| d.is_absolute()),
        );
        if literal {
            cmd.env("JATO_KEY_ENV", "PATH,LANG");
        }
        run(cmd.env("PATH", std::env::join_paths(dirs).unwrap()).args([
            "test",
            "--lib",
            "--",
            "--nocapture",
        ]))
    };
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let old = std::env::var_os("JATO_TEST_PATH_EARLIER").map(PathBuf::from);
    replace(root, old.as_deref().unwrap_or(current));
    let (first, _) = test(false, false);
    assert!(
        first.contains("script=true fr_FR.UTF-8 C.UTF-8 original one"),
        "{first}"
    );
    if old.is_some() {
        replace(root, current);
        let (_, upgrade) = test(false, false);
        assert!(!upgrade.contains("] miss:"), "{upgrade}");
    }
    let (hit, log) = test(true, false);
    assert!(
        !log.contains("] miss:")
            && log.contains("[script:sample] hit")
            && log.contains("[sample] hit"),
        "{log}"
    );
    assert!(hit.contains("runtime=false C.UTF-8 -"), "{hit}");
    // Rerun the real script and rustc under the second launcher. Their
    // observed values must be the same ones used for lookup.
    fs::write(&input, "two").unwrap();
    let (edited, _) = test(true, false);
    assert!(
        edited.contains("compiler=true fr_FR.UTF-8 C.UTF-8"),
        "{edited}"
    );
    assert!(
        edited.contains("script=true fr_FR.UTF-8 C.UTF-8 original two"),
        "{edited}"
    );
    assert!(edited.contains("runtime=false C.UTF-8 -"), "{edited}");
    let (exact, _) = test(true, true);
    assert!(exact.contains("compiler=false C.UTF-8 -"), "{exact}");
    assert!(
        exact.contains("script=false C.UTF-8 - original two"),
        "{exact}"
    );
    // Adding an earlier tool changes lookup under the second launcher.
    helper(&right, "replacement");
    let (conflict, log) = test(true, false);
    assert!(
        conflict.contains("script=false fr_FR.UTF-8 C.UTF-8 replacement two"),
        "{conflict} {log}"
    );
    assert!(!log.contains("[script:sample] hit"), "{log}");
}

#[test]
fn readable_embedded_files_survive_a_checkout_mask_change() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project(
        r#"
pub const DATA:&[u8]=include_bytes!("../assets/bytes");
pub const NOTE:&str=include_str!("../assets/name with spaces");
"#,
    );
    let dir = temp.path();
    let project = dir.join("project");
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    let paths = [assets.join("bytes"), assets.join("name with spaces")];
    let mode =
        |path: &Path, bits| fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
    for file in &paths {
        fs::write(file, "first").unwrap();
        mode(file, 0o600);
    }
    run(Command::new(env!("CARGO"))
        .current_dir(&project)
        .env("CARGO_HOME", dir.join("cargo"))
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .args(["generate-lockfile", "--offline"]));
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let earlier = std::env::var_os("JATO_TEST_MODE_EARLIER").map(PathBuf::from);
    replace(dir, earlier.as_deref().unwrap_or(current));
    let build = || {
        run(installed(dir)
            .env("JATO_WHOLE_BUILDS", "1")
            .args(["build", "--lib", "--locked"]))
        .1
    };
    let first = build();
    assert!(first.contains("[sample] stored"), "{first}");
    if earlier.is_some() {
        replace(dir, current);
    }
    for file in &paths {
        mode(file, 0o644);
    }
    let changed = build();
    assert!(
        changed.contains("[sample] hit") && changed.contains("[cargo] stored"),
        "{changed}"
    );
    // The enclosing build must take the new permissions from the hit.
    let whole = build();
    assert!(whole.contains("[cargo] hit"), "{whole}");
    mode(&paths[0], 0o600);
    let time = fs::metadata(&paths[0]).unwrap().modified().unwrap();
    fs::write(&paths[0], "other").unwrap();
    fs::File::open(&paths[0])
        .unwrap()
        .set_modified(time)
        .unwrap();
    let bytes = build();
    assert!(
        miss(&bytes, "sample").contains("assets/bytes changed"),
        "{bytes}"
    );
    mode(&paths[0], 0o400);
    let owner = build();
    assert!(
        miss(&owner, "sample").contains("assets/bytes permissions changed"),
        "{owner}"
    );
}

#[test]
fn a_macro_can_examine_the_permissions_of_an_embedded_file() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project(
        r#"
pub const INCLUDED: &[u8] = include_bytes!("../file");
pub const MODE: u32 = examine::mode!();
"#,
    );
    let dir = temp.path();
    let root = dir.join("project");
    let dep = root.join("examine");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname='examine'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n",
    )
    .unwrap();
    fs::write(
        dep.join("src/lib.rs"),
        r##"
use std::os::unix::fs::PermissionsExt;
#[proc_macro]
pub fn mode(_:proc_macro::TokenStream)->proc_macro::TokenStream {
    let mode=std::fs::metadata("src/../file").unwrap().permissions().mode();
    if mode & 4 != 0 { return r#"compile_error!("unexpected public file")"#.parse().unwrap() }
    mode.to_string().parse().unwrap()
}
"##,
    )
    .unwrap();
    let manifest = root.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[dependencies]\nexamine={path='examine'}\n");
    fs::write(manifest, text).unwrap();
    let file = root.join("file");
    fs::write(&file, "data").unwrap();
    let build = |mode| {
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        dev(dir)
            .env("JATO_LOG", "debug")
            .args(["build", "--lib"])
            .output()
            .unwrap()
    };
    let private = build(0o600);
    assert!(private.status.success(), "{private:?}");
    let public = build(0o644);
    let log = String::from_utf8_lossy(&public.stderr);
    assert!(
        !public.status.success() && log.contains("unexpected public file"),
        "{log}"
    );
    assert!(
        miss(&log, "sample").contains("permissions changed"),
        "{log}"
    );
}

/// A newly prepended directory was never examined by the old launch.
/// Verifying only the files that were opened would miss both shadows.
#[cfg(target_env = "gnu")]
#[test]
fn dev_rechecks_tools_instead_of_the_inherited_search_path() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project(
        r#"
#[test] fn run() {
    let answer = std::process::Command::new("fixture-runtime").output().unwrap();
    assert!(answer.status.success());
    println!("{} {}", env!("GENERATED"), String::from_utf8(answer.stdout).unwrap());
}"#,
    );
    let root = temp.path();
    fs::write(root.join("project/build.rs"), r#"
use std::process::Command;
fn main() {
    let answer=Command::new("fixture-generate").output().unwrap();
    assert!(answer.status.success());
    let optional=Command::new("fixture-optional").output().is_ok();
    println!("cargo:rustc-env=GENERATED={}-{}", String::from_utf8(answer.stdout).unwrap(), optional);
}"#).unwrap();
    let tool = |dir: &str, name: &str, content: &str| {
        let path = root.join(dir).join(name);
        fs::write(&path, format!("#!/bin/sh\nprintf {content}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    for dir in ["base", "first", "restart", "runtime", "shadow", "added"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    tool("base", "fixture-generate", "one");
    tool("base", "fixture-runtime", "original");
    tool("restart", "unrelated", "other");
    tool("shadow", "fixture-generate", "two");
    tool("added", "fixture-optional", "available");
    tool("runtime", "fixture-runtime", "other");
    let test = |dir: &str, extra: &[&str]| {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = [root.join(dir), root.join("base")]
            .into_iter()
            .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()));
        run(dev(root)
            .env("JATO_LOG", "debug")
            .env("JATO_WHOLE_BUILDS", "1")
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .args(["test", "--lib"])
            .args(extra))
    };
    // Let Cargo create its home and lock file before recording a build.
    let (out, _) = test("first", &["--", "--nocapture"]);
    assert!(out.contains("one-false original"), "{out}");
    let (_, first) = test("first", &["--no-run"]);
    assert!(first.contains("[cargo] stored"), "{first}");
    let (_, same) = test("restart", &["--no-run"]);
    assert!(same.contains("[cargo] hit"), "{same}");
    let (_, repeat) = test("restart", &["--", "--nocapture"]);
    assert!(
        repeat.contains("[script:sample] hit")
            && repeat.contains("[sample] hit")
            && !repeat.contains("] miss:"),
        "{repeat}"
    );
    let (_, build) = test("shadow", &["--no-run"]);
    assert!(!build.contains("[cargo] hit"), "{build}");
    let (out, _) = test("shadow", &["--", "--nocapture"]);
    assert!(out.contains("two-false original"), "{out}");
    let (out, changed) = test("added", &["--", "--nocapture"]);
    assert!(out.contains("one-true original"), "{out} {changed}");
    assert!(
        miss(&changed, "script:sample").contains("PATH lookup changed"),
        "{changed}"
    );
    test("first", &[]);
    let (_, skipped) = test("restart", &[]);
    assert!(skipped.contains("previously passed"), "{skipped}");
    let (_, live) = test("runtime", &[]);
    assert!(
        !live.contains("previously passed") && live.contains("[sample] hit"),
        "{live}"
    );
    let (out, _) = test("runtime", &["--", "--nocapture"]);
    assert!(out.contains("one-false other"), "{out}");
}

#[test]
fn path_text_dependencies_and_explicit_settings_still_invalidate() {
    let tmp =
        project(r#"#[test] fn value(){ println!("raw {}",env!("PATH").contains("/changed:")); }"#);
    let root = tmp.path();
    let test = |name: &str, literal: bool| {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(root.join(name))
            .chain(std::env::split_paths(&path).filter(|p| p.is_absolute()));
        let mut cmd = dev(root);
        if literal {
            cmd.env("JATO_KEY_ENV", "PATH");
        }
        run(cmd
            .env("JATO_LOG", "debug")
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .args(["test", "--lib", "--", "--nocapture"]))
    };
    assert!(test("first", false).0.contains("raw false"));
    let (out, trace) = test("changed", false);
    assert!(
        out.contains("raw true")
            && trace.contains("[rustc] hit")
            && miss(&trace, "sample").contains("PATH"),
        "{trace}"
    );
    test("first", true);
    let (out, trace) = test("changed", true);
    assert!(
        out.contains("raw true") && miss(&trace, "rustc").contains("PATH"),
        "{trace}"
    );
}
