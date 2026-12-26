//! Publication and recovery of a managed target, as seen by Cargo projects.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, FileExt, symlink};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output};
use std::time::{Duration, Instant};

fn project() -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    let root = temp.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[profile.dev]\ndebug=0\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/message"))); }"#,
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-env-changed=REVISION");
    println!("cargo:rerun-if-env-changed=PAUSE_AT");
    let revision = env::var("REVISION").unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("message"), &revision).unwrap();
    if revision == "broken" {
        panic!("failed after writing the message");
    }
    if let Some(gate) = env::var_os("PAUSE_AT") {
        let gate = PathBuf::from(gate);
        fs::write(gate.with_extension("ready"), "").unwrap();
        fs::File::open(gate).unwrap().lock_shared().unwrap();
    }
}"#,
    )
    .unwrap();
    temp
}

fn command(root: &Path, program: &str) -> Command {
    let dir = root.parent().unwrap();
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
    cmd.current_dir(root)
        .env_remove("RUSTFLAGS")
        .env_remove("PAUSE_AT")
        .env("CARGO", env!("CARGO"))
        .env("CARGO_HOME", dir.join("cargo"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("TMPDIR", dir)
        .env("JATO_CACHE_DIR", dir.join("cache"))
        .env("JATO_WHOLE_BUILDS", "1")
        .env("JATO_BUSY", "0")
        .env("JATO_STAMPS_MB", "4")
        .env("JATO_KEEP_FOR", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_PUBLISH_EDITS", "0")
        .env("JATO_ATTIC", "0");
    cmd
}

fn jato(root: &Path) -> Command {
    command(root, env!("CARGO_BIN_EXE_jato"))
}

fn build(root: &Path, revision: &str) -> Command {
    let mut cmd = jato(root);
    cmd.env("REVISION", revision)
        .args(["managed", "build", "-q"]);
    cmd
}

fn success(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    out
}

fn target(root: &Path) -> PathBuf {
    let out = success(jato(root).args(["managed", "path"]));
    let path = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end());
    assert!(path.is_absolute(), "{path:?}");
    path
}

// A failed Cargo build can leave the preceding binary intact while its
// build script has already overwritten the file the binary was made from.
fn check(target: &Path, revision: &str) {
    let run = success(&mut Command::new(target.join("debug/app")));
    assert_eq!(run.stdout, revision.as_bytes());
    // Some Cargo versions group each package's units under its own name.
    let messages: Vec<_> = ignore::WalkBuilder::new(target.join("debug/build"))
        .standard_filters(false)
        .build()
        .map(|e| e.unwrap().into_path())
        .filter(|path| path.ends_with("out/message"))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect();
    assert_eq!(messages, [revision]);
}

#[test]
fn failed_build_returns_with_the_last_complete_target_in_place() {
    let temp = project();
    let root = temp.path().join("project");
    success(&mut build(&root, "good"));
    let published = target(&root);
    let out = build(&root, "broken").output().unwrap();
    assert_eq!(out.status.code(), Some(101), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("failed after writing the message"),
        "{out:?}"
    );
    check(&published, "good");
    success(&mut build(&root, "fixed"));
    assert_eq!(target(&root), published);
    check(&published, "fixed");
}

fn kill_group(child: &mut Child) {
    // SAFETY: these builds each started in their own process group. Include
    // Cargo and the script waiting on the file lock in the interruption.
    let sent = unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    assert_eq!(sent, 0, "{}", std::io::Error::last_os_error());
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

fn wait_for(child: &mut Child, what: &str, ready: impl Fn(Option<ExitStatus>) -> bool) {
    let start = Instant::now();
    loop {
        let status = child.try_wait().unwrap();
        if ready(status) {
            return;
        }
        if let Some(status) = status {
            panic!("build exited with {status} before {what}");
        }
        if start.elapsed() > Duration::from_secs(90) {
            kill_group(child);
            panic!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn finish(mut child: Child) {
    wait_for(&mut child, "a successful build", |status| {
        status.is_some_and(|s| s.success())
    });
}

fn paused_build(root: &Path) -> (Child, File) {
    let path = root.parent().unwrap().join("pause");
    let gate = File::create(&path).unwrap();
    gate.lock().unwrap();
    let mut child = build(root, "pending")
        .env("PAUSE_AT", &path)
        .process_group(0)
        .spawn()
        .unwrap();
    wait_for(&mut child, "the script to write its output", |_| {
        path.with_extension("ready").exists()
    });
    (child, gate)
}

#[test]
fn managed_path_recovers_the_last_success_after_an_interruption() {
    let temp = project();
    let root = temp.path().join("project");
    success(&mut build(&root, "good"));
    let published = target(&root);
    let (mut child, gate) = paused_build(&root);
    kill_group(&mut child);
    drop(gate);
    assert_eq!(target(&root), published);
    check(&published, "good");
    success(&mut build(&root, "recovered"));
    check(&published, "recovered");
}

#[test]
fn writers_queue_for_the_same_checkout_while_another_worktree_builds() {
    let temp = project();
    let root = temp.path().join("project");
    let other = temp.path().join("other checkout");
    let git = |args: &[&str]| {
        success(
            Command::new("git")
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .args([
                    "-c",
                    "user.name=Jato",
                    "-c",
                    "user.email=jato@example.invalid",
                ])
                .args(args),
        );
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "first"]);
    git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);

    let (first, gate) = paused_build(&root);
    let mut next = build(&root, "next").process_group(0).spawn().unwrap();
    // Establish that the second writer has actually queued before letting
    // the first one proceed. Merely spawning both leaves this up to chance.
    let pid = next.id().to_string();
    wait_for(&mut next, "the lock on this checkout", |_| {
        fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|row| {
                let mut fields = row.split_whitespace().skip(1);
                fields.next() == Some("->")
                    && fields.next() == Some("FLOCK")
                    && fields.nth(2) == Some(pid.as_str())
            })
    });

    let sibling = build(&other, "other").process_group(0).spawn().unwrap();
    finish(sibling);
    assert!(next.try_wait().unwrap().is_none());
    drop(gate);
    finish(first);
    finish(next);
    assert_ne!(target(&root), target(&other));
    check(&target(&root), "next");
    check(&target(&other), "other");
}

#[test]
fn managed_builds_leave_ordinary_targets_and_unmanaged_files_alone() {
    let temp = project();
    let root = temp.path().join("project");
    let ordinary = root.join("target");
    success(
        command(&root, env!("CARGO"))
            .env("CARGO_TARGET_DIR", &ordinary)
            .env("REVISION", "ordinary")
            .args(["build", "-q"]),
    );
    let mine = ordinary.join("debug/mine");
    fs::write(&mine, "keep me").unwrap();
    let managed = target(&root);
    assert!(!managed.starts_with(&ordinary));
    success(&mut build(&root, "managed"));
    assert_eq!(target(&root), managed);
    assert!(!managed.join("debug/mine").exists());
    check(&managed, "managed");

    // Even names in the disposable target may point at people's files.
    let foreign = managed.join("debug/foreign");
    symlink(&ordinary, &foreign).unwrap();
    success(
        jato(&root)
            .env("JATO_MANAGED", "1")
            .env("REVISION", "second")
            .args(["build", "-q"]),
    );
    assert_eq!(target(&root), managed);
    assert_eq!(
        fs::symlink_metadata(foreign).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    check(&managed, "second");
    success(jato(&root).args(["managed", "clean"]));
    assert!(!managed.join("debug/app").exists());
    check(&ordinary, "ordinary");
    assert_eq!(fs::read_to_string(mine).unwrap(), "keep me");
}

#[test]
fn neither_build_nor_clean_adopts_an_unmarked_or_substituted_directory() {
    let temp = project();
    let root = temp.path().join("project");
    let managed = target(&root);
    let private = managed.parent().unwrap().parent().unwrap();
    assert_eq!(
        private.parent().unwrap(),
        temp.path().canonicalize().unwrap()
    );
    assert_eq!(private.join("current/target"), managed);
    let reject = || {
        fs::create_dir_all(&managed).unwrap();
        let mine = managed.join("mine");
        fs::write(&mine, "keep me").unwrap();
        let mut clean = jato(&root);
        clean.args(["managed", "clean"]);
        for mut cmd in [build(&root, "new"), clean] {
            let out = cmd.output().unwrap();
            assert!(!out.status.success(), "{cmd:?}: {out:?}");
            assert_eq!(fs::read_to_string(&mine).unwrap(), "keep me");
        }
    };
    let saved = temp.path().join("saved");
    fs::rename(private, &saved).unwrap();
    fs::DirBuilder::new().mode(0o700).create(private).unwrap();
    reject();
    // The substitute below even has a valid owner file.
    fs::rename(private, temp.path().join("unmarked")).unwrap();
    symlink(saved, private).unwrap();
    reject();
}

#[test]
fn damage_to_a_restored_program_does_not_reach_the_record() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { print!("intact"); }"#,
    )
    .unwrap();
    success(
        command(&root, env!("CARGO"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .arg("generate-lockfile"),
    );
    let hits = || {
        let stats = success(jato(&root).args(["stats", "--json"]));
        let data: serde_json::Value = serde_json::from_slice(&stats.stdout).unwrap();
        data["counters"]["build_hit"].as_u64().unwrap_or(0)
    };
    let compile = || success(build(&root, "one").env("JATO_LOG", "debug"));
    let restore = || {
        let before = hits();
        let out = compile();
        assert_eq!(
            hits(),
            before + 1,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    compile();
    let program = target(&root).join("debug/app");
    let digest = || blake3::hash(&fs::read(&program).unwrap());
    let original = digest();
    restore();
    // Overwrite the inode itself. Replacing the directory entry could
    // conceal a hard link from a restored program back to the cache.
    let file = File::options().write(true).open(&program).unwrap();
    let date = file.metadata().unwrap().modified().unwrap();
    file.write_all_at(b"oops", 0).unwrap();
    file.set_modified(date).unwrap();
    drop(file);
    assert_ne!(digest(), original);
    restore();
    assert_eq!(digest(), original);
    assert_eq!(success(&mut Command::new(program)).stdout, b"intact");
}

#[test]
fn managed_dev_uses_one_profile_for_cold_builds_repeats_and_edits() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    let manifest = root.join("Cargo.toml");
    let mut toml = fs::read_to_string(&manifest).unwrap();
    toml.push_str("opt-level=1\n[profile.test]\nopt-level=2\n[profile.release]\nopt-level=2\n");
    fs::write(manifest, toml).unwrap();
    let source = root.join("src/main.rs");
    fs::write(&source, "fn main() {}").unwrap();
    success(command(&root, env!("CARGO")).arg("generate-lockfile"));
    let compile = |args: &[&str], profile: &str, level: &str| {
        let out = success(
            jato(&root)
                .env("JATO_LOG", "debug")
                .args(args)
                .arg("--message-format=json"),
        );
        let artifact = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "app")
            .unwrap();
        assert_eq!(artifact["profile"]["opt_level"], level);
        assert_eq!(
            Path::new(artifact["executable"].as_str().unwrap()),
            target(&root).join(profile).join("app")
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let dev = ["managed", "dev", "--locked"];
    compile(&dev, "jato-dev", "0");
    let log = compile(&dev, "jato-dev", "0");
    assert!(
        log.contains("[cargo] hit") || log.contains("[app] hit"),
        "{log}"
    );
    fs::write(source, "fn main() { println!(\"edited\"); }").unwrap();
    let log = compile(&dev, "jato-dev", "0");
    assert!(
        !log.contains("[app] hit") && !log.contains("[cargo] hit"),
        "{log}"
    );
    assert_eq!(
        success(&mut Command::new(target(&root).join("jato-dev/app"))).stdout,
        b"edited\n"
    );
    compile(&["dev", "managed", "build", "--profile=dev"], "debug", "1");
    compile(&["managed", "dev", "--release"], "release", "2");
    compile(&["dev", "--cargo-profile", "build"], "debug", "1");
    let tests = success(jato(&root).args([
        "dev",
        "test",
        "--cargo-profile",
        "--no-run",
        "--message-format=json",
    ]));
    let test = String::from_utf8(tests.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|v| v["reason"] == "compiler-artifact" && v["profile"]["test"] == true)
        .unwrap();
    assert_eq!(test["profile"]["opt_level"], "2");
    assert!(!root.join("target").exists());
}

#[test]
fn a_changed_dependency_rebuilds_its_reader_and_reuses_its_sibling() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    let manifest = root.join("Cargo.toml");
    let mut contents = fs::read_to_string(&manifest).unwrap();
    contents.push_str("[dependencies]\n");
    for name in ["left", "right"] {
        let path = root.join(name);
        fs::create_dir_all(path.join("src")).unwrap();
        fs::write(
            path.join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        )
        .unwrap();
        fs::write(path.join("src/lib.rs"), "pub const VALUE: u32 = 1;").unwrap();
        contents.push_str(&format!("{name} = {{ path = '{name}' }}\n"));
    }
    fs::write(manifest, contents).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {print!("{}", left::VALUE + right::VALUE);}"#,
    )
    .unwrap();
    success(command(&root, env!("CARGO")).arg("generate-lockfile"));
    let compile = || {
        let out = success(
            jato(&root)
                .env("JATO_LOG", "debug")
                .args(["managed", "build", "--locked", "-q"]),
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let value = || success(&mut Command::new(target(&root).join("debug/app"))).stdout;
    compile();
    assert_eq!(value(), b"2");
    let repeat = compile();
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
    let source = root.join("left/src/lib.rs");
    let date = fs::metadata(&source).unwrap().modified().unwrap();
    fs::write(&source, "pub const VALUE: u32 = 2;").unwrap();
    File::open(source).unwrap().set_modified(date).unwrap();
    let edit = compile();
    assert!(edit.contains("[right] hit"), "{edit}");
    for name in ["cargo", "app", "left"] {
        assert!(!edit.contains(&format!("[{name}] hit")), "{edit}");
    }
    assert_eq!(value(), b"3");
    let repeat = compile();
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
}

#[test]
fn dev_shares_from_the_first_checkout_before_another_worktree_exists() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub const VALUE: &str = \"one\";").unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {print!("{}:{}", app::VALUE, env!("CARGO_MANIFEST_DIR"));}"#,
    )
    .unwrap();
    success(command(&root, env!("CARGO")).arg("generate-lockfile"));
    let git = |args: &[&str]| {
        success(
            command(&root, "git")
                .args([
                    "-c",
                    "user.name=Jato",
                    "-c",
                    "user.email=jato@example.invalid",
                ])
                .args(args),
        );
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "one"]);
    let build = |here: &Path| {
        let out = success(
            jato(here)
                .env("JATO_LOG", "debug")
                .env("PWD", here)
                .env("OLDPWD", here.join("previous"))
                .args(["dev", "--locked", "-q"]),
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let said = |here: &Path| {
        let path = target(here).join("jato-dev/app");
        String::from_utf8(success(&mut Command::new(path)).stdout).unwrap()
    };
    build(&root);
    let first = said(&root);
    let other = temp.path().join("new tree");
    git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
    let log = build(&other);
    assert_ne!(target(&root), target(&other));
    let shared = first != format!("one:{}", root.display());
    if shared {
        assert!(
            log.contains("[cargo] hit") || log.contains("[app] hit"),
            "{log}"
        );
        assert_eq!(said(&other), first);
    } else {
        assert_eq!(said(&other), format!("one:{}", other.display()));
    }
    let source = other.join("src/main.rs");
    let date = fs::metadata(&source).unwrap().modified().unwrap();
    let changed = fs::read_to_string(&source)
        .unwrap()
        .replace("app::VALUE", "\"two\"");
    fs::write(&source, changed).unwrap();
    File::open(&source).unwrap().set_modified(date).unwrap();
    let edit = build(&other);
    assert!(!edit.contains("[cargo] hit"), "{edit}");
    assert!(edit.contains("[app] hit"), "{edit}");
    assert!(said(&other).starts_with("two:"));
    assert_eq!(said(&root), first);
    let ordinary = success(
        jato(&other)
            .env("JATO_MOUNT", "0")
            .args(["dev", "run", "-q"]),
    );
    assert_eq!(
        ordinary.stdout,
        format!("two:{}", other.display()).as_bytes()
    );
    assert_eq!(said(&root), first);
}

#[test]
fn shared_view_restores_another_checkout_and_replans_a_backdated_edit() {
    use std::io::Write;
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {print!("one {}", env!("CARGO_MANIFEST_DIR"));}"#,
    )
    .unwrap();
    success(command(&root, env!("CARGO")).arg("generate-lockfile"));
    let other = temp.path().join("other workspace");
    fs::create_dir_all(other.join("src")).unwrap();
    for name in ["Cargo.toml", "Cargo.lock", "src/main.rs"] {
        fs::copy(root.join(name), other.join(name)).unwrap();
    }
    let compile = |wd: &Path| {
        let out = jato(wd)
            .env("JATO_LOG", "debug")
            .env("PWD", wd)
            .args(["managed", "--shared", "build", "--locked", "-q"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() && log.contains("needs Linux user and mount namespaces") {
            assert!(
                log.contains("Operation not permitted")
                    || log.contains("Permission denied")
                    || log.contains("Function not implemented"),
                "{log}"
            );
            return None;
        }
        assert!(out.status.success(), "{log}");
        Some(log.into_owned())
    };
    let Some(first) = compile(&root) else { return };
    assert!(!first.contains("[cargo] hit"), "{first}");
    let program = |wd: &Path| target(wd).join("debug/app");
    let said =
        |wd: &Path| String::from_utf8(success(&mut Command::new(program(wd))).stdout).unwrap();
    let original = said(&root);
    assert!(
        original.starts_with("one ") && original.ends_with("/work"),
        "{original}"
    );
    let log = compile(&other).unwrap();
    assert!(log.contains("[cargo] hit"), "{log}");
    assert_ne!(target(&root), target(&other));
    assert_eq!(said(&other), original);
    let source = other.join("src/main.rs");
    let mut file = File::options().write(true).open(source).unwrap();
    let date = file.metadata().unwrap().modified().unwrap();
    file.write_all(br#"fn main() {print!("two {}", env!("CARGO_MANIFEST_DIR"));}"#)
        .unwrap();
    file.set_modified(date).unwrap();
    drop(file);
    let log = compile(&other).unwrap();
    assert!(!log.contains("[cargo] hit"), "{log}");
    assert_eq!(said(&other), original.replacen("one ", "two ", 1));
    assert_eq!(said(&root), original);
    let ordinary = success(jato(&root).args(["managed", "run", "-q"]));
    assert_eq!(
        ordinary.stdout,
        format!("one {}", root.display()).as_bytes()
    );
    let shared = success(jato(&root).args(["managed", "--shared", "run", "-q"]));
    assert_eq!(shared.stdout, original.as_bytes());
}

#[test]
fn managed_diagnostics_require_cargo_even_with_an_ordinary_plan() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    success(jato(&root).arg("check"));
    let incomplete = jato(&root)
        .args(["managed", "diag", "--no-fallback", "--json", "src/main.rs"])
        .output()
        .unwrap();
    assert_eq!(incomplete.status.code(), Some(2), "{incomplete:?}");
    assert!(
        String::from_utf8_lossy(&incomplete.stdout).contains("managed diagnostics require Cargo")
    );
    let ok = success(
        jato(&root)
            .env("JATO_MANAGED", "1")
            .args(["diag", "--json", "src/main.rs"]),
    );
    let report: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(report["compiler_check"], "passed", "{report}");
    assert!(target(&root).join("debug").is_dir());
    fs::write(root.join("src/main.rs"), "fn main(){ missing(); }").unwrap();
    let err = jato(&root)
        .args(["managed", "diag", "--json", "src/main.rs"])
        .output()
        .unwrap();
    assert!(!err.status.success());
    assert!(
        String::from_utf8_lossy(&err.stdout).contains("missing"),
        "{err:?}"
    );
}

#[test]
fn managed_commands_keep_caller_targets_and_configured_build_dirs_untouched() {
    let temp = project();
    let root = temp.path().join("project");
    let other = temp.path().join("outside");
    fs::create_dir(&other).unwrap();
    let compile = || {
        let mut cmd = build(&root, "managed");
        cmd.env("CARGO_TARGET_DIR", &other)
            .env("CARGO_BUILD_TARGET_DIR", &other)
            .env("CARGO_BUILD_BUILD_DIR", &other);
        cmd
    };
    success(&mut compile());
    let published = target(&root);
    check(&published, "managed");
    success(compile().arg("--help"));
    for args in [
        vec!["--target-dir", "../outside"],
        vec!["--config", "build.build-dir='../outside'"],
        vec!["--config=build.target-dir='../outside'"],
    ] {
        let refused = compile().args(&args).output().unwrap();
        assert!(!refused.status.success(), "{args:?}");
        check(&published, "managed");
    }
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
}

#[test]
fn a_temporary_compiler_probe_is_internal_to_the_managed_build() {
    let temp = project();
    let root = temp.path().join("project");
    fs::write(root.join("probe.rs"), "pub fn value(){}").unwrap();
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, fs, path::PathBuf, process::Command};
fn main() {
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("try");
    fs::create_dir(&dir).unwrap();
    let result = Command::new(env::var_os("RUSTC_WRAPPER").unwrap())
        .arg(env::var_os("RUSTC").unwrap())
        .args(["--crate-type=lib", "--emit=dep-info,metadata", "--out-dir"])
        .arg(&dir).arg("probe.rs").output().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    println!("cargo:rerun-if-changed=probe.rs");
}"#,
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    success(command(&root, env!("CARGO")).arg("generate-lockfile"));
    let run = || {
        jato(&root)
            .env("JATO_LOG", "debug")
            .args(["managed", "build", "-q"])
            .output()
            .unwrap()
    };
    let first = run();
    assert!(first.status.success(), "{first:?}");
    let second = run();
    assert!(
        second.status.success() && String::from_utf8_lossy(&second.stderr).contains("[cargo] hit"),
        "first {}\nsecond {}",
        String::from_utf8_lossy(&first.stderr),
        String::from_utf8_lossy(&second.stderr)
    );
    fs::write(root.join("probe.rs"), "invalid syntax").unwrap();
    assert!(!run().status.success());
}
