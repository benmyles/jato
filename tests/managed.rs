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

mod support;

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
    cmd.env("REVISION", revision).args(["dev", "build", "-q"]);
    cmd
}

fn success(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{cmd:?}: {out:?}");
    out
}

#[test]
fn an_explicit_workspace_member_shares_the_managed_target() {
    let temp = project();
    let root = temp.path().join("project");
    let member = temp.path().join("member");
    fs::create_dir_all(member.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['../member']\nresolver='2'\n",
    )
    .unwrap();
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname='member'\nversion='0.1.0'\nedition='2021'\nworkspace='../project'\n",
    )
    .unwrap();
    fs::write(member.join("src/main.rs"), "fn main() {}\n").unwrap();

    let executable = |cwd: &Path| {
        let out = success(jato(cwd).args(["dev", "build", "-j1", "--message-format=json"]));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find_map(|message| message.get("executable")?.as_str().map(str::to_owned))
            .unwrap()
    };
    assert_eq!(executable(&root), executable(&member));
}

fn git(root: &Path, args: &[&str]) {
    success(
        command(root, "git")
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
}

fn commit_project(root: &Path) {
    success(command(root, env!("CARGO")).arg("generate-lockfile"));
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-qm", "first"]);
}

fn target(root: &Path) -> PathBuf {
    // Read the physical generation, even when Cargo saw a mount private to
    // its process. Two checkouts share the cache parent in the worktree tests.
    let work = root.canonicalize().unwrap();
    let parent = work.parent().unwrap();
    let cache = parent.join("cache");
    let mut hash = blake3::Hasher::new_derive_key("jato managed target v1");
    for path in [&cache, &work] {
        let bytes = path.as_os_str().as_encoded_bytes();
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let id = hash.finalize().to_hex();
    parent.join(format!(".jato-managed-{}/current/target", &id[..32]))
}

fn dev(root: &Path) -> PathBuf {
    target(root).join("jato-dev")
}

// A failed Cargo build can leave the preceding binary intact while its
// build script has already overwritten the file the binary was made from.
fn check(profile: &Path, revision: &str) {
    let run = success(&mut Command::new(profile.join("app")));
    assert_eq!(run.stdout, revision.as_bytes());
    // Some Cargo versions group each package's units under its own name.
    let messages: Vec<_> = ignore::WalkBuilder::new(profile.join("build"))
        .standard_filters(false)
        .build()
        .map(|e| e.unwrap().into_path())
        .filter(|path| path.ends_with("out/message"))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect();
    assert_eq!(messages, [revision]);
}

fn fail_build(root: &Path) {
    let out = build(root, "broken").output().unwrap();
    assert_eq!(out.status.code(), Some(101), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("failed after writing the message"),
        "{out:?}"
    );
}

#[test]
fn failed_build_returns_with_the_last_complete_target_in_place() {
    let temp = project();
    let root = temp.path().join("project");
    success(&mut build(&root, "good"));
    let published = dev(&root);
    fail_build(&root);
    check(&published, "good");
    success(&mut build(&root, "fixed"));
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
fn the_next_build_recovers_the_last_success_after_an_interruption() {
    let temp = project();
    let root = temp.path().join("project");
    success(&mut build(&root, "good"));
    let published = dev(&root);
    let (mut child, gate) = paused_build(&root);
    kill_group(&mut child);
    drop(gate);
    // A successful command would replace the evidence of recovery.
    fail_build(&root);
    check(&published, "good");
    success(&mut build(&root, "recovered"));
    check(&published, "recovered");
}

#[test]
fn writers_queue_for_the_same_checkout_while_another_worktree_builds() {
    let temp = project();
    let root = temp.path().join("project");
    let other = temp.path().join("other checkout");
    commit_project(&root);
    git(
        &root,
        &["worktree", "add", "-q", "--detach", other.to_str().unwrap()],
    );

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
    check(&dev(&root), "next");
    check(&dev(&other), "other");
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
    let mine = ordinary.join("mine");
    fs::write(&mine, "keep me").unwrap();
    let managed = target(&root);
    assert!(!managed.starts_with(&ordinary));
    success(&mut build(&root, "managed"));
    assert!(!managed.join("mine").exists());
    assert!(!managed.join("debug/app").exists());
    check(&dev(&root), "managed");

    // Even names in the disposable target may point at people's files.
    let foreign = managed.join("foreign");
    symlink(&ordinary, &foreign).unwrap();
    success(jato(&root).env("REVISION", "second").args(["dev", "-q"]));
    assert_eq!(
        fs::symlink_metadata(foreign).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    check(&dev(&root), "second");
    success(
        jato(&root)
            .env("REVISION", "second")
            .args(["dev", "check", "-q"]),
    );
    assert!(!dev(&root).join("app").exists());
    check(&ordinary.join("debug"), "ordinary");
    assert_eq!(fs::read_to_string(mine).unwrap(), "keep me");
}

#[test]
fn dev_never_adopts_an_unmarked_or_substituted_directory() {
    let temp = project();
    let root = temp.path().join("project");
    success(&mut build(&root, "good"));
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
        let mut check = jato(&root);
        check.env("REVISION", "new").args(["dev", "check"]);
        for mut cmd in [build(&root, "new"), check] {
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
    let compile = || success(build(&root, "one").env("JATO_LOG", "debug"));
    let restore = || {
        let out = compile();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(log.contains("[cargo] hit"), "{log}");
    };
    compile();
    let program = dev(&root).join("app");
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
fn a_whole_hit_verifies_the_entire_snapshot_and_rolls_back_on_failure() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let temp = project();
    let root = temp.path().join("project");
    // Force the snapshot path on a small target. This needs neither
    // thousands of generated outputs nor a dependency graph.
    commit_project(&root);
    let build_once = |subvolume| {
        let out = success(
            build(&root, "good")
                .env("JATO_LOG", "debug")
                .env("JATO_SUBVOLUME", subvolume),
        );
        String::from_utf8(out.stderr).unwrap()
    };
    build_once("1");
    let sessions = slots(&root);
    let here = target(&root);
    let profile = dev(&root);
    let binary = profile.join("app");
    let restored = build_once("1");
    assert!(restored.contains("[cargo] hit:"), "{restored}");
    let restored_as_subvol = here.metadata().unwrap().ino() == 256;
    if private_root(&root).metadata().unwrap().ino() == 256 {
        assert!(restored_as_subvol, "{restored}");
    }
    let next = build_once("1");
    assert!(next.contains("[cargo] hit:"), "{next}");
    if restored_as_subvol && !next.contains("Btrfs snapshot unavailable") {
        assert!(next.contains("verified Btrfs snapshot"), "{next}");
    }
    check(&profile, "good");
    assert_eq!(slots(&root), sessions);
    let original = fs::read(&binary).unwrap();
    let mode = binary.metadata().unwrap().mode() & 0o777;
    let decline = || {
        let log = build_once("1");
        assert!(
            log.contains("[cargo] hit:") && !log.contains("verified Btrfs snapshot"),
            "{log}"
        );
        assert_eq!(fs::read(&binary).unwrap(), original);
        assert_eq!(binary.metadata().unwrap().mode() & 0o777, mode);
        let private = private_root(&root);
        for name in ["previous", "retired", "current/.jato-snapshot"] {
            assert!(!private.join(name).exists(), "{name}");
        }
    };
    let file = File::options().write(true).open(&binary).unwrap();
    let date = file.metadata().unwrap().modified().unwrap();
    file.write_all_at(b"oops", 0).unwrap();
    file.set_modified(date).unwrap();
    drop(file);
    decline();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o600)).unwrap();
    decline();
    fs::write(here.join("stray"), b"unexpected").unwrap();
    decline();
    assert!(!here.join("stray").exists());
    if rustix::fs::setxattr(
        &binary,
        "user.changed",
        b"x",
        rustix::fs::XattrFlags::empty(),
    )
    .is_ok()
    {
        decline();
        assert!(rustix::fs::getxattr(&binary, "user.changed", &mut [0u8; 1]).is_err());
    }
    let outside = temp.path().join("outside");
    fs::write(&outside, b"keep").unwrap();
    fs::remove_file(&binary).unwrap();
    symlink(&outside, &binary).unwrap();
    decline();
    assert_eq!(fs::read(outside).unwrap(), b"keep");
    let again = build_once("1");
    assert!(again.contains("[cargo] hit:"), "{again}");
    fail_build(&root);
    check(&profile, "good");
    assert_eq!(slots(&root), sessions);
    let automatic = build_once("");
    assert!(
        automatic.contains("[cargo] hit:") && !automatic.contains("verified Btrfs snapshot"),
        "{automatic}"
    );
    assert_ne!(here.metadata().unwrap().ino(), 256);
    let fallback = build_once("0");
    assert!(
        fallback.contains("[cargo] hit:") && !fallback.contains("verified Btrfs snapshot"),
        "{fallback}"
    );
    check(&profile, "good");
}

#[test]
fn dev_compilers_reuse_work_across_agent_calls_but_live_tests_see_the_caller() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {}
#[test] fn first() { report() }
#[test] fn second() { report() }
fn report() {
    println!("compiled {} {} {} {} {} {}",
        env!("REVISION"), option_env!("CODEX_TOOL_CALL_ID").unwrap_or("-"),
        option_env!("SHLVL").unwrap_or("-"), option_env!("JATO_LOG").unwrap_or("-"),
        option_env!("JATO_RECIPES").unwrap_or("-"),
        option_env!("JATO_TARGET_INCREMENTAL_MAX_BYTES").unwrap_or("-"));
    println!("live {} {}", std::env::var("CODEX_TOOL_CALL_ID").unwrap(),
        std::env::var("SHLVL").unwrap());
}"#,
    )
    .unwrap();
    commit_project(&root);
    let run = |id: &str, level: &str, revision: &str, declared: bool, limit: &str| {
        let mut cmd = jato(&root);
        cmd.env("REVISION", revision)
            .env("CODEX_TOOL_CALL_ID", id)
            .env("SHLVL", level)
            .env("JATO_TARGET_INCREMENTAL_MAX_BYTES", limit)
            .args(["dev", "test", "--locked", "--", "--nocapture"]);
        if declared {
            cmd.env(
                "JATO_KEY_ENV",
                "OTHER,CODEX_TOOL_CALL_ID,JATO_TARGET_INCREMENTAL_MAX_BYTES",
            );
        }
        if id == "one" {
            cmd.arg("first");
        } else {
            cmd.env("JATO_LOG", "debug")
                .env("JATO_RECIPES", temp.path().join("recipes"))
                .arg("second");
        }
        let out = success(&mut cmd);
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains(&format!("live {id} {level}")), "{stdout}");
        let call = if declared { id } else { "-" };
        assert!(
            stdout.contains(&format!("compiled {revision} {call} - - - {limit}")),
            "{stdout}"
        );
        String::from_utf8(out.stderr).unwrap()
    };
    run("one", "1", "old", false, "1GiB");
    let repeat = run("two", "3", "old", false, "1GiB");
    assert!(repeat.contains("[app] hit"), "{repeat}");
    for log in [
        // option_env! makes an otherwise ignored storage setting a real input.
        run("two", "3", "old", false, "2GiB"),
        run("three", "3", "new", false, "2GiB"),
        run("four", "3", "new", true, "2GiB"),
        run("five", "3", "new", true, "2GiB"),
    ] {
        assert!(!log.contains("[app] hit"), "{log}");
    }
}

