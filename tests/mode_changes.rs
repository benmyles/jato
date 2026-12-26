//! Mode changes in build scripts and the programs they launch.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn project(script: &str) -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='modes'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "").unwrap();
    fs::write(root.join("build.rs"), script).unwrap();
    temp
}

fn jato(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
    cmd.current_dir(dir.join("project"))
        .env("CARGO", env!("CARGO"))
        .env("CARGO_HOME", dir.join("cargo"))
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("JATO_DISABLE")
        .env("JATO_CACHE_DIR", dir.join("cache"))
        .env("JATO_CACHE_SCRIPTS", "1")
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_BUSY", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_STAMPS_MB", "4")
        .env("JATO_KEEP_FOR", "0")
        .env("JATO_TEST_STATS", "1")
        .env("JATO_LOG", "debug");
    cmd
}

fn count(dir: &Path, name: &str) -> u64 {
    let Ok(bytes) = fs::read(dir.join("cache/test-stats.json")) else {
        return 0;
    };
    let stats: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    stats["counters"][name].as_u64().unwrap_or(0)
}

fn build(cmd: &mut Command) -> String {
    let out = cmd.args(["cargo", "build", "--offline"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn output(dir: &Path) -> PathBuf {
    // Cargo can give each unit its own directory below the package.
    ignore::WalkBuilder::new(dir.join("target"))
        .standard_filters(false)
        .build()
        .map(|e| e.unwrap().into_path())
        .find(|p| p.ends_with("out/file"))
        .expect("script output")
}

#[test]
fn changing_an_existing_file_is_a_persistent_effect() {
    for (whole, script) in [
        (
            "0",
            r#"use std::os::unix::fs::PermissionsExt;
fn main() {
    std::fs::set_permissions("flag", std::fs::Permissions::from_mode(0o640)).unwrap();
}"#,
        ),
        (
            "1",
            r#"fn main() {
    assert!(std::process::Command::new("sh")
        .args(["-c", "chmod 640 flag"]).status().unwrap().success());
}"#,
        ),
    ] {
        let temp = project(script);
        let dir = temp.path();
        let flag = dir.join("project/flag");
        fs::write(&flag, "keep these bytes").unwrap();
        for _ in 0..2 {
            // Force Cargo to need the script, with the original mode
            // and bytes. Either a script or a whole-build hit loses chmod.
            fs::set_permissions(&flag, Permissions::from_mode(0o600)).unwrap();
            let said = build(jato(dir).env("JATO_WHOLE_BUILDS", whole));
            assert_eq!(
                fs::metadata(&flag).unwrap().mode() & 0o7777,
                0o640,
                "{said}"
            );
            assert_eq!(fs::read(&flag).unwrap(), b"keep these bytes");
            assert!(
                said.contains("change the mode of") && said.contains("/flag"),
                "{said}"
            );
            fs::remove_dir_all(dir.join("target")).unwrap();
        }
        assert_eq!(count(dir, "script_stored"), 0);
        assert_eq!(count(dir, "build_stored"), 0);
        assert_eq!(count(dir, "script_uncacheable"), 2);
    }
}

#[test]
fn a_scripts_own_file_is_restored_with_its_final_permissions() {
    let temp = project(
        r#"use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};
fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let tmp = out.join("tmp");
    let file = fs::File::create(&tmp).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(tmp, out.join("file")).unwrap();
    fs::set_permissions(out.join("file"), fs::Permissions::from_mode(0o751)).unwrap();
}"#,
    );
    let dir = temp.path();
    for whole in ["0", "0", "1", "1"] {
        let said = build(jato(dir).env("JATO_WHOLE_BUILDS", whole));
        assert_eq!(
            fs::metadata(output(dir)).unwrap().mode() & 0o7777,
            0o751,
            "{said}"
        );
        fs::remove_dir_all(dir.join("target")).unwrap();
    }
    assert!(count(dir, "script_hit") > 0);
    assert!(count(dir, "build_hit") > 0);
}

#[test]
fn a_script_truncating_an_existing_file_cannot_give_its_mode_to_a_clean_target() {
    for (whole, scripts, hit) in [("0", "1", "script_hit"), ("1", "0", "build_hit")] {
        let temp = project(
            r#"use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-env-changed=CONTENTS");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("file"), env::var("CONTENTS").unwrap()).unwrap();
}"#,
        );
        let dir = temp.path();
        build(jato(dir).env("JATO_DISABLE", "1").env("CONTENTS", "old"));
        let file = output(dir);
        fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        for expected in [0o644, 0o600, 0o600] {
            let mut cmd = jato(dir);
            cmd.env("JATO_WHOLE_BUILDS", whole)
                .env("JATO_CACHE_SCRIPTS", scripts)
                .env("CONTENTS", "new");
            // SAFETY: only the child's umask changes.
            unsafe {
                cmd.pre_exec(|| {
                    libc::umask(0o077);
                    Ok(())
                });
            }
            let said = build(&mut cmd);
            let file = output(dir);
            assert_eq!(fs::read(&file).unwrap(), b"new", "{said}");
            assert_eq!(
                fs::metadata(file).unwrap().mode() & 0o7777,
                expected,
                "{said}"
            );
            if expected == 0o644 {
                assert!(said.contains("kept its previous permissions"), "{said}");
            }
            fs::remove_dir_all(dir.join("target")).unwrap();
        }
        assert_eq!(count(dir, hit), 1);
    }
}

#[test]
fn an_explicit_mode_can_match_the_first_umask_by_chance() {
    let temp = project(
        r#"use std::{path::PathBuf, process::Command};
fn main() {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    assert!(Command::new("cc").args(["-c", "input.c", "-o"])
        .arg(out.join("file")).status().unwrap().success());
}"#,
    );
    let dir = temp.path();
    fs::write(dir.join("project/input.c"), "int i;").unwrap();
    let wrapper = dir.join("cc");
    fs::write(
        &wrapper,
        "#!/bin/sh\n/usr/bin/cc \"$@\" && chmod 644 \"$4\"\n",
    )
    .unwrap();
    fs::set_permissions(wrapper, Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(dir.to_owned()).chain(std::env::split_paths(&path)))
            .unwrap();
    for mask in [0o022, 0o022, 0o077] {
        let mut cmd = jato(dir);
        cmd.env("PATH", &path).env("JATO_CACHE_SCRIPTS", "0");
        // SAFETY: only the child's umask changes.
        unsafe {
            cmd.pre_exec(move || {
                libc::umask(mask);
                Ok(())
            });
        }
        let said = build(&mut cmd);
        assert_eq!(
            fs::metadata(output(dir)).unwrap().mode() & 0o7777,
            0o644,
            "{said}"
        );
        fs::remove_dir_all(dir.join("target")).unwrap();
    }
    assert_eq!(count(dir, "tool_hit"), 1);
    assert_eq!(count(dir, "tool_miss"), 2);
}
