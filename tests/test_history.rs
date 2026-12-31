//! A previous pass belongs to one test executable and the tests Cargo selected.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const ALL: &[&str] = &["north_files", "north_mode", "south_files", "south_mode"];

fn command(base: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("CARGO_")
            || name.starts_with("RUSTC")
            || name.starts_with("RUST_TEST_")
            || name.starts_with("GIT_")
            || name.starts_with("JATO_") && !matches!(&*name, "JATO_STORAGE" | "JATO_NOTES")
        {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(base.join("work"))
        .env("PWD", base.join("work"))
        .env("TMPDIR", base)
        .env("CARGO", env!("CARGO"))
        .env("CARGO_HOME", base.join("cargo"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_TERM_COLOR", "never")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("JATO_CACHE_DIR", base.join("cache"))
        .env("JATO_BUSY", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_STAMPS_MB", "4")
        .env("JATO_KEY_ENV", "APP_MODE")
        .env("APP_MODE", "green")
        .env_remove("RUSTFLAGS");
    cmd
}

fn success(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    out
}

fn workspace() -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR").map_or_else(std::env::temp_dir, Into::into);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path().join("work");
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['north','south']\nresolver='2'\n",
    )
    .unwrap();
    for (name, color, tree) in [("north", "blue", "spruce"), ("south", "gold", "acacia")] {
        let package = root.join(name);
        fs::create_dir_all(package.join("src")).unwrap();
        fs::write(
            package.join("Cargo.toml"),
            format!(
                "[package]\nname='{name}'\nversion='1.0.0'\nedition='2021'\n[lib]\ndoctest=false\n"
            ),
        )
        .unwrap();
        fs::write(package.join("color"), color).unwrap();
        fs::write(package.join("tree"), tree).unwrap();
        fs::write(
            package.join("src/lib.rs"),
            format!(
                r#"#[test]
fn {name}_files() {{
    assert_eq!(std::fs::read_to_string("color").unwrap(), "{color}");
    assert_eq!(std::fs::read_to_string("tree").unwrap(), "{tree}");
}}
#[test]
fn {name}_mode() {{
    assert_eq!(std::env::var("APP_MODE").unwrap(), "green");
}}"#
            ),
        )
        .unwrap();
    }
    success(
        command(temp.path(), env!("CARGO"))
            .env("CARGO_TARGET_DIR", temp.path().join("target"))
            .arg("generate-lockfile"),
    );
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &["commit", "-qm", "first"],
    ] {
        success(
            command(temp.path(), "git")
                .args([
                    "-c",
                    "user.name=Jato",
                    "-c",
                    "user.email=jato@example.invalid",
                ])
                .args(args),
        );
    }
    temp
}

fn test(base: &Path, mode: &str) -> Command {
    let mut cmd = command(base, env!("CARGO_BIN_EXE_jato"));
    if mode == "cargo" {
        cmd.env("CARGO_TARGET_DIR", base.join("target"));
    }
    cmd.args([mode, "test"]);
    cmd
}

// Use Cargo's actual filenames, including its disambiguating suffix.
fn executable<'a>(log: &'a str, package: &str) -> &'a str {
    let prefix = format!("{package}-");
    log.lines()
        .filter(|line| line.trim_start().starts_with("Running unittests "))
        .filter_map(|line| line.strip_suffix(')')?.rsplit('/').next())
        .find(|file| *file == package || file.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no executable for {package} in {log}"))
}

fn check(cmd: &mut Command, passed: &[&str], skipped: &[&str]) -> String {
    let out = success(cmd);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    let mut tests: Vec<_> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("test ")?.strip_suffix(" ... ok"))
        .collect();
    tests.sort_unstable();
    assert_eq!(tests, passed, "{stdout}\n{stderr}");
    let mut messages: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("jato: skipped "))
        .collect();
    messages.sort_unstable();
    let expected: Vec<_> = skipped
        .iter()
        .map(|file| format!("jato: skipped {file} (previously passed)"))
        .collect();
    assert_eq!(messages, expected, "{stdout}\n{stderr}");
    stderr
}

fn repeat(base: &Path) -> String {
    let first = check(&mut test(base, "dev"), ALL, &[]);
    let both = [executable(&first, "north"), executable(&first, "south")];
    check(&mut test(base, "dev"), &[], &both);
    first
}