#[test]
fn dev_keeps_build_script_inputs_and_cargo_supplied_compiler_variables() {
    let temp = project();
    let root = temp.path().join("project");
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-env-changed=CODEX_TOOL_CALL_ID");
    println!("cargo:rerun-if-env-changed=JATO_MAX_SIZE");
    println!("cargo:rustc-env=SHLVL=script-{}-{}", std::env::var("CODEX_TOOL_CALL_ID").unwrap(), std::env::var("JATO_MAX_SIZE").unwrap());
}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {
    print!("{} {} {}", env!("SHLVL"), option_env!("CODEX_TOOL_CALL_ID").unwrap_or("-"),
        option_env!("JATO_LOG").unwrap_or("-"));
}"#,
    )
    .unwrap();
    commit_project(&root);
    let compile = |id: &str, limit: &str| {
        let out = success(
            jato(&root)
                .env("CODEX_TOOL_CALL_ID", id)
                .env("JATO_MAX_SIZE", limit)
                .env("SHLVL", "2")
                .env("JATO_LOG", "debug")
                .args(["dev", "build", "--locked"]),
        );
        assert_eq!(
            success(&mut Command::new(dev(&root).join("app"))).stdout,
            format!("script-{id}-{limit} - -").as_bytes()
        );
        String::from_utf8(out.stderr).unwrap()
    };
    compile("first", "100GiB");
    let changed = compile("second", "100GiB");
    assert!(changed.contains("[build_script_build] hit"), "{changed}");
    assert!(!changed.contains("[app] hit"), "{changed}");
    let resized = compile("second", "200GiB");
    assert!(resized.contains("[build_script_build] hit"), "{resized}");
    assert!(!resized.contains("[app] hit"), "{resized}");
    let repeat = compile("second", "200GiB");
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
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
    let default = ["dev", "--locked"];
    compile(&default, "jato-dev", "0");
    let log = compile(&default, "jato-dev", "0");
    assert!(
        log.contains("[cargo] hit") || log.contains("[app] hit"),
        "{log}"
    );
    fs::write(source, "fn main() { println!(\"edited\"); }").unwrap();
    let log = compile(&default, "jato-dev", "0");
    assert!(
        !log.contains("[app] hit") && !log.contains("[cargo] hit"),
        "{log}"
    );
    assert_eq!(
        success(&mut Command::new(dev(&root).join("app"))).stdout,
        b"edited\n"
    );
    compile(&["dev", "build", "--profile", "dev"], "debug", "1");
    compile(&["dev", "--release"], "release", "2");
    compile(&["dev", "build", "--cargo-profile"], "debug", "1");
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
                .args(["dev", "build", "--locked", "-q"]),
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let value = || success(&mut Command::new(dev(&root).join("app"))).stdout;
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
fn live_tests_wait_for_pipelined_archives() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['base','mid','top','app']\nresolver='2'\n",
    )
    .unwrap();
    for (name, dep, source) in [
        (
            "base",
            "",
            "pub struct B(pub usize); #[inline] pub fn mk(x:usize)->B{B(x)} pub fn count(x:usize)->usize{x+2}",
        ),
        (
            "mid",
            "base",
            "pub use base::B; #[inline] pub fn val()->B{base::mk(base::count(3))}",
        ),
        ("top", "mid", "pub fn val()->usize{mid::val().0+1}"),
        ("app", "top", "#[test] fn live(){assert_eq!(top::val(),6)}"),
    ] {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        let mut manifest = format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n");
        if !dep.is_empty() {
            manifest.push_str(&format!("[dependencies]\n{dep}={{path='../{dep}'}}\n"));
        }
        fs::write(dir.join("Cargo.toml"), manifest).unwrap();
        fs::write(dir.join("src/lib.rs"), source).unwrap();
    }

    // Only base reads the phase. The first time, top sees both the metadata
    // and archive. Then let Cargo have the metadata while the archive is away.
    let wrapper = root.join("rustc");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
case " $* " in
    *" --crate-name base "*) ;;
    *) exec "$REAL_RUSTC" "$@" ;;
esac
prev=
for arg do
    if [ "$prev" = --out-dir ]; then out=$arg; fi
    prev=$arg
done
"$REAL_RUSTC" "$@" 2>"$out/messages"
read -r phase < mode
if [ "$phase" = ready ]; then
    cat "$out/messages" >&2
else
    for lib in "$out"/libbase-*.rlib; do mv "$lib" "$out/late"; done
    cat "$out/messages" >&2
    if [ "$phase" = changed ]; then
        # Change the first ar member's timestamp, leaving the metadata intact.
        printf '1' | dd of="$out/late" bs=1 seek=24 conv=notrunc status=none
    fi
    sleep 1
    mv "$out/late" "$lib"
