//! Cargo can remember answers about a different compiler at the same path.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Units,
    Whole,
    Managed,
}

fn replace(mode: Mode, setting: &str, edit: bool) {
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path().join("project");
    let compiler = temp.path().join(if setting == "PATH" {
        "rustc"
    } else {
        "compiler"
    });
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-changed=trigger");
    println!("cargo:rustc-env=SCRIPT={}", std::env::var("CARGO_CFG_REVISION").unwrap());
}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {
    let compiled = if cfg!(revision = "two") { "two" } else { "one" };
    println!("{} {}", env!("SCRIPT"), compiled);
}"#,
    )
    .unwrap();
    let trigger = root.join("trigger");
    fs::write(&trigger, "first").unwrap();
    if setting == "build.rustc" {
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "build.rustc='../compiler'\n",
        )
        .unwrap();
    }
    let install = |revision: &str| {
        let prefix = match setting {
            "RUSTC_WORKSPACE_WRAPPER" => "",
            "PATH" => "\"$REAL_RUSTC\" ",
            _ => "rustc ",
        };
        fs::write(
            &compiler,
            format!(
                "#!/bin/sh\nexec {prefix}\"$@\" '--cfg=revision=\"{revision}\"' '--check-cfg=cfg(revision,values(\"one\",\"two\"))'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
        let file = fs::File::open(&compiler).unwrap();
        let date = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        file.set_times(fs::FileTimes::new().set_accessed(date).set_modified(date))
            .unwrap();
        let meta = file.metadata().unwrap();
        (meta.ino(), meta.len(), meta.modified().unwrap())
    };
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if name.starts_with("CARGO_")
                || name.starts_with("RUSTC")
                || (name.starts_with("JATO_") && !matches!(&*name, "JATO_STORAGE" | "JATO_NOTES"))
            {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(&root)
            .env_remove("RUSTFLAGS")
            .env("CARGO", env!("CARGO"))
            .env("CARGO_HOME", temp.path().join("cargo"))
            .env("CARGO_CACHE_RUSTC_INFO", "1")
            .env("JATO_CACHE_DIR", temp.path().join("cache"))
            .env(
                "JATO_WHOLE_BUILDS",
                if mode == Mode::Units { "0" } else { "1" },
            )
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_KEEP_FOR", "0")
            .env("JATO_STAMPS_MB", "4")
            .env("JATO_LOG", "debug");
        if mode == Mode::Managed {
            cmd.arg("dev");
        } else {
            cmd.arg("cargo")
                .env("CARGO_TARGET_DIR", root.join("target"));
        }
        cmd
    };
    let target = || {
        if mode == Mode::Managed {
            fs::read_dir(temp.path())
                .unwrap()
                .flatten()
                .find(|entry| {
                    entry
                        .file_name()
                        .as_encoded_bytes()
                        .starts_with(b".jato-managed-")
                })
                .unwrap()
                .path()
                .join("current/target/jato-dev")
        } else {
            root.join("target/debug")
        }
    };
    let build = |expected: &str| {
        let mut cmd = command();
        match setting {
            "--config" => {
                cmd.args(["run", "--quiet", "--config"])
                    .arg(format!("build.rustc='{}'", compiler.display()));
            }
            "build.rustc" => {
                cmd.arg("build");
            }
            "PATH" => {
                let path = std::env::var_os("PATH").unwrap();
                let dirs =
                    std::iter::once(temp.path().to_owned()).chain(std::env::split_paths(&path));
                cmd.arg("build")
                    .env("PATH", std::env::join_paths(dirs).unwrap())
                    .env(
                        "REAL_RUSTC",
                        Path::new(env!("CARGO")).with_file_name("rustc"),
                    );
            }
            _ => {
                cmd.arg("build").env(setting, &compiler);
            }
        }
        let out = cmd.arg("--offline").output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let run = if setting == "--config" {
            out.stdout
        } else {
            let run = Command::new(target().join("app")).output().unwrap();
            assert!(run.status.success(), "{run:?}");
            run.stdout
        };
        assert_eq!(
            String::from_utf8(run).unwrap(),
            format!("{expected} {expected}\n"),
            "setting={setting} mode={mode:?} edit={edit}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let original = install("one");
    build("one");
    assert_eq!(original, install("two"));
    if edit {
        fs::write(trigger, "another").unwrap();
    }
    build("two");
    build("two");
    fs::remove_dir_all(target()).unwrap();
    assert!(!target().join("app").exists());
    build("two");
}

#[test]
fn cargo_refreshes_its_answers_after_a_same_size_compiler_replacement() {
    replace(Mode::Whole, "RUSTC", true);
}

#[test]
fn unit_caching_also_refreshes_cargos_answers() {
    replace(Mode::Units, "build.rustc", true);
}

#[test]
fn a_rewritten_workspace_wrapper_changes_an_otherwise_fresh_build() {
    replace(Mode::Whole, "RUSTC_WORKSPACE_WRAPPER", false);
}

#[test]
fn unit_caching_rechecks_an_otherwise_fresh_build() {
    replace(Mode::Units, "CARGO_BUILD_RUSTC", false);
}

#[test]
fn a_run_with_a_compiler_named_on_the_command_line_rechecks_a_warm_target() {
    replace(Mode::Units, "--config", false);
}

#[test]
fn a_compiler_found_on_path_is_also_checked() {
    replace(Mode::Whole, "PATH", false);
}

#[test]
fn a_managed_build_checks_the_compiler_before_replaying_the_project() {
    replace(Mode::Managed, "RUSTC", false);
}