fn edit(path: &Path, text: &str) {
    let before = fs::metadata(path).unwrap();
    assert_eq!(before.len(), text.len() as u64);
    fs::write(path, text).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
}

#[test]
fn rustdoc_runs_both_individual_and_merged_doctests_even_after_a_unit_pass() {
    let temp = workspace();
    let base = temp.path();
    let package = base.join("work/north");
    for edition in ["2021", "2024"] {
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname='north'\nversion='1.0.0'\nedition='{edition}'\n"),
        )
        .unwrap();
        let runtime = if edition == "2024" {
            "assert_eq!(std::env::var(\"DOC_SETTING\").as_deref(), Ok(\"a b=c\"));"
        } else {
            ""
        };
        fs::write(
            package.join("src/lib.rs"),
            r#"/// ```
/// assert_eq!(north::value(), 3);
/// RUNTIME
/// ```
/// ```
/// assert_eq!(std::fs::read_to_string("color").unwrap(), "blue");
/// ```
pub fn value() -> i32 { 3 }
#[test] fn unit() { assert_eq!(value(), 3); }"#
                .replace("RUNTIME", runtime),
        )
        .unwrap();
        let run = || {
            let mut cmd = test(base, "dev");
            if edition == "2024" {
                cmd.args(["--test-env", "DOC_SETTING=a b=c"]);
            }
            cmd.args(["-p", "north"]).output().unwrap()
        };
        fs::write(package.join("color"), "blue").unwrap();
        let first = run();
        assert!(first.status.success(), "{first:?}");
        assert!(
            String::from_utf8_lossy(&first.stdout).contains("2 passed"),
            "{first:?}"
        );
        fs::write(package.join("color"), "red").unwrap();
        let next = run();
        let err = String::from_utf8_lossy(&next.stderr);
        assert_eq!(next.status.code(), Some(101), "{next:?}");
        assert!(err.contains("jato: skipped north-"), "{next:?}");
        assert!(err.contains("doctest failed"), "{next:?}");
        assert!(
            String::from_utf8_lossy(&next.stdout).contains("1 failed"),
            "{next:?}"
        );
    }
}

#[test]
fn a_successful_exit_cannot_hide_a_later_merged_doctest_failure() {
    let temp = workspace();
    let base = temp.path();
    let package = base.join("work/north");
    fs::write(
        package.join("Cargo.toml"),
        "[package]\nname='north'\nversion='1.0.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(
        package.join("src/lib.rs"),
        r#"/// ```
/// std::process::exit(0);
/// ```
/// ```
/// assert_eq!(std::env::var("APP_MODE").as_deref(), Ok("a b=c"));
/// assert_eq!(std::fs::read_to_string("color").unwrap(), "blue");
/// ```
pub fn example() {}"#,
    )
    .unwrap();
    for (explicit, plain) in [(false, false), (true, false), (true, true)] {
        let run = || {
            let mut cmd = test(base, "dev");
            cmd.args(["-p", "north"]).env("RUST_TEST_THREADS", "1");
            if explicit {
                cmd.args(["--test-env", "APP_MODE=a b=c"]);
            } else {
                cmd.env("APP_MODE", "a b=c");
            }
            if plain {
                cmd.env("JATO_DISABLE", "1");
            }
            cmd
        };
        fs::write(package.join("color"), "blue").unwrap();
        let first = success(&mut run());
        assert!(
            String::from_utf8_lossy(&first.stdout).contains("2 passed"),
            "{first:?}"
        );
        fs::write(package.join("color"), "red").unwrap();
        let next = run().output().unwrap();
        assert_eq!(next.status.code(), Some(101), "{next:?}");
        assert!(
            String::from_utf8_lossy(&next.stdout).contains("1 failed"),
            "{next:?}"
        );
    }
}