fi
rm "$out/messages"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let phase = |mode: &str| {
        fs::write(root.join("mode"), format!("{mode}\n")).unwrap();
        let mut cmd = jato(&root);
        cmd.env("RUSTC", &wrapper)
            .env(
                "REAL_RUSTC",
                Path::new(env!("CARGO")).with_file_name("rustc"),
            )
            .env("CARGO_INCREMENTAL", "0")
            .env("JATO_LOG", "debug")
            .arg("dev");
        cmd
    };
    let run = |mode| {
        let out = success(phase(mode).args([
            "test",
            "-j",
            "2",
            "-p",
            "app",
            "--lib",
            "--",
            "--nocapture",
        ]));
        String::from_utf8(out.stderr).unwrap()
    };
    let first = run("ready");
    assert!(first.contains("[top] stored"), "{first}");
    let slow = run("slow");
    assert!(slow.contains("[top] hit after waiting "), "{slow}");
    assert!(!slow.contains("[top] miss:"), "{slow}");
    let changed = run("changed");
    assert!(changed.contains("[top] waiting for "), "{changed}");
    // For metadata-only use of base, top may just check that the
    // archive exists. The final linker reads its bytes in all cases.
    assert!(
        changed.contains("[app] miss: build input libbase-"),
        "{changed}"
    );
    assert!(!changed.contains("[app] hit"), "{changed}");

    // On an edit, the missing archive sorts before the changed metadata.
    // Start the consumer right away and report the reason it cannot hit.
    let base = root.join("base/src/lib.rs");
    fs::write(
        &base,
        fs::read_to_string(&base).unwrap().replace("x+2", "x+3"),
    )
    .unwrap();
    fs::write(
        root.join("app/src/main.rs"),
        "fn main(){ print!(\"{}\", top::val()); }",
    )
    .unwrap();
    let out = success(
        phase("edit")
            .args([
                "build",
                "-j",
                "2",
                "-p",
                "app",
                "--bin",
                "app",
                "--export-executables",
            ])
            .arg(temp.path().join("exports")),
    );
    let log = String::from_utf8_lossy(&out.stderr);
    let miss = log
        .lines()
        .find(|line| line.contains("[top] miss:"))
        .unwrap_or_else(|| panic!("{log}"));
    assert!(miss.contains(".rmeta changed"), "{log}");
    assert!(!log.contains("[top] waiting for "), "{log}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let bin = report["executables"][0]["path"].as_str().unwrap();
    assert_eq!(success(&mut Command::new(bin)).stdout, b"7");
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
    commit_project(&root);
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
        let path = dev(here).join("app");
        String::from_utf8(success(&mut Command::new(path)).stdout).unwrap()
    };
    let initial = build(&root);
    let first = said(&root);
    let other = temp.path().join("new tree");
    git(
        &root,
        &["worktree", "add", "-q", "--detach", other.to_str().unwrap()],
    );
    let log = build(&other);
    let shared = first != format!("one:{}", root.display());
    if shared {
        assert!(
            log.contains("[cargo] hit") || log.contains("[app] hit"),
            "{log}"
        );
        assert_eq!(said(&other), first);
    } else {
        assert!(initial.contains("namespaces unavailable"), "{initial}");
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
fn dev_reuses_a_build_in_a_git_clone_and_replans_a_backdated_edit() {
    use std::io::Write;
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() {print!("one {}", env!("CARGO_MANIFEST_DIR"));}"#,
    )
    .unwrap();
    commit_project(&root);
    let other = temp.path().join("other workspace");
    git(&root, &["clone", "-q", ".", other.to_str().unwrap()]);
    let compile = |wd: &Path| {
        let out = success(
            jato(wd)
                .env("JATO_LOG", "debug")
                .env("PWD", wd)
                .args(["dev", "build", "--locked", "-q"]),
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let first = compile(&root);
    assert!(!first.contains("[cargo] hit"), "{first}");
    let program = |wd: &Path| dev(wd).join("app");
    let said =
        |wd: &Path| String::from_utf8(success(&mut Command::new(program(wd))).stdout).unwrap();
    let original = said(&root);
    let log = compile(&other);
    let copy = said(&other);
    if original == format!("one {}", root.display()) {
        // Without mount namespaces each build retains the physical path.
        assert!(first.contains("namespaces unavailable"), "{first}");
        assert_eq!(copy, format!("one {}", other.display()));
        assert!(!log.contains("[cargo] hit"), "{log}");
    } else {
        assert!(
            original.starts_with("one ") && original.ends_with("/work"),
            "{original}"
        );
        assert!(log.contains("[cargo] hit"), "{log}");
        assert_eq!(copy, original);
    }
    let source = other.join("src/main.rs");
    let mut file = File::options().write(true).open(source).unwrap();
    let date = file.metadata().unwrap().modified().unwrap();
    file.write_all(br#"fn main() {print!("two {}", env!("CARGO_MANIFEST_DIR"));}"#)
        .unwrap();
    file.set_modified(date).unwrap();
    drop(file);
    let log = compile(&other);
    assert!(!log.contains("[cargo] hit"), "{log}");
    assert_eq!(said(&other), copy.replacen("one ", "two ", 1));
    assert_eq!(said(&root), original);
    let ordinary = success(
        jato(&root)
            .env("JATO_MOUNT", "0")
            .args(["dev", "run", "-q"]),
    );
    assert_eq!(
        ordinary.stdout,
        format!("one {}", root.display()).as_bytes()
    );
    let shared = success(jato(&root).args(["dev", "run", "-q"]));
    assert_eq!(shared.stdout, original.as_bytes());
}

#[test]
fn dev_check_reports_cargo_diagnostics_after_an_ordinary_success() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    let ordinary = temp.path().join("ordinary");
    success(
        jato(&root)
            .env("CARGO_TARGET_DIR", &ordinary)
            .args(["cargo", "check", "-q"]),
    );
    assert!(ordinary.join("debug").is_dir());
    let args = ["dev", "check", "--message-format=json"];
    success(jato(&root).args(args));
    assert!(dev(&root).is_dir());
    fs::write(root.join("src/main.rs"), "fn main(){ missing(); }").unwrap();
    let err = jato(&root).args(args).output().unwrap();
    assert_eq!(err.status.code(), Some(101), "{err:?}");
    let messages: Vec<serde_json::Value> = String::from_utf8_lossy(&err.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        messages.iter().any(|item| {
            item["reason"] == "compiler-message"
                && item["message"]["level"] == "error"
                && item["message"]["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("missing"))
        }),
        "{err:?}"
    );
    assert!(
        messages
            .iter()
            .any(|item| item["reason"] == "build-finished" && item["success"] == false)
    );
}

#[test]
fn managed_build_dirs_keep_braces_in_cache_paths_literal() {
    for name in ["{workspace-path-hash}", "{v1}"] {
        let temp = project();
        let parent = temp.path().join(name);
        let root = parent.join("project");
        fs::create_dir(&parent).unwrap();
        fs::rename(temp.path().join("project"), &root).unwrap();
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[build]\nbuild-dir='../outside'\n",
        )
        .unwrap();
        for revision in ["first", "second"] {
            success(&mut build(&root, revision));
            check(&dev(&root), revision);
        }
        assert!(!parent.join("outside").exists());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}

#[test]
fn managed_commands_keep_caller_targets_and_configured_build_dirs_untouched() {
    let temp = project();
    let root = temp.path().join("project");
    let other = temp.path().join("outside");
    fs::create_dir(&other).unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    fs::write(
        root.join(".cargo/config.toml"),
        "[build]\ntarget-dir='../outside'\nbuild-dir='../outside'\n",
    )
    .unwrap();
    let compile = || {
        let mut cmd = build(&root, "managed");
        cmd.env("CARGO_TARGET_DIR", &other)
            .env("CARGO_BUILD_TARGET_DIR", &other)
            .env("CARGO_BUILD_BUILD_DIR", &other);
        cmd
    };
    success(&mut compile());
    let published = dev(&root);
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
fn nested_cargos_with_separate_targets_keep_separate_build_directories() {
    let temp = project();
    let root = temp.path().join("project");
    fs::create_dir_all(root.join("child/src")).unwrap();
    fs::write(
        root.join("child/Cargo.toml"),
        "[package]\nname='child'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("child/src/main.rs"), "fn main() {}").unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, process::Command};
fn main() {
    for dir in ["one", "two"] {
        let status = Command::new(env::var_os("CARGO").unwrap())
            .current_dir("child")
            .args(["build", "--release", "--target-dir", dir])
            .status().unwrap();
        assert!(status.success());
    }
}"#,
    )
    .unwrap();
    success(&mut build(&root, "nested"));
    for dir in ["one", "two"] {
        let release = root.join("child").join(dir).join("release");
        assert!(release.join("child").is_file());
        assert!(release.join("build").is_dir(), "{}", release.display());
        if dev(&root).join(".cargo-build-lock").exists() {
            assert!(release.join(".cargo-build-lock").is_file());
        }
    }
    assert!(!target(&root).join("release").exists());
}

#[cfg(target_env = "gnu")]
fn nested_helper(temporary: bool) -> tempfile::TempDir {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
#[test] fn embedded() {
    assert!(include_bytes!(concat!(env!("OUT_DIR"), "/product")).len() > 10);
}
"#,
    )
    .unwrap();
    let manifest = root.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[workspace]\nmembers=['helper','leaf']\n[profile.release]\nincremental=true\nopt-level=1\n");
    fs::write(manifest, text).unwrap();
    for name in ["helper", "leaf"] {
        fs::create_dir_all(root.join(name).join("src")).unwrap();
        let deps = if name == "helper" {
            "[dependencies]\nleaf={path='../leaf'}\n"
        } else {
            ""
        };
        fs::write(
            root.join(name).join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{deps}"),
        )
        .unwrap();
    }
    fs::write(
        root.join("leaf/src/lib.rs"),
        "pub fn number() -> u32 { 42 }",
    )
    .unwrap();
    fs::write(
        root.join("helper/src/main.rs"),
        r#"fn main(){print!("{} {}",leaf::number(),env!("FROM_BUILD"));}"#,
    )
    .unwrap();
    fs::write(
        root.join("helper/build.rs"),
        r#"
fn main() {
    println!("cargo:rerun-if-env-changed=HELPER_INPUT");
    println!("cargo:rustc-env=FROM_BUILD={}",std::env::var("HELPER_INPUT").unwrap());
}
"#,
    )
    .unwrap();
    fs::write(root.join("build.rs"),r#"
use std::{env,fs,path::PathBuf,process::Command};
fn main(){
    let out=PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = if TEMPORARY {
        out.join("scratch")
    } else {
        out.ancestors().find(|p|p.ends_with("build")).unwrap().parent().unwrap().parent().unwrap().join("nested")
    };
    assert!(!target.try_exists().unwrap());
    fs::create_dir(&target).unwrap();
    let host=env::var("HOST").unwrap();
    let mut cmd=Command::new(env::var_os("CARGO").unwrap());
    cmd.args(["build","-j","1","--release","--offline","--locked","-p","helper","--target",&host,"--target-dir"]).arg(&target);
    for key in ["CARGO_TARGET_DIR","CARGO_BUILD_TARGET_DIR","CARGO_BUILD_BUILD_DIR","OUT_DIR"] {cmd.env_remove(key);}
    let output=cmd.env("CARGO_PROFILE_RELEASE_INCREMENTAL","true").output().unwrap();
    assert!(output.status.success(),"{}",String::from_utf8_lossy(&output.stderr));
    fs::copy(target.join(&host).join("release/helper"),out.join("product")).unwrap();
    if TEMPORARY { fs::remove_dir_all(target).unwrap(); }
    if std::path::Path::new("side-effect").exists() { fs::write(".global-cache","written by the script").unwrap(); }
    if std::path::Path::new("fail").exists() {panic!("stop after building the helper");}
}
"#.replace("TEMPORARY",if temporary {"true"}else{"false"})).unwrap();
    commit_project(&root);
    temp
}

#[cfg(target_env = "gnu")]
fn nested_test(root: &Path, value: &str, expected: &str) -> String {
    let log = root.parent().unwrap().join("nested.log");
    fs::write(&log, "").unwrap();
    let home = root.parent().unwrap().join("home");
    let local = home.join("jato");
    let mut cmd = if local.is_file() {
        let mut cmd = command(root, local.to_str().unwrap());
        if std::env::var_os("RUSTUP_HOME").is_none()
            && let Some(dir) = std::env::home_dir()
        {
            cmd.env("RUSTUP_HOME", dir.join(".rustup"));
        }
        cmd.env("HOME", home);
        cmd
    } else {
        jato(root)
    };
    cmd.env("JATO_LOG", &log).env("HELPER_INPUT", value).args([
        "dev",
        "test",
        "--locked",
        "--offline",
        "-j",
        "1",
        "-p",
        "app",
        "--lib",
        "--",
        "--nocapture",
    ]);
    let output = support::output(&mut cmd);
    let trace = fs::read_to_string(log).unwrap();
    if root.join("fail").exists() {
        assert!(
            !output.status.success()
                && String::from_utf8_lossy(&output.stderr).contains("stop after building"),
            "{output:?} {trace}"
        );
    } else {
        assert!(output.status.success(), "{output:?} {trace}");
    }
    let product = ignore::WalkBuilder::new(dev(root).join("build"))
        .standard_filters(false)
        .build()
        .filter_map(Result::ok)
        .find(|e| e.file_name() == "product")
        .unwrap()
        .into_path();
    assert!(!product.with_file_name("scratch").exists());
    assert_eq!(
        success(&mut Command::new(product)).stdout,
        expected.as_bytes(),
        "{trace}"
    );
    trace
}

#[cfg(target_env = "gnu")]
#[test]
fn nested_cargo_reuses_compilers_and_rolls_back_its_incremental_sessions() {
    let temp = nested_helper(false);
    let root = temp.path().join("project");
    nested_test(&root, "one", "42 one");
    let original = slots(&root);
    let again = nested_test(&root, "one", "42 one");
    assert!(
        again.contains("[helper] hit")
            && again.contains("[leaf] hit")
            && !again.contains("[script:app] hit"),
        "{again}"
    );
    let source = root.join("leaf/src/lib.rs");
    let date = source.metadata().unwrap().modified().unwrap();
    fs::write(&source, "pub fn number() -> u32 { 43 }").unwrap();
    File::open(&source).unwrap().set_modified(date).unwrap();
    fs::write(root.join("fail"), "").unwrap();
    let edit = nested_test(&root, "one", "42 one");
    assert!(
        edit.contains("[leaf] gave rustc the previous dev session")
            && edit.contains("[helper] gave rustc the previous dev session"),
        "{edit}"
    );
    assert_eq!(slots(&root), original);
    fs::remove_file(root.join("fail")).unwrap();
    nested_test(&root, "one", "43 one");
}

#[cfg(target_env = "gnu")]
#[test]
fn temporary_nested_cargo_observes_generated_tools_and_retains_compilers_on_upgrade() {
    let temp = nested_helper(true);
    let root = temp.path().join("project");
    let outer = root.join("build.rs");
    // Match a script which writes its own compiler driver by rename.
    // A shell reading one input exercises the same calls without a C toolchain.
    let generated = r##"
    use std::os::unix::fs::{PermissionsExt,symlink};
    let tools=target.join("tools");
    fs::create_dir(&tools).unwrap();
    let driver=tools.join("driver");
    let new=tools.join("pending");
    let _=fs::read_to_string(&driver);
    fs::write(&new,"#!/bin/sh\ncat input\n").unwrap();
    fs::set_permissions(&new,fs::Permissions::from_mode(0o755)).unwrap();
    if std::path::Path::new("use-link").exists() {
        symlink(&new,&driver).unwrap();
    }else{fs::rename(new,&driver).unwrap();}
    cmd.env("PRIVATE_DRIVER",driver);
    "##;
    let original = fs::read_to_string(&outer).unwrap();
    fs::write(
        &outer,
        original.replace(
            "    let output=cmd.",
            &format!("{generated}\n    let output=cmd."),
        ),
    )
    .unwrap();
    fs::write(root.join("helper/build.rs"),r#"
fn main() {
    for _ in 0..2 {
        let answer=std::process::Command::new(std::env::var_os("PRIVATE_DRIVER").unwrap()).output().unwrap();
        assert!(answer.status.success());
        println!("cargo:rustc-env=FROM_BUILD={}",String::from_utf8(answer.stdout).unwrap());
    }
}
"#).unwrap();
    let input = root.join("helper/input");
    fs::write(&input, "one").unwrap();
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    let home = temp.path().join("home");
    fs::create_dir(&home).unwrap();
    let install = |image: &Path| {
        fs::copy(image, home.join("next")).unwrap();
        fs::rename(home.join("next"), home.join("jato")).unwrap();
    };
    let earlier = std::env::var_os("JATO_TEST_NESTED_EARLIER").map(PathBuf::from);
    install(earlier.as_deref().unwrap_or(current));
    let first = nested_test(&root, "unused", "42 one");
    if earlier.is_some() {
        assert!(first.contains("[script:app] not stored:"), "{first}");
    } else {
        assert!(first.contains("[script:app] stored:"), "{first}");
    }
    install(current);
    let upgrade = nested_test(&root, "unused", "42 one");
    if earlier.is_some() {
        assert!(
            upgrade.contains("[helper] hit")
                && upgrade.contains("[leaf] hit")
                && upgrade.contains("[script:app] stored:")
                && !upgrade.contains("[rustc] miss:"),
            "{upgrade}"
        );
    }
    let warm = nested_test(&root, "unused", "42 one");
    assert!(warm.contains("[script:app] hit"), "{warm}");
    let date = input.metadata().unwrap().modified().unwrap();
    fs::write(&input, "two").unwrap();
    File::open(&input).unwrap().set_modified(date).unwrap();
    let changed = nested_test(&root, "unused", "42 two");
    assert!(
        changed.contains("helper/input changed")
            && changed.contains("[leaf] hit")
            && changed.contains("[script:app] stored:"),
        "{changed}"
    );
    fs::write(root.join("use-link"), "").unwrap();
    let link = nested_test(&root, "unused", "42 two");
    let refusal = link
        .lines()
        .find(|l| l.contains("[script:app] not stored:"))
        .unwrap_or_else(|| panic!("{link}"));
    assert!(
        refusal.contains("link")
            && refusal.contains("OUT_DIR/scratch/tools/driver")
            && !refusal.contains(".jato-"),
        "{refusal}"
    );
}

#[cfg(target_env = "gnu")]
#[test]
fn temporary_nested_cargo_keeps_only_the_published_output_and_all_outside_inputs() {
    let temp = nested_helper(true);
    let root = temp.path().join("project");
    let first = nested_test(&root, "one", "42 one");
    assert!(
        first.contains("[script:app] stored:") && first.contains("1 outputs"),
        "{first}"
    );
    let warm = nested_test(&root, "one", "42 one");
    assert!(
        warm.contains("[script:app] hit") && !warm.contains("[helper] hit"),
        "{warm}"
    );
    let changed = nested_test(&root, "two", "42 two");
    assert!(
        changed.contains("[script:app] miss: environment changed (HELPER_INPUT)")
            && changed.contains("[leaf] hit"),
        "{changed}"
    );
    let source = root.join("leaf/src/lib.rs");
    let date = source.metadata().unwrap().modified().unwrap();
    fs::write(&source, "pub fn number() -> u32 { 44 }").unwrap();
    File::open(&source).unwrap().set_modified(date).unwrap();
    let edited = nested_test(&root, "two", "44 two");
    assert!(
        edited.contains("[leaf] gave rustc the previous dev session")
            && !edited.contains("[script:app] hit"),
        "{edited}"
    );
    fs::write(root.join("side-effect"), "").unwrap();
    for _ in 0..2 {
        let trace = nested_test(&root, "two", "44 two");
        assert!(
            trace.contains("[script:app] not stored:") && trace.contains(".global-cache"),
            "{trace}"
        );
        assert_eq!(
            fs::read_to_string(root.join(".global-cache")).unwrap(),
            "written by the script"
        );
        fs::remove_file(root.join(".global-cache")).unwrap();
    }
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
            .args(["dev", "build", "-q"])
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

fn private_root(root: &Path) -> PathBuf {
    target(root).parent().unwrap().parent().unwrap().into()
}

fn slots(root: &Path) -> std::collections::BTreeSet<PathBuf> {
    let dir = private_root(root).join("incremental");
    if !dir.exists() {
        return Default::default();
    }
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect()
}

#[test]
fn dev_keeps_unselected_packages_and_rustc_reuses_unchanged_objects() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='1.0.0'\nedition='2021'\n[workspace]\nmembers=['other']\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("other/src")).unwrap();
    fs::write(
        root.join("other/Cargo.toml"),
        "[package]\nname='other'\nversion='1.0.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("other/src/lib.rs"), "pub fn value() -> u32 { 7 }").unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod edit; pub mod kept;").unwrap();
    fs::write(
        root.join("src/kept.rs"),
        "pub fn kept() -> String { String::from(\"fixed\") }",
    )
    .unwrap();
    let edit = |n| {
        fs::write(
            root.join("src/edit.rs"),
            format!("pub fn edited() -> u32 {{ {n} }}"),
        )
        .unwrap()
    };
    edit(41);
    commit_project(&root);

    let nightly = std::env::var_os("JATO_TEST_NIGHTLY").map(PathBuf::from);
    let slow = temp.path().join("rustc");
    if let Some(rustc) = &nightly {
        // Separate the cloned work products from the ones rustc writes.
        // No assertion depends on how quickly the compiler runs.
        fs::write(
            &slow,
            format!("#!/bin/sh\nsleep 0.25\nexec '{}' \"$@\"\n", rustc.display()),
        )
        .unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let compile = |args: &[&str], call: &str| {
        let mut cmd = jato(&root);
        cmd.arg("dev")
            .args(args)
            .arg("--locked")
            .env("CODEX_TOOL_CALL_ID", call)
            .env("JATO_LOG", "debug");
        if let Some(rustc) = &nightly {
            cmd.env("RUSTC", &slow)
                .env("CARGO", rustc.with_file_name("cargo"))
                .env_remove("RUSTUP_TOOLCHAIN")
                .env("RUSTFLAGS", "-Zincremental-info -Zincremental-verify-ich");
        }
        String::from_utf8(success(&mut cmd).stderr).unwrap()
    };
    let lib = ["build", "-p", "app"];
    let tests = [
        "test",
        "-p",
        "app",
        "--lib",
        "--no-run",
        "--message-format=json",
    ];
    let first = compile(&lib, "one");
    assert!(first.contains("[app] kept dev session"), "{first}");
    let old = slots(&root);
    assert_eq!(old.len(), 1);
    // The same crate has separate state for its test harness. JSON output
    // also takes Cargo out of the shared checkout view.
    let test = compile(&tests, "two");
    assert!(test.contains("[app] kept dev session"), "{test}");
    assert!(
        !test.contains("gave rustc the previous dev session"),
        "{test}"
    );
    let both = slots(&root);
    assert!(old.is_subset(&both));
    assert_eq!(both.len(), 2);
    compile(&["build", "-p", "other"], "three");
    let all = slots(&root);
    assert!(both.is_subset(&all));
    assert_eq!(all.len(), 3);
    let original_time = root
        .join("src/edit.rs")
        .metadata()
        .unwrap()
        .modified()
        .unwrap();
    edit(42);
    File::open(root.join("src/edit.rs"))
        .unwrap()
        .set_modified(original_time)
        .unwrap();
    let changed = compile(&lib, "four");
    assert!(
        changed.contains("[app] gave rustc the previous dev session"),
        "{changed}"
    );
    assert!(
        !changed.contains("[app] hit") && !changed.contains("ignoring cache"),
        "{changed}"
    );
    let new = slots(&root);
    assert_eq!(new.len(), 3);
    assert!(old.is_disjoint(&new));
    assert_eq!(all.intersection(&new).count(), 2);
    let fresh = new.difference(&all).next().unwrap();
    if nightly.is_some() {
        assert!(changed.contains("[incremental]"), "{changed}");
        let mut objects: Vec<_> = ignore::WalkBuilder::new(fresh)
            .standard_filters(false)
            .build()
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|e| e == "o"))
            .map(|entry| entry.metadata().unwrap().modified().unwrap())
            .collect();
        objects.sort_unstable();
        assert!(
            objects
                .windows(2)
                .any(|w| w[1].duration_since(w[0]).unwrap() > Duration::from_millis(150)),
            "expected both a reused and a newly compiled object: {objects:?}"
        );
    }
    let test = compile(&tests, "five");
    assert!(
        test.contains("[app] gave rustc the previous dev session"),
        "{test}"
    );
    assert!(!test.contains("ignoring cache"), "{test}");
    let updated = slots(&root);
    assert_eq!(updated.len(), 3);
    assert!(both.is_disjoint(&updated));
    assert_eq!(new.intersection(&updated).count(), 2);
    // A different Cargo selection still asks for the same compilation.
    let repeat = compile(&["build", "-p", "app", "--lib"], "six");
    assert!(repeat.contains("[app] hit"), "{repeat}");
    assert_eq!(updated, slots(&root));
    let index: serde_json::Value = serde_json::from_slice(
        &fs::read(private_root(&root).join("current/sessions.json")).unwrap(),
    )
    .unwrap();
    for slot in index.as_object().unwrap().values() {
        let hit = slot["id"] == fresh.file_name().unwrap().to_str().unwrap();
        assert_eq!(slot["used"].as_u64().unwrap() > 0, hit, "{slot}");
    }
}

#[test]
fn dev_session_cleanup_runs_on_hits_and_rejects_damaged_state() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    let src = root.join("src/main.rs");
    fs::write(&src, "fn main() {}").unwrap();
    commit_project(&root);
    let run = |limit: &str| {
        let out = success(
            jato(&root)
                .env("JATO_LOG", "debug")
                .env("JATO_TARGET_INCREMENTAL_MAX_BYTES", limit)
                .args(["dev", "build", "--locked"]),
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let first = run("1GiB");
    let old = slots(&root);
    assert_eq!(old.len(), 1, "{first}");
    let graph = ignore::WalkBuilder::new(old.first().unwrap())
        .standard_filters(false)
        .build()
        .flatten()
        .find(|p| p.file_name() == "dep-graph.bin")
        .unwrap();
    fs::write(graph.path(), b"changed").unwrap();
    fs::write(src, "fn main() {print!(\"new\")}").unwrap();
    let log = run("1GiB");
    assert!(log.contains("session changed"), "{log}");
    assert_eq!(
        success(&mut Command::new(dev(&root).join("app"))).stdout,
        b"new"
    );
    let current = slots(&root);
    assert_eq!(current.len(), 1);
    assert!(old.is_disjoint(&current));
    let orphan = private_root(&root).join("incremental/s-1234567890abcdef");
    fs::create_dir(&orphan).unwrap();
    let repeat = run("1GiB");
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
    assert_eq!(slots(&root), current);
    assert!(!orphan.exists());
    // Simulate an idle checkout without a wall-clock wait. Even a whole
    // hit must discard the expired session with no capacity pressure.
    let index = private_root(&root).join("current/sessions.json");
    let mut entries: serde_json::Value =
        serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    for entry in entries.as_object_mut().unwrap().values_mut() {
        entry["saved"] = 0.into();
    }
    fs::write(&index, serde_json::to_vec(&entries).unwrap()).unwrap();
    let repeat = run("1GiB");
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
    assert!(slots(&root).is_empty());
    fs::write(root.join("src/main.rs"), "fn main() {print!(\"last\")}").unwrap();
    run("1GiB");
    assert_eq!(slots(&root).len(), 1);
    let trimmed = run("1");
    assert!(trimmed.contains("[cargo] hit"), "{trimmed}");
    assert!(slots(&root).is_empty());
    let raised = run("8589934592");
    assert!(raised.contains("[cargo] hit"), "{raised}");
    assert!(slots(&root).is_empty());
    assert!(!private_root(&root).join("retired").exists());
    assert!(!private_root(&root).join("previous").exists());
}

#[test]
fn test_compiler_state_survives_red_edits_without_replacing_a_good_generation() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("build.rs"),
        r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); }"#,
    )
    .unwrap();
    let src = root.join("src/lib.rs");
    let write = |n: i32| {
        fs::write(
            &src,
            format!("pub fn n() -> i32 {{ {n} }}\n#[test] fn check() {{ assert!(n() > 0); }}"),
        )
        .unwrap();
    };
    write(0);
    commit_project(&root);
    let current = private_root(&root).join("current");
    let committed = || fs::read(current.join("sessions.json")).unwrap();
    let extra = current.join("test-compilers.json");
    let run = |limit: &str, code: i32| {
        let out = jato(&root)
            .env("JATO_LOG", "debug")
            .env("JATO_TARGET_INCREMENTAL_MAX_BYTES", limit)
            .env("JATO_INCREMENTAL_MAX_AGE", "3600")
            .args(["dev", "test", "--locked", "--lib"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    success(jato(&root).args(["dev", "build", "--locked", "--lib"]));
    let lib = slots(&root);
    let index = committed();
    let entries: serde_json::Value = serde_json::from_slice(&index).unwrap();
    let bytes: u64 = entries
        .as_object()
        .unwrap()
        .values()
        .map(|s| s["bytes"].as_u64().unwrap())
        .sum();
    assert!(bytes > 0);
    let tight = run(&bytes.to_string(), 101);
    assert!(
        tight.contains("[app] discarded test compiler session")
            && tight.contains("checkout byte limit"),
        "{tight}"
    );
    assert!(tight.contains("[script:app] hit"), "{tight}");
    assert_eq!(slots(&root), lib);
    assert_eq!(committed(), index);
    assert!(!extra.exists());

    // An exact compiler hit still runs the failing test and cannot create state.
    let repeat = run("8GiB", 101);
    assert!(repeat.contains("[app] hit"), "{repeat}");
    assert_eq!(slots(&root), lib);
    write(-1);
    let first = run("8GiB", 101);
    assert!(
        first.contains("[app] retained completed test compiler session"),
        "{first}"
    );
    let red = slots(&root);
    assert!(red.is_superset(&lib));
    assert_eq!(red.len(), lib.len() + 1);
    assert!(extra.is_file());
    assert_eq!(committed(), index);

    // Publishing an unrelated generation carries the fallback forward.
    success(jato(&root).args(["dev", "build", "--locked", "--lib"]));
    assert!(extra.is_file());
    let index = committed();
    let previous = slots(&root);
    assert_eq!(previous.len(), red.len());
    write(-2);
    let second = run("8589934592", 101);
    assert!(
        second.contains(
            "[app] gave rustc the previous dev session (test compiler from a failed command)"
        ),
        "{second}"
    );
    assert_eq!(committed(), index);
    assert_eq!(slots(&root).intersection(&previous).count(), lib.len());
    assert_eq!(slots(&root).len(), red.len());
    write(1);
    let fixed = run("8GiB", 0);
    assert!(
        fixed.contains("[app] gave rustc the previous dev session"),
        "{fixed}"
    );
    assert!(!extra.exists());
    let good = slots(&root);
    let index = committed();
    assert_eq!(good.len(), red.len());
    write(-3);
    let failed = run("8GiB", 101);
    assert!(
        failed.contains("keeping the last committed test session"),
        "{failed}"
    );
    assert_eq!(committed(), index);
    assert_eq!(slots(&root), good);
    assert!(!extra.exists());

    // A smaller limit during rollback still retires the old sessions.
    // Raising it cannot revive their index entries and block new work.
    let trimmed = run("1", 101);
    assert!(trimmed.contains("[app] hit"), "{trimmed}");
    assert!(slots(&root).is_empty());
    write(-4);
    let fresh = run("8GiB", 101);
    assert!(
        fresh.contains("[app] retained completed test compiler session"),
        "{fresh}"
    );
    assert!(!fresh.contains("starting without dev state"), "{fresh}");
    assert_eq!(slots(&root).len(), 1);
}

#[test]
fn test_compiler_state_is_not_published_on_interruption_or_a_rustc_failure() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    let src = root.join("src/main.rs");
    fs::write(
        &src,
        r#"#[test] fn pause() {
    std::fs::write("ready", "").unwrap();
    loop { std::thread::park(); }
}"#,
    )
    .unwrap();
    commit_project(&root);
    let run = || {
        let mut cmd = jato(&root);
        cmd.args(["dev", "test", "--locked", "--", "--nocapture"]);
        cmd
    };
    let mut child = run()
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&mut child, "the test harness", |_| {
        root.join("ready").exists()
    });
    let staged = slots(&root);
    kill_group(&mut child);
    assert_eq!(staged.len(), 1);
    fs::write(src, "compile_error!(\"bad edit\");").unwrap();
    let failed = run().env("JATO_LOG", "debug").output().unwrap();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    let log = String::from_utf8_lossy(&failed.stderr);
    assert!(
        log.contains("bad edit") && !log.contains("gave rustc the previous dev session"),
        "{log}"
    );
    assert!(slots(&root).is_empty());
    assert!(
        !private_root(&root)
            .join("current/test-compilers.json")
            .exists()
    );
}

