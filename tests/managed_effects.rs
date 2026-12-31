//! A managed hit may only replace files in its private target.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs::{self, File, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn project() -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::tempdir_in(base).unwrap();
    let root = tmp.path().join("app");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    tmp
}

fn command(base: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if (name.starts_with("JATO_") && !matches!(&*name, "JATO_STORAGE" | "JATO_NOTES"))
            || name.starts_with("CARGO_")
            || name.starts_with("RUSTC")
        {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(base.join("app"))
        .env_remove("RUSTFLAGS")
        .env("CARGO", env!("CARGO"))
        .env("CARGO_HOME", base.join("cargo"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("TMPDIR", base)
        .env("JATO_CACHE_DIR", base.join("cache"))
        .env("JATO_ATTIC", "0")
        .env("JATO_WHOLE_BUILDS", "1")
        .env("JATO_BUSY", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_STAMPS_MB", "4")
        .env("JATO_KEEP_FOR", "0")
        .env("JATO_LOG", "debug");
    cmd
}

fn build_with_driver(base: &Path, body: &str) -> String {
    let driver = base.join("driver");
    fs::write(
        &driver,
        format!(
            r#"#!/bin/sh
set -eu
case " $* " in
    *" --crate-name app "*) {body} ;;
esac
exec rustc "$@"
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&driver, Permissions::from_mode(0o755)).unwrap();
    let out = command(base, env!("CARGO_BIN_EXE_jato"))
        .env("RUSTC", driver)
        .args(["dev", "build", "-q"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stderr).unwrap()
}

#[test]
fn a_managed_compiler_cannot_record_workspace_changes() {
    let tmp = project();
    let product = tmp.path().join("app/product");
    for action in ["echo made > product", "rm product", "mkdir product"] {
        let log = build_with_driver(tmp.path(), action);
        assert!(
            log.lines().any(|line| {
                line.contains("[app] not stored")
                    && line.contains("outside the managed target")
                    && line.contains("/product")
            }),
            "{log}"
        );
        match action {
            "rm product" => assert!(!product.exists()),
            "mkdir product" => assert!(product.is_dir()),
            _ => assert_eq!(fs::read_to_string(&product).unwrap(), "made\n"),
        }
    }
}

#[test]
fn a_managed_build_cannot_record_the_work_of_a_surviving_child() {
    let tmp = project();
    let gate = File::create(tmp.path().join("app/gate")).unwrap();
    gate.lock().unwrap();
    // The child releases its copies of Cargo's pipes and waits on us.
    let log = build_with_driver(
        tmp.path(),
        "flock -s -w 60 9 9<gate </dev/null >/dev/null 2>&1 &",
    );
    drop(gate);
    assert!(
        log.contains("[app] not stored: a child process was still running"),
        "{log}"
    );
}

#[test]
fn a_managed_wrapper_without_its_supervisor_runs_the_compiler_directly() {
    let tmp = project();
    let base = tmp.path();
    fs::write(
        base.join("app/src/main.rs"),
        r#"fn main() { assert!(option_env!("JATO_SESSION").is_none()); }"#,
    )
    .unwrap();
    let out = command(base, env!("CARGO"))
        .env("RUSTC_WRAPPER", env!("CARGO_BIN_EXE_jato"))
        .env("CARGO_TARGET_DIR", base.join("target"))
        .env("JATO_MANAGED", "1")
        .env(
            "JATO_SESSION",
            format!("departed-jato-{}", std::process::id()),
        )
        .args(["run", "-q"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!base.join("cache").exists());
}

#[test]
fn relative_path_entries_find_compilers_in_the_scripts_child_directory() {
    for (entry, absolute_first) in [("localbin", false), ("", false), ("localbin", true)] {
        let tmp = project();
        let base = tmp.path();
        let child = base.join("app/child");
        let compiler_dir = child.join(entry);
        fs::create_dir_all(&compiler_dir).unwrap();
        let compiler = compiler_dir.join("cc");
        fs::write(&compiler, "#!/bin/sh\necho CHILD_CC\n").unwrap();
        fs::set_permissions(&compiler, Permissions::from_mode(0o755)).unwrap();
        fs::write(
            base.join("app/build.rs"),
            r#"fn main() {
    let output = std::process::Command::new("cc")
        .current_dir("child")
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"CHILD_CC\n");
}"#,
        )
        .unwrap();
        let mut path = std::ffi::OsString::new();
        if absolute_first {
            let first = base.join("first");
            fs::create_dir(&first).unwrap();
            let compiler = first.join("cc");
            fs::write(
                &compiler,
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo CHILD_CC; else exec /usr/bin/cc \"$@\"; fi\n",
            )
            .unwrap();
            fs::set_permissions(compiler, Permissions::from_mode(0o755)).unwrap();
            path.push(first);
            path.push(":");
            // A different answer here demonstrates that the first absolute
            // match remains selected ahead of the relative entry.
            fs::write(child.join(entry).join("cc"), "#!/bin/sh\necho WRONG_CC\n").unwrap();
        }
        path.push(entry);
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        for mode in ["dev", "cargo"] {
            let out = command(base, env!("CARGO_BIN_EXE_jato"))
                .env("PATH", &path)
                .env("CARGO_TARGET_DIR", base.join(format!("target-{mode}")))
                .args([mode, "build", "-j1"])
                .output()
                .unwrap();
            assert!(out.status.success(), "entry={entry:?} mode={mode}: {out:?}");
        }
    }
}