#[test]
fn dev_remembers_each_crate_separately_and_cargo_always_runs_both() {
    let temp = workspace();
    let base = temp.path();
    let first = repeat(base);
    let north = executable(&first, "north");
    let south = executable(&first, "south");
    for _ in 0..2 {
        check(&mut test(base, "cargo"), ALL, &[]);
    }

    // The executable's name and the source's size and date stay the same.
    let source = base.join("work/north/src/lib.rs");
    let edited = fs::read_to_string(&source)
        .unwrap()
        .replace("north_mode", "north_edit");
    edit(&source, &edited);
    check(
        &mut test(base, "dev"),
        &["north_edit", "north_files"],
        &[south],
    );
    check(&mut test(base, "dev"), &[], &[north, south]);
}

#[test]
fn either_the_caller_or_cargo_can_require_live_dev_tests() {
    let temp = workspace();
    let base = temp.path();
    let live = || {
        check(test(base, "dev").env("JATO_CACHE_TESTS", "0"), ALL, &[]);
    };
    live();
    live();

    let config = base.join("work/.cargo");
    fs::create_dir(&config).unwrap();
    let settings = config.join("config.toml");
    // Cargo gives the tests the same environment for all four calls.
    // A forced run must neither supply nor consume a previous pass.
    fs::write(
        &settings,
        "[env]\nJATO_CACHE_TESTS = { value = '1', force = true }\n",
    )
    .unwrap();
    live();
    repeat(base);
    live();

    fs::write(&settings, "[env]\nJATO_CACHE_TESTS = '0'\n").unwrap();
    for _ in 0..2 {
        check(&mut test(base, "dev"), ALL, &[]);
    }
}

#[test]
fn explicit_test_reporting_stays_live() {
    let temp = workspace();
    let base = temp.path();
    for runtime in [false, true] {
        for format in [&["--format=terse"][..], &["--format", "pretty"]] {
            for _ in 0..2 {
                let mut cmd = test(base, "dev");
                cmd.args(["-p", "north", "--lib"]);
                if runtime {
                    cmd.args(["--test-env", "REPORT_SETTING=present"]);
                }
                let out = success(cmd.arg("--").args(format));
                assert!(
                    String::from_utf8_lossy(&out.stdout).contains("2 passed"),
                    "{out:?}"
                );
                assert!(
                    !String::from_utf8_lossy(&out.stderr).contains("previously passed"),
                    "{out:?}"
                );
            }
        }
    }
    if let Some(nightly) = std::env::var_os("JATO_TEST_NIGHTLY") {
        for args in [
            &["--format=json", "-Z", "unstable-options"][..],
            &["--report-time", "-Z", "unstable-options"],
            &["--ensure-time", "-Z", "unstable-options"],
        ] {
            for _ in 0..2 {
                let mut cmd = test(base, "dev");
                cmd.env("RUSTC", &nightly)
                    .args(["-p", "north", "--lib", "--"])
                    .args(args);
                let out = success(&mut cmd);
                let stdout = String::from_utf8_lossy(&out.stdout);
                if args[0] == "--format=json" {
                    assert!(
                        stdout
                            .lines()
                            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                            .any(|v| v["type"] == "suite"
                                && v["event"] == "ok"
                                && v["passed"] == 2),
                        "{out:?}"
                    );
                } else {
                    assert!(stdout.contains("2 passed"), "{out:?}");
                }
                assert!(
                    !String::from_utf8_lossy(&out.stderr).contains("previously passed"),
                    "{out:?}"
                );
            }
        }
    }
    let first = check(
        test(base, "dev").args(["-p", "north", "--lib"]),
        &["north_files", "north_mode"],
        &[],
    );
    let north = executable(&first, "north");
    check(
        test(base, "dev").args(["-p", "north", "--lib"]),
        &[],
        &[north],
    );
}