#[test]
fn a_later_compilation_failure_discards_the_completed_test_compiler() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"pub fn num() -> u8 { 2 }
#[cfg(test)] compile_error!("broken unit test");"#,
    )
    .unwrap();
    fs::create_dir(root.join("tests")).unwrap();
    fs::write(
        root.join("tests/ok.rs"),
        "#[test] fn check() { assert_eq!(app::num(), 2); }",
    )
    .unwrap();
    commit_project(&root);
    let failed = jato(&root)
        .env("JATO_LOG", "debug")
        .args(["dev", "test", "--locked", "--tests", "-j1"])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    let log = String::from_utf8_lossy(&failed.stderr);
    // With one job, check the integration harness actually finished
    // before Cargo compiled the library a second time for its unit tests.
    assert!(
        log.split_once("[ok] kept dev session")
            .is_some_and(|(_, rest)| rest.contains("broken unit test")),
        "{log}"
    );
    assert!(slots(&root).is_empty(), "{log}");
    assert!(
        !private_root(&root)
            .join("current/test-compilers.json")
            .exists()
    );
}

#[test]
fn dev_respects_cargo_incremental_and_separates_compiler_options() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { print!("{}", cfg!(other)); }"#,
    )
    .unwrap();
    commit_project(&root);
    let compile = |flags: &str, enabled: &str, expected: &[u8]| {
        let out = success(
            jato(&root)
                .env("RUSTFLAGS", flags)
                .env("CARGO_INCREMENTAL", enabled)
                .env("JATO_LOG", "debug")
                .args(["dev", "build", "--locked"]),
        );
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(
            !log.contains("gave rustc the previous dev session"),
            "{log}"
        );
        assert_eq!(
            success(&mut Command::new(dev(&root).join("app"))).stdout,
            expected
        );
    };
    compile("", "0", b"false");
    assert!(slots(&root).is_empty());
    compile("", "1", b"false");
    assert_eq!(slots(&root).len(), 1);
    compile("--cfg other", "1", b"true");
}

