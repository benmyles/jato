//! Live test execution and runtime inputs under both public command forms.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Project {
    dir: tempfile::TempDir,
    mode: &'static str,
}

impl Project {
    fn new(mode: &'static str, source: &str) -> Self {
        let base = std::env::var_os("JATO_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&base).unwrap();
        let dir = tempfile::tempdir_in(base).unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='live'\nversion='0.1.0'\nedition='2021'\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), source).unwrap();
        Self { dir, mode }
    }

    fn command(&self) -> Command {
        let base = self.dir.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.arg(self.mode);
        cmd.current_dir(base.join("project"))
            .env("PWD", base.join("project"))
            .env("CARGO", env!("CARGO"))
            .env("CARGO_HOME", base.join("cargo"))
            .env("CARGO_TARGET_DIR", base.join("target"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("JATO_CACHE_DIR", base.join("cache"))
            .env("JATO_WHOLE_BUILDS", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_LOAD_AWARE", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_STAMPS_MB", "4")
            .env_remove("JATO_LOG")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_OBSERVE")
            .env_remove("JATO_OBSERVED")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS");
        cmd
    }

    fn run(&self, settings: &[(&str, &str)]) -> Output {
        self.command()
            .args(["test", "--lib"])
            .envs(settings.iter().copied())
            .output()
            .unwrap()
    }
}

/// Compare with this process so a filter imposed by the test environment
/// is allowed. Check a child of the harness as well as the harness itself.
#[test]
fn compiler_only_observation_keeps_cargo_tests_and_their_children_live() {
    let p = Project::new(
        "cargo",
        r#"
/// ```
/// assert!(std::env::var_os("JATO_OBSERVED").is_none());
/// ```
pub fn sample() {}
#[test] fn selected() {
    assert!(std::env::var_os("JATO_OBSERVED").is_none());
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "cat /proc/self/status"]).output().unwrap();
    assert!(child.status.success());
    for status in [std::fs::read_to_string("/proc/self/status").unwrap(),
                   String::from_utf8(child.stdout).unwrap()] {
        for line in status.lines().filter(|s| s.starts_with("Seccomp") || s.starts_with("NoNewPrivs:")) {
            println!("observed {line}");
        }
    }
    assert!(!std::path::Path::new("fail").exists());
}
"#,
    );
    let run = |args: &[&str]| {
        p.command()
            .env_remove("JATO_WHOLE_BUILDS")
            .env("JATO_LOG", "debug")
            .env("JATO_OBSERVE", "compilers")
            .args(["test", "--workspace"])
            .args(args)
            .output()
            .unwrap()
    };
    let prepared = run(&["--no-run"]);
    assert!(prepared.status.success(), "{prepared:?}");
    assert!(!String::from_utf8_lossy(&prepared.stderr).contains("observing compilers only"));
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for clean in [false, true] {
        if clean {
            fs::remove_dir_all(p.dir.path().join("target")).unwrap();
        }
        let out = run(&["--no-fail-fast", "--", "--show-output"]);
        let log = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{log}\n{stdout}");
        assert!(log.contains("observing compilers only"), "{log}");
        assert_eq!(log.contains("Compiling live "), clean, "{log}");
        if clean {
            assert!(log.contains("[live] hit"), "{log}");
        }
        assert!(
            stdout.contains("selected ... ok") && stdout.contains("sample (line"),
            "{stdout}"
        );
        for line in status
            .lines()
            .filter(|s| s.starts_with("Seccomp") || s.starts_with("NoNewPrivs:"))
        {
            assert_eq!(
                stdout.matches(&format!("observed {line}\n")).count(),
                2,
                "{stdout}"
            );
        }
    }
    fs::write(p.dir.path().join("project/fail"), "").unwrap();
    let failed = run(&["--lib", "--", "--exact", "selected"]);
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
}

#[test]
fn a_workspace_test_after_an_edit_keeps_the_rebuilt_libraries_fresh() {
    let p = Project::new("cargo", "#[test] fn unchanged() {}\n");
    let root = p.dir.path().join("project");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='live'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['two']\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("two/src")).unwrap();
    fs::write(
        root.join("two/Cargo.toml"),
        "[package]\nname='two'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    let source = root.join("two/src/lib.rs");
    fs::write(&source, "#[test] fn before() {}\n").unwrap();
    let time = source.metadata().unwrap().modified().unwrap();
    let test = |name: &str| {
        // Include doctests. rustdoc resolves the names of the newly built
        // libraries after Cargo has cleared their old output directories.
        let output = p
            .command()
            .env_remove("JATO_WHOLE_BUILDS")
            .env("JATO_LOG", "debug")
            .args(["test", "--workspace"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("unchanged ... ok") && stdout.contains(name),
            "{stdout}"
        );
        String::from_utf8(output.stderr).unwrap()
    };
    test("before ... ok");
    fs::write(&source, "#[test] fn edited() {}\n").unwrap();
    fs::File::open(&source).unwrap().set_modified(time).unwrap();
    test("edited ... ok");
    for _ in 0..2 {
        let log = test("edited ... ok");
        assert!(
            !log.contains("Compiling live ") && !log.contains("Compiling two "),
            "{log}"
        );
    }
}

#[test]
fn a_test_rechecks_a_lock_that_did_not_change_the_file() {
    for mode in ["cargo", "dev"] {
        let p = Project::new(
            mode,
            r#"#[test] fn needs_lock() {
            assert_eq!(std::env::var("CHECK_LOCK").as_deref(), Ok("1"));
            let file = std::fs::File::open("gate").unwrap();
            file.try_lock().expect("gate is held");
        }"#,
        );
        let root = p.dir.path().join("project");
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[env]\nCHECK_LOCK={value='1',force=true}\n",
        )
        .unwrap();
        let gate = fs::File::create(root.join("gate")).unwrap();

        let first = p.run(&[]);
        assert!(first.status.success(), "{mode} {first:?}");
        // An advisory lock changes no bytes, names or environment values.
        gate.lock().unwrap();
        let out = p.run(&[]);
        assert_eq!(out.status.code(), Some(101), "{mode}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("gate is held"),
            "{mode}: {out:?}"
        );
        drop(gate);
        let again = p.run(&[]);
        assert!(again.status.success(), "{mode}: {again:?}");
    }
}