#[test]
fn benchmark_and_unseeded_shuffle_run_live() {
    let Some(nightly) = std::env::var_os("JATO_TEST_NIGHTLY") else {
        return;
    };
    let temp = workspace();
    let base = temp.path();
    fs::write(
        base.join("work/north/src/lib.rs"),
        r#"#![feature(test)]
extern crate test;
#[bench] fn timing(b: &mut test::Bencher) {
    b.iter(|| std::hint::black_box(2 + 2));
}
#[test] fn first() {}
#[test] fn second() {}"#,
    )
    .unwrap();
    let run = |inherit: &[(&str, &str)], cargo: &[&str], args: &[&str]| {
        let mut cmd = test(base, "dev");
        cmd.env("RUSTC", &nightly)
            .envs(inherit.iter().copied())
            .args(["-p", "north", "--lib"])
            .args(cargo)
            .arg("--")
            .args(args);
        success(&mut cmd)
    };
    for args in [&["--bench"][..], &["--bench", "--test"]] {
        for _ in 0..2 {
            let out = run(&[], &[], args);
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("ns/iter"),
                "{out:?}"
            );
            assert!(
                !String::from_utf8_lossy(&out.stderr).contains("previously passed"),
                "{out:?}"
            );
        }
    }
    let shuffle = |env: &[(&str, &str)], cargo: &[&str], flags: &[&str], reusable: bool| {
        let mut args = vec!["-Z", "unstable-options"];
        args.extend_from_slice(flags);
        for repeat in [false, true] {
            let out = run(env, cargo, &args);
            let skipped = String::from_utf8_lossy(&out.stderr).contains("previously passed");
            assert_eq!(skipped, repeat && reusable, "{out:?}");
            if !reusable {
                assert!(
                    String::from_utf8_lossy(&out.stdout).contains("shuffle seed"),
                    "{out:?}"
                );
            }
        }
    };
    let enabled = ("RUST_TEST_SHUFFLE", "1");
    shuffle(&[], &[], &["--shuffle"], false);
    shuffle(&[], &[], &["--shuffle", "--", "--shuffle-seed"], false);
    shuffle(&[enabled], &[], &[], false);
    shuffle(
        &[("RUST_TEST_SHUFFLE", "0")],
        &["--test-env", "RUST_TEST_SHUFFLE=1"],
        &[],
        false,
    );
    shuffle(&[], &[], &["--shuffle-seed=17"], true);
    shuffle(&[enabled, ("RUST_TEST_SHUFFLE_SEED", "44")], &[], &[], true);
    shuffle(
        &[enabled],
        &["--test-env", "RUST_TEST_SHUFFLE=0"],
        &[],
        true,
    );
}

#[test]
fn nocapture_environment_runs_tests_live_with_runtime_overrides() {
    let temp = workspace();
    let base = temp.path();
    fs::write(
        base.join("work/north/src/lib.rs"),
        "#[test] fn output() { println!(\"visible test output\"); }",
    )
    .unwrap();
    let run = |args: &[&str], inherited: Option<&str>| {
        let mut cmd = test(base, "dev");
        cmd.args(["-p", "north", "--lib"]).args(args);
        if let Some(value) = inherited {
            cmd.env("RUST_TEST_NOCAPTURE", value);
        }
        success(&mut cmd)
    };
    let visible = |out: Output| {
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("visible test output"),
            "{out:?}"
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("previously passed"),
            "{out:?}"
        );
    };
    for _ in 0..2 {
        visible(run(&[], Some("1")));
        visible(run(&["--test-env", "RUST_TEST_NOCAPTURE=1"], None));
    }
    let config = base.join("work/.cargo");
    fs::create_dir(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        "[env]\nRUST_TEST_NOCAPTURE = '1'\n",
    )
    .unwrap();
    for _ in 0..2 {
        visible(run(&[], None));
    }
    fs::remove_file(config.join("config.toml")).unwrap();

    // An explicit zero overrides the inherited request and permits reuse.
    let args = ["--test-env", "RUST_TEST_NOCAPTURE=0"];
    let first = run(&args, Some("1"));
    assert!(
        !String::from_utf8_lossy(&first.stdout).contains("visible test output"),
        "{first:?}"
    );
    let second = run(&args, Some("1"));
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("previously passed"),
        "{second:?}"
    );
}

#[test]
fn neither_no_run_nor_a_filtered_pass_counts_as_a_full_pass() {
    let temp = workspace();
    let base = temp.path();
    check(test(base, "dev").arg("--no-run"), &[], &[]);
    check(
        test(base, "dev").arg("_mode"),
        &["north_mode", "south_mode"],
        &[],
    );
    let full = check(&mut test(base, "dev"), ALL, &[]);
    let both = [executable(&full, "north"), executable(&full, "south")];
    check(&mut test(base, "dev"), &[], &both);
    check(
        test(base, "dev").args(["--", "_files"]),
        &["north_files", "south_files"],
        &[],
    );
    check(test(base, "dev").arg("--no-run"), &[], &[]);
}