#[test]
fn failed_and_interrupted_commands_leave_only_the_last_good_dev_session() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    let write = |n| {
        let main = r#"fn main() {
    print!("VERSION");
    match std::env::var("CODEX_TOOL_CALL_ID").as_deref() {
        Ok("fail") => std::process::exit(17),
        Ok("pause") => {
            std::fs::write("ready", "").unwrap();
            loop { std::thread::park(); }
        }
        _ => (),
    }
}"#;
        fs::write(root.join("src/main.rs"), main.replace("VERSION", n)).unwrap();
    };
    write("one");
    commit_project(&root);
    let run = |call: &str| {
        let mut cmd = jato(&root);
        cmd.env("CODEX_TOOL_CALL_ID", call)
            .env("JATO_LOG", "debug")
            .args(["dev", "run", "--locked", "-q"]);
        cmd
    };
    assert_eq!(success(&mut run("pass")).stdout, b"one");
    let good = slots(&root);
    assert_eq!(good.len(), 1);
    let failed = || {
        let out = run("fail").output().unwrap();
        assert_eq!(out.status.code(), Some(17), "{out:?}");
        assert_eq!(slots(&root), good);
        assert_eq!(
            success(Command::new(dev(&root).join("app")).env_remove("CODEX_TOOL_CALL_ID")).stdout,
            b"one"
        );
    };
    write("two");
    failed();
    write("three");
    let mut child = run("pause")
        .process_group(0)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait_for(&mut child, "the new program", |_| {
        root.join("ready").exists()
    });
    let staged = slots(&root);
    kill_group(&mut child);
    assert_eq!(staged.len(), 2);
    write("four");
    failed();
    write("five");
    let out = success(&mut run("pass"));
    assert_eq!(out.stdout, b"five");
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("[app] gave rustc the previous dev session"),
        "{log}"
    );
    assert_eq!(slots(&root).len(), 1);
    assert!(good.is_disjoint(&slots(&root)));
}

#[test]
fn dev_retires_superseded_snapshots_and_compilations_on_each_edit() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    let source = root.join("src/main.rs");
    fs::write(&source, "fn main() {}").unwrap();
    commit_project(&root);
    let build = |call: usize| {
        let out = success(
            jato(&root)
                .args(["dev", "build", "--locked"])
                .env("JATO_TEST_STATS", "1")
                .env("JATO_LOG", "debug")
                .env("CODEX_TOOL_CALL_ID", format!("call-{call}")),
        );
        let stats: serde_json::Value =
            serde_json::from_slice(&fs::read(temp.path().join("cache/test-stats.json")).unwrap())
                .unwrap();
        let log = String::from_utf8(out.stderr).unwrap();
        (stats["entries"].as_u64().unwrap(), log)
    };
    let (initial, log) = build(0);
    assert!(log.contains("[cargo] stored"), "{log}");
    for i in 1..=4 {
        fs::write(&source, format!("fn main() {{print!(\"{i}\")}}")).unwrap();
        let (entries, log) = build(i);
        assert!(log.contains("[cargo] stored"), "{log}");
        assert!(entries <= initial + 1, "{entries} versus {initial}: {log}");
        assert_eq!(slots(&root).len(), 1);
        assert_eq!(
            success(&mut Command::new(dev(&root).join("app"))).stdout,
            i.to_string().as_bytes()
        );
    }
    let (_, repeat) = build(4);
    assert!(repeat.contains("[cargo] hit"), "{repeat}");
    let (_, next) = build(5);
    assert!(next.contains("[cargo] hit"), "{next}");
}