#[test]
fn a_runtime_variable_alone_can_turn_a_pass_into_a_failure() {
    for mode in ["cargo", "dev"] {
        let p = Project::new(
            mode,
            r#"#[test] fn session() {
            assert!(std::env::var_os("JATO_NOTES_TO").is_none());
            assert_eq!(std::env::var("LD_PRELOAD").as_deref(), Ok(""));
            assert_eq!(std::env::var("REX_VERDICT").as_deref(), Ok("green"));
        }"#,
        );
        let run = |verdict, preload| {
            let mut settings = vec![("REX_VERDICT", verdict), ("LD_PRELOAD", preload)];
            if mode == "dev" {
                settings.push(("JATO_KEY_ENV", "REX_VERDICT"));
            }
            p.run(&settings)
        };
        for _ in 0..2 {
            let out = run("green", "");
            assert!(out.status.success(), "{mode} {out:?}");
        }
        for (verdict, preload, changed) in [("red", "", "red"), ("green", "::", "::")] {
            let red = run(verdict, preload);
            assert_eq!(red.status.code(), Some(101), "{mode} {red:?}");
            assert!(
                String::from_utf8_lossy(&red.stdout).contains(changed),
                "{mode} {red:?}"
            );
        }
        let green = run("green", "");
        assert!(green.status.success(), "{mode} {green:?}");
    }
}

#[test]
fn each_invocation_restores_the_permissions_the_test_sets() {
    use std::os::unix::fs::PermissionsExt;
    for mode in ["cargo", "dev"] {
        let p = Project::new(
            mode,
            r#"#[test] fn change_mode() {
            use std::os::unix::fs::PermissionsExt;
            let flag = std::fs::File::open("flag").unwrap();
            flag.set_permissions(std::fs::Permissions::from_mode(0o640)).unwrap();
        }"#,
        );
        let file = p.dir.path().join("project/flag");
        fs::write(&file, "untouched").unwrap();
        for _ in 0..2 {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            let out = p.run(&[]);
            assert!(out.status.success(), "{mode} {out:?}");
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
    }
}

#[test]
fn uncaptured_test_output_is_printed_in_full_and_in_order() {
    for mode in ["cargo", "dev"] {
        check_large_output(mode);
    }
}

fn check_large_output(mode: &'static str) {
    let p = Project::new(mode, "");
    let root = p.dir.path().join("project");
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name='large'
version='0.1.0'
edition='2021'
[[test]]
name='big'
path='big.rs'
harness=false
[[test]]
name='tail'
path='tail.rs'
harness=false
"#,
    )
    .unwrap();
    fs::write(
        root.join("big.rs"),
        r#"use std::io::{self, Write};
fn main() {
    io::stdout().write_all(&vec![b'x'; (4 << 20) + 12345]).unwrap();
    io::stderr().write_all(&vec![b'y'; (4 << 20) + 54321]).unwrap();
}"#,
    )
    .unwrap();
    fs::write(
        root.join("tail.rs"),
        r#"fn main() { println!("last"); eprintln!("last"); }"#,
    )
    .unwrap();
    for _ in 0..2 {
        let mut cmd = p.command();
        let out = cmd
            .args([
                "test",
                "-q",
                "--test",
                "big",
                "--test",
                "tail",
                "--",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode} {}", out.status);
        for (stream, byte, len) in [
            (out.stdout, b'x', (4 << 20) + 12345),
            (out.stderr, b'y', (4 << 20) + 54321),
        ] {
            assert_eq!(stream.len(), len + 5, "{mode}");
            assert!(stream[..len].iter().all(|&b| b == byte));
            assert_eq!(&stream[len..], b"last\n");
        }
    }
}

#[test]
fn cargo_keeps_the_live_programs_path() {
    let p = Project::new("cargo", "");
    let root = p.dir.path().join("project");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='live'\nversion='0.1.0'\nedition='2021'\n\
         [[test]]\nname='path'\npath='path.rs'\nharness=false\n\
         [[bench]]\nname='path'\npath='path.rs'\nharness=false\n",
    )
    .unwrap();
    let source = r#"fn main() { println!("{}", std::env::var("PATH").unwrap()); }"#;
    fs::write(root.join("src/main.rs"), source).unwrap();
    fs::write(root.join("path.rs"), source).unwrap();

    for args in [
        &["run", "-q"][..],
        &["test", "-q", "--test", "path"][..],
        &["bench", "-q", "--bench", "path"][..],
    ] {
        let mut jato = p.command();
        let mut cargo = Command::new(env!("CARGO"));
        cargo.current_dir(&root);
        for (key, value) in jato.get_envs() {
            match value {
                Some(value) => {
                    cargo.env(key, value);
                }
                None => {
                    cargo.env_remove(key);
                }
            }
        }
        let expected = cargo.args(args).output().unwrap();
        assert!(expected.status.success(), "plain Cargo: {expected:?}");
        let actual = jato.args(args).output().unwrap();
        assert!(actual.status.success(), "Jato: {actual:?}");
        assert_eq!(actual.stdout, expected.stdout, "{args:?}");
    }
}