#[test]
fn a_changed_assertion_or_runtime_input_can_fail_a_previous_pass() {
    let temp = workspace();
    let base = temp.path();
    repeat(base);
    for (file, before, changed) in [
        ("color", "blue", "pink"),
        ("tree", "spruce", "willow"),
        ("src/lib.rs", "blue", "pink"),
    ] {
        let path = base.join("work/north").join(file);
        let original = fs::read_to_string(&path).unwrap();
        edit(&path, &original.replace(before, changed));
        let out = test(base, "dev").output().unwrap();
        assert_eq!(out.status.code(), Some(101), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("north_files ... FAILED") && stdout.contains(changed),
            "{out:?}"
        );
        edit(&path, &original);
    }
}

#[test]
fn a_changed_runtime_environment_can_turn_a_warm_pass_into_a_failure() {
    let temp = workspace();
    let base = temp.path();
    let run = |call: &str| {
        let mut cmd = test(base, "dev");
        cmd.env("CODEX_TOOL_CALL_ID", call)
            .env("INVOCATION_ID", call)
            .env("WINDOW_TITLE", call);
        cmd
    };
    // Another shell can reuse both passes. APP_MODE is a declared input.
    let first = check(&mut run("first"), ALL, &[]);
    let both = [executable(&first, "north"), executable(&first, "south")];
    check(
        run("next")
            .env("JATO_MAX_SIZE", "512GiB")
            .env("JATO_MIN_FREE", "1MiB")
            .env("JATO_LOAD_AWARE", "0")
            .env("CARGO_TERM_PROGRESS_WIDTH", "80")
            .env("JATO_TARGET_INCREMENTAL_MAX_BYTES", "8589934592")
            .env("JATO_INCREMENTAL_MAX_AGE", "3600"),
        &[],
        &both,
    );
    for _ in 0..2 {
        let out = run("next").env("APP_MODE", "red").output().unwrap();
        assert_eq!(out.status.code(), Some(101), "{out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("_mode ... FAILED") && stdout.contains("red"),
            "{out:?}"
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("previously passed"),
            "{out:?}"
        );
    }
}

#[test]
fn test_env_selects_a_pass_without_changing_the_build() {
    let temp = workspace();
    let base = temp.path();
    let north = base.join("work/north");
    fs::write(
        north.join("build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-env-changed=SAMPLE_FILE");
    println!("cargo:rerun-if-env-changed=SAMPLE_WORD");
    assert_eq!(std::env::var("SAMPLE_FILE").as_deref(), Ok("color"));
    assert!(std::env::var_os("SAMPLE_WORD").is_none());
}"#,
    )
    .unwrap();
    fs::write(
        north.join("src/lib.rs"),
        r#"#[test] fn sample() {
    assert_eq!(env!("SAMPLE_FILE"), "color");
    assert!(option_env!("SAMPLE_WORD").is_none());
    let file = std::env::var("SAMPLE_FILE").unwrap();
    let word = std::env::var("SAMPLE_WORD").unwrap_or_else(|_| "blue".into());
    assert!(std::fs::read_to_string(file).unwrap() == word, "wrong sample");
}"#,
    )
    .unwrap();
    fs::write(north.join("tree"), "sample=cedar").unwrap();
    let run = |args: &[&str]| {
        let mut cmd = test(base, "dev");
        cmd.args(["-p", "north", "--lib"])
            .args(args)
            .env("SAMPLE_FILE", "color")
            .env_remove("SAMPLE_WORD")
            .env("JATO_LOG", "debug")
            .env("JATO_TEST_STATS", "1");
        cmd
    };
    let misses = || {
        let bytes = fs::read(base.join("cache/test-stats.json")).unwrap();
        let stats: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        ["miss", "script_miss"].map(|key| stats["counters"][key].as_u64().unwrap_or(0))
    };
    let first = check(&mut run(&[]), &["sample"], &[]);
    let cold = misses();
    let name = executable(&first, "north");
    let verify = |cmd: &mut Command, skip: bool| {
        let log = if skip {
            check(cmd, &[], &[name])
        } else {
            check(cmd, &["sample"], &[])
        };
        assert!(!log.contains("sample=cedar"), "{log}");
        assert_eq!(misses(), cold, "{log}");
    };

    // An explicit value counts even when the shell already supplied it.
    let same = ["--test-env", "SAMPLE_FILE=color"];
    let file = "--test-env=SAMPLE_FILE=tree";
    let word = "--test-env=SAMPLE_WORD=sample=cedar";
    let other = [file, word];
    verify(&mut run(&same), false);
    verify(&mut run(&other), false);
    verify(&mut run(&same), true);
    verify(&mut run(&[word, file]), true);
    verify(&mut run(&[]), true);

    // Only the override can pass now, including in both live modes.
    edit(&north.join("color"), "pink");
    verify(&mut run(&other), true);
    verify(run(&other).env("JATO_CACHE_TESTS", "0"), false);
    verify(run(&other).args(["--", "--nocapture"]), false);
    let failed = run(&[file, "--test-env=SAMPLE_WORD=sample=maple"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stdout).contains("wrong sample"));
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("sample=maple"));
    assert_eq!(misses(), cold);
    // Without a supervisor Cargo supplies the environment to the test.
    check(run(&other).env("JATO_DISABLE", "1"), &["sample"], &[]);
}