#[cfg(target_env = "gnu")]
#[test]
fn dev_build_scripts_can_resolve_the_c_compiler_before_running_it() {
    if !Path::new("/usr/bin/cc").is_file() {
        return;
    }
    let temp = project();
    let root = temp.path().join("project");
    fs::write(root.join("answer.c"), "int answer(void) { return 42; }\n").unwrap();
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, path::PathBuf, process::Command};
fn main() {
    let path = env::var_os("PATH").unwrap();
    let cc = env::split_paths(&path).map(|dir| dir.join("cc"))
        .find(|p| p.is_file()).unwrap().canonicalize().unwrap();
    let obj = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("answer.o");
    assert!(Command::new(cc).args(["-c", "answer.c", "-o"]).arg(&obj).status().unwrap().success());
    println!("cargo:rustc-link-arg={}", obj.display());
}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"extern "C" { fn answer() -> i32; }
fn main() { print!("{}", unsafe { answer() }); }"#,
    )
    .unwrap();
    commit_project(&root);
    let out = success(
        jato(&root)
            .env("JATO_TOOLS", "1")
            .args(["dev", "run", "--locked", "-j1"]),
    );
    assert_eq!(out.stdout, b"42");
}

#[cfg(target_env = "gnu")]
#[test]
fn dev_rechecks_a_custom_c_driver_when_its_script_watches_an_inherited_setting() {
    use std::os::unix::fs::PermissionsExt;
    if !Path::new("/usr/bin/cc").is_file() {
        return;
    }
    let temp = project();
    let root = temp.path().join("project");
    let tools = root.join("tools");
    fs::create_dir(&tools).unwrap();
    let driver = tools.join("cc");
    fs::write(
        &driver,
        "#!/bin/sh\nexec /usr/bin/cc -DSIGN=\"$SIGN\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(driver, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("sign.c"), "int sign(void) { return SIGN; }\n").unwrap();
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-env-changed=SIGN");
    let obj = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("sign.o");
    assert!(Command::new("cc").args(["-c", "sign.c", "-o"]).arg(&obj).status().unwrap().success());
    println!("cargo:rustc-link-arg={}", obj.display());
}"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"extern "C" { fn sign() -> i32; }
fn main() { print!("{}", unsafe { sign() }); }"#,
    )
    .unwrap();
    commit_project(&root);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let search =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&path))).unwrap();
    for sign in ["2", "3", "2"] {
        let out = success(
            jato(&root)
                .env("PATH", &search)
                .env("SIGN", sign)
                .args(["dev", "run", "--locked", "-j1"]),
        );
        assert_eq!(out.stdout, sign.as_bytes());
    }
}

#[cfg(target_env = "gnu")]
#[test]
fn dev_reuses_script_outputs_and_native_tools_across_live_test_selections() {
    if !Command::new("nasm")
        .arg("-v")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['other']\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("other/src")).unwrap();
    fs::write(
        root.join("other/Cargo.toml"),
        "[package]\nname='other'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(root.join("other/src/lib.rs"), "#[test] fn other() {}").unwrap();
    fs::write(root.join("addend"), "0").unwrap();
    fs::write(root.join("value.inc"), "%define VALUE 39\n").unwrap();
    fs::write(root.join("value.asm"), "%include \"value.inc\"\ndb VALUE\n").unwrap();
    fs::write(root.join("extra.h"), "#define EXTRA 3\n").unwrap();
    fs::write(
        root.join("extra.c"),
        "#include \"extra.h\"\nint extra(void) {return EXTRA;}",
    )
    .unwrap();
    fs::write(root.join("build.rs"), r#"use std::{env, process::Command, path::PathBuf};
fn main() {
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let obj = dir.join("extra.o");
    assert!(Command::new("nasm").args(["-f","bin","value.asm","-o"]).arg(dir.join("num")).status().unwrap().success());
    assert!(Command::new("cc").args(["-c","extra.c","-o"]).arg(&obj).status().unwrap().success());
    assert!(Command::new("ar").arg("crs").arg(dir.join("libextra.a")).arg(&obj).status().unwrap().success());
    println!("cargo:rustc-link-search=native={}",dir.display());
    println!("cargo:rustc-link-lib=static=extra");
    println!("cargo:rustc-env=ADDEND={}", std::fs::read_to_string("addend").unwrap());
    println!("cargo:rustc-env=SCRIPT_VALUE={}", env::var("SCRIPT_INPUT").unwrap());
}"#).unwrap();
    fs::write(root.join("src/lib.rs"),r#"extern "C" { fn extra() -> i32; }
#[test] fn live() {
    assert_eq!(std::env::var("LD_PRELOAD").unwrap(), "::");
    assert!(std::env::var_os("JATO_STAND_INS").is_none());
    assert!(std::env::var_os("JATO_SCRIPT_DIRECT").is_none());
    let value = include_bytes!(concat!(env!("OUT_DIR"), "/num"))[0] as i32
        + env!("ADDEND").parse::<i32>().unwrap();
    println!("actual {} {} {}", unsafe { extra() } + value, env!("SCRIPT_VALUE"), std::env::var("CODEX_TOOL_CALL_ID").unwrap());
}"#).unwrap();
    commit_project(&root);
    let run = |both: bool, id: &str, script: &str, value: i32| {
        let mut cmd = jato(&root);
        cmd.env("JATO_LOG", "debug")
            .env("LD_PRELOAD", "::")
            .env("CODEX_TOOL_CALL_ID", id)
            .env("SCRIPT_INPUT", script)
            .env("JATO_KEY_ENV", "SCRIPT_INPUT")
            .args([
                "dev",
                "test",
                "-j",
                "3",
                "--locked",
                "--no-fail-fast",
                "-p",
                "app",
            ]);
        if both {
            cmd.args(["-p", "other"]);
        }
        let out = success(cmd.args(["--lib", "--", "--nocapture", "--test-threads=1", "live"]));
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            stdout.contains(&format!("actual {value} {script} {id}")),
            "{stdout}"
        );
        String::from_utf8(out.stderr).unwrap()
    };
    let first = run(true, "one", "first", 42);
    assert!(first.contains("reused 0 of 2 native commands"), "{first}");
    let repeat = run(false, "one", "first", 42);
    assert!(repeat.contains("[script:app] hit"), "{repeat}");
    let agent = run(false, "two", "first", 42);
    assert!(agent.contains("[script:app] hit"), "{agent}");
    // Only the script reads this file. Both native compilations still match.
    fs::write(root.join("addend"), "1").unwrap();
    let script = run(false, "two", "first", 43);
    assert!(script.contains("reused 2 of 2 native commands"), "{script}");
    let header = root.join("value.inc");
    let time = header.metadata().unwrap().modified().unwrap();
    fs::write(&header, "%define VALUE 40\n").unwrap();
    File::open(&header).unwrap().set_modified(time).unwrap();
    let asm = run(false, "two", "first", 44);
    assert!(asm.contains("reused 1 of 2 native commands"), "{asm}");
    fs::write(root.join("extra.h"), "#define EXTRA 4\n").unwrap();
    let c = run(false, "two", "first", 45);
    assert!(c.contains("reused 1 of 2 native commands"), "{c}");
    let env = run(false, "two", "second", 45);
    assert!(!env.contains("[script:app] hit"), "{env}");
}

#[cfg(all(target_arch = "x86_64", target_env = "gnu"))]
#[test]
fn dev_reuses_native_objects_across_rust_linker_flag_changes() {
    use object::{Object, ObjectSection};
    if !Path::new("/usr/bin/gcc").is_file()
        || !["/usr/bin/nasm", "/home/linuxbrew/.linuxbrew/bin/nasm"]
            .iter()
            .any(|path| Path::new(path).is_file())
    {
        return;
    }
    let temp = project();
    let root = temp.path().join("project");
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(root.join("pod.h"), "#define VALUE 41\n").unwrap();
    fs::write(
        root.join("pod.c"),
        "#include \"pod.h\"\nconst unsigned char pod = VALUE;\n",
    )
    .unwrap();
    fs::write(root.join("config.in"), "%define VALUE 41\n").unwrap();
    fs::write(
        root.join("bits.asm"),
        "%include \"config.asm\"\nsection .rodata\ndb VALUE\n",
    )
    .unwrap();
    fs::write(
        root.join("flags.asm"),
        "%defstr S %!CARGO_ENCODED_RUSTFLAGS\nsection .rodata\ndb S,0\n",
    )
    .unwrap();
    fs::write(
        root.join("location.asm"),
        "%defstr S %!OUT_DIR\nsection .rodata\ndb S,0\n",
    )
    .unwrap();
    fs::write(
        root.join("build.rs"),
        r#"use std::{env, fs, process::Command};
fn main() {
    let out = env::var("OUT_DIR").unwrap();
    fs::copy("config.in", format!("{out}/config.asm")).unwrap();
    assert!(Command::new("gcc").args(["-O0", "-fPIC", "-o", &format!("{out}/pod.o"),
        "-c", "pod.c"]).status().unwrap().success());
    for name in ["bits", "flags", "location"] {
        assert!(Command::new("nasm").args(["-felf64", "-g", "-Fdwarf", &format!("-I{out}/"),
            "-I./", &format!("{name}.asm"), "-o", &format!("{out}/{name}.o")])
            .status().unwrap().success());
    }
}"#,
    )
    .unwrap();
    fs::create_dir(root.join(".cargo")).unwrap();
    let configure = |threads| {
        let flag = format!("-Clink-arg=-Wl,--threads={threads}");
        fs::write(
            root.join(".cargo/config.toml"),
            format!("[build]\nrustflags=['{flag}']\n"),
        )
        .unwrap();
        flag
    };
    let first = configure(2);
    commit_project(&root);
    let check = |flag: &str, value: u8| {
        // With an explicit target the host linker building the script
        // needn't understand lld's --threads.
        let mut command = jato(&root);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![
            PathBuf::from("/usr/bin"),
            PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
        ];
        paths.extend(std::env::split_paths(&path));
        command.env("PATH", std::env::join_paths(paths).unwrap());
        let output = success(command.env("JATO_LOG", "debug").args([
            "dev",
            "check",
            "--locked",
            "--target",
            env!("JATO_BUILD_TARGET"),
            "--message-format=json",
        ]));
        let log = String::from_utf8(output.stderr).unwrap();
        let dir = output
            .stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
            .find_map(|v| v["out_dir"].as_str().map(PathBuf::from))
            .unwrap();
        for (name, expected) in [
            ("pod.o", vec![value]),
            ("bits.o", vec![value]),
            ("flags.o", format!("{flag}\0").into_bytes()),
            ("location.o", format!("{}\0", dir.display()).into_bytes()),
        ] {
            let bytes = fs::read(dir.join(name)).unwrap();
            let object = object::File::parse(bytes.as_slice()).unwrap();
            let data = object.section_by_name(".rodata").unwrap().data().unwrap();
            assert_eq!(data, expected, "{name}: {log}");
        }
        (dir, log)
    };
    let (before, _) = check(&first, 41);
    let next = configure(3);
    let (after, flags) = check(&next, 41);
    assert_ne!(before, after);
    assert!(flags.contains("[gcc pod.o] hit"), "{flags}");
    assert!(flags.contains("[nasm bits.asm] hit"), "{flags}");
    assert!(!flags.contains("[nasm flags.asm] hit"), "{flags}");
    assert!(!flags.contains("[nasm location.asm] hit"), "{flags}");

    for (name, text) in [
        ("pod.h", "#define VALUE 42\n"),
        ("config.in", "%define VALUE 42\n"),
    ] {
        let path = root.join(name);
        let time = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, text).unwrap();
        File::open(path).unwrap().set_modified(time).unwrap();
    }
    let (_, edited) = check(&next, 42);
    assert!(!edited.contains("[gcc pod.o] hit"), "{edited}");
    assert!(!edited.contains("[nasm bits.asm] hit"), "{edited}");
}

