//! Set JATO_TEST_EARLIER to a Jato from before the observation change
//! (0.22.339 missed both of the inputs below).
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn upgrade(whole: bool) {
    let Some(previous) = std::env::var_os("JATO_TEST_EARLIER") else {
        return;
    };
    let previous = Path::new(&previous).canonicalize().unwrap();
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    let dir = tempfile::tempdir_in(base).unwrap();
    let work = dir.path().join("app");
    let target = work.join("target");
    let log = dir.path().join("build.log");
    fs::create_dir_all(work.join("src")).unwrap();
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    let (input, source, hit) = if whole {
        fs::write(
            work.join("build.rs"),
            r#"fn main() {
                println!("cargo:rerun-if-changed=.global-cache-list");
                let word = std::fs::read_to_string(".global-cache-list").unwrap();
                println!("cargo:rustc-env=WORD={word}");
            }"#,
        )
        .unwrap();
        (
            ".global-cache-list",
            r#"fn main() { print!("{}", env!("WORD")); }"#,
            "[cargo] hit",
        )
    } else {
        (
            "src/.package-cache-data",
            r#"fn main() { print!("{}", include_str!(".package-cache-data")); }"#,
            "[app] hit",
        )
    };
    fs::write(work.join("src/main.rs"), source).unwrap();
    let build = |jato: &Path, word: &str, reused: bool| {
        let out = Command::new(jato)
            .current_dir(&work)
            .env("CARGO", env!("CARGO"))
            .env("CARGO_HOME", dir.path().join("cargo"))
            .env("CARGO_TARGET_DIR", &target)
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_ATTIC")
            .env("JATO_CACHE_DIR", dir.path().join("cache"))
            .env("JATO_LOG", &log)
            .env("JATO_WHOLE_BUILDS", if whole { "1" } else { "0" })
            .env("JATO_CACHE_SCRIPTS", "1")
            .env("JATO_PUBLISH_EDITS", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_KEEP_FOR", "0")
            .env("JATO_STAMPS_MB", "4")
            .args(["cargo", "build", "--offline"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let trace = fs::read_to_string(&log).unwrap();
        fs::remove_file(&log).unwrap();
        let app = Command::new(target.join("debug/app")).output().unwrap();
        assert!(app.status.success(), "{app:?}");
        assert_eq!(app.stdout, word.as_bytes(), "{jato:?}\n{trace}");
        assert_eq!(trace.contains(hit), reused, "{jato:?}\n{trace}");
        // Leave the target's history and kept records in play.
        fs::remove_dir_all(target.join("debug")).unwrap();
    };
    let file = work.join(input);
    fs::write(&file, "first").unwrap();
    build(&previous, "first", false);
    build(&previous, "first", true);
    // Even identical inputs must be observed again under the new epoch.
    build(current, "first", false);
    build(current, "first", true);
    fs::write(&file, "other").unwrap();
    build(current, "other", false);
    build(current, "other", true);
    // An upgrade must not clear the earlier binary's shared cache.
    fs::write(file, "first").unwrap();
    build(&previous, "first", true);
}

#[test]
fn an_upgrade_reobserves_a_compilers_source() {
    upgrade(false);
}

#[test]
fn an_upgrade_reobserves_a_whole_build_with_a_script() {
    upgrade(true);
}