#[test]
fn test_env_with_unmarked_managed_target() {
    let temp = workspace();
    let base = temp.path();
    let north = base.join("work/north");
    fs::write(
        north.join("build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-env-changed=PROBE");
    assert_eq!(std::env::var("PROBE").as_deref(), Ok("inherited"));
}"#,
    )
    .unwrap();
    fs::write(
        north.join("src/lib.rs"),
        r#"#[test] fn setting() {
    assert_eq!(std::env::var("PROBE").as_deref(), Ok("value with spaces=equals"));
}"#,
    )
    .unwrap();
    let cache_parent = base.join("cache parent with spaces");
    fs::create_dir_all(&cache_parent).unwrap();
    for live in [false, true] {
        let mut cmd = test(base, "dev");
        cmd.env("JATO_CACHE_DIR", cache_parent.join("cache"))
            .env("PROBE", "inherited")
            .env("JATO_KEY_ENV", "APP_MODE,PROBE")
            .args([
                "-p",
                "north",
                "--lib",
                "--test-env",
                "PROBE=value with spaces=equals",
            ]);
        if live {
            cmd.args(["--", "--nocapture"]);
        }
        check(&mut cmd, &["setting"], &[]);
    }
}

#[test]
fn a_custom_cargo_runner_can_reject_previously_passing_tests() {
    let temp = workspace();
    let base = temp.path();
    repeat(base);
    let config = base.join("work/.cargo");
    fs::create_dir(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        r#"[target.'cfg(unix)']
runner = ["sh", "-c", "echo rejected-by-runner >&2; exit 42"]
"#,
    )
    .unwrap();
    let out = test(base, "dev").output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        stderr.lines().any(|line| line == "rejected-by-runner"),
        "{out:?}"
    );
    assert!(!stderr.contains("previously passed"), "{out:?}");
    let guarded = test(base, "dev")
        .args(["--test-env", "SAMPLE_WORD=private-value"])
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&guarded.stderr);
    assert!(
        !guarded.status.success() && message.contains("--test-env"),
        "{message}"
    );
    assert!(!message.contains("private-value") && !message.contains("rejected-by-runner"));
}