#[cfg(target_env = "gnu")]
#[test]
fn a_custom_build_script_observes_an_arbitrary_generator_without_tool_wrappers() {
    use std::os::unix::fs::PermissionsExt;
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\nbuild='support/generate.rs'\n",
    )
    .unwrap();
    fs::create_dir(root.join("support")).unwrap();
    fs::write(
        root.join("support/generate.rs"),
        r#"use std::{env, path::PathBuf, process::Command};
fn main() {
    let program = env::current_dir().unwrap().join("support/pick");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    assert!(Command::new(program).arg(out.join("message")).status().unwrap().success());
}"#,
    )
    .unwrap();
    // The caller names the generator's variable. Only the generator knows its file.
    let generator = root.join("support/pick");
    let write = |version| {
        fs::write(
            &generator,
            format!(
                "#!/bin/sh\nset -eu\nread -r word < ingredients\nprintf '%s %s {version}' \"$word\" \"$CODEX_TOOL_CALL_ID\" > \"$1\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&generator, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write(1);
    let input = root.join("ingredients");
    fs::write(&input, "apple\n").unwrap();
    commit_project(&root);
    let run = |id: &str, quiet: bool, expected: &str, event: &str| {
        let mut cmd = jato(&root);
        cmd.env("JATO_TOOLS", "0")
            .env("CODEX_TOOL_CALL_ID", id)
            .env("JATO_KEY_ENV", "CODEX_TOOL_CALL_ID")
            .env("JATO_LOG", "debug")
            .args(["dev", "build", "--locked"]);
        if quiet {
            cmd.arg("-q");
        }
        let log = String::from_utf8(success(&mut cmd).stderr).unwrap();
        check(&dev(&root), expected);
        assert!(log.contains(event), "{log}");
    };
    run("one", false, "apple one 1", "[script:app] stored");
    run("one", true, "apple one 1", "[script:app] hit");
    run("one", true, "apple one 1", "[cargo] hit");
    let stamp = input.metadata().unwrap().modified().unwrap();
    fs::write(&input, "peach\n").unwrap();
    File::open(&input).unwrap().set_modified(stamp).unwrap();
    run("one", true, "peach one 1", "[script:app] stored");
    run("two", true, "peach two 1", "[script:app] stored");
    write(2);
    run("two", true, "peach two 2", "[script:app] stored");
}

#[cfg(target_env = "gnu")]
#[test]
fn dev_scripts_recheck_inputs_decline_side_effects_and_respect_opt_out() {
    let temp = project();
    let root = temp.path().join("project");
    fs::write(
        root.join("build.rs"),
        r#"use std::{fs,env,path::PathBuf};
fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let msg = fs::read_to_string("input").unwrap();
    fs::write(out.join("message"),&msg).unwrap();
    if msg == "fail" { panic!("script failed") }
    if msg == "writes" { fs::write("effect", "done").unwrap(); }
}"#,
    )
    .unwrap();
    let input = root.join("input");
    fs::write(&input, "start").unwrap();
    commit_project(&root);
    let build = |scripts: &str, quiet: bool| {
        let mut cmd = jato(&root);
        cmd.env("JATO_CACHE_SCRIPTS", scripts)
            .env("JATO_LOG", "debug")
            .args(["dev", "build", "--locked"]);
        if quiet {
            cmd.arg("-q");
        }
        cmd
    };
    let run = |scripts: &str, quiet: bool| {
        let out = success(&mut build(scripts, quiet));
        let message = success(&mut Command::new(dev(&root).join("app"))).stdout;
        assert_eq!(message, fs::read(&input).unwrap());
        String::from_utf8(out.stderr).unwrap()
    };
    let first = run("1", false);
    assert!(first.contains("[script:app] stored"), "{first}");
    let repeat = run("1", true);
    assert!(repeat.contains("[script:app] hit"), "{repeat}");
    fs::write(&input, "fail").unwrap();
    let fail = build("1", false).output().unwrap();
    assert!(
        !fail.status.success() && String::from_utf8_lossy(&fail.stderr).contains("script failed"),
        "{fail:?}"
    );
    fs::write(&input, "writes").unwrap();
    for _ in 0..2 {
        let log = run("1", false);
        assert!(log.contains("[script:app] not stored"), "{log}");
        fs::remove_file(root.join("effect")).unwrap();
    }
    fs::write(&input, "normal").unwrap();
    assert!(!run("0", false).contains("[script:app]"));
}

type Executables = std::collections::BTreeMap<String, PathBuf>;

// Another command has published a different target. Exporting from the
// earlier record must leave that generation and its contents in place.
fn direct_export(
    root: &Path,
    original: &Executables,
    repeat: impl FnOnce() -> (String, Executables),
) -> Executables {
    use std::os::unix::fs::MetadataExt;
    let current = target(root);
    let held = File::open(&current).unwrap();
    let marker = current.join("unrelated");
    fs::write(&marker, "keep me").unwrap();
    let (log, fresh) = repeat();
    assert!(
        log.lines()
            .any(|line| line.contains("jato [cargo] hit:") && line.contains("direct export")),
        "{log}"
    );
    let before = held.metadata().unwrap();
    let after = fs::metadata(current).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert_eq!(fs::read(marker).unwrap(), b"keep me");
    let digest = |path: &Path| {
        blake3::Hasher::new()
            .update_reader(File::open(path).unwrap())
            .unwrap()
            .finalize()
    };
    assert_eq!(fresh.len(), original.len());
    for (name, path) in original {
        assert_ne!(&fresh[name], path);
        assert_eq!(digest(&fresh[name]), digest(path), "{name}");
    }
    fresh
}

#[test]
fn executable_exports_keep_the_shared_compiler_requests_and_survive_later_builds() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::remove_file(root.join("src/main.rs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['shared','desk','helper']\nresolver='2'\n",
    )
    .unwrap();
    for package in ["shared", "desk", "helper"] {
        let dir = root.join(package);
        fs::create_dir_all(dir.join("src")).unwrap();
        let mut manifest =
            format!("[package]\nname='{package}'\nversion='0.1.0'\nedition='2021'\n");
        if package == "shared" {
            fs::write(dir.join("src/lib.rs"), "pub fn answer()->u32 {42}").unwrap();
        } else {
            manifest.push_str("[dependencies]\nshared={path='../shared'}\n");
            fs::write(
                dir.join("src/lib.rs"),
                "#[test] fn check(){ assert_eq!(shared::answer(),42); }",
            )
            .unwrap();
            fs::write(
                dir.join("src/main.rs"),
                format!("fn main() {{print!(\"{package} {{}}\",shared::answer())}}"),
            )
            .unwrap();
        }
        fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    }
    commit_project(&root);
    let parent = temp.path().join("kept programs");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join("unrelated"), "mine").unwrap();
    let mut initial = jato(&root);
    let first = success(
        initial
            .env("CODEX_TOOL_CALL_ID", "one")
            .env("JATO_LOG", "debug")
            .args([
                "dev",
                "test",
                "-j",
                "3",
                "--locked",
                "-p",
                "desk",
                "-p",
                "helper",
                "--lib",
                "--",
                "--nocapture",
            ]),
    );
    let shared = String::from_utf8_lossy(&first.stderr).contains(".jato-view-");
    let command = |both| {
        let mut cmd = jato(&root);
        cmd.env("CODEX_TOOL_CALL_ID", "two")
            .env("JATO_LOG", "debug")
            .args([
                "dev",
                "build",
                "-j",
                "3",
                "--locked",
                "--export-executables",
            ])
            .arg(&parent)
            .args(["-p", "desk"]);
        if both {
            cmd.args(["-p", "helper"]);
        }
        cmd
    };
    let export = |cmd: &mut Command, expected: usize| {
        let out = success(cmd);
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            !stdout.contains(".jato-view-") && !stdout.contains(".jato-managed-"),
            "{stdout}"
        );
        let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        let directory = Path::new(report["directory"].as_str().unwrap());
        assert_eq!(directory.parent(), Some(parent.as_path()));
        let mut programs = Executables::new();
        for item in report["executables"].as_array().unwrap() {
            let path = PathBuf::from(item["path"].as_str().unwrap());
            assert!(path.is_absolute() && path.starts_with(directory));
            programs.insert(item["name"].as_str().unwrap().to_owned(), path);
        }
        assert_eq!(programs.len(), expected);
        (String::from_utf8(out.stderr).unwrap(), programs)
    };
    let (log, original) = export(&mut command(true), 2);
    assert!(
        log.contains("[rustc] hit") && log.contains("[shared] hit"),
        "{log}"
    );
    if shared {
        assert!(log.contains(".jato-view-"), "{log}");
    }
    let run = |p: &Path| success(&mut Command::new(p)).stdout;
    assert_eq!(run(&original["desk"]), b"desk 42");
    assert_eq!(run(&original["helper"]), b"helper 42");
    let (_, narrow) = export(&mut command(false), 1);
    assert_eq!(run(&narrow["desk"]), b"desk 42");
    assert!(!dev(&root).join("helper").exists());
    let cached = direct_export(&root, &original, || export(&mut command(true), 2));
    assert!(!dev(&root).join("helper").exists());
    assert_eq!(run(&cached["desk"]), b"desk 42");

    // The previous target can supply extents even for packed objects.
    // A same-size edit with its mtime restored must fall back to the
    // recorded executable, leaving the damaged target alone.
    let previous = dev(&root).join("desk");
    let (log, latest) = export(&mut command(false), 1);
    assert!(
        log.contains("direct export") && log.contains("1 cloned from the previous target"),
        "{log}"
    );
    assert_eq!(run(&latest["desk"]), b"desk 42");
    let file = File::options().write(true).open(&previous).unwrap();
    let date = file.metadata().unwrap().modified().unwrap();
    file.write_all_at(b"oops", 0).unwrap();
    file.set_modified(date).unwrap();
    drop(file);
    let (log, recovered) = export(&mut command(false), 1);
    assert!(
        log.contains("direct export") && log.contains("0 cloned from the previous target"),
        "{log}"
    );
    assert_eq!(run(&recovered["desk"]), b"desk 42");
    assert_eq!(run(&latest["desk"]), b"desk 42");
    let mut first = [0; 4];
    File::open(&previous)
        .unwrap()
        .read_exact_at(&mut first, 0)
        .unwrap();
    assert_eq!(&first, b"oops");

    // The narrow request now has a record too. Change only the source
    // bytes, keeping the length and modification time of the original.
    let source = root.join("desk/src/main.rs");
    let time = fs::metadata(&source).unwrap().modified().unwrap();
    let edited = fs::read_to_string(&source).unwrap().replace("desk", "next");
    fs::write(&source, edited).unwrap();
    File::open(&source).unwrap().set_modified(time).unwrap();
    let (log, changed) = export(&mut command(false), 1);
    assert!(!log.contains("[cargo] hit"), "{log}");
    assert_eq!(run(&changed["desk"]), b"next 42");
    assert_eq!(run(&original["desk"]), b"desk 42");
    assert_eq!(run(&original["helper"]), b"helper 42");
    assert_eq!(fs::read(parent.join("unrelated")).unwrap(), b"mine");
    let before = fs::read_dir(&parent).unwrap().count();
    fs::write(
        root.join("desk/src/main.rs"),
        "compile_error!(\"bad edit\");",
    )
    .unwrap();
    let fail = command(false).output().unwrap();
    assert!(!fail.status.success() && fail.stdout.is_empty(), "{fail:?}");
    assert!(String::from_utf8_lossy(&fail.stderr).contains("bad edit"));
    assert_eq!(fs::read_dir(&parent).unwrap().count(), before);
    assert_eq!(run(&changed["desk"]), b"next 42");
}