#[test]
fn cargo_configured_runner_environment_reaches_repeated_tests() {
    let temp = workspace();
    let base = temp.path();
    let name = format!(
        "CARGO_TARGET_{}_RUNNER",
        env!("JATO_BUILD_TARGET")
            .replace(['-', '.'], "_")
            .to_ascii_uppercase()
    );
    let config = base.join("work/.cargo");
    fs::create_dir(&config).unwrap();
    let source = base.join("work/north/src/lib.rs");
    for (setting, expected) in [
        ("'hello'", "std::ffi::OsString::from(\"hello\")"),
        (
            "{ value = 'hello', force = true }",
            "std::ffi::OsString::from(\"hello\")",
        ),
        (
            "{ value = 'hello', relative = true }",
            "std::env::current_dir().unwrap().parent().unwrap().join(\"hello\").into_os_string()",
        ),
    ] {
        fs::write(
            config.join("config.toml"),
            format!("[env]\n{name} = {setting}\n"),
        )
        .unwrap();
        fs::write(
            &source,
            format!(
                "#[test] fn configured() {{ assert_eq!(std::env::var_os({name:?}).unwrap(), {expected}); }}"
            ),
        )
        .unwrap();
        for _ in 0..2 {
            check(
                test(base, "dev").args(["-p", "north", "--lib"]),
                &["configured"],
                &[],
            );
        }
        let guarded = test(base, "dev")
            .args([
                "-p",
                "north",
                "--lib",
                "--test-env",
                "SAMPLE_WORD=private-value",
            ])
            .output()
            .unwrap();
        let message = String::from_utf8_lossy(&guarded.stderr);
        assert!(
            !guarded.status.success() && message.contains("--test-env"),
            "{message}"
        );
        assert!(!message.contains("private-value"));
    }
}

#[test]
fn removed_scratch_tree_keeps_its_absence_condition() {
    let temp = workspace();
    let base = temp.path();
    let north = base.join("work/north");
    fs::write(
        north.join("src/lib.rs"),
        r#"
#[test]
fn scratch() {
    use std::fs;
    fs::create_dir("exclusive").unwrap();
    fs::create_dir("exclusive/nested").unwrap();
    fs::write("exclusive/nested/file", "temporary").unwrap();
    assert_eq!(fs::read("exclusive/nested/file").unwrap(), b"temporary");
    fs::remove_dir_all("exclusive").unwrap();
}
"#,
    )
    .unwrap();
    let run = || {
        let mut cmd = test(base, "dev");
        cmd.args(["-p", "north"]).env("JATO_LOG", "debug");
        cmd
    };
    let first = check(&mut run(), &["scratch"], &[]);
    check(&mut run(), &[], &[executable(&first, "north")]);
    fs::create_dir(north.join("exclusive")).unwrap();
    let failed = run().output().unwrap();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    assert!(north.join("exclusive").is_dir());
}

#[test]
fn replacing_an_existing_file_is_always_live() {
    let temp = workspace();
    let base = temp.path();
    let north = base.join("work/north");
    fs::write(
        north.join("src/lib.rs"),
        r#"
#[test]
fn change() {
    std::fs::write("color","blue").unwrap();
}
"#,
    )
    .unwrap();
    for _ in 0..2 {
        fs::write(north.join("color"), "pink").unwrap();
        check(test(base, "dev").args(["-p", "north"]), &["change"], &[]);
        assert_eq!(fs::read(north.join("color")).unwrap(), b"blue");
    }
}

#[test]
fn test_pass_tracks_runtime_file_and_directory_metadata() {
    use std::time::{Duration, UNIX_EPOCH};
    let temp = workspace();
    let base = temp.path();
    let north = base.join("work/north");
    let data = north.join("sample");
    let other = north.join("other");
    let directory = north.join("samples");
    fs::write(&data, "same").unwrap();
    fs::hard_link(&data, &other).unwrap();
    fs::create_dir(&directory).unwrap();
    let set_time = |path: &Path, seconds| {
        fs::File::open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    };
    set_time(&data, 1_000_000_000);
    set_time(&directory, 1_000_000_000);
    fs::write(
        north.join("src/lib.rs"),
        r#"#[test] fn metadata() {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata("sample").unwrap();
    assert_eq!(file.mtime(), 1_000_000_000);
    assert_eq!(file.ino(), std::fs::metadata("other").unwrap().ino());
    assert_eq!(std::fs::metadata("samples").unwrap().mtime(), 1_000_000_000);
}"#,
    )
    .unwrap();
    let run = || {
        let mut cmd = test(base, "dev");
        cmd.args(["-p", "north", "--lib"]);
        cmd
    };
    let warm = || {
        let first = check(&mut run(), &["metadata"], &[]);
        check(&mut run(), &[], &[executable(&first, "north")]);
    };
    let fails = || {
        let out = run().output().unwrap();
        assert_eq!(out.status.code(), Some(101), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("metadata ... FAILED"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("previously passed"));
    };
    warm();
    set_time(&data, 1_000_000_001);
    fails();
    set_time(&data, 1_000_000_000);
    warm();
    set_time(&directory, 1_000_000_001);
    fails();
    set_time(&directory, 1_000_000_000);
    warm();
    fs::remove_file(&data).unwrap();
    fs::write(&data, "same").unwrap();
    set_time(&data, 1_000_000_000);
    fails();
}

#[test]
fn test_pass_tracks_descriptor_and_symlink_metadata() {
    use std::os::unix::fs::symlink;
    use std::time::{Duration, UNIX_EPOCH};
    for (name, assertion) in [
        (
            "descriptor",
            r#"std::fs::File::open("sample").unwrap().metadata().unwrap()"#,
        ),
        ("link", r#"std::fs::symlink_metadata("link").unwrap()"#),
        (
            "dangling",
            r#"std::fs::symlink_metadata("dangling").unwrap()"#,
        ),
    ] {
        let temp = workspace();
        let base = temp.path();
        let north = base.join("work/north");
        let file = north.join("sample");
        fs::write(&file, "same").unwrap();
        symlink("sample", north.join("link")).unwrap();
        symlink("absent", north.join("dangling")).unwrap();
        let path = match name {
            "descriptor" => file,
            other => north.join(other),
        };
        let set_time = |seconds: u64| {
            if name == "descriptor" {
                fs::File::open(&path)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
                    .unwrap();
            } else {
                let status = Command::new("touch")
                    .args(["-h", "-d", &format!("@{seconds}")])
                    .arg(&path)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        };
        set_time(1_000_000_000);
        fs::write(
            north.join("src/lib.rs"),
            format!(
                r#"#[test] fn metadata() {{
    use std::os::unix::fs::MetadataExt;
    assert_eq!(({assertion}).mtime(), 1_000_000_000);
}}"#
            ),
        )
        .unwrap();
        let run = || {
            let mut cmd = test(base, "dev");
            cmd.args(["-p", "north", "--lib"]);
            cmd
        };
        let first = check(&mut run(), &["metadata"], &[]);
        check(&mut run(), &[], &[executable(&first, "north")]);
        set_time(1_000_000_001);
        let out = run().output().unwrap();
        assert_eq!(out.status.code(), Some(101), "{name}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("metadata ... FAILED"));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("previously passed"));
    }
}

#[test]
fn test_pass_tracks_metadata_of_its_own_executable() {
    let temp = workspace();
    let base = temp.path();
    fs::write(
        base.join("work/north/src/lib.rs"),
        r#"#[test] fn by_name() {
    let path = std::env::args_os().next().unwrap();
    assert!(std::fs::metadata(path).unwrap().is_file());
}
#[test] fn by_descriptor() {
    let path = std::env::args_os().next().unwrap();
    let file = std::fs::File::open(path).unwrap();
    assert!(file.metadata().unwrap().is_file());
}"#,
    )
    .unwrap();
    // The new generation replaces the executable even when its bytes match.
    for name in ["by_name", "by_descriptor"] {
        for _ in 0..2 {
            check(
                test(base, "dev").args(["-p", "north", "--lib", "--", "--exact", name]),
                &[name],
                &[],
            );
        }
    }
}

#[test]
fn explicit_metadata_probe_of_dev_library_directory_is_not_skipped() {
    let temp = workspace();
    let base = temp.path();
    fs::write(
        base.join("work/north/src/lib.rs"),
        r#"#[test] fn profile_metadata() {
    let target = std::path::PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap());
    let path = target.join("jato-dev");
    assert!(std::env::split_paths(&std::env::var_os("LD_LIBRARY_PATH").unwrap())
        .any(|dir| dir == path));
    assert!(std::fs::metadata(path).unwrap().is_dir());
}"#,
    )
    .unwrap();
    let run = || {
        let mut cmd = test(base, "dev");
        cmd.args(["-p", "north", "--lib"]);
        cmd
    };
    check(&mut run(), &["profile_metadata"], &[]);
    // Jato recreates its private generation, including the profile directory.
    // The test's own metadata query must prevent reuse of its earlier pass.
    check(&mut run(), &["profile_metadata"], &[]);
}