#[test]
fn exports_keep_normal_cargo_json_separate_and_handle_compiler_only_builds() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {print!(\"ready\")}").unwrap();
    commit_project(&root);
    let output =
        success(jato(&root).args(["dev", "build", "--message-format=json-render-diagnostics"]));
    let messages: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let bin = messages
        .iter()
        .find_map(|m| m["executable"].as_str())
        .unwrap();
    assert_eq!(success(&mut Command::new(bin)).stdout, b"ready");
    for key in ["compiler", "live"] {
        let mut cmd = jato(&root);
        cmd.args(["dev", "build", "--export-executables=../programs"]);
        if key == "compiler" {
            cmd.env("JATO_WHOLE_BUILDS", "0");
        } else {
            cmd.env("JATO_DISABLE", "1");
        }
        let out = success(&mut cmd);
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let bin = Path::new(report["executables"][0]["path"].as_str().unwrap());
        assert!(bin.starts_with(temp.path().join("programs")));
        assert_eq!(success(&mut Command::new(bin)).stdout, b"ready");
    }
    for options in [
        &["--export-executables"][..],
        &["--export-executables="],
        &["--export-executables", "bin", "--message-format=json"],
        &["--export-executables=foo", "--export-executables=bar"],
    ] {
        let out = jato(&root)
            .args(["dev", "build"])
            .args(options)
            .output()
            .unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    }
}

#[test]
fn no_run_exports_only_cargos_test_executables_with_their_target_kinds() {
    let temp = project();
    let root = temp.path().join("project");
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(root.join("src/lib.rs"), "#[test] fn library() {}").unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"fn main() { panic!("ordinary executable"); } #[test] fn binary() {}"#,
    )
    .unwrap();
    fs::create_dir(root.join("tests")).unwrap();
    fs::write(root.join("tests/app.rs"), "#[test] fn integration() {}").unwrap();
    commit_project(&root);

    let test = || {
        let mut cmd = jato(&root);
        cmd.env("JATO_LOG", "debug").args([
            "dev",
            "test",
            "--locked",
            "--offline",
            "-j",
            "1",
            "-p",
            "app",
        ]);
        cmd
    };
    success(test().args(["--", "--nocapture"]));
    let base = temp.path().join("kept tests");
    let export = |selection: &[&str]| {
        let out = success(
            test()
                .args(selection)
                .args(["--no-run", "--export-executables"])
                .arg(&base),
        );
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            !text.contains(".jato-view-") && !text.contains(".jato-managed-"),
            "{text}"
        );
        let result: serde_json::Value = serde_json::from_str(&text).unwrap();
        let dir = Path::new(result["directory"].as_str().unwrap());
        assert_eq!(dir.parent(), Some(base.as_path()));
        let mut suites = Executables::new();
        for row in result["executables"].as_array().unwrap() {
            assert_eq!(row["name"], "app");
            assert_eq!(row["manifest_path"], "Cargo.toml");
            let path = PathBuf::from(row["path"].as_str().unwrap());
            assert!(path.is_absolute() && path.starts_with(dir));
            let kind = row["kind"].as_str().unwrap().to_owned();
            assert!(suites.insert(kind, path).is_none(), "{text}");
        }
        (String::from_utf8(out.stderr).unwrap(), suites)
    };
    let (initial, original) = export(&[]);
    assert!(
        initial.contains("[rustc] hit") && initial.contains("[app] hit"),
        "{initial}"
    );
    assert!(
        !initial
            .lines()
            .any(|s| s.contains("] miss:") && !s.contains("[cargo]")),
        "{initial}"
    );
    success(jato(&root).args(["dev", "check", "--locked", "--lib"]));
    let restored = direct_export(&root, &original, || export(&[]));
    // A changed test that fails if run is legal in a compile-only export.
    fs::write(
        root.join("tests/app.rs"),
        "#[test] fn changed() { panic!(); }",
    )
    .unwrap();
    let (_, updated) = export(&["--test", "app"]);
    assert_eq!(updated.len(), 1);
    let list = |path: &Path| {
        String::from_utf8(success(Command::new(path).current_dir(temp.path()).arg("--list")).stdout)
            .unwrap()
    };
    assert!(list(&updated["test"]).contains("changed: test"));
    // No public JSON stream was consumed or modified on the ordinary path.
    let json = success(test().args([
        "--lib",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]));
    let messages: Vec<serde_json::Value> = String::from_utf8(json.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(messages.last().unwrap()["reason"], "build-finished");
    assert!(messages.iter().any(|a| {
        a["profile"]["test"] == true
            && a["executable"]
                .as_str()
                .is_some_and(|p| Path::new(p).is_file())
    }));
    for suites in [original, restored] {
        assert_eq!(suites.len(), 3);
        for (kind, name) in [
            ("lib", "library"),
            ("bin", "binary"),
            ("test", "integration"),
        ] {
            assert!(list(&suites[kind]).contains(&format!("{name}: test")));
        }
    }
    let before = fs::read_dir(&base).unwrap().count();
    fs::write(root.join("tests/app.rs"), "compile_error!(\"bad suite\");").unwrap();
    let failure = test()
        .args(["--no-run", "--test", "app", "--export-executables"])
        .arg(&base)
        .output()
        .unwrap();
    assert!(
        !failure.status.success() && failure.stdout.is_empty(),
        "{failure:?}"
    );
    assert!(String::from_utf8_lossy(&failure.stderr).contains("bad suite"));
    assert_eq!(fs::read_dir(&base).unwrap().count(), before);
}

#[test]
fn export_tests_resolves_workspace_from_relative_member_manifest() {
    let temp = project();
    let root = temp.path().join("project");
    let member = root.join("member");
    fs::create_dir_all(member.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['member']\nresolver='2'\n",
    )
    .unwrap();
    fs::remove_file(root.join("build.rs")).unwrap();
    fs::write(
        member.join("Cargo.toml"),
        "[package]\nname='member'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(member.join("src/lib.rs"), "#[test] fn member_test() {}\n").unwrap();
    let output = temp.path().join("exports");
    symlink(&root, temp.path().join("alias")).unwrap();
    for manifest in ["project/member/Cargo.toml", "alias/member/Cargo.toml"] {
        let out = success(
            jato(&root)
                .current_dir(temp.path())
                .args([
                    "dev",
                    "test",
                    "-j1",
                    "--manifest-path",
                    manifest,
                    "--no-run",
                    "--export-executables",
                ])
                .arg(&output),
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let items = report["executables"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["manifest_path"], "member/Cargo.toml");
    }
}

#[test]
fn exported_suites_in_a_staged_package_use_its_own_manifest() {
    let temp = project();
    let root = temp.path().join("project");
    let package = root.join("target/package/member");
    fs::create_dir_all(package.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=['target/package/member']\nresolver='2'\n",
    )
    .unwrap();
    fs::write(package.join("src/lib.rs"), "#[test] fn staged() {}\n").unwrap();
    for (setting, expected) in [
        ("", "Cargo.toml"),
        ("workspace='../../..'", "target/package/member/Cargo.toml"),
    ] {
        fs::write(
            package.join("Cargo.toml"),
            format!("[package]\nname='member'\nversion='0.1.0'\nedition='2021'\n{setting}\n"),
        )
        .unwrap();
        let out = success(
            jato(&root)
                .current_dir(&package)
                .args(["dev", "test", "-j1", "--no-run", "--export-executables"])
                .arg(temp.path().join("exports")),
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["executables"][0]["manifest_path"], expected);
    }
}

#[test]
fn export_replays_verbose_build_script_output_without_confusing_it_with_artifacts() {
    let temp = project();
    let root = temp.path().join("project");
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.join("build.rs"),
        r##"fn main() {
        println!("ordinary script output");
        println!(r#"{{"reason":"build-finished","success":true}}"#);
    }"##,
    )
    .unwrap();
    let output = temp.path().join("exports");
    for _ in 0..2 {
        let out = success(
            jato(&root)
                .args([
                    "dev",
                    "build",
                    "-vv",
                    "--color",
                    "always",
                    "-j1",
                    "--export-executables",
                ])
                .arg(&output),
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["executables"].as_array().unwrap().len(), 1);
        assert!(report["executables"][0].get("manifest_path").is_none());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("ordinary script output"), "{stderr}");
        assert!(stderr.contains("build-finished"), "{stderr}");
    }
}

#[test]
fn timed_builds_ask_cargo_for_a_new_report() {
    for git_checkout in [false, true] {
        let temp = project();
        let root = temp.path().join("project");
        if git_checkout {
            commit_project(&root);
        }
        for mode in ["dev", "cargo"] {
            for args in [
                &["build", "--timings"][..],
                &["check", "--timings"][..],
                &["test", "--no-run", "--timings"][..],
            ] {
                let run = || {
                    let out = success(
                        jato(&root)
                            .env("REVISION", "timed")
                            .env("CARGO_TARGET_DIR", temp.path().join("cargo-target"))
                            .arg(mode)
                            .args(args)
                            .arg("-j1"),
                    );
                    let stderr = String::from_utf8(out.stderr).unwrap();
                    let path = stderr
                        .lines()
                        .find_map(|line| {
                            line.split_once("Timing report saved to ")
                                .map(|(_, path)| path)
                        })
                        .unwrap_or_else(|| panic!("missing timing report: {stderr}"));
                    let path = PathBuf::from(path);
                    assert!(path.is_file(), "missing {}", path.display());
                    assert!(
                        String::from_utf8(fs::read(&path).unwrap())
                            .unwrap()
                            .contains("<html>")
                    );
                    path
                };
                let first = run();
                // Cargo uses at least millisecond precision in report filenames.
                std::thread::sleep(Duration::from_millis(5));
                let second = run();
                assert_ne!(first, second, "{mode} {args:?} reused a timing report");
            }
        }
    }
}
