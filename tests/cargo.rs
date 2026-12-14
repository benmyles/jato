//! Jato exercised through real Cargo projects.
//!
//! Each project has its own Cargo home, target directory and cache. Set
//! JATO_TEST_DIR to hold them on a particular filesystem: on Btrfs or XFS
//! results are shared by cloning, elsewhere they are stored compressed.
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Project {
    temp: tempfile::TempDir,
    root: PathBuf,
    /// Whether builds are looked up and recorded as wholes. Most tests
    /// are about single compilations and say how many they expect.
    whole: bool,
}

fn write(path: impl AsRef<Path>, data: &str) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

fn scratch() -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix("jato-test-")
        .tempdir_in(base)
        .unwrap()
}

/// An application with one library that includes a text file and reads an
/// optional compile-time environment variable.
fn populate(root: &Path) {
    write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(
        root.join("src/main.rs"),
        "fn main() { println!(\"{}\", leaf::value()); }",
    );
    write(
        root.join("leaf/Cargo.toml"),
        "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        root.join("leaf/src/lib.rs"),
        "mod value; pub use value::value;",
    );
    write(
        root.join("leaf/src/value.rs"),
        "pub fn value() -> String { format!(\"{}:{}\", include_str!(\"text file\"), option_env!(\"LEAF_ENV\").unwrap_or(\"none\")) }",
    );
    write(root.join("leaf/src/text file"), "one");
}

impl Project {
    fn new() -> Self {
        Self::named("project")
    }

    fn named(directory: &str) -> Self {
        let temp = scratch();
        let root = temp.path().join(directory);
        populate(&root);
        Self {
            root,
            temp,
            whole: false,
        }
    }

    /// A project whose builds are recorded and restored as wholes, as
    /// they are for anyone who has not asked otherwise.
    fn whole() -> Self {
        Self {
            whole: true,
            ..Self::new()
        }
    }

    fn command(&self) -> Command {
        self.command_in(&self.root)
    }

    /// Jato run in `root` with this project's cache and Cargo home.
    fn command_in(&self, root: &Path) -> Command {
        self.command_with(env!("CARGO_BIN_EXE_jato").as_ref(), root)
    }

    fn command_with(&self, jato: &Path, root: &Path) -> Command {
        let mut cmd = Command::new(jato);
        cmd.current_dir(root)
            .env("CARGO_HOME", self.temp.path().join("cargo"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("JATO_CACHE_DIR", self.temp.path().join("cache"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO", env!("CARGO"))
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_EARLY_RECHECK")
            .env_remove("JATO_LOG")
            .env_remove("JATO_MAX_SIZE")
            .env_remove("JATO_MIN_FREE")
            .env_remove("JATO_MAX_STAMPS")
            .env_remove("JATO_MAINTAIN_SECS")
            .env_remove("JATO_STAMPS_MB")
            .env_remove("JATO_STRAY_GRACE_SECS")
            .env_remove("JATO_KEEP_INCREMENTAL")
            .env_remove("JATO_INCREMENTAL_GRACE")
            .env_remove("JATO_INCREMENTAL_MAX_AGE")
            .env_remove("JATO_TARGET_INCREMENTAL_MAX_BYTES")
            .env_remove("JATO_RA_INCREMENTAL_MAX_BYTES")
            .env_remove("JATO_SWEEP_INTERVAL")
            .env_remove("JATO_RA_TARGET_MAX_AGE")
            .env_remove("JATO_MEMORY")
            .env_remove("JATO_KEY_ENV")
            .env_remove("JATO_OBSERVED")
            .env_remove("JATO_PATH")
            .env_remove("JATO_CACHE_TESTS")
            .env_remove("JATO_TEST_EVENT_LIMIT")
            .env_remove("JATO_PARALLEL_TESTS")
            .env_remove("JATO_TEST_THREADS")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("JATO_ACCELERATE")
            .env_remove("JATO_SEED")
            .env_remove("JATO_NEAR")
            .env_remove("JATO_ASYNC_RECORD")
            .env_remove("JATO_STAND_INS")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_TEST_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_REMOTE_READONLY")
            .env_remove("JATO_REMOTE_TOKEN")
            .env_remove("JATO_CACHE_SCRIPTS")
            .env_remove("JATO_RECORD_EDITS")
            .env_remove("JATO_MOUNT")
            .env_remove("JATO_DIRECT_TEST")
            .env("JATO_LOAD_AWARE", "0")
            .env_remove("CI")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR")
            .env_remove("CLICOLOR_FORCE")
            .env("TERM", "xterm-256color")
            // Tests edit and build within seconds and expect each result to
            // be recorded. The test of editing spells says otherwise.
            .env("JATO_EDIT_WINDOW", "0")
            // What is recorded must not depend on what else this machine
            // is doing. The test of a busy machine says otherwise.
            .env("JATO_BUSY", "0")
            // Small test crates compile in <500ms; disable the fast-crate
            // saved-state cutoff unless a test explicitly exercises it.
            .env("JATO_STATE_MIN_MS", "0")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_BOOTSTRAP")
            .env_remove("LEAF_ENV");
        if let (Some(stand_ins), Some(path)) =
            (std::env::var_os("JATO_STAND_INS"), std::env::var_os("PATH"))
        {
            let kept = std::env::split_paths(&path).filter(|dir| dir.as_os_str() != stand_ins);
            if let Ok(cleaned) = std::env::join_paths(kept) {
                cmd.env("PATH", cleaned);
            }
        }
        if !self.whole {
            cmd.env("JATO_WHOLE_BUILDS", "0");
        }
        // To see why a test went as it did, name a file here.
        if let Some(log) = std::env::var_os("JATO_TEST_LOG") {
            cmd.env("JATO_LOG", log);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        success(self.command().args(args))
    }

    /// How many of the crates built in `root` Cargo itself would compile
    /// again, asked without Jato.
    fn stale_for_cargo(&self, root: &Path, target: &Path) -> usize {
        let mut cmd = self.command_in(root);
        let output = success(
            cmd.env("JATO_DISABLE", "1")
                .env("CARGO_TARGET_DIR", target)
                .args(["cargo", "build", "--message-format=json"]),
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|message| message["reason"] == "compiler-artifact")
            .filter(|message| message["fresh"] == false)
            .count()
    }
    fn clean(&self) {
        self.run(&["cargo", "clean"]);
    }
    fn stats(&self) -> Value {
        serde_json::from_slice(&self.run(&["stats", "--json"]).stdout).unwrap()
    }
    fn count(&self, name: &str) -> u64 {
        self.stats()["counters"][name].as_u64().unwrap_or(0)
    }
    fn hits(&self) -> u64 {
        self.count("hit")
    }
    fn misses(&self) -> u64 {
        self.count("miss")
    }
    /// Counters over one run of `work`.
    fn during(&self, work: impl FnOnce()) -> (u64, u64) {
        let (hits, misses) = (self.hits(), self.misses());
        work();
        (self.hits() - hits, self.misses() - misses)
    }
}

fn spawn_retry_etxtbsy(cmd: &mut Command) -> std::process::Child {
    for attempt in 0..40 {
        match cmd.spawn() {
            Ok(child) => return child,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 39 => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(err) => panic!("spawn {cmd:?}: {err}"),
        }
    }
    unreachable!()
}

fn output_retry_etxtbsy(cmd: &mut Command) -> Output {
    // Shell launchers inspect PWD and OLDPWD on startup. Isolate fixture
    // commands from the parent shell's checkout while honoring an explicit
    // environment override in a test.
    if let Some(dir) = cmd
        .get_current_dir()
        .filter(|dir| dir.is_absolute())
        .map(Path::to_owned)
    {
        if !cmd.get_envs().any(|(key, _)| key == "PWD") {
            cmd.env("PWD", dir);
        }
        if !cmd.get_envs().any(|(key, _)| key == "OLDPWD") {
            cmd.env_remove("OLDPWD");
        }
    }
    for attempt in 0..40 {
        match cmd.output() {
            Ok(out) => return out,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 39 => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(err) => panic!("output {cmd:?}: {err}"),
        }
    }
    unreachable!()
}

fn success(cmd: &mut Command) -> Output {
    let out = output_retry_etxtbsy(cmd);
    assert!(
        out.status.success(),
        "{cmd:?}\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The option that makes rustc leave linking to the C compiler's own
/// linker, on compilers that would otherwise bring theirs.
fn system_linker() -> &'static str {
    let rustc = Path::new(env!("CARGO")).with_file_name("rustc");
    let accepted = Command::new(rustc)
        .args(["-Clinker-features=-lld", "--print", "sysroot"])
        .output()
        .is_ok_and(|out| out.status.success());
    if accepted {
        "-Clinker-features=-lld"
    } else {
        ""
    }
}

/// Whether this system lets Jato watch what a compiler reads. Without
/// that nothing is stored, and only the pass-through behaviour applies.
fn observes() -> bool {
    cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
}

/// The decisions Jato logged for the crate `name`, in order.
fn decisions(output: &Output, name: &str) -> Vec<String> {
    let prefix = format!("jato [{name}] ");
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_cleared_target_is_restored_and_edits_are_compiled() {
    let p = Project::new();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    if !observes() {
        return;
    }
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n"));
    assert_eq!(misses, 0, "{}", p.stats());
    assert!(hits >= 2, "{}", p.stats());

    // An included file and a compile-time variable are both inputs.
    write(p.root.join("leaf/src/text file"), "two");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"two:none\n");
    assert_eq!(
        success(p.command().env("LEAF_ENV", "set").args(["run", "-q"])).stdout,
        b"two:set\n"
    );
    // A variable no crate reads is not.
    let (_, misses) = p.during(|| {
        p.clean();
        success(p.command().env("UNRELATED", "x").args(["build", "-q"]));
    });
    assert_eq!(misses, 0);

    // Undoing an edit returns to a result that is already known.
    write(p.root.join("leaf/src/text file"), "one");
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
}

fn recording_field(line: &str, name: &str) -> u64 {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(name))
        .unwrap_or_else(|| panic!("{name} missing in {line}"))
        .parse()
        .unwrap()
}

#[test]
fn first_git_restore_with_current_plans_needs_no_migration_writer() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::whole();
    success(p.command().args(["cargo", "generate-lockfile"]));
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "initial"]);
    p.run(&["check", "--locked"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // A current-format checkout used to queue twice on its first
    // restore just to record two empty legacy migrations.
    let log = p.temp.path().join("first-restore.log");
    success(
        p.command()
            .env("JATO_LOG", &log)
            .args(["check", "--locked"]),
    );
    let text = fs::read_to_string(log).unwrap();
    assert_eq!(p.count("build_hit"), 1, "{text}");
    assert!(!text.contains("operation=check_plans "), "{text}");
    success(p.command().args(["diag", "--no-fallback", "src/main.rs"]));
}

fn finishes_while_writer_is_busy(p: &Project, cmd: &mut Command) -> bool {
    use std::os::fd::AsRawFd;
    let gate = fs::OpenOptions::new()
        .write(true)
        .open(p.temp.path().join("cache/locks/index-writer.lock"))
        .unwrap();
    // SAFETY: the descriptor is open for writing at offset zero.
    assert_eq!(
        unsafe { libc::lockf(gate.as_raw_fd(), libc::F_TLOCK, 1) },
        0
    );
    finishes_with_lock_held(gate, cmd)
}

fn finishes_with_lock_held(gate: fs::File, cmd: &mut Command) -> bool {
    let mut child = cmd.spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let returned = child.try_wait().unwrap();
    drop(gate);
    assert!(child.wait().unwrap().success());
    returned.is_some()
}

#[test]
fn why_reads_build_history_without_taking_compiler_admission() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["check", "-q"]);
    let jobs = p.temp.path().join("cache/locks/jobs");
    fs::create_dir_all(jobs.join("waiting")).unwrap();
    let admission = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(jobs.join("admission.lock"))
        .unwrap();
    admission.lock().unwrap();
    let path = p.temp.path().join("report");
    let returned = finishes_with_lock_held(
        admission,
        p.command()
            .arg("why")
            .stdout(fs::File::create(&path).unwrap()),
    );
    let report = fs::read_to_string(path).unwrap();
    assert!(returned && report.contains("Cargo check\n"), "{report}");
    assert!(report.contains("Last build recorded cleanly"), "{report}");
}

#[test]
fn quiet_builds_report_restore_phases_for_the_target_that_was_built() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let cold = p.root.join("target");
    let restored = p.temp.path().join("second-target");
    let why = |target: &Path| {
        String::from_utf8(success(p.command().args(["why", "--target-dir"]).arg(target)).stdout)
            .unwrap()
    };
    let trace = p.temp.path().join("recording.log");
    success(p.command().env("JATO_LOG", &trace).args(["build", "-q"]));
    let cold_report = why(&cold);
    assert!(cold_report.contains("Cargo ran cargo_ms="), "{cold_report}");
    let peak = cold_report
        .lines()
        .find(|line| line.contains("[cargo] index leases="))
        .unwrap_or_else(|| panic!("{cold_report}"));
    assert!(recording_field(peak, "leases=") > 0, "{peak}");
    let log = fs::read_to_string(&trace).unwrap();
    let writers: Vec<_> = log
        .lines()
        .filter(|line| line.contains("[index-writer] "))
        .collect();
    assert!(
        !writers
            .iter()
            .any(|line| line.contains("operation=target_usage ")),
        "separate writer for a completed build: {log}"
    );
    for (field, maximum) in [("wait_us=", "max_wait_us="), ("held_us=", "max_held_us=")] {
        let longest = writers
            .iter()
            .map(|line| recording_field(line, field))
            .max()
            .unwrap();
        assert_eq!(recording_field(peak, maximum), longest, "{peak}\n{log}");
    }
    let parts: u64 = [
        "begin_us=",
        "claim_us=",
        "check_us=",
        "insert_us=",
        "link_us=",
        "storage_us=",
        "commit_us=",
        "sync_us=",
        "unlink_us=",
    ]
    .into_iter()
    .map(|name| recording_field(peak, name))
    .sum();
    assert!(parts <= recording_field(peak, "max_held_us="), "{peak}");

    let timing = cold_report
        .lines()
        .find(|line| line.contains("after Cargo post_cargo_ms="))
        .unwrap();
    assert_eq!(recording_field(timing, "flush_failed_batches="), 0);
    assert!(recording_field(timing, "flush_batches=") <= recording_field(timing, "flush_pending="));
    assert!(
        recording_field(timing, "flush_wait_ms=") <= recording_field(timing, "flush_stores_ms=")
    );
    let phases: u64 = [
        "join_recorders_ms=",
        "observer_ms=",
        "profile_lock_ms=",
        "verify_ms=",
        "flush_stores_ms=",
        "prepare_exec_ms=",
        "publish_build_ms=",
        "sweep_ms=",
        "settle_ms=",
    ]
    .into_iter()
    .map(|name| recording_field(timing, name))
    .sum();
    assert!(
        phases <= recording_field(timing, "post_cargo_ms="),
        "{timing}"
    );
    let recording = cold_report
        .lines()
        .find(|line| line.contains("whole-build recording record_ms="))
        .unwrap();
    let trace = fs::read_to_string(trace).unwrap();
    assert!(trace.contains(recording), "{recording}");
    let unit = trace
        .lines()
        .find(|line| line.contains("unit recording record_ms=") && line.contains(" cleanup_ms="))
        .unwrap();
    for line in [recording, unit] {
        let phases: u64 = [
            "inputs_ms=",
            "output_lookup_ms=",
            "stage_ms=",
            "prepare_ms=",
            "publish_ms=",
            "cleanup_ms=",
        ]
        .into_iter()
        .map(|name| recording_field(line, name))
        .sum();
        assert!(phases <= recording_field(line, "record_ms="), "{line}");
        assert!(
            recording_field(line, "temps=") <= recording_field(line, "read="),
            "{line}"
        );
        assert!(
            recording_field(line, "read=") <= recording_field(line, "outputs="),
            "{line}"
        );
    }
    assert!(
        !cold_report.contains("restored the complete build"),
        "{cold_report}"
    );

    let hits = p.count("build_hit");
    success(
        p.command()
            .env("CARGO_TARGET_DIR", &restored)
            .args(["build", "-q"]),
    );
    assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
    let report = why(&restored);
    for field in [
        "Cargo build",
        "restored the complete build",
        "whole restore files=",
        "logical_bytes=",
        "prepare_ms=",
        "write_ms=",
        "publish_ms=",
        "inputs_ms=",
        "lookup_other_ms=",
        "finalize_ms=",
        "target_lock_ms=",
        "total_ms=",
        "after_lookup_ms=",
        "reply_ms=",
        "sweep_ms=",
        "settle_ms=",
        "maintenance_busy=false",
    ] {
        assert!(report.contains(field), "{field}: {report}");
    }
    assert!(!report.contains("Cargo ran cargo_ms="), "{report}");
    assert!(!report.contains("post_cargo_ms="), "{report}");
    assert_eq!(recording_field(&report, "retouch_files="), 0, "{report}");
    assert_eq!(recording_field(&report, "retouch_ms="), 0, "{report}");
    assert_eq!(why(&cold), cold_report);
    let alias = p.temp.path().join("target alias");
    std::os::unix::fs::symlink(&restored, &alias).unwrap();
    let aliased = p.run(&["why", &format!("--target-dir={}", alias.display())]);
    assert_eq!(String::from_utf8(aliased.stdout).unwrap(), report);
    assert!(
        String::from_utf8(p.run(&["why"]).stdout)
            .unwrap()
            .contains("whole restore files=")
    );

    // The older command finishes last. Its target keeps its result and
    // the newer command still owns the workspace report.
    // Repair one file in a populated target. Publication must also
    // give the unchanged target files the same time as the repair.
    fs::remove_file(restored.join("debug/app")).unwrap();
    let hold = p.temp.path().join("resume");
    let mut replay = p
        .command()
        .env("CARGO_TARGET_DIR", &restored)
        .env("JATO_TEST_HOLD", &hold)
        .args(["build", "-q"])
        .spawn()
        .unwrap();
    let waiting = hold.with_extension("waiting");
    for _ in 0..4000 {
        if waiting.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(waiting.exists(), "the restore never reached placement");
    let escaped = p.temp.path().join("private target");
    success(
        p.command()
            .env("CARGO_TARGET_DIR", &escaped)
            .args(["check", "-q"]),
    );
    write(&hold, "");
    assert!(replay.wait().unwrap().success());
    let report = why(&restored);
    assert!(report.contains("whole-build completion"), "{report}");
    assert!(recording_field(&report, "retouch_files=") > 0, "{report}");
    assert!(
        recording_field(&report, "retouch_ms=") <= recording_field(&report, "publish_ms="),
        "{report}"
    );
    let escaped_report = why(&escaped);
    assert!(
        escaped_report.contains("Cargo ran cargo_ms="),
        "{escaped_report}"
    );
    assert!(
        escaped_report.contains("target_lock=uncontended"),
        "{escaped_report}"
    );
    let workspace = String::from_utf8(p.run(&["why"]).stdout).unwrap();
    assert!(
        workspace.contains("Cargo check") && !workspace.contains("whole restore files="),
        "{workspace}"
    );

    // No files need replacing. Even when cleanup is due the reply
    // must be delivered while a different publisher owns the writer.
    let returned = finishes_while_writer_is_busy(
        &p,
        p.command()
            .env("CARGO_TARGET_DIR", &restored)
            .env("JATO_SWEEP_INTERVAL", "0")
            .args(["build", "-q"]),
    );
    let report = why(&restored);
    assert!(returned, "{report}");
    assert!(report.contains("whole restore files=0/"), "{report}");
    assert!(report.contains("maintenance_busy=true"), "{report}");
    assert!(
        Command::new(restored.join("debug/app"))
            .output()
            .unwrap()
            .status
            .success()
    );

    write(p.root.join("src/main.rs"), "fn main() { invalid_rust }");
    assert!(
        !p.command()
            .args(["build", "-q"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let failure = why(&cold);
    assert!(failure.contains("failed with exit status"), "{failure}");
    assert!(failure.contains("first recorded mismatch"), "{failure}");
    assert_eq!(why(&restored), report);

    let absent_cache = p.temp.path().join("no-cache");
    let absent_target = p.temp.path().join("no-target");
    let missing = success(
        p.command()
            .env("JATO_CACHE_DIR", &absent_cache)
            .args(["why", "--target-dir"])
            .arg(&absent_target),
    );
    assert!(String::from_utf8_lossy(&missing.stdout).contains("No retained Jato build report"));
    assert!(!absent_cache.exists() && !absent_target.exists());
}

#[test]
fn compiler_only_checks_replace_the_previous_target_report_without_tracing() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    success(p.command().env_remove("JATO_LOG").args(["build", "-q"]));
    success(
        p.command()
            .env_remove("JATO_LOG")
            .env("JATO_WHOLE_BUILDS", "0")
            .args(["check", "-q"]),
    );
    let report =
        String::from_utf8(success(p.command().args(["why", "--target-dir", "target"])).stdout)
            .unwrap();
    assert!(report.contains("Cargo check\n"), "{report}");
    assert!(!report.contains("Cargo build\n"), "{report}");
    assert!(report.contains("target_lock=uncontended"), "{report}");
    assert!(report.contains("[cargo] index leases="), "{report}");
}

#[test]
fn a_warm_cargo_check_does_not_queue_to_report_incremental_usage() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let check = || {
        let mut cmd = p.command();
        cmd.env("JATO_SWEEP_INTERVAL", "0").args(["check", "-q"]);
        cmd
    };
    success(&mut check());
    let returned = finishes_while_writer_is_busy(&p, &mut check());
    let report =
        String::from_utf8(success(p.command().args(["why", "--target-dir", "target"])).stdout)
            .unwrap();
    assert!(returned, "{report}");
    assert!(
        report
            .lines()
            .any(|line| line.contains("after Cargo post_cargo_ms=")
                && line.contains("maintenance_busy=true")),
        "{report}"
    );
}

#[test]
fn a_busy_writer_does_not_make_every_restore_sweep_the_target() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    success(
        p.command()
            .env("JATO_KEEP_INCREMENTAL", "0")
            .env("JATO_INCREMENTAL_MAX_AGE", "0")
            .env("JATO_TARGET_INCREMENTAL_MAX_BYTES", "0")
            .args(["build", "-q"]),
    );
    let plant = |name: &str| {
        let dir = p.root.join("target/debug/incremental").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::File::open(&dir)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
            .unwrap();
        dir
    };
    let restore = || {
        let mut cmd = p.command();
        cmd.env("JATO_INCREMENTAL_MAX_AGE", "3600")
            .env("JATO_SWEEP_INTERVAL", "300")
            .args(["build", "-q"]);
        cmd
    };
    let first = plant("old_crate-00000001");
    assert!(finishes_while_writer_is_busy(&p, &mut restore()));
    assert!(!first.exists(), "first sweep did not run");
    let later = plant("old_crate-00000002");
    assert!(finishes_while_writer_is_busy(&p, &mut restore()));
    assert!(later.is_dir(), "repeated sweep while the writer was busy");
    success(&mut restore());
    assert!(
        later.is_dir(),
        "repeated sweep to publish the earlier result"
    );
    success(restore().env("JATO_SWEEP_INTERVAL", "0"));
    assert!(!later.exists(), "forced sweep was suppressed");
}

#[test]
fn a_recorded_cargo_build_reclaims_an_idle_crate_directory_and_its_lock() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let dir = p.root.join("target/debug/incremental/old_crate-00000001");
    let lock = dir.join("s-001.lock");
    write(&lock, "");
    make_old(&lock);
    fs::File::open(&dir)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
        .unwrap();
    success(
        p.command()
            .env("JATO_SWEEP_INTERVAL", "0")
            .args(["build", "-q"]),
    );
    let why = p.run(&["why", "--target-dir", "target"]);
    let report = String::from_utf8_lossy(&why.stdout);
    let line = report
        .lines()
        .find(|line| line.contains("incremental sweep scan_ms="))
        .unwrap_or_else(|| panic!("{report}"));
    assert!(writer_field(line, "removed_dirs") > 0);
    for field in [
        "scan_ms",
        "reclaim_ms",
        "reclaimed_bytes",
        "remaining_dirs",
        "remaining_bytes",
    ] {
        writer_field(line, field);
    }
    assert!(
        !dir.exists(),
        "Jato treated its own Cargo lock as a busy profile"
    );
}

#[test]
fn a_new_file_the_compiler_would_find_is_not_overlooked() {
    let p = Project::new();
    p.run(&["build", "-q"]);
    // rustc looks for a module in two places. A second file makes the
    // module ambiguous while every file read before stays the same.
    write(p.root.join("leaf/src/value/mod.rs"), "pub fn value() {}");
    p.clean();
    let fail = p.command().arg("build").output().unwrap();
    assert!(!fail.status.success());
    assert!(String::from_utf8_lossy(&fail.stderr).contains("E0761"));
    fs::remove_dir_all(p.root.join("leaf/src/value")).unwrap();
    let (_, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n"));
    if observes() {
        assert_eq!(misses, 0);
    }
}

#[test]
fn diagnostics_are_replayed_and_failures_are_never_reused() {
    let p = Project::whole();
    write(
        p.root.join("src/main.rs"),
        "fn main() { let unused_marker = leaf::value(); }",
    );
    let args = ["check", "--all-targets", "--message-format=json"];
    let warnings = |out: &Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|m| m["reason"] == "compiler-message")
            .map(|m| m["message"]["rendered"].as_str().unwrap().to_owned())
            .collect()
    };
    let first = warnings(&p.run(&args));
    assert!(first.iter().any(|w| w.contains("unused_marker")));
    p.clean();
    assert_eq!(warnings(&p.run(&args)), first);
    if observes() {
        // The whole check was recorded, so it is put back as one.
        assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
        // And each crate is, when Cargo asks for them one at a time.
        p.clean();
        let (hits, _) = p.during(|| {
            let out = success(p.command().env("JATO_WHOLE_BUILDS", "0").args(args));
            assert_eq!(warnings(&out), first);
        });
        assert!(hits >= 2, "{}", p.stats());
    }

    // An unusable cache directory leaves Cargo working.
    p.clean();
    let file = p.temp.path().join("ordinary-file");
    write(&file, "unusable cache");
    success(p.command().env("JATO_CACHE_DIR", &file).args(["check"]));

    // A failed compilation reports the compiler's own error and status each
    // time, and the corrected source compiles.
    write(
        p.root.join("src/main.rs"),
        "fn main() { missing_function(); }",
    );
    for _ in 0..2 {
        let out = p.command().arg("check").output().unwrap();
        assert_eq!(out.status.code(), Some(101));
        assert!(String::from_utf8_lossy(&out.stderr).contains("missing_function"));
    }
    write(p.root.join("src/main.rs"), "fn main() {}");
    p.run(&["check"]);
}

#[test]
fn another_target_directory_and_another_checkout_share_results() {
    if !observes() {
        return;
    }
    let p = Project::new();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    let original = fs::read(p.root.join("target/debug/app")).unwrap();

    // The same checkout built into a directory Cargo has never used.
    let other_target = p.temp.path().join("elsewhere/out");
    let (hits, misses) = p.during(|| {
        let out = success(
            p.command()
                .env("CARGO_TARGET_DIR", &other_target)
                .args(["run", "-q"]),
        );
        assert_eq!(out.stdout, b"one:none\n");
    });
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
    assert_eq!(fs::read(other_target.join("debug/app")).unwrap(), original);

    // The same sources checked out somewhere else.
    let copy = p.temp.path().join("second/checkout");
    populate(&copy);
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&copy).args(["run", "-q"]));
        assert_eq!(out.stdout, b"one:none\n");
    });
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
    assert_eq!(fs::read(copy.join("target/debug/app")).unwrap(), original);

    // Each restored file is the build's own: changing one changes no other.
    fs::write(copy.join("target/debug/app"), "overwritten").unwrap();
    assert_eq!(fs::read(p.root.join("target/debug/app")).unwrap(), original);
    fs::remove_dir_all(&other_target).unwrap();
    success(
        p.command()
            .env("CARGO_TARGET_DIR", &other_target)
            .args(["build", "-q"]),
    );
    assert_eq!(fs::read(other_target.join("debug/app")).unwrap(), original);

    // An edit in one checkout is that checkout's alone.
    write(copy.join("leaf/src/text file"), "copy");
    assert_eq!(
        success(p.command_in(&copy).args(["run", "-q"])).stdout,
        b"copy:none\n"
    );
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
}

#[test]
fn folded_compiler_environment_paths_follow_both_roots() {
    if !observes() {
        return;
    }
    let mut results = Vec::new();
    for name in ["OUT_DIR", "PROBE_PATH"] {
        let p = Project::whole();
        let first = p.temp.path().join("one");
        let other = p.temp.path().join("another-longer-checkout");
        let manifest = "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n";
        for root in [&first, &other] {
            write(root.join("Cargo.toml"), manifest);
            write(
                root.join("src/main.rs"),
                &format!(
                    r#"const N:usize=env!("{name}").len();
                fn main() {{ println!("{{}}", N); }}"#
                ),
            );
            if name == "OUT_DIR" {
                write(
                    root.join("build.rs"),
                    r#"fn main() { println!("cargo:rerun-if-changed=build.rs"); }"#,
                );
            }
        }
        success(p.command_in(&first).args(["cargo", "generate-lockfile"]));
        fs::copy(first.join("Cargo.lock"), other.join("Cargo.lock")).unwrap();
        let run = |root: &Path, target: &Path| {
            let out = success(
                p.command_in(root)
                    .env("CARGO_PROFILE_DEV_DEBUG", "0")
                    .env("CARGO_TARGET_DIR", target)
                    .env("PROBE_PATH", root)
                    .args(["run"]),
            );
            String::from_utf8(out.stdout)
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap()
        };
        let initial = run(&first, &first.join("target"));
        let second = other.join("target");
        let expected = initial + other.as_os_str().len() - first.as_os_str().len();
        results.push((name, run(&other, &second), expected));
        let third = other.join("longer-target");
        let delta = if name == "OUT_DIR" {
            third.as_os_str().len() - second.as_os_str().len()
        } else {
            0
        };
        results.push((name, run(&other, &third), expected + delta));
        results.push((name, run(&other, &third), expected + delta));
    }
    assert!(
        results
            .iter()
            .all(|(_, actual, expected)| actual == expected),
        "{results:?}"
    );
}

#[test]
fn a_folded_manifest_directory_is_specific_to_the_checkout() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let copy = p.temp.path().join("another-checkout");
    let manifest = "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n";
    write(p.root.join("Cargo.toml"), manifest);
    let source = format!(
        "const _: () = assert!(env!(\"CARGO_MANIFEST_DIR\").len() == {});\nfn main() {{}}",
        p.root.as_os_str().len()
    );
    write(p.root.join("src/main.rs"), &source);
    success(p.command().args(["cargo", "generate-lockfile"]));
    write(copy.join("Cargo.toml"), manifest);
    write(copy.join("src/main.rs"), &source);
    fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    let args = ["check", "--locked"];
    success(p.command().args(args));
    p.clean();
    success(p.command().args(args));
    assert_eq!(p.count("build_hit"), 1);
    let other = p.command_in(&copy).args(args).output().unwrap();
    let err = String::from_utf8_lossy(&other.stderr);
    assert!(!other.status.success() && err.contains("E0080"), "{err}");
}

#[test]
fn diag_does_not_share_a_verdict_when_an_edit_folds_a_manifest_path() {
    check_folded_verdict("CARGO_MANIFEST_PATH");
}

#[test]
fn diag_does_not_share_a_verdict_when_an_edit_folds_a_generated_path() {
    check_folded_verdict("OUT_DIR");
}

fn check_folded_verdict(variable: &str) {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::new();
    let copy = p.temp.path().join("second");
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(p.root.join("src/main.rs"), "fn main() {}");
    if variable == "OUT_DIR" {
        write(
            p.root.join("build.rs"),
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let dir = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{dir}/probe-length"), dir.len().to_string()).unwrap();
}"#,
        );
    }
    success(p.command().args(["cargo", "generate-lockfile"]));
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "initial"]);
    git(
        &p.root,
        &["worktree", "add", "-q", "--detach", copy.to_str().unwrap()],
    );
    success(p.command().args(["check", "--locked"]));
    // The plan predates this edit. Only the new compilation observes
    // the location, and rustc can fold the value away completely.
    let length = if variable == "OUT_DIR" {
        let target = p.root.join("target");
        let probe = files_of(&target)
            .into_iter()
            .find(|path| path.ends_with("probe-length"))
            .unwrap();
        fs::read_to_string(target.join(probe))
            .unwrap()
            .parse()
            .unwrap()
    } else {
        p.root.join("Cargo.toml").as_os_str().len()
    };
    let source =
        format!("const _: () = assert!(env!(\"{variable}\").len() == {length});\nfn main() {{}}");
    for root in [&p.root, &copy] {
        write(root.join("src/main.rs"), &source);
    }
    let args = ["diag", "--no-fallback", "src/main.rs"];
    success(p.command().args(args));
    let hits = p.count("diag_verdict_hit");
    success(p.command().args(args));
    assert!(p.count("diag_verdict_hit") > hits);
    // A separate plan or a different environment could otherwise hide a
    // published verdict by making the second checkout miss its key.
    let shared = p.temp.path().join("cache/diag/shared");
    if shared.exists() {
        for shard in fs::read_dir(shared).unwrap() {
            let path = shard.unwrap().path();
            if path.is_dir() {
                assert!(fs::read_dir(path).unwrap().all(|entry| {
                    entry.unwrap().path().extension() != Some(OsStr::new("verdict"))
                }));
            }
        }
    }
    let other = p.command_in(&copy).args(args).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&other.stdout),
        String::from_utf8_lossy(&other.stderr)
    );
    assert_eq!(other.status.code(), Some(1), "{text}");
    assert!(text.contains("E0080"), "{text}");
}

#[test]
fn direct_plans_in_a_checkout_with_spaces_leave_compilation_to_cargo() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::whole();
    let second = p.temp.path().join("with a space");
    write(
        p.root.join("tests/location.rs"),
        r#"
        #[test] fn location() {
            assert_eq!(std::path::Path::new(env!("CARGO_MANIFEST_DIR")), std::env::current_dir().unwrap());
        }
    "#,
    );
    success(p.command().args(["cargo", "generate-lockfile"]));
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "initial"]);
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            second.to_str().unwrap(),
        ],
    );
    let args = ["test", "-p", "app", "--test", "location", "--locked"];
    success(p.command().args(args));
    success(p.command().args(["check", "--locked"]));
    let direct = p.count("direct_test_direct");
    let out = success(p.command_in(&second).args(args));
    assert!(String::from_utf8_lossy(&out.stdout).contains("location ... ok"));
    assert_eq!(p.count("direct_test_direct"), direct);
    let incomplete = p
        .command_in(&second)
        .args(["diag", "--no-fallback", "src/main.rs"])
        .output()
        .unwrap();
    assert_eq!(incomplete.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&incomplete.stderr).contains("needs escaping"));
    success(p.command_in(&second).args(["diag", "src/main.rs"]));
}

#[test]
fn adjacent_binary_strings_do_not_hide_checkout_paths_from_test_builds() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Rust strings have explicit lengths. Simulate a linker placing another
    // string immediately after the checkout name, without a NUL in between.
    let test = r#"
        #[test]
        fn location() {
            let data = std::hint::black_box(concat!(env!("CARGO_MANIFEST_DIR"), "called"));
            let here = std::env::current_dir().unwrap();
            assert_eq!(std::path::Path::new(data.strip_suffix("called").unwrap()), here);
        }
        fn main() {}
    "#;
    let args = ["test", "--bin", "app", "--locked"];
    write(p.root.join("src/main.rs"), test);
    success(p.command().args(["cargo", "generate-lockfile"]));
    success(p.command().args(args));
    let copy = p.temp.path().join("second-checkout");
    populate(&copy);
    write(copy.join("src/main.rs"), test);
    fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    let hits = p.count("test_hit");
    success(p.command_in(&copy).args(args));
    // Run the executable too. A cache hit on an old pass can otherwise
    // hide an executable that would fail in this directory.
    success(p.command_in(&copy).env("JATO_CACHE_TESTS", "0").args(args));
    assert_eq!(p.count("test_hit"), hits, "{}", p.stats());
    success(p.command_in(&copy).args(args));
    assert!(p.count("test_hit") > hits, "{}", p.stats());
}

#[test]
fn output_that_names_its_checkout_is_not_used_in_another() {
    if !observes() {
        return;
    }
    let p = Project::new();
    // The library keeps the absolute path of its own directory.
    write(
        p.root.join("leaf/src/value.rs"),
        "pub fn value() -> String { env!(\"CARGO_MANIFEST_DIR\").to_owned() }",
    );
    let here = format!("{}\n", p.root.join("leaf").display());
    assert_eq!(p.run(&["run", "-q"]).stdout, here.as_bytes());
    let copy = p.temp.path().join("moved/checkout");
    populate(&copy);
    fs::copy(
        p.root.join("leaf/src/value.rs"),
        copy.join("leaf/src/value.rs"),
    )
    .unwrap();
    let there = format!("{}\n", copy.join("leaf").display());
    let out = success(
        p.command_in(&copy)
            .env("JATO_LOG", "debug")
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, there.as_bytes());
    assert!(
        decisions(&out, "leaf")
            .iter()
            .any(|d| d.contains("which is not where this build is")),
        "{:?}",
        decisions(&out, "leaf")
    );
    // In its own checkout it is still reused, in any target directory.
    let (hits, misses) = p.during(|| {
        let out = success(
            p.command()
                .env("CARGO_TARGET_DIR", p.temp.path().join("t2"))
                .args(["run", "-q"]),
        );
        assert_eq!(out.stdout, here.as_bytes());
    });
    assert_eq!((hits, misses), (2, 0));
}

#[test]
fn a_cleaned_target_prefers_its_checkout_for_a_partial_restore() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let build = |root: &Path| {
        success(
            p.command_in(root)
                .env("JATO_SEED", "0")
                .args(["build", "-q"]),
        );
        let out = success(&mut Command::new(root.join("target/debug/app")));
        String::from_utf8(out.stdout).unwrap()
    };
    let lib = r#"pub fn value() -> &'static str { env!("CARGO_MANIFEST_DIR") }"#;
    write(p.root.join("leaf/src/lib.rs"), lib);
    let local = p.root.join("leaf");
    assert_eq!(build(&p.root).trim(), local.to_str().unwrap());
    // Push the local record beyond the four newest candidates.
    for i in 0..5 {
        let root = p.temp.path().join(format!("foreign{i}"));
        populate(&root);
        write(root.join("leaf/src/lib.rs"), lib);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        assert_eq!(build(&root).trim(), root.join("leaf").to_str().unwrap());
    }
    p.clean();
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("edited {}", leaf::value()); }"#,
    );
    assert_eq!(build(&p.root), format!("edited {}\n", local.display()));
    let why = p.run(&["why", "--target-dir", "target"]);
    let report = String::from_utf8_lossy(&why.stdout);
    assert!(
        report.contains("1 of its 2 compilations to make again"),
        "{report}"
    );
    // Only the local manifest needs decoding in the exact lookup. All
    // five other entries have a pin, even inside the near-restore window.
    assert!(
        report.contains("candidates_checked=1, skipped_pinned=5"),
        "{report}"
    );
}

/// A program that says where it was built is its own in every checkout.
/// The rest of the build is not: another checkout starts from the build
/// with that program to make again.
#[test]
fn a_build_whose_program_names_its_checkout_is_started_from_in_another() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let main = "fn main() { println!(\"{} {}\", env!(\"CARGO_MANIFEST_DIR\"), leaf::value()); }";
    write(p.root.join("src/main.rs"), main);
    let program = |root: &Path| {
        let out = Command::new(root.join("target/debug/app"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let says = |root: &Path| format!("{} one:none\n", root.display());
    p.run(&["build"]);
    assert_eq!(program(&p.root), says(&p.root));
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let explanation = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    assert!(
        explanation.contains("whole-build prerequisites target_files=0"),
        "{explanation}"
    );
    assert!(
        explanation.contains(&format!(
            "whole-build location requires workspace={:?}",
            p.root
        )),
        "{explanation}"
    );
    // Where it was made it is put back whole.
    p.clean();
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(program(&p.root), says(&p.root));
    // Somewhere else the library is put back and the program compiled.
    let checkout = |name: &str| {
        let root = p.temp.path().join(name);
        populate(&root);
        write(root.join("src/main.rs"), main);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        root
    };
    let second = checkout("second/checkout");
    let out = success(
        p.command_in(&second)
            .env("JATO_LOG", "debug")
            .args(["build"]),
    );
    let said = decisions(&out, "cargo");
    assert!(
        said.iter().any(|d| d.contains("1 of its 2 compilations")
            && d.contains("names where it was made")),
        "{said:?}"
    );
    assert!(
        decisions(&out, "leaf").is_empty(),
        "{:?}",
        decisions(&out, "leaf")
    );
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
    assert_eq!(program(&second), says(&second));
    assert_eq!(p.stale_for_cargo(&second, &second.join("target")), 0);
    // That build is put back whole there, and the first one where it was.
    fs::remove_dir_all(second.join("target")).unwrap();
    success(p.command_in(&second).args(["build"]));
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    assert_eq!(program(&second), says(&second));
    p.clean();
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), 3, "{}", p.stats());
    assert_eq!(program(&p.root), says(&p.root));
    // A third checkout, with the library changed as well.
    let third = checkout("third");
    write(third.join("leaf/src/text file"), "two");
    success(p.command_in(&third).args(["build"]));
    assert_eq!(p.count("build_near"), 2, "{}", p.stats());
    assert_eq!(program(&third), format!("{} two:none\n", third.display()));
    // Go past the four candidates considered for a partial restore.
    // Without local target history the older exact record must still win.
    for name in ["fourth", "fifth", "sixth"] {
        let other = checkout(name);
        success(p.command_in(&other).args(["build"]));
        assert_eq!(program(&other), says(&other));
    }
    fs::remove_dir_all(p.root.join("target")).unwrap();
    let hits = p.count("build_hit");
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
    assert_eq!(program(&p.root), says(&p.root));
    // A check first, and the build after it in the same target directory:
    // recorded as resting on the check, with the check's files in it.
    // Most of them are the check's, as they are in a workspace whose
    // build scripts write a great deal.
    let q = Project::whole();
    let script = r#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    for n in 0..60 {
        std::fs::write(format!("{out}/made-{n}.txt"), n.to_string()).unwrap();
    }
    println!("cargo:rerun-if-changed=build.rs");
}
"#;
    write(q.root.join("build.rs"), script);
    write(q.root.join("src/main.rs"), main);
    // Keep the prerequisite check portable. Checking the binary would
    // record its use of CARGO_MANIFEST_DIR even without emitting code.
    let library = "pub fn portable() {}";
    write(q.root.join("src/lib.rs"), library);
    q.run(&["check", "--lib"]);
    q.run(&["build"]);
    assert_eq!(q.count("build_stored"), 2, "{}", q.stats());
    // Where only the check has been put back, the programs have not been
    // built: the build starts from the recorded one, and is not left to
    // Cargo as one in a target directory that is built already.
    let fourth = q.temp.path().join("fourth");
    populate(&fourth);
    write(fourth.join("build.rs"), script);
    write(fourth.join("src/main.rs"), main);
    fs::copy(q.root.join("Cargo.lock"), fourth.join("Cargo.lock")).unwrap();
    write(fourth.join("src/lib.rs"), library);
    success(q.command_in(&fourth).args(["check", "--lib"]));
    assert_eq!(q.count("build_hit"), 1, "{}", q.stats());
    success(q.command_in(&fourth).args(["build"]));
    assert_eq!(q.count("build_left_to_cargo"), 0, "{}", q.stats());
    assert_eq!(q.count("build_near"), 1, "{}", q.stats());
    assert_eq!(q.count("build_stored"), 3, "{}", q.stats());
    assert_eq!(program(&fourth), says(&fourth));
}

#[test]
fn escaped_targets_recheck_build_script_permissions() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    for (whole, command) in [(true, "build"), (false, "check"), (true, "test")] {
        let p = Project {
            whole,
            ..Project::new()
        };
        let target = p.temp.path().join("private target");
        let helper = p.root.join("helper");
        write(&helper, "#!/bin/sh\nexit 0\n");
        let original_mtime = fs::metadata(&helper).unwrap().modified().unwrap();
        write(
            p.root.join("build.rs"),
            r#"fn main() {
            assert!(std::process::Command::new("./helper").status().unwrap().success());
            println!("cargo:rerun-if-changed=helper");
        }"#,
        );
        let run = || {
            let mut cmd = p.command();
            cmd.arg(command).arg("-q");
            if command == "check" {
                cmd.arg("--target-dir").arg(&target);
            } else {
                cmd.env("CARGO_TARGET_DIR", &target);
            }
            cmd
        };
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        success(&mut run());
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&helper).unwrap().modified().unwrap(),
            original_mtime
        );
        let failed = run().output().unwrap();
        assert_eq!(failed.status.code(), Some(101), "{command} {failed:?}");
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("PermissionDenied"),
            "{failed:?}"
        );
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        success(&mut run());
        assert_eq!(p.count("build_stored"), 0, "{}", p.stats());
    }
}

fn physical_out_dir_project(whole: bool) -> Project {
    let p = Project {
        whole,
        ..Project::new()
    };
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            let out = std::fs::canonicalize(std::env::var_os("OUT_DIR").unwrap()).unwrap();
            println!("cargo:rustc-env=TARGET_PHYSICAL={}", out.display());
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{}", env!("TARGET_PHYSICAL")); }
           #[test] fn own_directory() {
               // A direct test may run from a private overlay. Compare the
               // script's value with the target selected for this invocation.
               let root = std::fs::canonicalize("target").unwrap().join("debug");
               assert!(std::path::Path::new(env!("TARGET_PHYSICAL")).starts_with(root));
           }"#,
    );
    p
}

fn verify_physical_out_dir(whole: bool, child: bool, test: bool) {
    let p = physical_out_dir_project(whole);
    let link = p.root.join("target");
    let target = if child {
        link.join("nested")
    } else {
        link.clone()
    };
    for place in ["one", "two", "two", "one"] {
        let dest = p.temp.path().join(place);
        fs::create_dir_all(&dest).unwrap();
        if link.is_symlink() {
            fs::remove_file(&link).unwrap();
        }
        std::os::unix::fs::symlink(&dest, &link).unwrap();
        let mut cmd = p.command();
        cmd.env("CARGO_TARGET_DIR", &target)
            .env("JATO_CACHE_SCRIPTS", "1")
            .env("CARGO_INCREMENTAL", "0");
        if test {
            success(cmd.args(["test", "-q", "-p", "app", "--bin", "app", "own_directory"]));
        } else {
            let out = success(cmd.args(["run", "-q"]));
            let text = String::from_utf8(out.stdout).unwrap();
            let root = fs::canonicalize(&target).unwrap();
            assert!(
                Path::new(text.trim()).starts_with(&root),
                "expected {root:?}, got {text:?}"
            );
        }
    }
}

// A compiler may use a configured path as data. A script may also
// canonicalize it, so the two spellings have to survive the same edit.
fn direct_target_project(setting: &str) -> (Project, PathBuf) {
    let p = physical_out_dir_project(true);
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    let target = p.root.join("pointer");
    if setting == "config" {
        write(
            p.root.join(".cargo/config.toml"),
            "[build]\ntarget-dir='pointer'\n",
        );
    }
    if setting != "CARGO_BUILD_TARGET_DIR" {
        let real = p.temp.path().join("first");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(real, &target).unwrap();
    }
    (p, target)
}

fn direct_target_command(p: &Project, target: &Path, setting: &str, args: &[&str]) -> Command {
    let mut cmd = p.command();
    cmd.env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .env("CARGO_INCREMENTAL", "0")
        .env("JATO_CACHE_TESTS", "0")
        .args(args);
    match setting {
        "config" => {}
        "--target-dir" => {
            cmd.arg(setting).arg(target);
        }
        _ => {
            cmd.env(setting, target);
        }
    }
    cmd
}

#[test]
fn a_fresh_target_under_a_link_or_parent_starts_observing_the_first_script() {
    if !observes() {
        return;
    }
    for mode in ["child", "parent"] {
        let (p, link) = direct_target_project("CARGO_TARGET_DIR");
        let target = if mode == "parent" {
            p.root.join("../out")
        } else {
            link.join("new/target")
        };
        fs::remove_file(p.root.join("src/main.rs")).unwrap();
        let file = p.root.join("src/lib.rs");
        write(&file, "pub const FIRST: &str = env!(\"OUT_DIR\");");
        assert!(!target.exists());
        let run = |args: &[&str]| {
            direct_target_command(&p, &target, "CARGO_TARGET_DIR", args)
                .env("JATO_CACHE_SCRIPTS", "1")
                .output()
                .unwrap()
        };
        let check = run(&["check", "-p", "app"]);
        assert!(check.status.success(), "{mode}: {check:?}");
        assert!(p.count("script_stored") > 0, "{mode}: {}", p.stats());
        let start = format!("{}/debug/", target.display());
        let physical = format!("{}/debug/", target.canonicalize().unwrap().display());
        let code = format!(
            r#"const fn begins(text: &str, wanted: &str) -> bool {{
                let a = text.as_bytes();
                let b = wanted.as_bytes();
                let mut i = 0;
                while i < b.len() {{
                    if i >= a.len() || a[i] != b[i] {{ return false; }}
                    i += 1;
                }}
                true
            }}
            const _: () = assert!(begins(env!("OUT_DIR"), {start:?}));
            const _: () = assert!(begins(env!("TARGET_PHYSICAL"), {physical:?}));"#
        );
        write(&file, &code);
        let args = ["diag", "--json", "--no-fallback", "src/lib.rs"];
        let edited = run(&args);
        assert!(edited.status.success(), "{mode}: {edited:?}");
        write(&file, &format!("{code}\nconst _: u8 = false;"));
        let bad = run(&args);
        assert_eq!(bad.status.code(), Some(1), "{mode}: {bad:?}");
        assert!(
            String::from_utf8_lossy(&bad.stdout).contains("E0308"),
            "{bad:?}"
        );
    }
}

#[test]
fn direct_tests_keep_both_out_dir_spellings_across_edits() {
    if !observes() {
        return;
    }
    for setting in ["CARGO_TARGET_DIR", "--target-dir", "CARGO_BUILD_TARGET_DIR"] {
        let (p, target) = direct_target_project(setting);
        for rev in 0..=2 {
            if rev == 2 && target.is_symlink() {
                let real = p.temp.path().join("second");
                fs::create_dir(&real).unwrap();
                fs::remove_file(&target).unwrap();
                std::os::unix::fs::symlink(real, &target).unwrap();
            }
            write(
                p.root.join("src/main.rs"),
                &format!(
                    r#"fn main() {{}}
                    #[test] fn see_target() {{
                        let configured = std::env::current_dir().unwrap().join("pointer");
                        let physical = configured.canonicalize().unwrap();
                        assert!(std::path::Path::new(env!("OUT_DIR")).starts_with(&configured));
                        assert!(std::path::Path::new(env!("TARGET_PHYSICAL")).starts_with(physical));
                        println!("revision {{}}", {rev});
                    }}"#
                ),
            );
            let ran = success(
                direct_target_command(
                    &p,
                    &target,
                    setting,
                    &["test", "-q", "-p", "app", "--bin", "app"],
                )
                .args(["see_target", "--", "--nocapture"]),
            );
            assert!(
                String::from_utf8_lossy(&ran.stdout).contains(&format!("revision {rev}")),
                "{setting} {ran:?}"
            );
        }
        assert!(p.count("direct_test_direct") > 0, "{setting} {}", p.stats());
    }
}

#[test]
fn direct_diagnostics_use_cargos_literal_target_paths() {
    if !observes() {
        return;
    }
    for setting in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "config"] {
        let (p, target) = direct_target_project(setting);
        fs::remove_file(p.root.join("src/main.rs")).unwrap();
        let source = p.root.join("src/lib.rs");
        write(&source, "pub fn original() {}");
        success(&mut direct_target_command(&p, &target, setting, &["check"]));
        // Under the old direct compiler the literal pointed to the
        // physical directory or to the unused default target. It accepted
        // a failing assertion and rejected the passing one.
        let physical = target.canonicalize().unwrap();
        let wrong = if target.is_symlink() {
            physical.clone()
        } else {
            p.root.join("target")
        };
        for (prefix, exit) in [(&wrong, 1), (&target, 0)] {
            write(
                &source,
                &format!(
                    r#"const fn has_prefix(path: &str, root: &str) -> bool {{
                    let bytes = path.as_bytes();
                    let prefix = root.as_bytes();
                    if bytes.len() <= prefix.len() || bytes[prefix.len()] != b'/' {{ return false; }}
                    let mut i = 0;
                    while i < prefix.len() {{
                        if bytes[i] != prefix[i] {{ return false; }}
                        i += 1;
                    }}
                    true
                }}
                const _: () = assert!(has_prefix(env!("OUT_DIR"), {prefix:?}), "wrong OUT_DIR");
                const _: () = assert!(has_prefix(env!("TARGET_PHYSICAL"), {physical:?}));"#
                ),
            );
            let result = direct_target_command(
                &p,
                &target,
                setting,
                &["diag", "--no-fallback", "--json", "src/lib.rs"],
            )
            .output()
            .unwrap();
            assert_eq!(result.status.code(), Some(exit), "{setting} {result:?}");
            if exit == 1 {
                assert!(
                    String::from_utf8_lossy(&result.stdout).contains("wrong OUT_DIR"),
                    "{result:?}"
                );
            }
        }
    }
}

#[test]
fn moving_a_target_link_during_lock_contention_leaves_the_new_destination_alone() {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    if !observes() {
        return;
    }
    let p = Project::whole();
    let link = p.root.join("target");
    let first = p.temp.path().join("first");
    let next = p.temp.path().join("next");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&next).unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    p.run(&["check", "-q"]);
    let gate = fs::OpenOptions::new()
        .write(true)
        .open(p.temp.path().join("cache/locks/targets.lock"))
        .unwrap();
    // SAFETY: this private lock file is open for writing at offset zero.
    assert_eq!(
        unsafe { libc::lockf(gate.as_raw_fd(), libc::F_TLOCK, 0) },
        0
    );
    let log = p.temp.path().join("wait.log");
    let mut child = p
        .command()
        .env("JATO_LOG", "debug")
        .args(["check", "-q"])
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !fs::read_to_string(&log)
        .unwrap()
        .contains("waiting for another jato build")
    {
        assert!(
            child.try_wait().unwrap().is_none() && start.elapsed() < Duration::from_secs(60),
            "{}",
            fs::read_to_string(&log).unwrap()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&next, &link).unwrap();
    drop(gate);
    let status = child.wait().unwrap();
    let events = fs::read_to_string(log).unwrap();
    assert!(
        !status.success() && events.contains("target directory changed"),
        "{events}"
    );
    assert!(fs::read_dir(&next).unwrap().next().is_none(), "{events}");
    p.run(&["check", "-q"]);
}

#[test]
fn moving_a_target_link_keeps_the_physical_out_dir_current() {
    if observes() {
        verify_physical_out_dir(true, false, false);
        verify_physical_out_dir(true, true, false);
    }
}

#[test]
fn moving_a_target_link_is_visible_to_scripts_and_compilers() {
    if observes() {
        verify_physical_out_dir(false, false, false);
    }
}

#[test]
fn moving_a_target_link_does_not_reuse_an_old_test_program() {
    if observes() {
        verify_physical_out_dir(true, false, true);
    }
}

#[test]
fn linked_targets_recheck_units_during_selection_without_whole_builds() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let physical = p.temp.path().join("physical storage");
    fs::create_dir(&physical).unwrap();
    std::os::unix::fs::symlink(&physical, p.root.join("target")).unwrap();
    let run = || {
        let mut cmd = p.command();
        cmd.args(["run", "-q"]);
        cmd
    };
    // A populated external target without an owner stamp needs verification.
    assert_eq!(
        success(run().env("JATO_DISABLE", "1")).stdout,
        b"one:none\n"
    );
    assert_eq!(success(&mut run()).stdout, b"one:none\n");
    let input = p.root.join("leaf/src/text file");
    write(&input, "two");
    make_old(&input);
    assert_eq!(success(&mut run()).stdout, b"two:none\n");
    let why = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
    assert!(
        why.contains("rechecking Cargo fingerprints during selection"),
        "{why}"
    );
    assert_eq!(p.count("build_stored"), 0);
}

fn mark_legacy_target(p: &Project) {
    let previous = if cfg!(target_arch = "aarch64") {
        ".jato-builds-v18-arm64"
    } else {
        ".jato-builds-v18"
    };
    write(p.root.join("target").join(previous), "");
}

#[test]
fn escaped_target_links_use_cargos_spelling_for_verification() {
    if !observes() {
        return;
    }
    for whole in [true, false] {
        let p = Project {
            whole,
            ..Project::new()
        };
        let physical = p.temp.path().join("build storage");
        fs::create_dir(&physical).unwrap();
        let alias = p.root.join("my output");
        std::os::unix::fs::symlink(&physical, &alias).unwrap();
        let target = alias.join("local");
        let run = || {
            success(
                p.command()
                    .env("CARGO_TARGET_DIR", &target)
                    .args(["run", "-q"]),
            )
            .stdout
        };
        assert_eq!(run(), b"one:none\n");
        assert_eq!(run(), b"one:none\n");
        let file = p.root.join("leaf/src/text file");
        write(&file, "new");
        make_old(&file);
        assert_eq!(run(), b"new:none\n");
        let why = success(
            p.command()
                .args(["why", "--target-dir"])
                .arg(physical.join("local")),
        );
        let why = String::from_utf8(why.stdout).unwrap();
        assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
        assert!(
            why.contains("target whose path cannot be relocated"),
            "{why}"
        );
        assert_eq!(p.count("build_stored"), 0);
    }
}

#[test]
fn compiler_only_runs_verify_targets_from_before_compiler_dependency_tracking() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let args = ["run", "-q"];
    let old = success(p.command().env("JATO_DISABLE", "1").args(args));
    assert_eq!(old.stdout, b"one:none\n");
    mark_legacy_target(&p);
    let file = p.root.join("leaf/src/text file");
    write(&file, "current");
    make_old(&file);
    assert_eq!(p.run(&args).stdout, b"current:none\n");
    assert_eq!(p.count("build_stored"), 0);
}

#[test]
fn freshness_retry_never_unlinks_through_a_linked_unit_or_marker() {
    if !observes() {
        return;
    }
    use std::os::unix::fs::{MetadataExt, symlink};
    for directory in [false, true] {
        let p = Project::whole();
        let args = ["test", "--no-run", "-q"];
        success(p.command().env("JATO_DISABLE", "1").args(args));
        let target = p.root.join("target");
        let rel = files_of(&target)
            .into_iter()
            .find(|p| p.ends_with("dep-lib-leaf"))
            .unwrap();
        let marker = target.join(&rel);
        let before = fs::File::open(&marker).unwrap();
        let link = if directory {
            marker.parent().unwrap()
        } else {
            marker.as_path()
        };
        // It still looks like a Cargo marker when canonicalized, but the
        // other profile lies outside the selected unit's Cargo lock.
        let sibling = target
            .join("other")
            .join(link.strip_prefix(&target).unwrap());
        fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        fs::rename(link, &sibling).unwrap();
        symlink(sibling, link).unwrap();
        let out = p
            .command()
            .env("JATO_EARLY_RECHECK", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("invalidating") && stderr.contains("dep-lib-leaf"),
            "{stderr}"
        );
        assert!(link.is_symlink());
        assert_eq!(
            before.metadata().unwrap().ino(),
            fs::metadata(&marker).unwrap().ino()
        );
        assert_eq!(p.count("build_stored"), 0);
    }
}

#[test]
fn compiler_only_checks_retry_unverified_units_without_repeating_json() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let args = ["check", "-p", "leaf", "--message-format=json"];
    success(p.command().env("JATO_DISABLE", "1").args(args));
    mark_legacy_target(&p);
    let output = success(p.command().env("JATO_EARLY_RECHECK", "0").args(args));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.matches("compiler-artifact").count(), 1, "{stdout}");
    assert_eq!(stdout.matches("build-finished").count(), 1, "{stdout}");
    assert_eq!(p.count("build_doubted"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 0);
    let src = p.root.join("leaf/src/lib.rs");
    write(&src, "compile_error!(\"fresh check\");");
    make_old(&src);
    let out = p
        .command()
        .env("JATO_EARLY_RECHECK", "0")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(101), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("fresh check"), "{stdout}");
    assert_eq!(stdout.matches("build-finished").count(), 1, "{stdout}");
}

#[test]
fn escaped_targets_recheck_old_edits_before_running_the_program() {
    if !observes() {
        return;
    }
    for whole in [true, false] {
        let p = Project {
            whole,
            ..Project::named("checkout with spaces")
        };
        let run = || success(p.command().args(["run", "-q"])).stdout;
        assert_eq!(run(), b"one:none\n");
        let input = p.root.join("leaf/src/text file");
        write(&input, "two");
        make_old(&input);
        assert_eq!(run(), b"two:none\n");
        let report = success(p.command().args(["why", "--target-dir", "target"]));
        let why = String::from_utf8(report.stdout).unwrap();
        assert!(
            why.contains("target whose path cannot be relocated"),
            "{why}"
        );
        assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
    }
}

#[test]
fn an_unavailable_target_lock_cannot_bypass_shared_target_verification() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let target = p.temp.path().join("external");
    success(
        p.command()
            .env("CARGO_TARGET_DIR", &target)
            .env("JATO_DISABLE", "1")
            .arg("build"),
    );
    fs::create_dir_all(p.temp.path().join("cache/locks/targets.lock")).unwrap();
    let out = p
        .command()
        .env("CARGO_TARGET_DIR", &target)
        .args(["run", "-q"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot lock the target"),
        "{out:?}"
    );
    assert!(out.stdout.is_empty(), "{out:?}");
}

#[test]
fn escaped_targets_require_the_lock_before_forcing_a_recheck() {
    if !observes() {
        return;
    }
    let p = Project::named("with spaces");
    fs::create_dir_all(p.temp.path().join("cache/locks/targets.lock")).unwrap();
    let result = p.command().arg("build").output().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("cannot lock the target"),
        "{result:?}"
    );
    assert!(!p.root.join("target/debug").exists());
}

#[test]
fn a_path_cargo_must_escape_keeps_its_results_where_they_were_made() {
    for mode in ["0", "1"] {
        let p = Project::named("project with spaces");
        let run = |root: &Path| {
            success(
                p.command_in(root)
                    .env("JATO_ACCELERATE", mode)
                    .args(["run", "-q"]),
            )
            .stdout
        };
        assert_eq!(run(&p.root), b"one:none\n");
        p.clean();
        let (hits, misses) = p.during(|| assert_eq!(run(&p.root), b"one:none\n"));
        if observes() {
            assert_eq!((hits, misses), (2, 0), "{}", p.stats());
        }
        write(p.root.join("leaf/src/text file"), "two");
        assert_eq!(run(&p.root), b"two:none\n");
        let copy = p.temp.path().join("another checkout with spaces");
        populate(&copy);
        write(copy.join("leaf/src/text file"), "three");
        assert_eq!(run(&copy), b"three:none\n");
        assert_eq!(p.count("state_variant_saved"), 0);
        assert_eq!(p.count("state_warm_given"), 0);
    }
}

/// A project in `dir/ws` that takes a crate from beside itself, `dir/shared`,
/// which says `said`.
fn beside(dir: &Path, said: &str) -> PathBuf {
    let root = dir.join("ws");
    write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nshared={path='../shared'}\n",
    );
    write(
        root.join("src/main.rs"),
        "fn main() { println!(\"{}\", shared::said()); }",
    );
    write(
        dir.join("shared/Cargo.toml"),
        "[package]\nname='shared'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        dir.join("shared/src/lib.rs"),
        &format!("pub fn said() -> &'static str {{ {said:?} }}"),
    );
    root
}

#[test]
fn a_crate_beside_a_checkout_is_looked_at_beside_each_checkout() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let binary = |root: &Path| {
        let out = Command::new(root.join("target/debug/app"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let first = beside(&p.temp.path().join("first"), "one");
    success(p.command_in(&first).args(["build"]));
    assert_eq!(binary(&first), "one\n");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let lock = fs::read(first.join("Cargo.lock")).unwrap();
    let copy = |name: &str, said: &str| {
        let root = beside(&p.temp.path().join(name), said);
        fs::write(root.join("Cargo.lock"), &lock).unwrap();
        root
    };
    // A checkout with the same crate beside it is the same build.
    let same = copy("same", "one");
    success(p.command_in(&same).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(binary(&same), "one\n");
    // One with another crate beside it is not, though the first
    // checkout's neighbour is still as it was.
    let other = copy("other", "two");
    success(p.command_in(&other).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(binary(&other), "two\n");
}

#[test]
fn a_file_included_from_beside_a_checkout_is_looked_at_beside_each_checkout() {
    let p = Project::named("first/checkout");
    // A crate that takes a file from outside its workspace.
    let outside = |root: &Path, motto: &str| {
        write(
            root.join("src/main.rs"),
            "fn main() { println!(\"{} {}\", leaf::value(), include_str!(\"../../motto.txt\")); }",
        );
        write(root.parent().unwrap().join("motto.txt"), motto);
    };
    outside(&p.root, "onward");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none onward\n");
    let copy = |name: &str, motto: &str| {
        let root = p.temp.path().join(name).join("checkout");
        populate(&root);
        outside(&root, motto);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        root
    };
    // Where the file says something else the crate is compiled, though
    // the file beside the first checkout is as it was.
    let second = copy("second", "sideways");
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&second).args(["run", "-q"]));
        assert_eq!(out.stdout, b"one:none sideways\n");
    });
    assert_eq!((hits, misses), (1, 1), "{}", p.stats());
    // Where it says the same, the result is the same.
    let third = copy("third", "onward");
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&third).args(["run", "-q"]));
        assert_eq!(out.stdout, b"one:none onward\n");
    });
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
}

#[test]
fn settings_above_a_checkout_are_looked_for_above_each_checkout() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    let copy = |root: &Path| {
        populate(root);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    };
    // A checkout further down, with nothing new above it, is given the
    // build.
    let plain = p.temp.path().join("plain/further/down/checkout");
    copy(&plain);
    success(p.command_in(&plain).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // One below a directory with settings for Cargo is another build.
    let set = p.temp.path().join("set/further/checkout");
    copy(&set);
    write(
        p.temp.path().join("set/.cargo/config.toml"),
        "[env]\nLEAF_ENV = \"from above\"\n",
    );
    assert_eq!(
        success(p.command_in(&set).args(["run", "-q"])).stdout,
        b"one:from above\n"
    );
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

/// A program finds what it keeps for the person in the home directory by
/// the home directory's name: git its `.gitconfig`, a tool the settings
/// it reads. From a checkout further down, the same steps up would lead
/// somewhere else, and nothing took them.
#[test]
fn settings_kept_in_the_home_directory_are_found_there_from_any_checkout() {
    if !observes() {
        return;
    }
    let p = Project {
        whole: true,
        ..Project::named("home/app")
    };
    let home = p.temp.path().join("home");
    let at_home = |root: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("HOME", &home);
        // The toolchains stay where they are.
        if std::env::var_os("RUSTUP_HOME").is_none()
            && let Some(real) = std::env::var_os("HOME")
        {
            cmd.env("RUSTUP_HOME", Path::new(&real).join(".rustup"));
        }
        cmd
    };
    let script = |root: &Path| {
        write(
            root.join("leaf/build.rs"),
            r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let home = std::env::var("HOME").unwrap();
    let kept = std::fs::read_to_string(format!("{home}/.leafrc")).unwrap_or_default();
    println!("cargo:rustc-env=LEAF_ENV={}", kept.trim());
}
"#,
        );
    };
    script(&p.root);
    write(home.join(".leafrc"), "kept\n");
    assert_eq!(
        success(at_home(&p.root).args(["run", "-q"])).stdout,
        b"one:kept\n"
    );
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let copy = |root: &Path| {
        populate(root);
        script(root);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    };
    // Further down in the home directory, and outside it.
    let down = home.join("work/further/down/app");
    copy(&down);
    assert_eq!(
        success(at_home(&down).args(["run", "-q"])).stdout,
        b"one:kept\n"
    );
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    let outside = p.temp.path().join("elsewhere/app");
    copy(&outside);
    assert_eq!(
        success(at_home(&outside).args(["run", "-q"])).stdout,
        b"one:kept\n"
    );
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    // What is kept there is still what the build read.
    write(home.join(".leafrc"), "new\n");
    let other = home.join("other/app");
    copy(&other);
    assert_eq!(
        success(at_home(&other).args(["run", "-q"])).stdout,
        b"one:new\n"
    );
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
}

#[test]
fn a_directory_named_like_one_at_the_top_of_the_filesystem_was_not_searched_for() {
    if !observes() {
        return;
    }
    // Every program looks in `/lib`. A crate kept in `lib` does not make
    // that a search for `lib` in each directory above the workspace, which
    // would have had to look in the ones between as well.
    let p = Project::whole();
    fs::rename(p.root.join("leaf"), p.root.join("lib")).unwrap();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='lib'}\n",
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn a_build_is_put_back_after_the_checkout_that_made_it_is_gone() {
    if !observes() {
        return;
    }
    // Cargo asks about every directory on the way to a workspace. A
    // build made in one that has since been deleted, with the directory
    // it was in, is none the worse for that.
    let p = Project::whole();
    let first = p.temp.path().join("first/deep/checkout");
    populate(&first);
    let out = success(p.command_in(&first).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    let second = p.temp.path().join("second/checkout");
    populate(&second);
    fs::copy(first.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    fs::remove_dir_all(p.temp.path().join("first")).unwrap();
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

/// Whether git is installed.
fn has_git() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Run git in `dir` as someone with a name, whatever this machine's own
/// settings for git are.
fn git(dir: &Path, args: &[&str]) {
    success(
        Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args([
                "-c",
                "user.name=Jato",
                "-c",
                "user.email=jato@example.invalid",
            ])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args),
    );
}

/// Make `p` a repository with everything committed, and give its root
/// package a build script that names no inputs: Cargo then asks git which
/// files the package has, to compare their times.
fn commit_all(p: &Project) {
    write(p.root.join("build.rs"), "fn main() {}\n");
    write(p.root.join(".gitignore"), "/target\n");
    p.run(&["cargo", "generate-lockfile"]);
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "-A"]);
    git(&p.root, &["commit", "-q", "-m", "first"]);
}

#[test]
fn a_build_is_put_back_in_another_worktree_and_after_a_commit() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::whole();
    commit_all(&p);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 0, "{}", p.stats());
    // What git keeps about the repository changes with a commit, with the
    // branch, and when it only looks. The files that were built do not.
    git(&p.root, &["commit", "-q", "--allow-empty", "-m", "nothing"]);
    git(&p.root, &["checkout", "-q", "-b", "topic"]);
    git(&p.root, &["status"]);
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // A worktree keeps its part of the repository somewhere else, under
    // the first checkout, and has a file where that has a directory.
    let tree = p.temp.path().join("trees/second");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            tree.to_str().unwrap(),
        ],
    );
    let out = success(p.command_in(&tree).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    // A clone is a repository of its own.
    let clone = p.temp.path().join("clone");
    git(
        p.temp.path(),
        &["clone", "-q", p.root.to_str().unwrap(), "clone"],
    );
    let out = success(p.command_in(&clone).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 3, "{}", p.stats());
    // So is a worktree of a repository that has no files checked out.
    let bare = p.temp.path().join("bare.git");
    git(
        p.temp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            p.root.to_str().unwrap(),
            "bare.git",
        ],
    );
    let third = p.temp.path().join("third");
    git(
        &bare,
        &["worktree", "add", "-q", third.to_str().unwrap(), "topic"],
    );
    let out = success(p.command_in(&third).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 4, "{}", p.stats());
    // What is committed in one worktree and built there from nothing is
    // found by the next one to check it out.
    edit_leaf(&tree, "two");
    git(&tree, &["commit", "-q", "-a", "-m", "second"]);
    success(p.command_in(&tree).args(["cargo", "clean"]));
    let out = success(p.command_in(&tree).args(["run", "-q"]));
    assert_eq!(out.stdout, b"two\n");
    assert_eq!(p.count("build_hit"), 4, "{}", p.stats());
    git(&p.root, &["checkout", "-q", "--detach", "other"]);
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"two\n");
    assert_eq!(p.count("build_hit"), 5, "{}", p.stats());
}

#[test]
fn cargo_discovers_a_directory_target_replacing_an_extensionless_file() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let entry = p.root.join("src/bin/extra");
    write(&entry, "notes");
    let check = ["check", "--workspace"];
    let diag = ["diag", "--json", "--workspace"];
    p.run(&check);
    p.run(&check);
    assert!(p.count("build_hit") > 0, "{}", p.stats());
    p.run(&diag);
    p.run(&diag);
    // Cargo can learn that extra is a file from the parent directory
    // without opening it. Keep the spelling of every name in src/bin.
    fs::remove_file(&entry).unwrap();
    write(
        entry.join("main.rs"),
        r#"fn main(){compile_error!("new binary");}"#,
    );
    let result = output_retry_etxtbsy(p.command().args(diag));
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_ne!(report["compiler_check"], "passed", "{report}");
    assert!(!result.status.success(), "{result:?}");
    let result = output_retry_etxtbsy(p.command().args(check));
    assert_eq!(result.status.code(), Some(101), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("new binary"),
        "{result:?}"
    );
}

#[test]
fn a_build_script_can_branch_on_directory_entry_types_without_stat() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let entry = p.root.join("notes/item");
    write(&entry, "");
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        let entry=std::fs::read_dir("notes").unwrap().next().unwrap().unwrap();
        let kind=if entry.file_type().unwrap().is_dir() {"dir"} else {"file"};
        println!("cargo:rustc-env=ENTRY_KIND={kind}");
    }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){println!("{}",env!("ENTRY_KIND"));}"#,
    );
    let run = || p.run(&["run", "-q"]).stdout;
    assert_eq!(run(), b"file\n");
    p.clean();
    assert_eq!(run(), b"file\n");
    p.clean();
    fs::remove_file(&entry).unwrap();
    fs::create_dir(&entry).unwrap();
    assert_eq!(run(), b"dir\n");
}

#[test]
fn what_cargo_passes_over_in_a_directory_it_lists_keeps_no_build_away() {
    if !observes() || !has_git() {
        return;
    }
    // To ask git for the files of a package, Cargo lists the top of the
    // repository and the directories of the package. It takes nothing from
    // the names there: not from a file git does not track, not from the
    // directory an earlier build was made in.
    let p = Project::whole();
    commit_all(&p);
    // The build script asks where its package really is, as one does that
    // goes on to read files beside it. That is a question about each
    // directory on the way, and no look at what they hold.
    write(
        p.root.join("build.rs"),
        r#"fn main() {
    let here = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let real = std::fs::canonicalize(format!("{here}/leaf/..")).unwrap();
    assert!(std::fs::metadata(&real).unwrap().is_dir());
}
"#,
    );
    git(&p.root, &["commit", "-q", "-a", "-m", "ask"]);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    let tree = p.temp.path().join("trees/second");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            tree.to_str().unwrap(),
        ],
    );
    write(tree.join("notes.txt"), "to self");
    write(tree.join("scratch/more/notes.txt"), "to self");
    write(tree.join("leaf/src/.swap"), "");
    let out = success(p.command_in(&tree).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // Another target directory, with the first still where it was.
    let elsewhere = p.temp.path().join("another-target");
    let out = success(
        p.command()
            .env("CARGO_TARGET_DIR", &elsewhere)
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    // A copy that is no repository at all: Cargo lists other directories
    // there, for the same files.
    let export = p.temp.path().join("export");
    fs::create_dir_all(&export).unwrap();
    let archive = success(
        Command::new("git")
            .current_dir(&p.root)
            .args(["archive", "HEAD"]),
    );
    let mut unpack = Command::new("tar")
        .current_dir(&export)
        .arg("-x")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(unpack.stdin.as_mut().unwrap(), &archive.stdout).unwrap();
    assert!(unpack.wait_with_output().unwrap().status.success());
    let out = success(p.command_in(&export).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 3, "{}", p.stats());
}

#[test]
fn a_package_added_where_a_workspace_looks_for_packages_is_built() {
    if !observes() {
        return;
    }
    // A workspace that finds its packages by a pattern.
    let p = Project::whole();
    let ready = |root: &Path| {
        fs::remove_dir_all(root.join("src")).unwrap();
        write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\n    # Wherever they are.\n    \"crates/*\",\n]\n",
        );
        write(
            root.join("crates/first/Cargo.toml"),
            "[package]\nname='first'\nversion='0.1.0'\nedition='2021'\n",
        );
        write(root.join("crates/first/src/main.rs"), "fn main() {}");
    };
    let package = |root: &Path, at: &str, name: &str| {
        write(
            root.join(at).join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(root.join(at).join("src/main.rs"), "fn main() {}");
    };
    ready(&p.root);
    p.run(&["build"]);
    assert!(p.root.join("target/debug/first").exists());
    let copy = |name: &str| {
        let root = p.temp.path().join(name).join("checkout");
        populate(&root);
        ready(&root);
        root
    };
    // The same again is put back.
    let same = copy("same");
    fs::copy(p.root.join("Cargo.lock"), same.join("Cargo.lock")).unwrap();
    success(p.command_in(&same).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // A package beside the first one, before Cargo has had a chance to
    // put it in the lock file.
    let second = copy("second");
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    package(&second, "crates/second", "second");
    success(p.command_in(&second).args(["build"]));
    assert!(second.join("target/debug/second").exists());
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn a_build_cargo_makes_for_one_of_its_subcommands_is_cargo_s_own() {
    if !observes() || !has_git() {
        return;
    }
    // For clippy, Cargo turns into a small program of clippy's that starts
    // Cargo again. That Cargo reads the repository and lists directories
    // like any other, and what it starts as compilers are its own.
    // Only with the toolchain's own clippy: another toolchain's, found
    // along PATH, would compile with another compiler.
    if !Path::new(env!("CARGO"))
        .with_file_name("clippy-driver")
        .exists()
    {
        return;
    }
    let p = Project::whole();
    commit_all(&p);
    success(p.command().args(["clippy"]));
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let tree = p.temp.path().join("trees/second");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            tree.to_str().unwrap(),
        ],
    );
    write(tree.join("notes.txt"), "to self");
    success(p.command_in(&tree).args(["clippy"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // And a worktree with a change starts from that build.
    let third = p.temp.path().join("trees/third");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "more",
            third.to_str().unwrap(),
        ],
    );
    edit_leaf(&third, "two");
    make_old(&third.join("leaf/src/value.rs"));
    success(p.command_in(&third).args(["clippy"]));
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
}

#[test]
fn a_build_in_a_target_made_without_jato_is_said_to_be_of_use_only_there() {
    if !observes() {
        return;
    }
    // Someone who has been building with Cargo alone starts using Jato.
    // Cargo finds everything in the target directory up to date, and
    // nothing is compiled that Jato could keep.
    let p = Project::whole();
    success(
        p.command()
            .env("JATO_DISABLE", "1")
            .args(["cargo", "build"]),
    );
    let log = p.temp.path().join("note.log");
    let run = |path: &Path| success(p.command_in(path).env("JATO_LOG", &log).args(["run", "-q"]));
    assert_eq!(run(&p.root).stdout, b"one:none\n");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let said = p.stats()["only_there"][1].as_str().map(str::to_owned);
    let said = said.unwrap_or_default();
    assert!(said.contains("pre-existing target"), "{said}");
    let why_target =
        || String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    let original = why_target();
    let requirements = original
        .lines()
        .find(|line| line.contains("whole-build prerequisites"))
        .expect(&original);
    assert!(
        requirements.contains(" example=") && !requirements.contains("target_files=0"),
        "{original}"
    );
    let shown = String::from_utf8(p.run(&["stats"]).stdout).unwrap();
    assert!(
        shown.contains("requires pre-existing target files"),
        "{shown}"
    );
    // Another checkout gets nothing from it, and makes a build that any
    // checkout can have.
    let second = p.temp.path().join("second/checkout");
    populate(&second);
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    let out = run(&second);
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 0, "{}", p.stats());
    assert!(p.stats()["only_there"].is_null(), "{}", p.stats());
    let trace = fs::read_to_string(&log).unwrap();
    assert!(
        trace.contains("[index-writer] operation=publish "),
        "{trace}"
    );
    assert!(
        !trace.contains("[index-writer] operation=build_note "),
        "a successful build queued a second writer"
    );
    assert_eq!(why_target(), original);
    let fresh = success(
        p.command_in(&second)
            .args(["why", "--target-dir", "target"]),
    );
    assert!(
        String::from_utf8(fresh.stdout)
            .unwrap()
            .contains("whole-build prerequisites target_files=0")
    );
    let third = p.temp.path().join("third/checkout");
    populate(&third);
    fs::copy(p.root.join("Cargo.lock"), third.join("Cargo.lock")).unwrap();
    let out = success(p.command_in(&third).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn creating_and_removing_a_fixture_requires_the_name_to_stay_free() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("src/lib.rs"),
        r#"#[test] fn reserve() {
            use std::fs;
            use std::ffi::c_char;
            fs::File::create_new("new").unwrap();
            fs::remove_file("new").unwrap();
            fs::create_dir("dir").unwrap();
            fs::remove_dir("dir").unwrap();
            std::os::unix::fs::symlink("missing", "soft").unwrap();
            fs::remove_file("soft").unwrap();
            fs::write("from", "temporary").unwrap();
            let linked = fs::hard_link("from", "hard");
            if linked.is_ok() { fs::remove_file("hard").unwrap(); }
            if linked.is_err() { fs::remove_file("from").unwrap(); }
            linked.unwrap();
            unsafe extern "C" {
                fn renameat2(fd: i32, old: *const c_char, to: i32, new: *const c_char, flags: u32) -> i32;
            }
            let moved = unsafe { renameat2(-100, c"from".as_ptr(), -100, c"moved".as_ptr(), 1) };
            fs::remove_file(if moved == 0 { "moved" } else { "from" }).unwrap();
            assert_eq!(moved, 0);
            assert!(!std::path::Path::new("probe").exists());
            fs::write("probe", "temporary").unwrap();
            fs::remove_file("probe").unwrap();
            // A write-only open without create cannot make a file.
            assert!(fs::OpenOptions::new().write(true).open("update").is_err());
            fs::write("update", "temporary").unwrap();
            fs::remove_file("update").unwrap();
        }"#,
    );
    let run = || {
        p.command()
            .env("JATO_CACHE_TESTS", "1")
            .args(["test", "--lib"])
            .output()
            .unwrap()
    };
    assert!(run().status.success());
    assert!(run().status.success());
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
    for name in ["new", "dir", "soft", "hard", "moved", "probe", "update"] {
        let path = p.root.join(name);
        write(&path, "kept");
        let out = run();
        assert_eq!(out.status.code(), Some(101), "{name} {out:?}");
        assert_eq!(p.count("test_hit"), 1, "{name} {}", p.stats());
        assert_eq!(fs::read(&path).unwrap(), b"kept");
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn a_temporary_file_does_not_erase_the_scripts_failed_open() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            use std::fs;
            println!("cargo:rerun-if-changed=build.rs");
            let existed = fs::OpenOptions::new().append(true).open("data").is_ok();
            if !existed {
                fs::write("data", "temporary").unwrap();
                fs::remove_file("data").unwrap();
            }
            println!("cargo:rustc-env=EXISTED={existed}");
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){println!("{}",env!("EXISTED"));}"#,
    );
    let run = || success(p.command().args(["run", "-q"]));
    assert_eq!(run().stdout, b"false\n");
    p.clean();
    write(p.root.join("data"), "fixture");
    assert_eq!(run().stdout, b"true\n");
    assert_eq!(fs::read(p.root.join("data")).unwrap(), b"fixture");
}

#[test]
fn a_cached_test_needs_the_same_socket_names_to_be_free() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener};
    if !observes() {
        return;
    }
    let p = Project::whole();
    let name = format!(
        "reserve-{}",
        p.temp.path().file_name().unwrap().to_string_lossy()
    );
    let addr = SocketAddr::from_abstract_name(&name).unwrap();
    write(
        p.root.join("src/lib.rs"),
        r#"#[test] fn reserve() {
            use std::os::linux::net::SocketAddrExt;
            use std::os::unix::net::{SocketAddr, UnixListener};
            let name = std::env::var("SOCKET_NAME").unwrap();
            let addr = SocketAddr::from_abstract_name(&name).unwrap();
            let _first = UnixListener::bind_addr(&addr).unwrap();
            let _second = UnixListener::bind("probe.sock").unwrap();
            std::fs::remove_file("probe.sock").unwrap();
        }"#,
    );
    let run = || {
        p.command()
            .env("SOCKET_NAME", &name)
            .env("JATO_TEST_BACKOFF", "0")
            .args(["test", "--lib"])
            .output()
            .unwrap()
    };
    assert!(run().status.success());
    assert!(run().status.success());
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
    let listener = UnixListener::bind_addr(&addr).unwrap();
    let busy = run();
    assert_eq!(busy.status.code(), Some(101), "{busy:?}");
    drop(listener);
    let file = p.root.join("probe.sock");
    write(&file, "fixture");
    let occupied = run();
    assert_eq!(occupied.status.code(), Some(101), "{occupied:?}");
    assert_eq!(fs::read(file).unwrap(), b"fixture");
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
}

#[test]
fn a_test_must_resend_datagrams_and_messages_to_a_jato_named_service() {
    use std::io::Read;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener};
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("src/lib.rs"),
        r#"use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram, UnixStream};
        use std::io::Write;
        fn receiver() -> SocketAddr {
            SocketAddr::from_abstract_name(std::env::var("RECEIVER").unwrap()).unwrap()
        }
        #[test] fn datagram() {
            UnixDatagram::unbound().unwrap().send_to_addr(b"ok", &receiver()).unwrap();
        }
        #[test] fn pair() {
            let (a, _b) = UnixDatagram::pair().unwrap();
            a.send_to_addr(b"ok", &receiver()).unwrap();
        }
        #[test] fn stream() {
            UnixStream::connect_addr(&receiver()).unwrap().write_all(b"ok").unwrap();
        }"#,
    );
    let suffix = p.temp.path().file_name().unwrap().to_string_lossy();
    let send = |which: &str, name: &str| {
        success(
            p.command()
                .env("JATO_TEST_BACKOFF", "0")
                .env("RECEIVER", name)
                .args(["test", "--lib", which, "--", "--exact"]),
        );
        assert_eq!(p.count("test_hit"), 0, "{which} {}", p.stats());
    };
    for which in ["datagram", "pair", "stream"] {
        let name = format!("jato-external-{which}-{suffix}");
        let addr = SocketAddr::from_abstract_name(&name).unwrap();
        if which == "stream" {
            let listener = UnixListener::bind_addr(&addr).unwrap();
            listener.set_nonblocking(true).unwrap();
            for _ in 0..2 {
                send(which, &name);
                let (mut conn, _) = listener.accept().unwrap();
                let mut buf = [0; 2];
                conn.read_exact(&mut buf).unwrap();
                assert_eq!(&buf, b"ok");
            }
        } else {
            let receiver = UnixDatagram::bind_addr(&addr).unwrap();
            receiver.set_nonblocking(true).unwrap();
            for _ in 0..2 {
                send(which, &name);
                let mut buf = [0; 8];
                let len = receiver.recv(&mut buf).unwrap();
                assert_eq!(&buf[..len], b"ok");
            }
        }
    }
}

#[test]
fn binding_a_udp_port_without_connecting_is_still_network_use() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("src/lib.rs"),
        r#"#[test] fn send() {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.send_to(b"ok", std::env::var("RECEIVER").unwrap()).unwrap();
        }"#,
    );
    let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    receiver.set_nonblocking(true).unwrap();
    for n in 1..=2 {
        success(
            p.command()
                .env("JATO_TEST_BACKOFF", "0")
                .env("RECEIVER", receiver.local_addr().unwrap().to_string())
                .args(["test", "--lib"]),
        );
        assert_eq!(p.count("test_hit"), 0, "{}", p.stats());
        assert_eq!(p.count("test_network"), n, "{}", p.stats());
        let mut bytes = [0; 8];
        let len = receiver.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..len], b"ok");
    }
}

#[test]
fn a_borrowed_build_retains_exclusive_script_directory_conditions() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            let dir=std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("generated");
            let created=std::fs::create_dir(&dir).is_ok();
            std::fs::write(dir.join("flag"),"payload").unwrap();
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=CREATED={created}");
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){print!("{}",env!("CREATED"));}"#,
    );
    let target = p.root.join("target");
    let run = |args: &[&str]| {
        p.run(args);
        success(&mut Command::new(target.join("debug/app"))).stdout
    };
    let initial = ["build"];
    let other = ["build", "-p", "app"];
    assert_eq!(run(&initial), b"true");
    let dir = ignore::WalkBuilder::new(&target)
        .standard_filters(false)
        .build()
        .flatten()
        .find(|e| e.file_name() == "generated" && e.path().join("flag").is_file())
        .unwrap()
        .into_path();
    // A real Cargo invocation with another selection may keep the
    // applied script run. The resulting record still needs its condition.
    let stored = p.count("build_stored");
    assert_eq!(run(&other), b"true");
    assert_eq!(p.count("build_stored"), stored + 1);
    p.clean();
    let hits = p.count("build_hit");
    assert_eq!(run(&other), b"true");
    assert_eq!(p.count("build_hit"), hits + 1);
    for args in [other.as_slice(), initial.as_slice()] {
        p.clean();
        // A new target with even the exact same file below that name
        // has no run marker. Cargo must see the directory already there.
        write(dir.join("flag"), "payload");
        assert_eq!(run(args), b"false");
    }
    // In the other direction, creating a file *inside* an existing
    // directory must not erase the script's observation of the directory.
    for (whole, scripts) in [("1", "1"), ("0", "1"), ("1", "0")] {
        let cache = p.temp.path().join(format!("present-{whole}-{scripts}"));
        for present in [true, false] {
            p.clean();
            if present {
                fs::create_dir_all(&dir).unwrap();
            }
            success(
                p.command()
                    .env("JATO_CACHE_DIR", &cache)
                    .env("JATO_WHOLE_BUILDS", whole)
                    .env("JATO_CACHE_SCRIPTS", scripts)
                    .env("JATO_NEAR", "0")
                    .args(initial),
            );
            let app = success(&mut Command::new(target.join("debug/app")));
            assert_eq!(
                app.stdout,
                (!present).to_string().as_bytes(),
                "{whole}/{scripts}"
            );
        }
    }
}

#[test]
fn an_exclusive_script_output_is_not_interchangeable_with_an_existing_copy() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main(){
        use std::io::Write;
        println!("cargo:rerun-if-changed=build.rs");
        let file=std::fs::File::create_new("target/fixture");
        println!("cargo:rustc-env=CREATED={}",file.is_ok());
        if let Ok(mut f)=file { f.write_all(b"generated").unwrap(); }
    }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){println!("{}",env!("CREATED"));}"#,
    );
    let target = p.root.join("target");
    for (i, before) in [None, Some("generated"), Some("different"), None]
        .into_iter()
        .enumerate()
    {
        if i > 0 {
            fs::rename(&target, p.temp.path().join(format!("old-{i}"))).unwrap();
        }
        if let Some(text) = before {
            write(target.join("fixture"), text);
        }
        success(p.command().env("JATO_NEAR", "0").arg("build"));
        let out = success(&mut Command::new(target.join("debug/app")));
        assert_eq!(
            out.stdout,
            format!("{}\n", before.is_none()).as_bytes(),
            "{i} {}",
            p.stats()
        );
        assert_eq!(
            fs::read_to_string(target.join("fixture")).unwrap(),
            before.unwrap_or("generated")
        );
    }
}

#[test]
fn a_macro_can_branch_on_creating_a_temporary_directory() {
    if !observes() {
        return;
    }
    let p = Project::new();
    add_macros(&p.root);
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='macros'}\n",
    );
    write(
        p.root.join("macros/src/lib.rs"),
        r#"use proc_macro::TokenStream;
        #[proc_macro]
        pub fn fresh(_: TokenStream) -> TokenStream {
            let made=std::fs::create_dir("fixture").is_ok();
            if made {std::fs::remove_dir("fixture").unwrap();}
            made.to_string().parse().unwrap()
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){println!("{}",macros::fresh!());}"#,
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"true\n");
    p.clean();
    fs::create_dir(p.root.join("fixture")).unwrap();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"false\n");
    assert!(p.root.join("fixture").is_dir());
}

#[test]
fn missing_test_fixtures_cannot_be_removed_on_a_cached_pass() {
    if !observes() {
        return;
    }
    for temporary in [
        "",
        r#"std::fs::write(file,"tmp").unwrap();std::fs::remove_file(file).unwrap();"#,
    ] {
        let p = Project::whole();
        write(
            p.root.join("src/lib.rs"),
            &format!(
                r#"#[test]fn remove() {{
            let file="fixture";
            let removed=std::fs::remove_file(file).is_ok();
            {temporary}
            assert!(!removed);
        }}"#
            ),
        );
        let run = || {
            p.command()
                .env("JATO_CACHE_TESTS", "1")
                .args(["test", "--lib"])
                .output()
                .unwrap()
        };
        assert!(run().status.success());
        assert!(run().status.success());
        assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
        write(p.root.join("fixture"), "test");
        let failed = run();
        assert_eq!(failed.status.code(), Some(101), "{failed:?}");
        assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
    }
}

#[test]
fn a_script_observes_the_result_of_removing_a_file_even_if_it_recreates_it() {
    if !observes() {
        return;
    }
    for after in [
        "",
        r#"std::fs::write(file,b"generated").unwrap();"#,
        r#"std::fs::write(file,b"generated").unwrap(); std::fs::remove_file(file).unwrap();"#,
    ] {
        let p = Project::whole();
        write(
            p.root.join("build.rs"),
            &format!(
                r#"fn main(){{
            println!("cargo:rerun-if-changed=build.rs");
            // Cargo can clear its prior diagnostics. The very same
            // name used by a script can affect the generated program.
            let file="target/nested/debug/build/p/0000000000000000/fingerprint/output-bin-inner";
            std::fs::create_dir_all(std::path::Path::new(file).parent().unwrap()).unwrap();
            let removed=std::fs::remove_file(file).is_ok();
            {after}
            println!("cargo:rustc-env=REMOVED={{removed}}");
        }}"#
            ),
        );
        write(
            p.root.join("src/main.rs"),
            r#"fn main(){println!("{}",env!("REMOVED"));}"#,
        );
        for (i, present) in [false, true, false].into_iter().enumerate() {
            let target = p.root.join("target");
            if i > 0 {
                fs::rename(&target, p.temp.path().join(format!("old-{i}"))).unwrap();
            }
            if present {
                // Match the output of a prior run exactly. The first unlink
                // can still tell that output from a missing file.
                write(
                    target
                        .join("nested/debug/build/p/0000000000000000/fingerprint/output-bin-inner"),
                    "generated",
                );
            }
            success(p.command().env("JATO_NEAR", "0").arg("build"));
            let out = success(&mut Command::new(target.join("debug/app")));
            assert_eq!(
                out.stdout,
                format!("{present}\n").as_bytes(),
                "{after} {i} {}",
                p.stats()
            );
        }
    }
}

#[test]
fn a_restore_never_follows_an_output_directory_replaced_by_a_symlink() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        println!("cargo:rerun-if-changed=build.rs");
        std::fs::create_dir_all("target/generated/nested").unwrap();
        std::fs::write("target/generated/nested/result", b"generated").unwrap();
    }"#,
    );
    p.run(&["build"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let generated = p.root.join("target/generated");
    let outside = p.temp.path().join("external");
    write(outside.join("nested/result"), "keep");
    fs::rename(&generated, p.temp.path().join("old")).unwrap();
    std::os::unix::fs::symlink(&outside, &generated).unwrap();
    p.run(&["build"]);
    assert_eq!(fs::read(outside.join("nested/result")).unwrap(), b"keep");
    assert_eq!(p.count("build_hit"), 0, "{}", p.stats());
    fs::remove_file(&generated).unwrap();
    fs::create_dir_all(generated.join("nested")).unwrap();
    let link = generated.join("nested/result");
    std::os::unix::fs::symlink(outside.join("nested/result"), &link).unwrap();
    p.run(&["build"]);
    assert!(link.is_symlink());
    assert_eq!(fs::read(&link).unwrap(), b"keep");
}

#[test]
fn retry_cleanup_never_follows_a_build_script_outside_the_target() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    fs::create_dir_all(p.root.join("target")).unwrap();
    std::os::unix::fs::symlink("..", p.root.join("target/dest")).unwrap();
    for name in ["plain", "parent", "link"] {
        write(p.root.join(name), "original");
    }
    write(p.root.join("choice"), "wait");
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        use std::io::Write;
        println!("cargo:rerun-if-changed=choice");
        if std::fs::read_to_string("choice").unwrap() == "go" {
            for path in ["plain", "target/../parent", "target/dest/link"] {
                std::fs::OpenOptions::new().create(true).append(true)
                    .open(path).unwrap().write_all(b"+").unwrap();
            }
        }
    }"#,
    );
    p.run(&["build"]);
    write(p.root.join("choice"), "go");
    success(p.command().env("JATO_TEST_DOUBT", "retry").arg("build"));
    assert_eq!(p.count("build_doubted"), 1, "{}", p.stats());
    for name in ["plain", "parent", "link"] {
        assert_eq!(
            fs::read_to_string(p.root.join(name)).unwrap(),
            "original++",
            "{name}"
        );
    }
}

#[test]
fn a_target_file_read_or_updated_by_a_script_is_not_cargos_own_metadata() {
    if !observes() {
        return;
    }
    for test in [false, true] {
        for operation in [
            r#"let value=std::fs::read_to_string(file).unwrap();
               std::fs::write(file,"replaced").unwrap();"#,
            r#"use std::io::{Read,Seek,Write};
               let mut f=std::fs::OpenOptions::new().read(true).write(true).open(file).unwrap();
               let mut value=String::new();
               f.read_to_string(&mut value).unwrap();
               f.rewind().unwrap();
               f.write_all(b"replaced").unwrap();"#,
            r#"use std::io::Write;
               let value="appended";
               std::fs::OpenOptions::new().append(true).open(file).unwrap().write_all(b"+").unwrap();"#,
        ] {
            let p = Project::whole();
            write(
                p.root.join("build.rs"),
                &format!(
                    r#"fn main(){{
                println!("cargo:rerun-if-changed=build.rs");
                println!("cargo:rerun-if-changed=target/previous");
                let file="target/previous";
                {operation}
                println!("cargo:rustc-env=INITIAL={{value}}");
            }}"#
                ),
            );
            let show = r#"println!("initial={}",env!("INITIAL"));"#;
            write(p.root.join("src/main.rs"), &format!("fn main(){{{show}}}"));
            write(
                p.root.join("src/lib.rs"),
                &format!("#[test] fn initial(){{{show}}}"),
            );
            let file = p.root.join("target/previous");
            for initial in ["first", "second"] {
                write(&file, initial);
                let bytes = if test {
                    success(p.command().env("JATO_CACHE_TESTS", "0").args([
                        "test",
                        "--lib",
                        "--",
                        "--nocapture",
                    ]))
                    .stdout
                } else {
                    p.run(&["build", "-q"]);
                    success(&mut Command::new(p.root.join("target/debug/app"))).stdout
                };
                let text = String::from_utf8(bytes).unwrap();
                let append = operation.contains("append(true)");
                let value = if append { "appended" } else { initial };
                assert!(text.contains(&format!("initial={value}")), "{text}");
                assert_eq!(
                    fs::read_to_string(&file).unwrap(),
                    if append {
                        format!("{initial}+")
                    } else {
                        "replaced".into()
                    }
                );
                assert_eq!(p.count("build_stored"), 0, "{}", p.stats());
                if initial == "first" {
                    // A second, freshly populated target at exactly the
                    // same name rules out any Cargo freshness decision.
                    fs::rename(p.root.join("target"), p.temp.path().join("previous-target"))
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn a_script_that_rewrites_an_input_explains_the_skipped_build_in_one_transaction() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(p.root.join("probe"), "initial");
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            let value = std::fs::read_to_string("probe").unwrap();
            std::fs::write("probe", value + "!").unwrap();
        }"#,
    );
    let log = p.temp.path().join("reason.log");
    let out = success(p.command().env("JATO_LOG", &log).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    assert_eq!(
        fs::read_to_string(p.root.join("probe")).unwrap(),
        "initial!"
    );
    assert_eq!(p.count("build_stored"), 0);
    let stats = p.stats();
    let why = stats["unrecorded"][1].as_str().unwrap_or_default();
    assert!(why.contains("probe"), "{stats}");
    let trace = fs::read_to_string(log).unwrap();
    assert!(
        trace.contains("[index-writer] operation=reason "),
        "{trace}"
    );
    assert!(
        !trace.contains("[index-writer] operation=build_note "),
        "a skipped build queued a second writer"
    );
}

/// Put the binary beside the target directory so generated includes
/// can use a relative name without traversing a parent directory.
fn main_beside_target(root: &Path, source: &str) {
    let manifest = root.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[[bin]]\nname='app'\npath='main.rs'\n");
    write(manifest, &text);
    fs::remove_file(root.join("src/main.rs")).unwrap();
    write(root.join("main.rs"), source);
}

#[test]
fn a_build_in_a_target_another_command_used_is_put_back_where_that_command_s_is() {
    if !observes() {
        return;
    }
    // A check and a build share what Cargo builds for the machine doing
    // the building: build scripts, and what running them leaves. A build
    // made after a check, in the same target directory, has read some of
    // what the check left there, and that names the checkout.
    let p = Project::whole();
    let ready = |root: &Path| {
        write(
            root.join("build.rs"),
            r#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    // Give the consuming crate a portable path. Reading OUT_DIR directly
    // would let it fold the absolute path into the compiled result.
    let root = std::env::current_dir().unwrap();
    let rel = std::path::Path::new(&out).strip_prefix(root).unwrap();
    println!("cargo:rustc-env=GENERATED={}/made.rs", rel.display());
    std::fs::write(format!("{out}/made.rs"), "const MADE: u32 = 7;").unwrap();
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
        );
        main_beside_target(
            root,
            "include!(env!(\"GENERATED\"));\nfn main() { println!(\"{MADE} {}\", leaf::value()); }",
        );
    };
    ready(&p.root);
    p.run(&["check"]);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"7 one:none\n");
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
    // Another checkout, where the check is put back and then the build.
    let second = p.temp.path().join("second/checkout");
    populate(&second);
    ready(&second);
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    success(p.command_in(&second).args(["check"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"7 one:none\n");
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    // Where nothing was checked first, the build is put back with what it
    // had taken from the check: it was recorded as resting on it.
    let third = p.temp.path().join("third/checkout");
    populate(&third);
    ready(&third);
    fs::copy(p.root.join("Cargo.lock"), third.join("Cargo.lock")).unwrap();
    let out = success(p.command_in(&third).args(["run", "-q"]));
    assert_eq!(out.stdout, b"7 one:none\n");
    assert_eq!(p.count("build_hit"), 3, "{}", p.stats());
    assert_eq!(p.stale_for_cargo(&third, &third.join("target")), 0);
    // And a change there starts from it like from any other build.
    let fourth = p.temp.path().join("fourth/checkout");
    populate(&fourth);
    ready(&fourth);
    fs::copy(p.root.join("Cargo.lock"), fourth.join("Cargo.lock")).unwrap();
    edit_leaf(&fourth, "two");
    make_old(&fourth.join("leaf/src/value.rs"));
    let out = success(p.command_in(&fourth).args(["run", "-q"]));
    assert_eq!(out.stdout, b"7 two\n");
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    // What the check had made of the changed crate was left out, and the
    // build had no use for it. A check there makes it.
    success(p.command_in(&fourth).args(["check"]));
    assert_eq!(p.stale_for_cargo(&fourth, &fourth.join("target")), 0);
}

#[test]
fn cached_tests_need_permission_to_execute_their_helpers() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    let helper = p.root.join("target/tool");
    write(&helper, "#!/bin/sh\necho one\n");
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    write(
        p.root.join("src/lib.rs"),
        r#"#[test] fn calls_tool() {
            let result = std::process::Command::new("target/tool").output().unwrap();
            assert!(result.status.success());
            assert_eq!(result.stdout, b"one\n");
        }"#,
    );
    let run = || {
        p.command()
            .env("JATO_CACHE_TESTS", "1")
            .args(["test", "--lib"])
            .output()
            .unwrap()
    };
    assert!(run().status.success());
    assert!(run().status.success());
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o644)).unwrap();
    let failed = run();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stdout).contains("PermissionDenied"),
        "{failed:?}"
    );
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(run().status.success());
    assert_eq!(p.count("test_hit"), 2, "{}", p.stats());
}

#[test]
fn a_permission_probe_without_executing_the_file_is_also_a_test_input() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    let helper = p.root.join("tool");
    write(&helper, "#!/bin/sh\nexit 0\n");
    write(
        p.root.join("src/lib.rs"),
        r#"#[test] fn permissions() {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata("tool").unwrap().permissions().mode() & 0o777, 0o755);
        }
        #[test] fn access() {
            assert!(std::process::Command::new("/bin/sh").args(["-c", "test -x ./tool"]).status().unwrap().success());
        }"#,
    );
    for (name, mode) in [("permissions", 0o750), ("access", 0o644)] {
        let run = || {
            p.command()
                .env("JATO_CACHE_TESTS", "1")
                .args(["test", "--lib", name])
                .output()
                .unwrap()
        };
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(run().status.success());
        let hits = p.count("test_hit");
        assert!(run().status.success());
        assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());
        fs::set_permissions(&helper, fs::Permissions::from_mode(mode)).unwrap();
        let failed = run();
        assert_eq!(failed.status.code(), Some(101), "{name} {failed:?}");
        assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());
    }
}

#[test]
fn build_script_helpers_need_execute_permission_on_restore_and_during_diag() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() || !has_git() {
        return;
    }
    let p = Project::whole();
    let tool = p.root.join("helper");
    write(&tool, "#!/bin/sh\necho answer\n");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            let result = std::process::Command::new("./helper").output().unwrap();
            assert!(result.status.success());
            println!("cargo:rerun-if-changed=helper");
            println!("cargo:rustc-env=VALUE={}", String::from_utf8(result.stdout).unwrap().trim());
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {println!("{}",env!("VALUE"));}"#,
    );
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "initial"]);
    let run = |args: &[&str]| p.command().args(args).output().unwrap();
    let check = ["check", "-p", "app"];
    let diag = ["diag", "-p", "app", "--no-fallback", "--json"];
    p.run(&check);
    p.run(&diag);
    p.run(&check);
    let hits = p.count("build_hit");
    assert!(hits > 0, "{}", p.stats());
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o644)).unwrap();
    let incomplete = run(&diag);
    assert_eq!(incomplete.status.code(), Some(2), "{incomplete:?}");
    p.clean();
    let failed = run(&check);
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("PermissionDenied"),
        "{failed:?}"
    );
    assert_eq!(p.count("build_hit"), hits, "{}", p.stats());
}

#[test]
fn a_helper_executed_under_target_can_name_the_checkout() {
    if !observes() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let p = Project::whole();
    let tool = |root: &Path, value: &str| {
        let path = root.join("target/tool");
        write(
            &path,
            &format!(
                "#!/bin/sh\nbase='{}'\nprintf '%s %s\\n' '{value}' \"${{#base}}\"\n",
                root.display()
            ),
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let prepare = |root: &Path| {
        write(
            root.join("build.rs"),
            r#"
fn main() {
    let output = std::process::Command::new("target/tool").output().unwrap();
    assert!(output.status.success());
    println!("cargo:rerun-if-changed=target/tool");
    println!("cargo:rustc-env=ANSWER={}", String::from_utf8(output.stdout).unwrap().trim());
}"#,
        );
        write(
            root.join("src/main.rs"),
            r#"fn main() {println!("{}",env!("ANSWER"));}"#,
        );
        tool(root, "one");
    };
    let check = |root: &Path, value: &str| {
        success(p.command_in(root).args(["build", "-q"]));
        let got = success(&mut Command::new(root.join("target/debug/app")));
        assert_eq!(
            String::from_utf8(got.stdout).unwrap().trim(),
            format!("{value} {}", root.as_os_str().len())
        );
    };
    prepare(&p.root);
    check(&p.root, "one");
    let hits = p.count("build_hit");
    check(&p.root, "one");
    assert_eq!(p.count("build_hit"), hits + 1);
    // Cargo alone can still consider this script fresh since chmod
    // preserves the helper's modification time.
    fs::set_permissions(
        p.root.join("target/tool"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let failed = p.command().args(["build", "-q"]).output().unwrap();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("PermissionDenied"),
        "{failed:?}"
    );
    let other = p.temp.path().join("another-checkout");
    populate(&other);
    prepare(&other);
    fs::copy(p.root.join("Cargo.lock"), other.join("Cargo.lock")).unwrap();
    check(&other, "one");
    tool(&other, "two");
    check(&other, "two");
    fs::set_permissions(other.join("target/tool"), fs::Permissions::from_mode(0o644)).unwrap();
    let failed = p.command_in(&other).args(["build", "-q"]).output().unwrap();
    assert_eq!(failed.status.code(), Some(101), "{failed:?}");
}

#[test]
fn a_file_a_build_script_writes_that_names_its_checkout_is_the_same_file_in_another() {
    if !observes() {
        return;
    }
    // The script writes source that names a file by its full path, as
    // generated code does. The crate that includes it is compiled once.
    let p = Project::new();
    let ready = |root: &Path| {
        write(
            root.join("build.rs"),
            r#"fn main() {
    let here = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    // Give the consuming crate a portable path. Reading OUT_DIR directly
    // would let it fold the absolute path into the compiled result.
    let root = std::env::current_dir().unwrap();
    let rel = std::path::Path::new(&out).strip_prefix(root).unwrap();
    println!("cargo:rustc-env=GENERATED={}/made.rs", rel.display());
    let code = format!("const TEXT: &str = include_str!({:?});", format!("{here}/leaf/src/text file"));
    std::fs::write(format!("{out}/made.rs"), code).unwrap();
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
        );
        main_beside_target(
            root,
            "include!(env!(\"GENERATED\"));\nfn main() { println!(\"{TEXT} {}\", leaf::value()); }",
        );
    };
    ready(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one one:none\n");
    let second = p.temp.path().join("second/checkout");
    populate(&second);
    ready(&second);
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&second).args(["run", "-q"]));
        assert_eq!(out.stdout, b"one one:none\n");
    });
    assert_eq!((hits, misses), (3, 0), "{}", p.stats());
    // The file it names is that checkout's own.
    write(second.join("leaf/src/text file"), "two");
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"two two:none\n");
}

#[test]
fn a_script_output_identical_to_a_stale_compilation_is_not_a_cargo_copy() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let build = || {
        success(
            p.command()
                .env("CARGO_INCREMENTAL", "0")
                .args(["build", "--message-format=json"]),
        )
    };
    let library = |out: &Output| {
        let name = out
            .stdout
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .find(|msg| msg["reason"] == "compiler-artifact" && msg["target"]["name"] == "leaf")
            .unwrap();
        let path = name["filenames"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .find(|s| s.ends_with(".rlib"))
            .unwrap();
        fs::read(path).unwrap()
    };
    // Carry a snapshot as a separate input, independent of the current leaf.
    // Only Cargo's own copies should follow a compiler output when it changes.
    let bytes = library(&success(
        p.command()
            .env("CARGO_INCREMENTAL", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .args(["build", "--message-format=json"]),
    ));
    p.clean();
    fs::write(p.root.join("snapshot"), &bytes).unwrap();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        let path = format!("{}/carried", std::env::var("OUT_DIR").unwrap());
        std::fs::copy("snapshot", &path).unwrap();
        println!("cargo:rerun-if-changed=snapshot");
        println!("cargo:rustc-env=CARRIED={path}");
    }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
        use std::io::Write;
        println!("{}", leaf::value());
        std::io::stdout().write_all(include_bytes!(env!("CARRIED"))).unwrap();
    }"#,
    );
    assert_eq!(library(&build()), bytes);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    p.clean();
    write(p.root.join("leaf/src/text file"), "two");
    build();
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    let app = p.root.join("target/debug/app");
    let expected = [b"two:none\n".as_slice(), &bytes].concat();
    assert_eq!(success(&mut Command::new(&app)).stdout, expected);
    p.clean();
    build();
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(success(&mut Command::new(&app)).stdout, expected);
}

#[test]
fn a_build_whose_script_starts_a_cargo_inside_the_target_is_put_back_where_it_was_made() {
    if !observes() {
        return;
    }
    // A build script builds another package of the workspace with a Cargo
    // of its own, into a directory of its own inside the target directory:
    // a program that one crate carries in another. That Cargo looks for
    // what it keeps there (what it remembers of the compiler, each unit's
    // fingerprint, the program it links into place) before it writes it.
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n[workspace]\nmembers=['inner']\n",
    );
    write(
        p.root.join("inner/Cargo.toml"),
        "[package]\nname='inner'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join("inner/src/main.rs"),
        "fn main() { println!(\"inner\"); }",
    );
    write(
        p.root.join("build.rs"),
        r#"use std::path::{Path, PathBuf};
use std::process::Command;
fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=inner/src");
    let profile = out
        .ancestors()
        .find(|d| d.file_name().is_some_and(|n| n == "build"))
        .and_then(Path::parent)
        .unwrap();
    let nested = profile.parent().unwrap().join("nested");
    let mut cargo = Command::new(std::env::var("CARGO").unwrap());
    cargo
        .current_dir(&root)
        .args(["build", "--release", "-p", "inner", "--target-dir"])
        .arg(&nested);
    for (name, _) in std::env::vars() {
        if name == "CARGO_TARGET_DIR"
            || name.starts_with("CARGO_CFG_")
            || name.starts_with("CARGO_FEATURE_")
            || name.starts_with("CARGO_PROFILE_")
        {
            cargo.env_remove(name);
        }
    }
    assert!(cargo.status().unwrap().success());
}
"#,
    );
    p.run(&["build"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let nested = p.root.join("target/nested");
    let program = nested.join("release/inner");
    let remembered = nested.join(".rustc_info.json");
    assert!(program.is_file() && remembered.is_file());
    // The same build again, in the target directory that made it: every
    // file that Cargo looked for and wrote is there as the record has it.
    // The record holds, and nothing is compiled or run.
    let hits = p.count("build_hit");
    let again = p.run(&["build"]);
    assert_eq!(
        p.count("build_hit"),
        hits + 1,
        "{}\n{}",
        String::from_utf8_lossy(&again.stderr),
        p.stats()
    );
    // With one of them gone, the record holds as it does in a new target
    // directory, and the file is put back.
    fs::remove_file(&program).unwrap();
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), hits + 2, "{}", p.stats());
    assert!(program.is_file());
    // A file there that is not the one the build wrote is another matter:
    // the record was made without it, and does not hold.
    let was = fs::read(&remembered).unwrap();
    let mut other = was.clone();
    other.extend_from_slice(b"\n");
    fs::write(&remembered, &other).unwrap();
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), hits + 2, "{}", p.stats());
}

#[test]
fn what_a_build_script_reads_of_a_repository_is_an_input() {
    if !observes() || !has_git() {
        return;
    }
    // Cargo's own look at the repository is no input of a build. A build
    // script that puts the branch into the program has read it for itself.
    let p = Project::whole();
    commit_all(&p);
    write(
        p.root.join("build.rs"),
        r#"fn main() {
    let head = std::fs::read_to_string(".git/HEAD").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/head.rs"), format!("const HEAD: &str = {:?};", head.trim())).unwrap();
}
"#,
    );
    write(
        p.root.join("src/main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/head.rs\"));\nfn main() { println!(\"{HEAD} {}\", leaf::value()); }",
    );
    git(&p.root, &["commit", "-q", "-a", "-m", "say where"]);
    assert_eq!(
        p.run(&["run", "-q"]).stdout,
        b"ref: refs/heads/main one:none\n"
    );
    git(&p.root, &["checkout", "-q", "-b", "topic"]);
    p.clean();
    assert_eq!(
        p.run(&["run", "-q"]).stdout,
        b"ref: refs/heads/topic one:none\n"
    );
    assert_eq!(p.count("build_hit"), 0, "{}", p.stats());
    git(&p.root, &["checkout", "-q", "main"]);
    p.clean();
    assert_eq!(
        p.run(&["run", "-q"]).stdout,
        b"ref: refs/heads/main one:none\n"
    );
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

/// Give a file a time long before anything was built, as a file copied
/// with its times from somewhere else has. Cargo, which goes by times,
/// then takes whatever was built before for newer than the file.
fn make_old(path: &Path) {
    let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(long_ago).unwrap();
}

/// A checkout of `p`'s sources somewhere else, with the lock file `p`'s
/// build wrote.
fn checkout(p: &Project, name: &str) -> PathBuf {
    let root = p.temp.path().join(name).join("checkout");
    populate(&root);
    add_side(&root);
    fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    root
}

/// A second library the application uses, which nothing in these tests
/// changes.
fn add_side(root: &Path) {
    write(
        root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\nside={path='side'}\n",
    );
    write(
        root.join("side/Cargo.toml"),
        "[package]\nname='side'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(root.join("side/src/lib.rs"), "pub fn side() -> u32 { 5 }");
    write(
        root.join("src/main.rs"),
        "fn main() { println!(\"{} {}\", leaf::value(), side::side()); }",
    );
}

#[test]
fn a_build_of_changed_sources_starts_from_one_made_before() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none 5\n");
    // Another checkout, with one library changed before anything is built
    // there, and changed in a file that looks older than the first build.
    // The first build's files are put in place without what the library's
    // compiler wrote. Cargo finds that missing and compiles the library and
    // the program that uses it, and nothing else: the other library's
    // compiler is not even asked for.
    let second = checkout(&p, "second");
    edit_leaf(&second, "two");
    make_old(&second.join("leaf/src/value.rs"));
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&second).args(["run", "-q"]));
        assert_eq!(out.stdout, b"two 5\n");
    });
    assert_eq!((hits, misses), (0, 2), "{}", p.stats());
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(p.count("build_hit"), 0, "{}", p.stats());
    // That build is recorded like one made from nothing, and the next
    // checkout with the same change is given it whole.
    let third = checkout(&p, "third");
    edit_leaf(&third, "two");
    let out = success(p.command_in(&third).args(["run", "-q"]));
    assert_eq!(out.stdout, b"two 5\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // Cargo agrees that everything there is up to date.
    assert_eq!(p.stale_for_cargo(&third, &third.join("target")), 0);
    // A checkout of the first sources still gets the first build, and one
    // with yet another change starts from whichever is nearer.
    let fourth = checkout(&p, "fourth");
    let out = success(p.command_in(&fourth).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none 5\n");
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    let fifth = checkout(&p, "fifth");
    edit_leaf(&fifth, "three");
    write(fifth.join("side/src/lib.rs"), "pub fn side() -> u32 { 6 }");
    let out = success(p.command_in(&fifth).args(["run", "-q"]));
    assert_eq!(out.stdout, b"three 6\n");
    assert_eq!(p.count("build_near"), 2, "{}", p.stats());
    // Without the old build to start from, the same sources give the
    // same program.
    let sixth = checkout(&p, "sixth");
    edit_leaf(&sixth, "four");
    let out = success(
        p.command_in(&sixth)
            .env("JATO_NEAR", "0")
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, b"four 5\n");
    assert_eq!(p.count("build_near"), 2, "{}", p.stats());
}

#[test]
fn a_build_started_from_another_and_then_doubted_is_made_from_nothing() {
    if !observes() {
        return;
    }
    // Should Cargo ever call a build done with a file missing that was
    // left out for it to make again, everything put in place is taken
    // away and Cargo builds from nothing. Nothing makes Cargo do that, so
    // the test says it happened.
    let p = Project::whole();
    add_side(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none 5\n");
    let second = checkout(&p, "second");
    edit_leaf(&second, "two");
    let (hits, misses) = p.during(|| {
        let out = success(
            p.command_in(&second)
                .env("JATO_TEST_DOUBT", "a file")
                .args(["run", "-q"]),
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Cargo did not remake a file"),
            "{out:?}"
        );
        assert_eq!(out.stdout, b"two 5\n");
    });
    assert_eq!(p.count("build_doubted"), 1, "{}", p.stats());
    for args in [vec!["why"], vec!["why", "--target-dir", "target"]] {
        let why = String::from_utf8(success(p.command_in(&second).args(args)).stdout).unwrap();
        assert!(
            why.contains("Cargo did not remake a file") && why.contains("so Cargo runs once more"),
            "{why}"
        );
        assert!(
            why.lines()
                .any(|line| line.contains("verify_ms=") && line.contains("undo_ms=")),
            "{why}"
        );
        assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 2, "{why}");
    }
    // The library and the program were compiled when the build started
    // from the first one. From nothing, they and the other library are
    // found in the cache.
    assert_eq!((hits, misses), (3, 2), "{}", p.stats());
    // And that build is recorded.
    let third = checkout(&p, "third");
    edit_leaf(&third, "two");
    let out = success(p.command_in(&third).args(["run", "-q"]));
    assert_eq!(out.stdout, b"two 5\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn what_only_a_macro_reads_is_compiled_again_in_a_build_started_from_another() {
    if !observes() {
        return;
    }
    // Cargo knows nothing of a file a procedural macro reads. The crate
    // that used the macro is compiled again all the same, because what
    // its compiler wrote is left out of the files put in place.
    let p = Project::whole();
    let ready = |root: &Path, hidden: &str| {
        add_macros(root);
        write(
            root.join("leaf/Cargo.toml"),
            "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='../macros'}\n",
        );
        write(root.join("leaf/src/lib.rs"), "pub use macros::*;");
        write(
            root.join("src/main.rs"),
            "fn main() { println!(\"{}\", leaf::hidden!()); }",
        );
        write(root.join("hidden.txt"), hidden);
    };
    ready(&p.root, "first");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"first\n");
    let second = p.temp.path().join("second/checkout");
    populate(&second);
    ready(&second, "second");
    make_old(&second.join("hidden.txt"));
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"second\n");
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
}

#[test]
fn what_a_build_script_reads_has_it_run_again_and_settings_leave_nothing_to_start_from() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // A build script that reads a file without telling Cargo, and a
    // setting of Cargo's.
    let ready = |root: &Path, number: &str| {
        add_side(root);
        write(root.join("number.txt"), number);
        write(
            root.join("build.rs"),
            r#"fn main() {
    let number = std::fs::read_to_string("number.txt").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    // Give the consuming crate a portable path. Reading OUT_DIR directly
    // would let it fold the absolute path into the compiled result.
    let root = std::env::current_dir().unwrap();
    let rel = std::path::Path::new(&out).strip_prefix(root).unwrap();
    println!("cargo:rustc-env=GENERATED={}/number.rs", rel.display());
    std::fs::write(format!("{out}/number.rs"), format!("const NUMBER: u32 = {};", number.trim())).unwrap();
}
"#,
        );
        main_beside_target(
            root,
            "include!(env!(\"GENERATED\"));\nfn main() { println!(\"{NUMBER} {} {}\", leaf::value(), side::side()); }",
        );
    };
    ready(&p.root, "1");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"1 one:none 5\n");
    let copy = |name: &str, number: &str| {
        let root = checkout(&p, name);
        ready(&root, number);
        root
    };
    // What the build script read differs: Cargo would not run it again
    // in a target directory that holds its output. It runs again all the
    // same, for the compiler that made it does.
    let second = copy("second", "2");
    make_old(&second.join("number.txt"));
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"2 one:none 5\n");
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(p.stale_for_cargo(&second, &second.join("target")), 0);
    // A manifest differs, and the lock file that went with it is gone.
    let third = copy("third", "1");
    let manifest = fs::read_to_string(third.join("side/Cargo.toml")).unwrap();
    write(
        third.join("side/Cargo.toml"),
        &manifest.replace("0.1.0", "0.1.1"),
    );
    fs::remove_file(third.join("Cargo.lock")).unwrap();
    let out = success(p.command_in(&third).args(["run", "-q"]));
    assert_eq!(out.stdout, b"1 one:none 5\n");
    // That is Cargo's own to plan the build with again, and the build
    // starts from the first: see the test of manifests that differ.
    assert_eq!(p.count("build_near"), 2, "{}", p.stats());
    // A file appears where Cargo looked for programs to build and found
    // no directory: Cargo's to find, like the manifest.
    let fourth = copy("fourth", "1");
    write(fourth.join("src/bin/extra.rs"), "fn main() {}");
    success(p.command_in(&fourth).args(["build"]));
    assert!(fourth.join("target/debug/extra").exists());
    assert_eq!(p.count("build_near"), 3, "{}", p.stats());
    assert_eq!(p.stale_for_cargo(&fourth, &fourth.join("target")), 0);
    // Settings of Cargo's appear. What they do to a compilation Cargo
    // does not always remember, so the build is carried out.
    let sixth = copy("sixth", "1");
    write(
        sixth.join(".cargo/config.toml"),
        "[env]\nLEAF_ENV = \"set\"\n",
    );
    let out = success(p.command_in(&sixth).args(["run", "-q"]));
    assert_eq!(out.stdout, b"1 one:set 5\n");
    assert_eq!(p.count("build_near"), 3, "{}", p.stats());
    // The build script itself differs. Its compiler is one of Cargo's, so
    // the build starts from the first, leaves out the earlier script's
    // outputs so the new version runs in a clean directory, and records
    // the finished build for other checkouts.
    let fifth = copy("fifth", "1");
    let script = fs::read_to_string(fifth.join("build.rs")).unwrap();
    write(
        fifth.join("build.rs"),
        &script.replace("number.trim()", "number.trim().repeat(2)"),
    );
    make_old(&fifth.join("build.rs"));
    let stored = p.count("build_stored");
    let out = success(p.command_in(&fifth).args(["run", "-q"]));
    assert_eq!(out.stdout, b"11 one:none 5\n");
    assert_eq!(p.count("build_near"), 4, "{}", p.stats());
    assert_eq!(p.count("build_stored"), stored + 1, "{}", p.stats());
    // A copy of `fifth` gets that recorded build whole.
    let seventh = checkout(&p, "seventh");
    ready(&seventh, "1");
    write(
        seventh.join("build.rs"),
        &script.replace("number.trim()", "number.trim().repeat(2)"),
    );
    let hits = p.count("build_hit");
    let out = success(p.command_in(&seventh).args(["run", "-q"]));
    assert_eq!(out.stdout, b"11 one:none 5\n");
    assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
}

/// Every file under a target directory but the compiler's saved state,
/// whose directories are named anew each time, and Jato's own note of
/// the builds it recorded there.
fn files_of(target: &Path) -> std::collections::BTreeSet<PathBuf> {
    fn walk(dir: &Path, top: &Path, into: &mut std::collections::BTreeSet<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()) {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                if entry.file_name() != "incremental" {
                    walk(&path, top, into);
                }
            } else if !entry.file_name().to_string_lossy().starts_with(".jato-") {
                into.insert(path.strip_prefix(top).unwrap().to_owned());
            }
        }
    }
    let mut all = std::collections::BTreeSet::new();
    walk(target, target, &mut all);
    all
}

#[test]
fn a_replanned_build_removes_the_depfile_of_a_removed_program() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    write(p.root.join("src/bin/retired.rs"), "fn main() {}");
    p.run(&["build"]);
    assert!(p.root.join("target/debug/retired.d").is_file());
    let copy = checkout(&p, "without-retired");
    success(p.command_in(&copy).arg("build"));
    assert_eq!(p.count("build_replanned"), 1, "{}", p.stats());
    let target = copy.join("target");
    assert!(!target.join("debug/retired").exists());
    assert!(!target.join("debug/retired.d").exists());
    assert!(target.join("debug/app.d").is_file());
    let clean = p.temp.path().join("from-scratch");
    success(
        p.command_in(&copy)
            .env("CARGO_TARGET_DIR", &clean)
            .env("JATO_CACHE_DIR", p.temp.path().join("separate-cache"))
            .arg("build"),
    );
    assert_eq!(p.stale_for_cargo(&copy, &target), 0);
    assert_eq!(files_of(&target), files_of(&clean));
    fs::remove_dir_all(&target).unwrap();
    success(p.command_in(&copy).arg("build"));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(p.stale_for_cargo(&copy, &target), 0);
    assert_eq!(files_of(&target), files_of(&clean));
}

#[test]
fn whole_builds_restore_into_cargos_configured_target_directory() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    for (build_hits, name) in [(0, "first"), (1, "second")] {
        let parent = p.temp.path().join(name);
        let ws = parent.join("workspace");
        populate(&ws);
        write(
            ws.join(".cargo/config.toml"),
            "[build]\ntarget-dir = '../artifacts'\n",
        );
        let run = |extra: &[&str], build_env: Option<&str>| {
            let mut cmd = p.command_in(&ws.join("src"));
            cmd.env("JATO_MOUNT", "0")
                .env("JATO_LOG", "debug")
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_TARGET_DIR");
            if let Some(value) = build_env {
                cmd.env("CARGO_BUILD_TARGET_DIR", value);
            }
            success(cmd.arg("build").args(extra))
        };
        if name == "second" {
            fs::copy(
                p.temp.path().join("first/workspace/Cargo.lock"),
                ws.join("Cargo.lock"),
            )
            .unwrap();
        }
        let run_log = run(&[], None);
        let trace = String::from_utf8_lossy(&run_log.stderr);
        assert_eq!(
            success(&mut Command::new(parent.join("artifacts/debug/app"))).stdout,
            b"one:none\n"
        );
        assert_eq!(p.count("build_hit"), build_hits, "{trace}");
        assert!(!ws.join("target").exists());
        assert!(
            fs::read_dir(parent.join("artifacts")).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".jato-builds-")
            }),
            "{trace}"
        );
        if name == "second" {
            run(
                &["--config", "build.target-dir='from-cli'"],
                Some("from-env"),
            );
            assert!(ws.join("src/from-cli/debug/app").is_file());
            assert!(!ws.join("src/from-env").exists());
            run(&["--target-dir", "explicit"], None);
            assert!(ws.join("src/explicit/debug/app").is_file());
        }
    }
}

/// Cargo reads its manifests and lock file whenever it runs and plans the
/// build by them. A build whose manifests differ from a recorded one's
/// starts from that one, and Cargo is left to see what follows: which
/// compilations are as they were, which have to be run, and which are no
/// longer part of the build.
#[test]
fn a_build_whose_manifests_differ_starts_from_one_made_before() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    write(p.root.join("src/bin/one.rs"), "fn main() {}");
    assert_eq!(
        p.run(&["run", "-q", "--bin", "app"]).stdout,
        b"one:none 5\n"
    );
    p.run(&["build"]);
    let program = |root: &Path| {
        let out = Command::new(root.join("target/debug/app"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let copy = |name: &str| {
        let root = checkout(&p, name);
        write(root.join("src/bin/one.rs"), "fn main() {}");
        root
    };
    // What a build of the same sources from nothing leaves in its target
    // directory, with a cache of its own.
    let from_nothing = |root: &Path| {
        let target = root.join("target-from-nothing");
        success(
            p.command_in(root)
                .env("CARGO_TARGET_DIR", &target)
                .env("JATO_CACHE_DIR", root.join("cache-of-its-own"))
                .args(["build"]),
        );
        files_of(&target)
    };
    let build = |root: &Path| {
        let out = success(p.command_in(root).env("JATO_LOG", "debug").args(["build"]));
        let said = decisions(&out, "cargo");
        assert!(
            said.iter()
                .any(|d| d.contains("Cargo plans the build again")),
            "{said:?}"
        );
        out
    };
    let compiled =
        |out: &Output, name: &str| decisions(out, name).iter().any(|d| d.starts_with("stored"));

    // A manifest that says something more, of no consequence to any
    // compilation: nothing is compiled.
    let second = copy("second");
    let manifest = fs::read_to_string(second.join("Cargo.toml")).unwrap();
    write(
        second.join("Cargo.toml"),
        &format!("{manifest}\n[package.metadata.notes]\nkept = true\n"),
    );
    let (hits, misses) = p.during(|| drop(build(&second)));
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_replanned"), 1, "{}", p.stats());
    assert_eq!(program(&second), "one:none 5\n");
    assert_eq!(p.stale_for_cargo(&second, &second.join("target")), 0);
    assert_eq!(files_of(&second.join("target")), from_nothing(&second));
    // And the build is one to put back.
    let stored = p.count("build_hit");
    fs::remove_dir_all(second.join("target")).unwrap();
    success(p.command_in(&second).args(["build"]));
    assert_eq!(p.count("build_hit"), stored + 1, "{}", p.stats());
    assert_eq!(p.stale_for_cargo(&second, &second.join("target")), 0);

    // A library's edition changes: the library is compiled, and what
    // uses it. The third crate is not.
    let third = copy("third");
    let manifest = fs::read_to_string(third.join("leaf/Cargo.toml")).unwrap();
    write(
        third.join("leaf/Cargo.toml"),
        &manifest.replace("2021", "2018"),
    );
    let out = build(&third);
    assert!(compiled(&out, "leaf") && compiled(&out, "app"), "{:?}", out);
    assert!(
        decisions(&out, "side").is_empty(),
        "{:?}",
        decisions(&out, "side")
    );
    assert_eq!(program(&third), "one:none 5\n");
    assert_eq!(p.stale_for_cargo(&third, &third.join("target")), 0);
    // What the compilers of the library as it was had written is gone,
    // with what Cargo kept of them: file for file what a build from
    // nothing leaves.
    assert_eq!(files_of(&third.join("target")), from_nothing(&third));

    // A library gets a new version: Cargo compiles the library and what
    // uses it, and writes the lock file. A build that changed what it
    // had read is not recorded, as ever.
    let fourth = copy("fourth");
    let manifest = fs::read_to_string(fourth.join("side/Cargo.toml")).unwrap();
    write(
        fourth.join("side/Cargo.toml"),
        &manifest.replace("0.1.0", "0.2.0"),
    );
    let lock = fs::read_to_string(fourth.join("Cargo.lock")).unwrap();
    let out = build(&fourth);
    assert!(compiled(&out, "side") && compiled(&out, "app"), "{:?}", out);
    assert!(
        decisions(&out, "leaf").is_empty(),
        "{:?}",
        decisions(&out, "leaf")
    );
    assert_ne!(fs::read_to_string(fourth.join("Cargo.lock")).unwrap(), lock);
    assert_eq!(program(&fourth), "one:none 5\n");
    assert_eq!(p.stale_for_cargo(&fourth, &fourth.join("target")), 0);
    assert_eq!(files_of(&fourth.join("target")), from_nothing(&fourth));

    // A program is added where Cargo looks for programs, and a crate
    // beside the others that the application now uses.
    let fifth = copy("fifth");
    write(
        fifth.join("src/bin/two.rs"),
        "fn main() { println!(\"two\"); }",
    );
    write(
        fifth.join("more/Cargo.toml"),
        "[package]\nname='more'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(fifth.join("more/src/lib.rs"), "pub fn more() -> u32 { 9 }");
    let manifest = fs::read_to_string(fifth.join("Cargo.toml")).unwrap();
    write(
        fifth.join("Cargo.toml"),
        &format!("{manifest}more={{path='more'}}\n"),
    );
    write(
        fifth.join("src/main.rs"),
        "fn main() { println!(\"{} {} {}\", leaf::value(), side::side(), more::more()); }",
    );
    let out = build(&fifth);
    assert!(compiled(&out, "more") && compiled(&out, "two"), "{:?}", out);
    assert!(decisions(&out, "leaf").is_empty() && decisions(&out, "side").is_empty());
    assert_eq!(program(&fifth), "one:none 5 9\n");
    let two = Command::new(fifth.join("target/debug/two"))
        .output()
        .unwrap();
    assert_eq!(two.stdout, b"two\n");
    assert_eq!(p.stale_for_cargo(&fifth, &fifth.join("target")), 0);
    assert_eq!(files_of(&fifth.join("target")), from_nothing(&fifth));
    assert_eq!(p.count("build_replanned"), 4, "{}", p.stats());

    // A manifest that a build script reads as well is that script's to
    // read again: it runs, and Cargo plans the build.
    let q = Project::whole();
    let script = "fn main() { let m = std::fs::read_to_string(\"Cargo.toml\").unwrap(); println!(\"cargo:rustc-env=LEAF_ENV={}\", m.len()); println!(\"cargo:rerun-if-changed=build.rs\"); }";
    write(q.root.join("leaf/build.rs"), script);
    q.run(&["build"]);
    let sixth = q.temp.path().join("sixth");
    populate(&sixth);
    write(sixth.join("leaf/build.rs"), script);
    fs::copy(q.root.join("Cargo.lock"), sixth.join("Cargo.lock")).unwrap();
    let manifest = fs::read_to_string(sixth.join("leaf/Cargo.toml")).unwrap();
    write(
        sixth.join("leaf/Cargo.toml"),
        &format!("{manifest}\n[package.metadata.notes]\nkept = true\n"),
    );
    success(q.command_in(&sixth).args(["build"]));
    assert_eq!(q.count("build_near"), 1, "{}", q.stats());
    assert_eq!(q.count("build_replanned"), 1, "{}", q.stats());

    // A library with a build script gets a new version. Cargo runs the
    // script for the library as it now is, in a directory of its own,
    // and what the script wrote for the library as it was goes with what
    // Cargo kept of that run.
    let r = Project::whole();
    let script = "fn main() { let out = std::env::var(\"OUT_DIR\").unwrap(); std::fs::write(format!(\"{out}/made.rs\"), \"pub const MADE: u32 = 3;\").unwrap(); println!(\"cargo:rerun-if-changed=build.rs\"); }";
    let ready = |root: &Path| {
        write(root.join("leaf/build.rs"), script);
        write(
            root.join("leaf/src/lib.rs"),
            "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));\npub fn value() -> u32 { MADE }",
        );
    };
    ready(&r.root);
    assert_eq!(r.run(&["run", "-q"]).stdout, b"3\n");
    r.run(&["build"]);
    let seventh = r.temp.path().join("seventh");
    populate(&seventh);
    ready(&seventh);
    let manifest = fs::read_to_string(seventh.join("leaf/Cargo.toml")).unwrap();
    write(
        seventh.join("leaf/Cargo.toml"),
        &manifest.replace("0.1.0", "0.3.0"),
    );
    success(r.command_in(&seventh).args(["build"]));
    assert_eq!(r.count("build_replanned"), 1, "{}", r.stats());
    let out = Command::new(seventh.join("target/debug/app"))
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"3\n");
    assert_eq!(r.stale_for_cargo(&seventh, &seventh.join("target")), 0);
    let target = seventh.join("target-from-nothing");
    success(
        r.command_in(&seventh)
            .env("CARGO_TARGET_DIR", &target)
            .env("JATO_CACHE_DIR", seventh.join("cache-of-its-own"))
            .args(["build"]),
    );
    assert_eq!(files_of(&seventh.join("target")), files_of(&target));
    let out = Command::new(sixth.join("target/debug/app"))
        .output()
        .unwrap();
    assert_eq!(
        out.stdout,
        format!("one:{}\n", manifest.len() + 38).as_bytes()
    );
}

#[test]
fn a_build_started_from_another_that_fails_is_finished_by_the_next() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none 5\n");
    let second = checkout(&p, "second");
    let value = second.join("leaf/src/value.rs");
    write(&value, "pub fn value() -> String { broken }");
    make_old(&value);
    let failed = p.command_in(&second).args(["run", "-q"]).output().unwrap();
    assert!(!failed.status.success());
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    // Mended, with a time as old as before.
    edit_leaf(&second, "mended");
    make_old(&value);
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"mended 5\n");
    // And back to what the first build was made from.
    populate(&second);
    add_side(&second);
    make_old(&value);
    let out = success(p.command_in(&second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none 5\n");
}

#[test]
fn changed_c_that_a_build_script_compiles_has_the_script_run_again() {
    if !observes() {
        return;
    }
    // Cargo does not know what a build script's compiler read, and would
    // not run the script again for a header that looks older than what
    // the script wrote. The record of the build says which script it was
    // that had the header read, and the script runs again because the
    // compiler that made it does.
    let p = Project::whole();
    compile_c(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"42\n");
    let copy = |name: &str| {
        let root = p.temp.path().join(name).join("checkout");
        populate(&root);
        compile_c(&root);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        write(root.join("native/answer.h"), "#define ANSWER 44\n");
        make_old(&root.join("native/answer.h"));
        root
    };
    let second = copy("second");
    let compiled = p.count("tool_stored");
    let out = success(
        p.command_in(&second)
            .env("JATO_LOG", "debug")
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, b"44\n");
    let said = decisions(&out, "cargo");
    assert!(
        said.iter()
            .any(|d| d.contains("a build script to run again")),
        "{said:?}"
    );
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_stored"), compiled + 1, "{}", p.stats());
    // The library has nothing to do with it.
    assert!(
        decisions(&out, "leaf").is_empty(),
        "{:?}",
        decisions(&out, "leaf")
    );
    assert_eq!(p.stale_for_cargo(&second, &second.join("target")), 0);
    // The build is one to put back.
    let third = copy("third");
    let whole = p.count("build_hit");
    assert_eq!(
        success(p.command_in(&third).args(["run", "-q"])).stdout,
        b"44\n"
    );
    assert_eq!(p.count("build_hit"), whole + 1, "{}", p.stats());
}

/// Run a command whose input and output are a terminal of so many
/// columns. Returns whether it succeeded and everything it wrote there.
fn on_terminal(cmd: &mut Command, columns: u16) -> (bool, Vec<u8>) {
    use std::io::Read;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::Stdio;
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    size.ws_col = columns;
    size.ws_row = 40;
    let (mut ours, mut theirs) = (0, 0);
    let made = unsafe {
        libc::openpty(
            &raw mut ours,
            &raw mut theirs,
            std::ptr::null_mut(),
            std::ptr::null(),
            &raw const size,
        )
    };
    assert_eq!(made, 0);
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };
    let mut child = cmd
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE")
        .stdin(theirs.try_clone().unwrap())
        .stdout(theirs.try_clone().unwrap())
        .stderr(theirs)
        .spawn()
        .unwrap();
    // The command keeps its ends until it is told of others, and the
    // terminal would never be seen to close.
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut written = Vec::new();
    let mut terminal = fs::File::from(ours);
    let mut buffer = [0u8; 4096];
    // Reading fails once nobody holds the other end.
    while let Ok(n) = terminal.read(&mut buffer) {
        if n == 0 {
            break;
        }
        written.extend_from_slice(&buffer[..n]);
    }
    (child.wait().unwrap().success(), written)
}

#[test]
fn a_build_is_the_same_build_on_any_terminal_and_on_none() {
    if !observes() {
        return;
    }
    const FINISHED: &[u8] = b"\x1b[1m\x1b[92m    Finished\x1b[0m";
    let within = |text: &[u8], part: &[u8]| text.windows(part.len()).any(|at| at == part);
    let p = Project::whole();
    // Made with nobody watching, as an agent makes it.
    p.run(&["build"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    // Put back for someone at a terminal, in the terminal's colours, at
    // whatever width.
    for (round, columns) in [(1, 100), (2, 60)] {
        p.clean();
        let (worked, shown) = on_terminal(p.command().args(["build"]), columns);
        assert!(worked, "{}", String::from_utf8_lossy(&shown));
        assert_eq!(p.count("build_hit"), round, "{}", p.stats());
        assert!(
            within(&shown, FINISHED),
            "{}",
            String::from_utf8_lossy(&shown)
        );
    }
    // A build with a warning, made on a terminal: the compiler's warning
    // is in colour there.
    write(
        p.root.join("leaf/src/value.rs"),
        "pub fn value() -> String { let unused = 1; String::from(\"three\") }",
    );
    p.clean();
    let (worked, shown) = on_terminal(p.command().args(["build"]), 100);
    assert!(worked && within(&shown, b"unused"));
    assert!(within(&shown, b"\x1b[33mwarning") || within(&shown, b"mwarning"));
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
    // Put back in a narrower window as it was laid out, which is what
    // Cargo does with the warnings of a crate it finds up to date.
    p.clean();
    let (worked, shown) = on_terminal(p.command().args(["build"]), 60);
    assert!(worked && within(&shown, b"unused") && within(&shown, FINISHED));
    assert_eq!(p.count("build_hit"), 3, "{}", p.stats());
    // And where there is no terminal, without the colours.
    p.clean();
    let out = p.run(&["build"]);
    assert_eq!(p.count("build_hit"), 4, "{}", p.stats());
    assert!(
        !out.stderr.contains(&0x1b),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(within(&out.stderr, b"warning: unused variable: `unused`"));
    assert!(within(&out.stderr, b"    Finished"));
    // The other way round: recorded without a terminal, with the warning.
    write(
        p.root.join("leaf/src/value.rs"),
        "pub fn value() -> String { let idle = 1; String::from(\"four\") }",
    );
    p.clean();
    let out = p.run(&["build"]);
    assert!(within(&out.stderr, b"warning: unused variable: `idle`"));
    p.clean();
    let (worked, shown) = on_terminal(p.command().args(["build"]), 100);
    assert!(worked && within(&shown, b"unused variable: `idle`") && within(&shown, FINISHED));
    assert_eq!(p.count("build_hit"), 5, "{}", p.stats());
}

/// A build is right for the sources as they were when Jato looked at
/// them. One edited after that, while the files are still being written,
/// has to look newer to Cargo than the build does.
#[test]
fn an_edit_made_while_a_build_is_put_back_is_newer_than_the_build() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["build"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    for target in [true, false] {
        // Once into a target directory that is there, and once where
        // there is none.
        fs::remove_dir_all(p.root.join("target")).unwrap();
        if target {
            fs::create_dir(p.root.join("target")).unwrap();
        }
        let hold = p.temp.path().join(format!("go-{target}"));
        let mut build = p
            .command()
            .env("JATO_TEST_HOLD", &hold)
            .args(["build"])
            .spawn()
            .unwrap();
        let waiting = hold.with_extension("waiting");
        for _ in 0..4000 {
            if waiting.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(waiting.exists(), "the build never looked at its sources");
        // Saved again as it was: the time is what Cargo goes by.
        write(p.root.join("leaf/src/text file"), "one");
        write(&hold, "");
        assert!(build.wait().unwrap().success());
        assert_eq!(p.stale_for_cargo(&p.root, &p.root.join("target")), 2);
    }
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
}

#[test]
fn an_edit_right_after_a_build_is_put_back_is_compiled() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["build"]);
    // A file written in the same instant as the files of a build that was
    // put back must still look newer to Cargo than they do. The kernel
    // gives a written file the time of its last clock tick, which is a
    // little behind the clock a program reads.
    for round in 0..12 {
        p.clean();
        p.run(&["build"]);
        assert_eq!(p.count("build_hit"), round + 1, "{}", p.stats());
        let text = format!("round {round}");
        edit_leaf(&p.root, &text);
        let out = success(
            p.command()
                .env("JATO_EDIT_WINDOW", "600")
                .args(["run", "-q"]),
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{text}\n"));
        // Back to the build that is recorded.
        write(
            p.root.join("leaf/src/value.rs"),
            "pub fn value() -> String { format!(\"{}:{}\", include_str!(\"text file\"), option_env!(\"LEAF_ENV\").unwrap_or(\"none\")) }",
        );
    }
}

#[test]
fn generated_copies_replay_with_their_own_permissions() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"use std::{env, fs, path::PathBuf, os::unix::fs::PermissionsExt};
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for i in 0..64 {
        let path = out.join(format!("part-{i}"));
        fs::write(&path, [42; 4096]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600 | (i & 1))).unwrap();
    }
}"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { print!("{}", env!("OUT_DIR")); }"#,
    );
    let build = || {
        success(p.command().env("JATO_CACHE_SCRIPTS", "0").arg("build"));
        let app = p.root.join("target/debug/app");
        let out = PathBuf::from(String::from_utf8(success(&mut Command::new(app)).stdout).unwrap());
        for i in 0..64 {
            let path = out.join(format!("part-{i}"));
            assert_eq!(fs::read(&path).unwrap(), [42; 4096]);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600 | (i & 1)
            );
        }
    };
    build();
    p.clean();
    build();
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn a_build_recorded_once_is_filled_in_without_running_cargo() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("src/main.rs"),
        "fn main() { let unused_marker = 1; println!(\"{}\", leaf::value()); }",
    );
    let text = |out: &Output| String::from_utf8_lossy(&out.stderr).into_owned();
    let first = text(&p.run(&["build"]));
    assert!(
        first.contains("Compiling leaf") && first.contains("unused_marker"),
        "{first}"
    );
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let original = fs::read(p.root.join("target/debug/app")).unwrap();

    // Nothing changed: Cargo is not started, and what it would have said
    // about a build with nothing to do is said for it.
    let again = text(&p.run(&["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert!(!again.contains("Compiling"), "{again}");
    assert!(
        again.contains("unused_marker") && again.contains("Finished"),
        "{again}"
    );
    assert!(again.contains("generated 1 warning"), "{again}");

    // The whole target directory comes back, and Cargo finds nothing in
    // it that it would build again.
    p.clean();
    let (hits, misses) = p.during(|| drop(p.run(&["build"])));
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), 2);
    assert_eq!(fs::read(p.root.join("target/debug/app")).unwrap(), original);
    assert_eq!(p.stale_for_cargo(&p.root, &p.root.join("target")), 0);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");

    // Another target directory, and the same sources somewhere else.
    let elsewhere = p.temp.path().join("other/target");
    let before = p.count("build_hit");
    success(
        p.command()
            .env("CARGO_TARGET_DIR", &elsewhere)
            .args(["build"]),
    );
    assert_eq!(p.count("build_hit"), before + 1, "{}", p.stats());
    assert_eq!(p.stale_for_cargo(&p.root, &elsewhere), 0);
    let copy = p.temp.path().join("second/checkout");
    populate(&copy);
    fs::copy(p.root.join("src/main.rs"), copy.join("src/main.rs")).unwrap();
    fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    success(p.command_in(&copy).args(["build"]));
    assert_eq!(p.count("build_hit"), before + 2, "{}", p.stats());
    assert_eq!(p.count("build_miss"), 1, "{}", p.stats());
    assert_eq!(fs::read(copy.join("target/debug/app")).unwrap(), original);
    assert_eq!(p.stale_for_cargo(&copy, &copy.join("target")), 0);
    assert_eq!(
        success(p.command_in(&copy).args(["run", "-q"])).stdout,
        b"one:none\n"
    );
}

/// A pipe with a name, holding so many tokens, and its name.
fn tokens(dir: &Path, count: usize) -> (fs::File, PathBuf) {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("tokens");
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let mut pipe = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .unwrap();
    pipe.write_all(&vec![b'|'; count]).unwrap();
    (pipe, path)
}

/// A library of several modules, which the compiler turns into machine
/// code on as many threads as it gets tokens for.
fn several_modules(root: &Path) {
    let mut lib = String::from("mod value; pub use value::value;\n");
    for name in ["a", "b", "c", "d", "e", "f"] {
        lib.push_str(&format!("pub mod {name};\n"));
        write(
            root.join(format!("leaf/src/{name}.rs")),
            &format!(
                "pub fn {name}(n: u64) -> String {{ (0..n).map(|i| format!(\"{name}{{i}}\")).collect() }}\n"
            ),
        );
    }
    write(root.join("leaf/src/lib.rs"), &lib);
}

/// Whoever starts a build may share its tokens with it, make for one, in
/// a pipe that has a name. Every compiler opens that file, takes tokens
/// out of it and puts them back.
#[test]
fn tokens_in_a_pipe_with_a_name_are_no_input_of_a_compiler() {
    if !observes() {
        return;
    }
    let p = Project::new();
    several_modules(&p.root);
    let (_pipe, path) = tokens(&p.temp.path().join("shared"), 3);
    let told = format!("-j4 --jobserver-auth=fifo:{}", path.display());
    let build = || {
        success(
            p.command()
                .env("CARGO_MAKEFLAGS", &told)
                .args(["build", "--release"]),
        )
    };
    let (hits, misses) = p.during(|| drop(build()));
    assert_eq!((hits, misses), (0, 2), "{}", p.stats());
    assert_eq!(p.count("uncacheable"), 0, "{}", p.stats());
    p.clean();
    let (hits, misses) = p.during(|| drop(build()));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
}

/// Cargo makes a pipe for its tokens unless it is given one, and to hand
/// on a pipe without a name it starts every compiler as a copy of itself.
/// Jato gives it one with a name, and only where nothing says how many
/// compilers to run.
#[test]
fn cargo_is_given_its_tokens_by_name_unless_something_says_how_many() {
    if !observes() || std::thread::available_parallelism().is_ok_and(|n| n.get() < 2) {
        return;
    }
    let p = Project::whole();
    several_modules(&p.root);
    write(
        p.root.join("leaf/build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let told = std::env::var("CARGO_MAKEFLAGS").unwrap_or_default();
    let how = if told.contains("--jobserver-auth=fifo:") { "by name" } else { "handed down" };
    println!("cargo:rustc-env=LEAF_ENV={how}");
}
"#,
    );
    let program = |target: &Path| {
        let out = Command::new(target.join("debug/app")).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let build = |target: &Path, more: &[&str], jobs: Option<&str>| {
        let mut cmd = p.command();
        // An outer cargo test or make may already have set parallelism.
        for var in ["CARGO_BUILD_JOBS", "CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"] {
            cmd.env_remove(var);
        }
        if let Some(jobs) = jobs {
            cmd.env("CARGO_BUILD_JOBS", jobs);
        }
        success(
            cmd.env("JATO_JOBSERVER", "1")
                // The test script inspects CARGO_MAKEFLAGS itself, which build-script
                // caching intentionally excludes so jobserver pipes never bust the cache.
                .env("JATO_CACHE_SCRIPTS", "0")
                .env("CARGO_TARGET_DIR", target)
                .arg("build")
                .args(more),
        )
    };
    let first = p.root.join("target");
    build(&first, &[], None);
    assert_eq!(program(&first), "one:by name\n");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    // The pipe went with the build.
    let left: Vec<_> = fs::read_dir(p.temp.path().join("cache/locks/jobs"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with("tokens-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    // A build told how many is Cargo's to arrange, on the command line
    // or in its environment or settings.
    let second = p.temp.path().join("second");
    build(&second, &["-j2"], None);
    assert_eq!(program(&second), "one:handed down\n");
    let from_env = p.temp.path().join("from-env");
    build(&from_env, &[], Some("2"));
    assert_eq!(program(&from_env), "one:handed down\n");
    write(p.root.join(".cargo/config.toml"), "[build]\njobs = 2\n");
    let third = p.temp.path().join("third");
    build(&third, &[], None);
    assert_eq!(program(&third), "one:handed down\n");
}

/// A build has more files than a process may hold open at once.
#[test]
fn a_build_of_more_files_than_may_be_open_at_once_is_put_back() {
    use std::os::unix::process::CommandExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    for name in ["a", "b", "c", "d", "e", "f"] {
        write(
            p.root.join(format!("src/bin/{name}.rs")),
            "fn main() { println!(\"{}\", leaf::value()); }",
        );
    }
    p.run(&["build"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    fn files(dir: &Path) -> usize {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| match entry.file_type().unwrap().is_dir() {
                true => files(&entry.path()),
                false => 1,
            })
            .sum()
    }
    p.clean();
    let mut cmd = p.command();
    cmd.args(["build"]);
    unsafe {
        cmd.pre_exec(|| {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = 40;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    success(&mut cmd);
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    let back = files(&p.root.join("target"));
    assert!(back > 64, "only {back} files were put back");
    assert_eq!(p.stale_for_cargo(&p.root, &p.root.join("target")), 0);
}

#[test]
fn a_recorded_build_gives_way_to_anything_that_changed() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["build"]);
    // Builds restored whole, and builds that Cargo had to carry out: under
    // watch from an empty target, or on its own in one already built.
    let builds = || {
        (
            p.count("build_hit"),
            p.count("build_miss") + p.count("build_left_to_cargo"),
        )
    };
    assert_eq!(builds(), (0, 1));
    p.run(&["build"]);
    assert_eq!(builds(), (1, 1));

    // An edit, and its undoing.
    write(p.root.join("leaf/src/text file"), "two");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"two:none\n");
    p.run(&["build"]);
    write(p.root.join("leaf/src/text file"), "one");
    p.run(&["build"]);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");

    // A variable the code reads at compile time.
    let before = builds();
    success(p.command().env("LEAF_ENV", "set").args(["build"]));
    assert_eq!(builds().1, before.1 + 1, "{}", p.stats());
    assert_eq!(
        success(p.command().env("LEAF_ENV", "set").args(["run", "-q"])).stdout,
        b"one:set\n"
    );
    // One it does not read.
    let before = builds();
    p.run(&["build"]);
    success(p.command().env("UNRELATED", "x").args(["build"]));
    assert_eq!(builds(), (before.0 + 2, before.1), "{}", p.stats());

    // CI changes Cargo 1.100+'s default incremental setting, so it has its own
    // whole-build recipe and never collides with a local build.
    p.clean();
    let before = builds();
    success(p.command().env("CI", "true").args(["build"]));
    assert_eq!(builds(), (before.0, before.1 + 1), "{}", p.stats());
    success(p.command().env("CI", "true").args(["build"]));
    assert_eq!(builds(), (before.0 + 1, before.1 + 1), "{}", p.stats());
    p.run(&["build"]);
    assert_eq!(p.stale_for_cargo(&p.root, &p.root.join("target")), 0);

    // A manifest.
    let manifest = fs::read_to_string(p.root.join("leaf/Cargo.toml")).unwrap();
    write(
        p.root.join("leaf/Cargo.toml"),
        &format!("{manifest}\n[features]\nextra=[]\n"),
    );
    let before = builds();
    p.run(&["build"]);
    assert_eq!(builds().1, before.1 + 1, "{}", p.stats());

    // A file that makes the build fail must fail it, and a failed build
    // is not something to restore. Cargo itself does not look for this
    // file, so the target is cleared to make it run the compiler.
    write(p.root.join("leaf/src/value/mod.rs"), "pub fn value() {}");
    p.clean();
    for _ in 0..2 {
        let fail = p.command().arg("build").output().unwrap();
        assert!(!fail.status.success());
        assert!(String::from_utf8_lossy(&fail.stderr).contains("E0761"));
    }
    fs::remove_dir_all(p.root.join("leaf/src/value")).unwrap();
    p.run(&["build"]);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");

    // Without whole builds, every command goes to Cargo.
    let before = builds();
    success(p.command().env("JATO_WHOLE_BUILDS", "0").args(["build"]));
    assert_eq!(builds(), before);
}

#[test]
fn a_package_cargo_walks_is_recorded_with_its_target_inside_it() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // A build script that names no inputs: Cargo then looks at every file
    // of the package, by listing the directory the target is made in.
    write(p.root.join("build.rs"), "fn main() {}");
    write(p.root.join("notes/idea.txt"), "first");
    p.run(&["build"]);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    // The target directory now stands in that listing. The build is the
    // same build with it, without it, and in a checkout that has none yet.
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    p.clean();
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    let copy = p.temp.path().join("second/checkout");
    populate(&copy);
    for file in ["build.rs", "notes/idea.txt", "Cargo.lock"] {
        write(
            copy.join(file),
            &fs::read_to_string(p.root.join(file)).unwrap(),
        );
    }
    success(p.command_in(&copy).args(["build"]));
    assert_eq!(p.count("build_hit"), 3, "{}", p.stats());
    assert_eq!(p.count("build_miss"), 1, "{}", p.stats());
    assert_eq!(
        success(p.command_in(&copy).args(["run", "-q"])).stdout,
        b"one:none\n"
    );
    // A file added to the package is nothing this build examined. Cargo
    // listed the directories to compare the files' times with what it had
    // built, and would run the build script again to be safe. The script
    // was watched, and looked at none of this.
    for added in ["notes/another.txt", "extra.txt"] {
        let before = p.count("build_hit");
        write(p.root.join(added), "more");
        p.run(&["build"]);
        assert_eq!(p.count("build_hit"), before + 1, "{added}: {}", p.stats());
    }
    // A build script that looks at what a directory holds has examined
    // it, and a file added there makes another build.
    write(
        p.root.join("build.rs"),
        r#"fn main() {
    let count = std::fs::read_dir("notes").unwrap().count();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/count.rs"), format!("const COUNT: usize = {count};")).unwrap();
}
"#,
    );
    write(
        p.root.join("src/main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/count.rs\"));\nfn main() { println!(\"{COUNT}\"); }",
    );
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"2\n");
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"2\n");
    let before = p.count("build_hit");
    write(p.root.join("notes/third.txt"), "more");
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"3\n");
    assert_eq!(p.count("build_hit"), before, "{}", p.stats());
}

#[test]
fn a_run_of_edits_is_left_to_rustc_and_a_pause_ends_it() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // As a person would have it: results of edits made minutes apart.
    let spell = || {
        let mut cmd = p.command();
        cmd.env("JATO_EDIT_WINDOW", "600");
        cmd
    };
    let run = |cmd: &mut Command| String::from_utf8(success(cmd.args(["run", "-q"])).stdout);
    assert_eq!(run(&mut spell()).unwrap(), "one:none\n");
    let stored = p.count("stored");
    assert_eq!((stored, p.count("continued")), (2, 0), "{}", p.stats());

    // The first edit after a build is compiled under watch and recorded.
    write(p.root.join("leaf/src/text file"), "two");
    assert_eq!(run(&mut spell()).unwrap(), "two:none\n");
    success(spell().args(["build", "-q"]));
    assert_eq!(p.count("stored"), stored + 2, "{}", p.stats());
    assert_eq!(p.count("continued"), 0, "{}", p.stats());

    // Edits that follow within minutes are compiled by rustc from what it
    // saved, unwatched, and leave nothing in the cache.
    for text in ["three", "four"] {
        write(p.root.join("leaf/src/text file"), text);
        assert_eq!(run(&mut spell()).unwrap(), format!("{text}:none\n"));
        success(spell().args(["build", "-q"]));
    }
    assert_eq!(p.count("stored"), stored + 2, "{}", p.stats());
    assert_eq!(p.count("continued"), 4, "{}", p.stats());

    // The state before them is still known, as a whole build.
    write(p.root.join("leaf/src/text file"), "one");
    let known = p.count("build_hit");
    let (hits, misses) = p.during(|| assert_eq!(run(&mut spell()).unwrap(), "one:none\n"));
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), known + 1, "{}", p.stats());
    assert_eq!(p.count("continued"), 4, "{}", p.stats());

    // After a pause the next compilation is recorded again, so that a
    // checkout in long use still adds what it builds to the cache.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    write(p.root.join("leaf/src/text file"), "five");
    let after_pause = run(spell().env("JATO_EDIT_WINDOW", "1")).unwrap();
    assert_eq!(after_pause, "five:none\n");
    assert_eq!(p.count("stored"), stored + 4, "{}", p.stats());
    assert_eq!(p.count("continued"), 4, "{}", p.stats());
    p.clean();
    let known_after = p.count("build_hit");
    let (hits, misses) = p.during(|| assert_eq!(run(&mut spell()).unwrap(), "five:none\n"));
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), known_after + 1, "{}", p.stats());
}

#[test]
fn on_a_busy_machine_compilations_in_a_built_target_are_not_watched() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // A build made from nothing is recorded however busy the machine is.
    let busy = || {
        let mut cmd = p.command();
        cmd.env("JATO_EDIT_WINDOW", "600").env("JATO_BUSY", "0.001");
        cmd
    };
    success(busy().args(["build"]));
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    assert_eq!(p.count("stored"), 2, "{}", p.stats());
    // Put back and then edited, with every processor in use: the edited
    // crate and the one that depends on it are left to rustc, though
    // neither was compiled here lately.
    p.clean();
    success(busy().args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    edit_leaf(&p.root, "in a hurry");
    let out = success(busy().args(["run", "-q"]));
    assert_eq!(out.stdout, b"in a hurry\n");
    assert_eq!(p.count("stored"), 2, "{}", p.stats());
    assert_eq!(p.count("continued"), 2, "{}", p.stats());
    // rustc was handed the state it saved in the first build all the same.
    assert_eq!(p.count("state_given"), 2, "{}", p.stats());
    // With processors to spare the next crate to be edited is recorded.
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}!\", leaf::value()); }",
    );
    let out = success(busy().env("JATO_BUSY", "0").args(["run", "-q"]));
    assert_eq!(out.stdout, b"in a hurry!\n");
    assert_eq!(p.count("stored"), 2, "{}", p.stats());
    assert_eq!(p.count("continued"), 3, "{}", p.stats());
}

#[test]
fn a_target_directory_filled_in_from_a_record_is_marked_as_cargo_marks_it() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // The build is recorded in a target directory that another command
    // had already made, so Cargo does not write its mark during the build.
    p.run(&["check", "-q"]);
    let tag = fs::read(p.root.join("target/CACHEDIR.TAG")).unwrap();
    p.run(&["build", "-q"]);
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
    let elsewhere = p.temp.path().join("other/target");
    success(
        p.command()
            .env("CARGO_TARGET_DIR", &elsewhere)
            .args(["build", "-q"]),
    );
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(fs::read(elsewhere.join("CACHEDIR.TAG")).unwrap(), tag);
    assert_eq!(p.stale_for_cargo(&p.root, &elsewhere), 0);
}

#[test]
fn tests_and_programs_start_from_a_recorded_build() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("leaf/src/lib.rs"),
        "mod value; pub use value::value;\n#[test] fn works() { assert_eq!(value(), \"one:none\"); }",
    );
    write(
        p.root.join("src/main.rs"),
        "fn main() { let unused_marker = 1; println!(\"{}\", leaf::value()); }",
    );
    let passed = |out: &Output| String::from_utf8_lossy(&out.stdout).contains("1 passed");
    let said = |out: &Output| String::from_utf8_lossy(&out.stderr).into_owned();

    // The first test run makes its build where the build can be recorded
    // whole, showing what is compiled as it goes. Cargo then finds the
    // build done and says the rest once, as it would have alone.
    let first = p.run(&["test", "-p", "leaf", "works", "--", "--test-threads=1"]);
    assert!(passed(&first));
    let text = said(&first);
    assert_eq!(text.matches("Compiling leaf").count(), 1, "{text}");
    assert_eq!(text.matches("Finished").count(), 1, "{text}");
    assert_eq!(text.matches("Running").count(), 1, "{text}");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // The same for a program, whose warnings must not be shown twice.
    let first = p.run(&["run", "arguments", "--for", "the-program"]);
    assert_eq!(first.stdout, b"one:none\n");
    let text = said(&first);
    assert_eq!(text.matches("Compiling app").count(), 1, "{text}");
    assert_eq!(text.matches("unused variable").count(), 1, "{text}");
    assert_eq!(text.matches("Finished").count(), 1, "{text}");
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());

    p.clean();
    // Nothing is compiled or fetched one command at a time: the build the
    // test needs is put back whole, and Cargo then runs the tests. Which
    // tests are asked for does not change the build.
    let (hits, misses) = p.during(|| assert!(passed(&p.run(&["test", "-p", "leaf"]))));
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n"));
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    assert_eq!(p.count("build_miss"), 2, "{}", p.stats());
    // Asked for by itself, either build is the one already recorded.
    p.clean();
    p.run(&["test", "-p", "leaf", "--no-run"]);
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), 4, "{}", p.stats());
    assert_eq!(p.count("build_miss"), 2, "{}", p.stats());

    // A build that fails ahead of the command is the command's to report.
    write(
        p.root.join("src/main.rs"),
        "fn main() { missing_function(); }",
    );
    p.clean();
    let failed = p.command().args(["run"]).output().unwrap();
    assert_eq!(failed.status.code(), Some(101));
    let text = said(&failed);
    assert_eq!(text.matches("cannot find function").count(), 1, "{text}");
}

#[test]
fn compilers_are_not_started_through_another_cache_s_stand_ins() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if !observes() {
        return;
    }
    let p = Project::new();
    // A directory first on PATH in which `cc` leads to a compiler cache.
    // This one keeps a count of its uses, as such tools do, which no
    // result could be recorded around.
    let tools = p.temp.path().join("tools");
    let shims = p.temp.path().join("shims");
    let counted = p.temp.path().join("uses");
    write(
        tools.join("ccache"),
        &format!(
            "#!/bin/sh\necho used >> '{}'\nexec /usr/bin/cc \"$@\"\n",
            counted.display()
        ),
    );
    fs::set_permissions(tools.join("ccache"), fs::Permissions::from_mode(0o755)).unwrap();
    write(&counted, "");
    fs::create_dir_all(&shims).unwrap();
    for name in ["cc", "gcc", "c++"] {
        symlink(tools.join("ccache"), shims.join(name)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(shims.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let run = || {
        success(
            p.command()
                .env("PATH", &path)
                .env_remove("JATO_PATH")
                .args(["run", "-q"]),
        )
    };
    assert_eq!(run().stdout, b"one:none\n");
    assert_eq!(fs::read(&counted).unwrap(), b"", "the stand-in was used");
    assert_eq!(p.count("uncacheable"), 0, "{}", p.stats());
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(run().stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
    // A directory that holds anything else is somebody's own and is kept.
    write(shims.join("a-tool-of-mine"), "#!/bin/sh\n");
    p.clean();
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}!\", leaf::value()); }",
    );
    assert_eq!(run().stdout, b"one:none!\n");
    assert_ne!(
        fs::read(&counted).unwrap(),
        b"",
        "the directory was left out"
    );
    assert_eq!(p.count("uncacheable"), 1, "{}", p.stats());
}

#[test]
fn a_c_compiler_configured_behind_another_cache_is_named_alone() {
    let p = Project::new();
    // As a compiler cache's setup leaves it for build scripts to find.
    write(
        p.root.join(".cargo/config.toml"),
        "[build]\nincremental = true\n\n[env]\nHOST_CC = \"ccache cc\" # theirs\nHOST_CXX = \"g++\"\n",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            let read = |name| std::env::var(name).unwrap_or_default();
            let found = format!("{}|{}", read("HOST_CC"), read("HOST_CXX"));
            std::fs::write(std::path::Path::new(&read("OUT_DIR")).join("found.txt"), found).unwrap();
            println!("cargo:rerun-if-env-changed=HOST_CC");
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{}", include_str!(concat!(env!("OUT_DIR"), "/found.txt"))); }"#,
    );
    // Further away, where Cargo only looks for what the project leaves
    // unsaid.
    write(
        p.temp.path().join("cargo/config.toml"),
        "[env]\nHOST_CXX = \"ccache c++\"\n",
    );
    // Whatever the environment these tests run in says about compilers.
    let command = || {
        let mut cmd = p.command();
        cmd.env_remove("HOST_CC").env_remove("HOST_CXX");
        cmd
    };
    let found = |cmd: &mut Command| String::from_utf8(success(cmd.args(["run", "-q"])).stdout);
    assert_eq!(found(&mut command()).unwrap(), "cc|g++\n");
    // What the person set for this command themselves is theirs to set.
    assert_eq!(
        found(command().env("HOST_CC", "clang")).unwrap(),
        "clang|g++\n"
    );
    assert_eq!(
        found(command().env("HOST_CC", "sccache clang")).unwrap(),
        "clang|g++\n"
    );
    // Without Jato, Cargo applies its configuration as written.
    assert_eq!(
        found(command().env("JATO_DISABLE", "1")).unwrap(),
        "ccache cc|g++\n"
    );
}

#[test]
fn a_file_that_may_not_be_read_is_known_by_what_can_be_seen_of_it() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Somewhere on the machine a build script looks around in, as one
    // that searches for a library does, is a file kept from this user, and
    // a link to something in a directory kept from this user.
    let kept = p.temp.path().join("elsewhere/kept");
    let keep = |text: &str| {
        if kept.exists() {
            fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
        }
        write(&kept, text);
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o000)).unwrap();
    };
    keep("nobody's business");
    // The link is there, and where it leads cannot even be asked about:
    // to the build script that is as good as nothing being there.
    let closed = p.temp.path().join("elsewhere/closed");
    write(closed.join("inside"), "out of reach");
    let link = p.temp.path().join("elsewhere/link");
    std::os::unix::fs::symlink(closed.join("inside"), &link).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    write(
        p.root.join("build.rs"),
        &format!(
            r#"fn main() {{
                let path = {kept:?};
                let size = std::fs::metadata(path).unwrap().len();
                let _ = std::fs::read(path);
                assert!(std::fs::metadata({link:?}).is_err());
                let to = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("size.txt");
                std::fs::write(to, size.to_string()).unwrap();
            }}"#
        ),
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{}", include_str!(concat!(env!("OUT_DIR"), "/size.txt"))); }"#,
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"17\n");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"17\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // What the build script could see of it has changed.
    keep("nobody's business at all");
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"24\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Give the project in `root` a build script that compiles C from the
/// workspace with debugging information, the way the `cc` crate does it,
/// after asking the compiler whether a header is there.
fn compile_c(root: &Path) {
    write(root.join("native/answer.h"), "#define ANSWER 42\n");
    write(
        root.join("native/answer.c"),
        "#include \"answer.h\"\nint answer(void) { return ANSWER; }\n",
    );
    write(
        root.join("native/probe.c"),
        "#include <jato_extra.h>\nint probe(void) { return EXTRA; }\n",
    );
    write(
        root.join("build.rs"),
        r#"use std::process::Command;
        fn main() {
            let out = std::env::var("OUT_DIR").unwrap();
            let cc = |args: &[&str]| {
                Command::new("cc").args(args).status().unwrap().success()
            };
            // Whether the header is installed, as build scripts ask.
            let probe = format!("{out}/probe.o");
            if cc(&["-Iextra", "-c", "native/probe.c", "-o", &probe]) {
                println!("cargo:rustc-cfg=extra");
            }
            let object = format!("{out}/answer.o");
            assert!(cc(&["-g", "-O1", "-c", "native/answer.c", "-o", &object]));
            let library = format!("{out}/libanswer.a");
            let _ = std::fs::remove_file(&library);
            assert!(Command::new("ar").args(["crs", &library, &object]).status().unwrap().success());
            println!("cargo:rustc-link-search=native={out}");
            println!("cargo:rustc-link-lib=static=answer");
            println!("cargo:rerun-if-changed=native");
            println!("cargo:rustc-check-cfg=cfg(extra)");
        }"#,
    );
    write(
        root.join("src/main.rs"),
        r#"unsafe extern "C" { fn answer() -> i32; }
        fn main() {
            let extra = if cfg!(extra) { " and more" } else { "" };
            println!("{}{extra}", unsafe { answer() });
        }"#,
    );
}

/// The files a build script's C compiler left in `target`, by name.
fn compiled_c(target: &Path, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![target.join("debug/build")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                dirs.push(entry.path());
            } else if entry.file_name() == name {
                found.push(entry.path());
            }
        }
    }
    found
}

#[test]
fn c_that_a_build_script_compiles_is_remembered_like_rust() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    compile_c(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"42\n");
    // The compilation that worked is kept. The one that failed was an
    // answer to the build script, and is asked again another time.
    assert_eq!(p.count("tool_miss"), 2, "{}", p.stats());
    assert_eq!(p.count("tool_stored"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    // The compiler was told other names for the workspace, so what it
    // wrote for a debugger does not say where this checkout is.
    let objects = compiled_c(&p.root.join("target"), "answer.o");
    assert_eq!(objects.len(), 1, "{objects:?}");
    let object = fs::read(&objects[0]).unwrap();
    let names = |bytes: &[u8], needle: &Path| {
        let needle = needle.as_os_str().as_encoded_bytes();
        bytes.windows(needle.len()).any(|window| window == needle)
    };
    assert!(!names(&object, &p.root), "the object names its checkout");
    assert!(names(&object, Path::new("/proc/self/cwd")));

    // So another checkout is given the whole build.
    let copy = |name: &str| {
        let root = p.temp.path().join(name).join("checkout");
        populate(&root);
        compile_c(&root);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        root
    };
    let second = copy("second");
    assert_eq!(
        success(p.command_in(&second).args(["run", "-q"])).stdout,
        b"42\n"
    );
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_miss"), 2, "{}", p.stats());

    // In a checkout whose Rust differs, and whose build is not started
    // from the first one's, Cargo carries the build out and runs the build
    // script, whose compiler is given what was kept.
    let third = copy("third");
    let main = fs::read_to_string(third.join("src/main.rs")).unwrap();
    write(
        third.join("src/main.rs"),
        &main.replace("{}{extra}", "{}{extra}!"),
    );
    assert_eq!(
        success(
            p.command_in(&third)
                .env("JATO_NEAR", "0")
                .env("JATO_CACHE_SCRIPTS", "0")
                .args(["run", "-q"])
        )
        .stdout,
        b"42!\n"
    );
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_miss"), 3, "{}", p.stats());
    assert_eq!(compiled_c(&third.join("target"), "answer.o").len(), 1);

    // A header is as much a part of the compilation as the file naming it.
    write(third.join("native/answer.h"), "#define ANSWER 43\n");
    assert_eq!(
        success(p.command_in(&third).args(["run", "-q"])).stdout,
        b"43!\n"
    );
    assert_eq!(p.count("tool_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_stored"), 2, "{}", p.stats());

    // What the failed compilation looked for is something the whole build
    // depends on, though nothing else in the build looks there: once the
    // header is there, the build is another one.
    let fourth = copy("fourth");
    write(fourth.join("extra/jato_extra.h"), "#define EXTRA 1\n");
    let before = p.count("build_hit");
    assert_eq!(
        success(p.command_in(&fourth).args(["run", "-q"])).stdout,
        b"42 and more\n"
    );
    assert_eq!(p.count("build_hit"), before, "{}", p.stats());
    assert_eq!(p.count("uncacheable"), 0, "{}", p.stats());
}

#[test]
fn package_diagnostics_run_rustc_for_the_requested_packages() {
    let p = Project::new();
    // The application is broken, but its leaf library still passes.
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['leaf']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(p.root.join("src/main.rs"), "fn main() { missing(); }");
    let run = |args: &[&str]| {
        p.command()
            .args(["diag", "--json"])
            .args(args)
            .output()
            .unwrap()
    };
    let clean = run(&["-p", "leaf"]);
    assert!(
        clean.status.success(),
        "{}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let parsed: Value = serde_json::from_slice(&clean.stdout).unwrap();
    assert_eq!(parsed["compiler_check"], "passed");
    assert_eq!(parsed["packages"], serde_json::json!(["leaf"]));
    let broken = run(&["--package=leaf", "-p", "app", "src/main.rs"]);
    assert_eq!(broken.status.code(), Some(1));
    let parsed: Value = serde_json::from_slice(&broken.stdout).unwrap();
    assert_eq!(parsed["compiler_check"], "failed");
    assert!(
        parsed["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E0425")
    );
    assert!(!run(&["--workspace", "-p", "leaf"]).status.success());
}

#[test]
fn a_native_compile_with_piped_input_travels_with_its_build_script() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let setup = |root: &Path| {
        populate(root);
        compile_c(root);
        write(
            root.join("build.rs"),
            r##"use std::{env, fs, io::Write, process::{Command, Stdio}};
            fn main() {
                let out = env::var("OUT_DIR").unwrap();
                fs::copy("native/answer.h", format!("{out}/answer.h")).unwrap();
                let add = env::var("C_ADD").unwrap_or_else(|_| "0".into());
                let mut cc = Command::new("cc").current_dir(&out)
                    .args(["-g", "-x", "c", "-c", "-", "-o", "answer.o"])
                    .arg(format!("-DADD={add}")).stdin(Stdio::piped()).spawn().unwrap();
                cc.stdin.take().unwrap().write_all(b"#include \"answer.h\"\nint answer(void) { return ANSWER+ADD; }\n").unwrap();
                assert!(cc.wait().unwrap().success());
                assert!(Command::new("ar").current_dir(&out)
                    .args(["crs", "libanswer.a", "answer.o"]).status().unwrap().success());
                println!("cargo:rustc-link-search=native={out}");
                println!("cargo:rustc-link-lib=static=answer");
                println!("cargo:rustc-check-cfg=cfg(extra)");
                println!("cargo:rerun-if-changed=native/answer.h");
                println!("cargo:rerun-if-env-changed=C_ADD");
            }"##,
        );
    };
    let second = p.temp.path().join("other-checkout");
    setup(&p.root);
    setup(&second);
    let run = |root: &Path, target: &Path, flag: &str| {
        success(
            p.command_in(root)
                .env("CARGO_TARGET_DIR", target)
                .env("C_ADD", flag)
                .env("JATO_LOG", p.temp.path().join("trace"))
                .args(["run", "-q"]),
        )
        .stdout
    };
    let first_target = p.root.join("target");
    let external = p.temp.path().join("another-target");
    assert_eq!(run(&p.root, &first_target, "0"), b"42\n");
    let objects = compiled_c(&first_target, "answer.o");
    assert_eq!(objects.len(), 1);
    let bytes = fs::read(&objects[0]).unwrap();
    assert!(memchr::memmem::find(&bytes, first_target.as_os_str().as_encoded_bytes()).is_none());
    assert!(memchr::memmem::find(&bytes, b"/proc/self/cwd/target").is_some());
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    assert_eq!(run(&second, &external, "0"), b"42\n");
    assert_eq!(
        p.count("build_hit"),
        1,
        "{}",
        fs::read_to_string(p.temp.path().join("trace")).unwrap()
    );
    write(second.join("native/answer.h"), "#define ANSWER 44\n");
    assert_eq!(run(&second, &external, "0"), b"44\n");
    assert_eq!(run(&second, &external, "3"), b"47\n");
}

/// What a build script has compiled is the same work whichever command
/// the build is for. Cargo lists a directory more for the loader when it
/// runs a build script in a build than in a check.
#[test]
fn what_a_build_script_compiled_for_a_check_is_there_for_a_build() {
    if !observes() {
        return;
    }
    let p = Project::new();
    compile_c(&p.root);
    p.run(&["check"]);
    assert_eq!(p.count("tool_stored"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_hit"), 0, "{}", p.stats());
    let built = p.temp.path().join("built");
    // A new external target can now reuse the entire script. Force
    // the script to run so we also exercise its nested compiler.
    success(
        p.command()
            .env("JATO_CACHE_SCRIPTS", "0")
            .env("CARGO_TARGET_DIR", &built)
            .args(["build"]),
    );
    assert_eq!(p.count("tool_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_stored"), 1, "{}", p.stats());
    let out = Command::new(built.join("debug/app")).output().unwrap();
    assert_eq!(out.stdout, b"42\n");
    let replay = p.temp.path().join("replay");
    success(p.command().env("CARGO_TARGET_DIR", &replay).arg("build"));
    assert_eq!(p.count("script_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_hit"), 1, "{}", p.stats());
    let out = Command::new(replay.join("debug/app")).output().unwrap();
    assert_eq!(out.stdout, b"42\n");
    // And the other way round.
    let q = Project::new();
    compile_c(&q.root);
    q.run(&["build"]);
    success(
        q.command()
            .env("CARGO_TARGET_DIR", q.temp.path().join("checked"))
            .args(["check"]),
    );
    assert_eq!(q.count("tool_hit"), 1, "{}", q.stats());
}

#[test]
fn a_tool_whose_result_cannot_be_kept_is_part_of_the_build_all_the_same() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    // An assembler that says more than is worth keeping, and writes the
    // file it is given.
    let tools = p.temp.path().join("tools");
    write(
        tools.join("yasm"),
        "#!/bin/sh\nhead -c 5000000 /dev/zero | tr '\\0' x\necho assembled > \"$1\"\n",
    );
    fs::set_permissions(tools.join("yasm"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(tools.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    write(
        p.root.join("build.rs"),
        r#"use std::io::Write;
        use std::process::{Command, Stdio};
        fn main() {
            let out = std::env::var("OUT_DIR").unwrap();
            let said = Command::new("yasm").arg(format!("{out}/made.txt")).output().unwrap();
            assert!(said.status.success());
            assert_eq!(said.stdout.len(), 5_000_000);
            // And a compiler that is sent its source, which nobody saw.
            let mut cc = Command::new("cc")
                .args(["-x", "c", "-c", "-", "-o", &format!("{out}/piped.o")])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            cc.stdin.take().unwrap().write_all(b"int piped(void) { return 7; }\n").unwrap();
            assert!(cc.wait().unwrap().success());
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
            let object = include_bytes!(concat!(env!("OUT_DIR"), "/piped.o"));
            print!("{} {}", object.len() > 100, include_str!(concat!(env!("OUT_DIR"), "/made.txt")));
        }"#,
    );
    let run = || success(p.command().env("PATH", &path).args(["run", "-q"]));
    assert_eq!(run().stdout, b"true assembled\n");
    // Only the assembler asked for a result, and it could not be kept.
    assert_eq!(p.count("tool_miss"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_uncacheable"), 1, "{}", p.stats());
    assert_eq!(p.count("tool_stored"), 0, "{}", p.stats());
    // What both did is the build's own doing, and the build is kept.
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    // That build wrote the lock file. Put back, it finds the file as it
    // should be and leaves it alone: to Cargo the time of the newest file
    // in a package is the state of a build script that names no inputs,
    // and it would run this one again.
    let lock = || {
        fs::metadata(p.root.join("Cargo.lock"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let written = lock();
    p.clean();
    assert_eq!(run().stdout, b"true assembled\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(lock(), written);
    assert_eq!(p.count("tool_miss"), 1, "{}", p.stats());
}

#[test]
fn a_link_by_a_compiler_that_a_build_script_runs_is_that_compiler_s_work() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // A build script that has rustc build a small program, as some do to
    // find out about the machine. rustc starts the C compiler to link it,
    // with its own tools put first on PATH and files in a directory that
    // is named anew each time.
    write(
        p.root.join("build.rs"),
        r#"use std::process::Command;
        fn main() {
            let out = std::env::var("OUT_DIR").unwrap();
            std::fs::write(format!("{out}/probe.rs"), "fn main() { print!(\"probed\"); }").unwrap();
            let built = Command::new(std::env::var("RUSTC").unwrap())
                .args(["--crate-name", "probe", "--crate-type", "bin", "--out-dir", &out])
                .arg(format!("{out}/probe.rs"))
                .status()
                .unwrap();
            assert!(built.success());
            let said = Command::new(format!("{out}/probe")).output().unwrap();
            std::fs::write(format!("{out}/said.txt"), said.stdout).unwrap();
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{}", include_str!(concat!(env!("OUT_DIR"), "/said.txt"))); }"#,
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"probed\n");
    // No result is kept for the link by itself: it could never be asked
    // for again. The build as a whole is kept, and found again.
    assert_eq!(p.count("tool_miss"), 0, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"probed\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn a_tool_given_another_path_by_its_build_script_does_not_hide_the_build() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    compile_c(&p.root);
    // An assembler of the project's own, in a directory the build script
    // puts first on PATH for the compiler it starts.
    let tools = p.root.join("tools");
    write(tools.join("as"), "#!/bin/sh\nexec /usr/bin/as \"$@\"\n");
    fs::set_permissions(tools.join("as"), fs::Permissions::from_mode(0o755)).unwrap();
    let script = fs::read_to_string(p.root.join("build.rs")).unwrap();
    write(
        p.root.join("build.rs"),
        &script.replace(
            "Command::new(\"cc\").args(args)",
            "Command::new(\"cc\").env(\"PATH\", format!(\"{}/tools:{}\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap(), std::env::var(\"PATH\").unwrap())).args(args)",
        ),
    );
    assert_ne!(script, fs::read_to_string(p.root.join("build.rs")).unwrap());
    assert_eq!(p.run(&["run", "-q"]).stdout, b"42\n");
    assert_eq!(p.count("tool_stored"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    // The compiler looked along a PATH the build never had. What matters
    // to the build is what its own PATH finds, and that is as it was.
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"42\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

/// Whether watched programs tell of their own reads here: the library
/// they load for that is built for Linux x86_64 and aarch64.
fn notes() -> bool {
    cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) && std::env::var_os("JATO_NOTES").is_none_or(|v| v != "0")
}

#[test]
fn programs_tell_of_what_they_read_and_are_watched_as_well_without() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    compile_c(&p.root);
    assert_eq!(p.run(&["run", "-q"]).stdout, b"42\n");
    // The compilers said much of what they read themselves. What a
    // program's loader opens before the program runs is always reported.
    let noted = p.count("noted");
    if notes() {
        assert!(noted > 500 && p.count("reported") > 0, "{}", p.stats());
    } else {
        assert_eq!(noted, 0, "{}", p.stats());
    }
    // Watched by the kernel alone, the same build is the same build: the
    // record made one way is found the other, and what is recorded the
    // other way round is found again too.
    let alone = |root: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("JATO_NOTES", "0");
        cmd
    };
    p.clean();
    assert_eq!(success(alone(&p.root).args(["run", "-q"])).stdout, b"42\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    write(p.root.join("native/answer.h"), "#define ANSWER 44\n");
    p.clean();
    let before = p.count("noted");
    assert_eq!(success(alone(&p.root).args(["run", "-q"])).stdout, b"44\n");
    assert_eq!(p.count("noted"), before, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"44\n");
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
    // And a header the compiler read is still what the result depends
    // on, told of or reported.
    write(p.root.join("native/answer.h"), "#define ANSWER 45\n");
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"45\n");
    assert_eq!(p.count("build_hit"), 2, "{}", p.stats());
}

#[test]
fn the_library_in_watched_programs_stands_in_for_nothing_else() {
    if !observes() || !notes() {
        return;
    }
    let p = Project::whole();
    p.run(&["build"]);
    let libs: Vec<PathBuf> = fs::read_dir(p.temp.path().join("cache/lib"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension() == Some(OsStr::new("so")))
        .collect();
    let library = libs
        .iter()
        .find(|path| {
            path.file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|n| n.starts_with("jato-fast-"))
        })
        .expect("the read-note library is kept in the cache");
    // Every program Jato watches loads this ahead of its C library, and
    // anything it defined would be taken for the program's own. It may
    // define the functions it stands in for and nothing more: no memory
    // functions, and nothing a Rust program brings itself.
    let Ok(listed) = Command::new("nm")
        .args(["-D", "--defined-only"])
        .arg(library)
        .output()
    else {
        return;
    };
    let defined: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().last().map(str::to_owned))
        .collect();
    assert!(defined.len() > 10, "{defined:?}");
    for name in &defined {
        let stood_in_for = [
            "open", "stat", "access", "unlink", "rmdir", "mkdir", "rename",
        ]
        .iter()
        .any(|kind| name.trim_start_matches('_').contains(kind));
        assert!(stood_in_for, "{name} is defined for every watched program");
    }
    // The build-script interception library must export zero C symbols and
    // require no external shared libraries.
    if let Some(script_lib) = libs.iter().find(|path| {
        path.file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|n| n.starts_with("jato-script-"))
    }) {
        let script_syms = Command::new("nm")
            .args(["-D", "--defined-only"])
            .arg(script_lib)
            .output()
            .unwrap();
        let script_defined: Vec<String> = String::from_utf8_lossy(&script_syms.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().last().map(str::to_owned))
            .collect();
        assert!(
            script_defined.is_empty(),
            "jato-script library exported symbols: {script_defined:?}"
        );
        let script_needed = Command::new("readelf")
            .arg("-d")
            .arg(script_lib)
            .output()
            .unwrap();
        let script_needed_text = String::from_utf8_lossy(&script_needed.stdout);
        assert!(
            !script_needed_text.contains("(NEEDED)"),
            "{script_needed_text}"
        );
    }
    // And it asks nothing of the system but what every C library has, so
    // that it loads into a program built against another one.
    let needed = Command::new("readelf")
        .arg("-d")
        .arg(library)
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&needed.stdout).contains("NEEDED"),
        "the library names another it needs"
    );
}

#[test]
fn a_program_that_exits_while_its_threads_still_ask_is_recorded() {
    if !observes() {
        return;
    }
    // A program that exits takes its other threads with it, whatever they
    // were doing. One that was waiting for Jato to look at its call never
    // makes the call, and by the time Jato looks there is no thread left
    // to ask what the call named. rustc ends this way with its worker
    // threads still at work.
    let p = Project::whole();
    for round in 1..=3 {
        write(
            p.root.join("build.rs"),
            &format!(
                r#"// Round {round}.
fn main() {{
    let out = std::env::var("OUT_DIR").unwrap();
    for thread in 0..8 {{
        let out = out.clone();
        std::thread::spawn(move || loop {{
            // Calls that change something, which Jato is always shown.
            let dir = format!("{{out}}/made-by-{{thread}}");
            let _ = std::fs::create_dir(&dir);
            let _ = std::fs::remove_dir(&dir);
        }});
    }}
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::process::exit(0);
}}
"#
            ),
        );
        let _ = fs::remove_dir_all(p.root.join("target"));
        // Carried out by Cargo each time, so that the script runs.
        let out = success(p.command().env("JATO_NEAR", "0").args(["run", "-q"]));
        assert_eq!(out.stdout, b"one:none\n");
        assert_eq!(p.count("build_stored"), round, "{}", p.stats());
    }
}

#[test]
fn a_program_that_gives_up_the_way_to_tell_is_watched_all_the_same() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Something outside the package that nothing but the build script
    // reads, so that only watching the build script can know of it.
    let data = p.temp.path().join("elsewhere/data.txt");
    write(&data, "first");
    // The build script closes every descriptor it was started with above
    // the usual three, as some programs do, opens a file of its own where
    // the one for telling Jato was, and only then reads.
    write(
        p.root.join("build.rs"),
        &format!(
            r#"use std::os::fd::IntoRawFd;
            unsafe extern "C" {{
                fn close(fd: i32) -> i32;
                fn dup2(from: i32, to: i32) -> i32;
            }}
            fn main() {{
                let out = std::env::var("OUT_DIR").unwrap();
                for fd in 3..1024 {{
                    unsafe {{ close(fd) }};
                }}
                let mine = std::fs::File::create(format!("{{out}}/mine.txt")).unwrap().into_raw_fd();
                assert_eq!(unsafe {{ dup2(mine, 217) }}, 217);
                let text = std::fs::read_to_string({data:?}).unwrap();
                assert!(std::fs::metadata("Cargo.toml").unwrap().is_file());
                std::fs::write(format!("{{out}}/data.txt"), text).unwrap();
                println!("cargo:rerun-if-changed=build.rs");
            }}"#
        ),
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
            let mine = include_bytes!(concat!(env!("OUT_DIR"), "/mine.txt"));
            println!("{} {}", include_str!(concat!(env!("OUT_DIR"), "/data.txt")), mine.len());
        }"#,
    );
    // Nothing was written into the build script's own file.
    assert_eq!(p.run(&["run", "-q"]).stdout, b"first 0\n");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"first 0\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // What it read after that was seen: with the file changed, the build
    // is another one.
    write(&data, "second");
    p.clean();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"second 0\n");
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn rustdoc_configured_as_another_cache_s_stand_in_is_started_itself() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if !observes() {
        return;
    }
    let p = Project::whole();
    // As a compiler cache's setup leaves it: Cargo's configuration names a
    // link to the cache as rustdoc. This one keeps a count of its uses, as
    // such tools do, which no build could be recorded around.
    let tools = p.temp.path().join("tools");
    let counted = p.temp.path().join("uses");
    write(
        tools.join("kache"),
        &format!(
            "#!/bin/sh\necho used >> '{}'\nexec rustdoc \"$@\"\n",
            counted.display()
        ),
    );
    fs::set_permissions(tools.join("kache"), fs::Permissions::from_mode(0o755)).unwrap();
    write(&counted, "");
    let stand_in = p.temp.path().join("shims/rustdoc");
    fs::create_dir_all(stand_in.parent().unwrap()).unwrap();
    symlink(tools.join("kache"), &stand_in).unwrap();
    write(
        p.root.join(".cargo/config.toml"),
        &format!(
            "[build]\nincremental = true\nrustdoc = \"{}\"\n",
            stand_in.display()
        ),
    );
    // A build script that asks rustdoc for its version, as those that
    // describe the build to the program do.
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            let rustdoc = std::env::var_os("RUSTDOC").unwrap();
            let out = std::process::Command::new(rustdoc).arg("-V").output().unwrap();
            assert!(out.status.success());
            let to = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("doc.txt");
            std::fs::write(to, out.stdout).unwrap();
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/doc.txt"))); }"#,
    );
    let command = || {
        let mut cmd = p.command();
        cmd.env_remove("RUSTDOC").env_remove("CARGO_BUILD_RUSTDOC");
        cmd
    };
    let version = success(command().args(["run", "-q"])).stdout;
    assert!(version.starts_with(b"rustdoc "), "{version:?}");
    assert_eq!(fs::read(&counted).unwrap(), b"", "the stand-in was used");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    p.clean();
    assert_eq!(success(command().args(["run", "-q"])).stdout, version);
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    // What the person names for this command themselves is looked at in
    // the same way.
    p.clean();
    success(command().env("RUSTDOC", &stand_in).args(["build"]));
    assert_eq!(fs::read(&counted).unwrap(), b"", "the stand-in was used");
    // Without Jato, Cargo applies its configuration as written.
    p.clean();
    success(command().env("JATO_DISABLE", "1").args(["build"]));
    assert_ne!(fs::read(&counted).unwrap(), b"", "Cargo was told otherwise");
}

/// Give `leaf` a body that the compiler has to compile anew.
fn edit_leaf(root: &Path, text: &str) {
    write(
        root.join("leaf/src/value.rs"),
        &format!("pub fn value() -> String {{ String::from({text:?}) }}"),
    );
}

#[test]
fn concurrent_edits_share_one_saved_session_but_run_their_own_programs() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let checkouts: Vec<_> = (1..=3)
        .map(|branch| {
            let root = p.temp.path().join(format!("checkout-{branch}"));
            write(
                root.join("Cargo.toml"),
                "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
            );
            write(
                root.join("src/main.rs"),
                &format!("fn main() {{ println!(\"{branch}\"); }}"),
            );
            root
        })
        .collect();
    std::thread::scope(|scope| {
        for (i, root) in checkouts.iter().enumerate() {
            let mut cmd = p.command_in(root);
            scope.spawn(move || {
                success(cmd.env("JATO_KEEP_FOR", "600").arg("build"));
                let out = success(&mut Command::new(root.join("target/debug/app")));
                assert_eq!(out.stdout, format!("{}\n", i + 1).as_bytes());
            });
        }
    });
    assert_eq!(p.count("state_saved"), 1, "{}", p.stats());
}

#[test]
fn the_compiler_s_saved_state_is_kept_for_other_checkouts() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // With the pauses a person leaves between edits.
    let command = |root: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("JATO_EDIT_WINDOW", "600");
        cmd
    };
    let run = |root: &Path| String::from_utf8(success(command(root).args(["run", "-q"])).stdout);
    let sessions = |root: &Path| {
        fs::read_dir(root.join("target/debug/incremental"))
            .map(|crates| crates.flatten().count())
            .unwrap_or(0)
    };
    success(command(&p.root).args(["build"]));
    // Both crates are the workspace's own, which rustc compiles so that it
    // can compile them again faster. What it saved for that is kept.
    assert_eq!(p.count("state_saved"), 2, "{}", p.stats());
    assert_eq!(p.count("state_given"), 0, "{}", p.stats());

    // A second checkout starts from the recorded build. Nothing in it has
    // been compiled there, so rustc has saved nothing there.
    let copy = p.temp.path().join("second/checkout");
    populate(&copy);
    fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    success(command(&copy).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(sessions(&copy), 0);

    // Its first edit is compiled from the state saved in the first one.
    edit_leaf(&copy, "edited");
    assert_eq!(run(&copy).unwrap(), "edited\n");
    assert_eq!(p.count("state_given"), 2, "{}", p.stats());
    assert_eq!(sessions(&copy), 2);
    // From then on that checkout has state of its own.
    edit_leaf(&copy, "edited again");
    assert_eq!(run(&copy).unwrap(), "edited again\n");
    assert_eq!(p.count("state_given"), 2, "{}", p.stats());
    assert_eq!(p.count("state_saved"), 2, "{}", p.stats());

    // The same in the checkout it came from, once its target is gone.
    p.clean();
    edit_leaf(&p.root, "here");
    assert_eq!(run(&p.root).unwrap(), "here\n");
    assert_eq!(p.count("state_given"), 4, "{}", p.stats());

    // What is kept is replaced by newer state once it has been there a
    // while, so that it follows the sources. The older lot goes.
    let kept = p.stats()["entries"].as_u64().unwrap();
    let third = p.temp.path().join("third/checkout");
    populate(&third);
    fs::copy(p.root.join("Cargo.lock"), third.join("Cargo.lock")).unwrap();
    success(command(&third).args(["build"]));
    edit_leaf(&third, "renewed");
    let trace = p.temp.path().join("state-renewal.log");
    let out = success(
        command(&third)
            .env("JATO_LOG", &trace)
            .env("JATO_KEEP_FOR", "0")
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, b"renewed\n");
    assert_eq!(p.count("state_given"), 6, "{}", p.stats());
    assert_eq!(p.count("state_saved"), 4, "{}", p.stats());
    let log = fs::read_to_string(&trace).unwrap();
    let states: Vec<_> = log
        .lines()
        .filter(|line| line.contains("state recording record_ms="))
        .collect();
    assert_eq!(states.len(), 2, "{log}");
    let links: Vec<_> = log
        .lines()
        .filter(|line| line.contains("[state-links]"))
        .collect();
    assert_eq!(links.len(), 2, "{log}");
    for line in links {
        assert!(
            recording_field(line, "linked=") <= recording_field(line, "temps="),
            "{line}"
        );
        assert!(
            (1..=4).contains(&recording_field(line, "workers=")),
            "{line}"
        );
        assert!(line.contains("link_us="), "{line}");
    }
    for line in states {
        let phases: u64 = [
            "lookup_ms=",
            "scan_ms=",
            "tables_ms=",
            "work_products_ms=",
            "prepare_ms=",
            "publish_ms=",
            "cleanup_ms=",
        ]
        .into_iter()
        .map(|name| recording_field(line, name))
        .sum();
        let field = |name| recording_field(line, name);
        assert!(phases <= field("record_ms="), "{line}");
        assert!(field("bytes=") > 0, "{line}");
        assert!(field("temps=") <= field("read="), "{line}");
        assert!(field("read=") <= field("files="), "{line}");
    }
    assert!(log.contains("[index-writer] operation=publish "));
    assert!(
        !log.contains("[index-writer] operation=retire "),
        "renewal requested a second writer"
    );
    // Two crate results plus the continued whole build, and no extra state
    // entries (the older state lot was replaced in place).
    assert_eq!(
        p.stats()["entries"].as_u64().unwrap(),
        kept + 3,
        "{}",
        p.stats()
    );
    assert_eq!(p.count("damaged"), 0, "{}", p.stats());
    // The next checkout is handed the newer lot.
    let fourth = p.temp.path().join("fourth/checkout");
    populate(&fourth);
    fs::copy(p.root.join("Cargo.lock"), fourth.join("Cargo.lock")).unwrap();
    success(command(&fourth).args(["build"]));
    edit_leaf(&fourth, "after that");
    assert_eq!(run(&fourth).unwrap(), "after that\n");
    assert_eq!(p.count("state_given"), 8, "{}", p.stats());
    assert_eq!(p.count("state_saved"), 4, "{}", p.stats());

    // Asked not to, Jato leaves rustc to start from nothing.
    p.clean();
    edit_leaf(&p.root, "from nothing");
    let out = success(
        command(&p.root)
            .env("JATO_SAVED_STATE", "0")
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, b"from nothing\n");
    assert_eq!(p.count("state_given"), 8, "{}", p.stats());
}

#[test]
fn saved_state_follows_a_library_into_a_target_directory_elsewhere() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Each checkout builds into a scratch directory of its own that is not
    // inside it, exercising the descriptor-alias fallback (JATO_MOUNT=0).
    let command = |root: &Path, target: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("JATO_EDIT_WINDOW", "600")
            .env("JATO_MOUNT", "0")
            .env("CARGO_TARGET_DIR", target);
        cmd
    };
    let first = p.temp.path().join("scratch/first");
    success(command(&p.root, &first).args(["build"]));
    // The library's state is kept: rustc writes a library itself, and can
    // be given its target directory under a name that is the same
    // anywhere. The program's is not, since a linker writes that.
    assert_eq!(p.count("state_saved"), 1, "{}", p.stats());

    let copy = p.temp.path().join("second/checkout");
    populate(&copy);
    fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    let second = p.temp.path().join("scratch/second");
    success(command(&copy, &second).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    edit_leaf(&copy, "edited elsewhere");
    let out = success(command(&copy, &second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"edited elsewhere\n");
    assert_eq!(p.count("state_given"), 1, "{}", p.stats());
    assert_eq!(p.count("uncacheable"), 0, "{}", p.stats());
    // What was compiled this way is a whole-build result like any other.
    fs::remove_dir_all(&second).unwrap();
    let hits_before = p.count("build_hit");
    let (hits, misses) = p.during(|| {
        let out = success(command(&copy, &second).args(["run", "-q"]));
        assert_eq!(out.stdout, b"edited elsewhere\n");
    });
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), hits_before + 1, "{}", p.stats());
}

#[test]
fn a_wrapper_rewritten_with_the_same_mtime_must_be_probed_again() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    let compiler = p.temp.path().join("tools/rustc");
    let probes = p.temp.path().join("tools/probes.log");
    let install = |line: &str| {
        write(
            &compiler,
            &format!(
                "#!/bin/bash\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"jato_held\" ]; then echo probe >> '{}'; fi\ndone\n{line}\nexec rustc \"$@\"\n",
                probes.display()
            ),
        );
        fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();
        let file = fs::File::open(&compiler).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
            .unwrap();
        file.metadata().unwrap().len()
    };
    let run = |name: &str| {
        edit_leaf(&p.root, name);
        let out = success(
            p.command()
                .env("JATO_NEAR", "0")
                .env("JATO_SEED", "0")
                .env("JATO_MOUNT", "0")
                .env("JATO_EDIT_WINDOW", "600")
                .env("CARGO_TARGET_DIR", p.temp.path().join("scratch").join(name))
                .env("RUSTC", &compiler)
                .args(["run", "-q"]),
        );
        assert_eq!(out.stdout, format!("{name}\n").as_bytes());
        fs::read_to_string(&probes).unwrap().lines().count()
    };
    let len = install("#exec219<&-");
    assert_eq!(run("first"), 1);
    assert_eq!(install("exec 219<&-"), len);
    assert_eq!(run("second"), 2);
    assert_eq!(run("third"), 2);
}

#[test]
fn a_compiler_that_gives_up_what_it_inherits_is_told_its_real_directory() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    // The compiler behind a program that closes what it was started with,
    // as a launcher written in some languages does without being asked.
    let closing = p.temp.path().join("tools/rustc");
    let probes = p.temp.path().join("tools/probes.log");
    write(
        &closing,
        &format!(
            "#!/bin/bash\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"jato_held\" ]; then echo probe >> '{}'; fi\ndone\nexec 219<&-\nexec rustc \"$@\"\n",
            probes.display()
        ),
    );
    fs::set_permissions(&closing, fs::Permissions::from_mode(0o755)).unwrap();
    let command = |root: &Path, target: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("JATO_EDIT_WINDOW", "600")
            .env("JATO_MOUNT", "0")
            .env("CARGO_TARGET_DIR", target)
            .env("RUSTC", &closing);
        cmd
    };
    let first = p.temp.path().join("scratch/first");
    let out = success(command(&p.root, &first).args(["run", "-q"]));
    assert_eq!(out.stdout, b"one:none\n");
    // Jato found that out before any crate was compiled, remembered the
    // answer in index-v3.mdbx without creating a lock file, and what the
    // compiler saved for an output directory named as it is stays there.
    assert_eq!(p.count("state_saved"), 0, "{}", p.stats());
    assert_eq!(
        fs::read_to_string(&probes)
            .unwrap_or_default()
            .lines()
            .count(),
        1,
        "descriptor probe should run once"
    );
    assert!(
        fs::read_dir(p.temp.path().join("cache/locks"))
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_name().to_string_lossy().starts_with("held-")),
        "probe results belong in index-v3.mdbx, not locks/"
    );

    let copy = p.temp.path().join("second/checkout");
    populate(&copy);
    fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    let second = p.temp.path().join("scratch/second");
    success(command(&copy, &second).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    edit_leaf(&copy, "edited elsewhere");
    let out = success(command(&copy, &second).args(["run", "-q"]));
    assert_eq!(out.stdout, b"edited elsewhere\n");
    assert_eq!(
        fs::read_to_string(&probes)
            .unwrap_or_default()
            .lines()
            .count(),
        1,
        "remembered probe result should not re-run on later builds"
    );
    assert_eq!(p.count("state_given"), 0, "{}", p.stats());
    assert_eq!(p.count("uncacheable"), 0, "{}", p.stats());
}

#[test]
fn mounted_builds_record_and_survive_continued_path_after_saved_state() {
    if !observes() {
        return;
    }
    let p = Project::new();
    // 1. Cold build with default mount enabled must record cleanly (no
    //    `reported writing .../mnt/target/.../*.d, which was not seen`).
    success(p.command().args(["build"]));
    assert_eq!(p.count("uncacheable"), 0, "{}", p.stats());
    assert!(p.count("stored") >= 2, "{}", p.stats());
    assert!(p.count("state_saved") >= 1, "{}", p.stats());

    // 2. Clean target in the same checkout must hit the cache cleanly.
    p.clean();
    let (hits, misses) = p.during(|| {
        success(p.command().args(["build"]));
    });
    assert!(
        hits >= 2 && misses == 0,
        "hits={hits} misses={misses} {}",
        p.stats()
    );

    // 3. Repeated fresh checkouts through RUSTC_WRAPPER=jato (`wrap_alone`)
    //    on a busy machine (`JATO_BUSY=0.001`, `JATO_EDIT_WINDOW=600`):
    //    `give_saved_state` spawns worker threads (`options_mark` + `place_saved`),
    //    then `Run::Continued` immediately enters the target mount namespace
    //    before `exec()`. Must never fail with `unshare` EINVAL (exit 1).
    let bin = env!("CARGO_BIN_EXE_jato");
    for i in 0..8 {
        let copy = p.temp.path().join(format!("fresh-{i}"));
        populate(&copy);
        fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
        edit_leaf(&copy, &format!("fresh-{i}"));
        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(&copy)
            .env("CARGO_HOME", p.temp.path().join("cargo"))
            .env("CARGO_TARGET_DIR", copy.join("target"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("JATO_CACHE_DIR", p.temp.path().join("cache"))
            .env("RUSTC_WRAPPER", bin)
            .env("JATO_EDIT_WINDOW", "600")
            .env("JATO_BUSY", "0.001")
            .env("TERM", "xterm-256color")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_BOOTSTRAP")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_MOUNT")
            .env_remove("JATO_WHOLE_BUILDS")
            .args(["build"]);
        let out = success(&mut cmd);
        assert!(
            out.status.success(),
            "iter {i} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(p.count("state_given") >= 8, "{}", p.stats());
    assert!(p.count("continued") >= 8, "{}", p.stats());
}

/// The object files rustc keeps for the crate whose name starts with
/// `krate`, counted on either side of the widest gap between the times
/// they were written: those there before, and those written after.
fn object_files(incremental: &Path, krate: &str) -> (usize, usize) {
    let state = fs::read_dir(incremental)
        .unwrap()
        .flatten()
        .find(|dir| dir.file_name().to_string_lossy().starts_with(krate))
        .unwrap();
    let mut times: Vec<std::time::SystemTime> = fs::read_dir(state.path())
        .unwrap()
        .flatten()
        .filter(|session| session.path().is_dir())
        .flat_map(|session| fs::read_dir(session.path()).unwrap().flatten())
        .filter(|file| file.path().extension() == Some(OsStr::new("o")))
        .map(|file| file.metadata().unwrap().modified().unwrap())
        .collect();
    times.sort();
    let gaps = times
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]).unwrap());
    let widest = gaps.enumerate().max_by_key(|(_, gap)| *gap);
    match widest {
        // The compiler pauses for longer than this before it starts.
        Some((at, gap)) if gap > std::time::Duration::from_millis(100) => {
            (at + 1, times.len() - at - 1)
        }
        _ => (0, times.len()),
    }
}

#[test]
fn rustc_accepts_and_verifies_saved_state_from_another_checkout() {
    let Some(rustc) = std::env::var_os("JATO_TEST_NIGHTLY") else {
        return;
    };
    let cargo = Path::new(&rustc).with_file_name("cargo");
    let p = Project::whole();
    // The compiler behind a pause. An object file that was there before
    // the compiler started is then much older than one it writes, however
    // quick or busy the machine is.
    let slow = p.temp.path().join("slow/rustc");
    write(
        &slow,
        &format!(
            "#!/bin/sh\nsleep 0.2\nexec '{}' \"$@\"\n",
            Path::new(&rustc).display()
        ),
    );
    fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let rustc = slow;
    // The compiler says when it turns saved state down, and checks every
    // result it takes from it against one computed afresh.
    let command = |root: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("CARGO", &cargo)
            .env("RUSTC", &rustc)
            .env("RUSTFLAGS", "-Zincremental-info -Zincremental-verify-ich")
            .env_remove("RUSTUP_TOOLCHAIN")
            .env("JATO_EDIT_WINDOW", "600");
        cmd
    };
    // Two modules, which rustc compiles to separate object files.
    let sources = |root: &Path| {
        write(
            root.join("src/main.rs"),
            "mod a; mod b; fn main() { println!(\"{}{}\", a::text(), b::text()); }",
        );
        write(
            root.join("src/a.rs"),
            "pub fn text() -> String { leaf::value() }",
        );
        write(
            root.join("src/b.rs"),
            "pub fn text() -> &'static str { \"!\" }",
        );
    };
    let edit = |root: &Path, marks: &str| {
        let (open, close) = marks.split_at(1);
        write(
            root.join("src/a.rs"),
            &format!("pub fn text() -> String {{ format!(\"{open}{{}}{close}\", leaf::value()) }}"),
        )
    };
    let checkout = |name: &str| {
        let root = p.temp.path().join(name).join("checkout");
        populate(&root);
        sources(&root);
        fs::copy(p.root.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
        root
    };
    sources(&p.root);
    success(command(&p.root).args(["build"]));
    assert_eq!(p.count("state_saved"), 2, "{}", p.stats());

    let second = checkout("second");
    success(command(&second).args(["build"]));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    edit(&second, "<>");
    let built = success(command(&second).args(["build"]));
    let said = String::from_utf8_lossy(&built.stderr);
    assert_eq!(p.count("state_given"), 1, "{}", p.stats());
    assert!(said.contains("[incremental]"), "{said}");
    assert!(!said.contains("ignoring cache"), "{said}");
    assert_eq!(
        success(command(&second).args(["run", "-q"])).stdout,
        b"<one:none>!\n"
    );
    // For a program rustc takes its analysis from the state and generates
    // all code again: it ties generated code to the real paths of the
    // libraries a program is linked with, and those are in another target
    // directory here.

    // With the state as it was saved, rustc turns it down: it was made
    // under another workspace's path. This is what the adjustment is for.
    let third = checkout("third");
    success(command(&third).args(["build"]));
    let from = fs::read_dir(p.root.join("target/debug/incremental")).unwrap();
    for krate in from.flatten() {
        let to = third
            .join("target/debug/incremental")
            .join(krate.file_name());
        fs::create_dir_all(&to).unwrap();
        for entry in fs::read_dir(krate.path()).unwrap().flatten() {
            let dest = to.join(entry.file_name());
            if entry.path().is_dir() {
                fs::create_dir_all(&dest).unwrap();
                for file in fs::read_dir(entry.path()).unwrap().flatten() {
                    fs::copy(file.path(), dest.join(file.file_name())).unwrap();
                }
            } else {
                fs::copy(entry.path(), dest).unwrap();
            }
        }
    }
    edit(&third, "[]");
    let built = success(command(&third).args(["build"]));
    let said = String::from_utf8_lossy(&built.stderr);
    assert!(said.contains("ignoring cache"), "{said}");
    assert_eq!(p.count("state_given"), 1, "{}", p.stats());

    // The same for a library whose target directory is somewhere else and
    // reaches the compiler on a descriptor.
    let outside = |name: &str| p.temp.path().join("scratch").join(name);
    let leaf_edit = |root: &Path, text: &str| {
        write(
            root.join("leaf/src/lib.rs"),
            "mod value; mod other; pub use value::value; pub use other::other;",
        );
        write(
            root.join("leaf/src/other.rs"),
            "pub fn other() -> u32 { 7 }",
        );
        edit_leaf(root, text);
    };
    let fourth = checkout("fourth");
    leaf_edit(&fourth, "kept");
    success(
        command(&fourth)
            .env("CARGO_TARGET_DIR", outside("fourth"))
            .env("JATO_KEEP_FOR", "0")
            .args(["build"]),
    );
    let fifth = checkout("fifth");
    leaf_edit(&fifth, "kept");
    let mut restore = command(&fifth);
    restore.env("CARGO_TARGET_DIR", outside("fifth"));
    success(restore.args(["build"]));
    let given = p.count("state_given");
    leaf_edit(&fifth, "handed on");
    let mut build = command(&fifth);
    build.env("CARGO_TARGET_DIR", outside("fifth"));
    let built = success(build.args(["build"]));
    let said = String::from_utf8_lossy(&built.stderr);
    assert!(p.count("state_given") > given, "{}", p.stats());
    assert!(!said.contains("ignoring cache"), "{said}");
    // The object file of the module that was not edited is the one the
    // state came with, there before the compiler started. The edited
    // module's was written after.
    let (kept, compiled) = object_files(&outside("fifth").join("debug/incremental"), "leaf-");
    assert!(kept > 0 && compiled > 0, "{kept} kept, {compiled} compiled");

    // And for a library whose target directory is inside its checkout.
    let sixth = checkout("sixth");
    leaf_edit(&sixth, "kept inside");
    success(command(&sixth).env("JATO_KEEP_FOR", "0").args(["build"]));
    let seventh = checkout("seventh");
    leaf_edit(&seventh, "kept inside");
    success(command(&seventh).args(["build"]));
    let given = p.count("state_given");
    leaf_edit(&seventh, "handed on inside");
    let built = success(command(&seventh).args(["build"]));
    let said = String::from_utf8_lossy(&built.stderr);
    assert!(p.count("state_given") > given, "{}", p.stats());
    assert!(!said.contains("ignoring cache"), "{said}");
    let (kept, compiled) = object_files(&seventh.join("target/debug/incremental"), "leaf-");
    assert!(kept > 0 && compiled > 0, "{kept} kept, {compiled} compiled");
}

#[test]
fn stopping_the_build_ahead_of_a_test_stops_the_command() {
    use std::io::{BufRead, BufReader, Read};
    if !observes() {
        return;
    }
    let p = Project::whole();
    // A build that takes long enough to be interrupted.
    write(
        p.root.join("build.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(8)); }",
    );
    write(
        p.root.join("src/main.rs"),
        "fn main() {}\n#[test] fn never_reached() { println!(\"the test ran\"); }",
    );
    let mut child = p
        .command()
        .args(["test", "--", "--nocapture"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Cargo says so when it starts on the package with the build script.
    let mut progress = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("Compiling app") {
        line.clear();
        assert_ne!(progress.read_line(&mut line).unwrap(), 0, "no build began");
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    success(Command::new("kill").args(["-INT", &child.id().to_string()]));
    let status = child.wait().unwrap();
    let mut printed = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut printed)
        .unwrap();
    assert_eq!(status.code(), Some(130), "{printed}");
    assert!(!printed.contains("the test ran"), "{printed}");
}

/// A procedural macro crate whose macros read things the compiler is never
/// told about: a file, the names in a directory, and a variable.
fn add_macros(root: &Path) {
    write(
        root.join("macros/Cargo.toml"),
        "[package]\nname='macros'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n",
    );
    write(
        root.join("macros/src/lib.rs"),
        r#"use proc_macro::TokenStream;
fn literal(text: String) -> TokenStream { format!("{text:?}").parse().unwrap() }
fn dir() -> String { std::env::var("CARGO_MANIFEST_DIR").unwrap() }
#[proc_macro]
pub fn hidden(_: TokenStream) -> TokenStream {
    literal(std::fs::read_to_string(format!("{}/hidden.txt", dir())).unwrap())
}
#[proc_macro]
pub fn names(_: TokenStream) -> TokenStream {
    let mut names: Vec<String> = std::fs::read_dir(format!("{}/assets", dir())).unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    literal(names.join(","))
}
#[proc_macro]
pub fn setting(_: TokenStream) -> TokenStream {
    literal(std::env::var("MACRO_SETTING").unwrap_or_default())
}
// The nearest `.settings/value` in the directories above the crate, the
// way tools look for the settings that apply to a project.
#[proc_macro]
pub fn nearest(_: TokenStream) -> TokenStream {
    let found = std::path::Path::new(&dir())
        .ancestors()
        .skip(1)
        .find_map(|above| std::fs::read_to_string(above.join(".settings/value")).ok());
    literal(found.unwrap_or_default())
}
"#,
    );
}

#[test]
fn settings_found_above_a_crate_are_found_again_from_where_it_is_kept() {
    if !observes() {
        return;
    }
    // A workspace kept inside a directory whose name is how the settings
    // it looks for begin, as the crates Cargo downloads are kept inside
    // its home directory, where its settings are.
    let p = Project::named("top/.settings/ws");
    let ready = |root: &Path, value: &str| {
        add_macros(root);
        write(
            root.join("leaf/Cargo.toml"),
            "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='../macros'}\n",
        );
        write(root.join("leaf/src/lib.rs"), "pub use macros::*;");
        write(
            root.join("src/main.rs"),
            "fn main() { println!(\"{}\", leaf::nearest!()); }",
        );
        write(root.parent().unwrap().join("value"), value);
    };
    ready(&p.root, "from above");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"from above\n");
    // The same crate, compiled where it is, finds the same settings.
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"from above\n"));
    assert_eq!((hits, misses), (3, 0), "{}", p.stats());
    // A second workspace below the same settings, further down, finds
    // them too, and is given the result.
    let below = p.temp.path().join("top/.settings/deeper/ws");
    populate(&below);
    ready(&below, "unused");
    fs::remove_file(below.parent().unwrap().join("value")).unwrap();
    fs::copy(p.root.join("Cargo.lock"), below.join("Cargo.lock")).unwrap();
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&below).args(["run", "-q"]));
        assert_eq!(out.stdout, b"from above\n");
    });
    assert_eq!((hits, misses), (3, 0), "{}", p.stats());
    // Settings nearer to that workspace are found first.
    write(
        below.parent().unwrap().join(".settings/value"),
        "from nearer",
    );
    let touch = |root: &Path| {
        let main = root.join("src/main.rs");
        let text = fs::read_to_string(&main).unwrap();
        write(&main, &format!("{text} "));
        write(&main, &text);
    };
    touch(&below);
    assert_eq!(
        success(p.command_in(&below).args(["run", "-q"])).stdout,
        b"from nearer\n"
    );
    // A copy somewhere else has other files above it, whatever they say:
    // the crate that looked is compiled there.
    let other = p.temp.path().join("other/.settings/ws");
    populate(&other);
    ready(&other, "from elsewhere");
    fs::copy(p.root.join("Cargo.lock"), other.join("Cargo.lock")).unwrap();
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&other).args(["run", "-q"]));
        assert_eq!(out.stdout, b"from elsewhere\n");
    });
    assert_eq!((hits, misses), (2, 1), "{}", p.stats());
}

#[test]
fn a_macro_can_observe_a_missing_file_before_creating_and_removing_it() {
    if !observes() {
        return;
    }
    let p = Project::new();
    add_macros(&p.root);
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='macros'}\n",
    );
    write(
        p.root.join("macros/src/lib.rs"),
        r#"use proc_macro::TokenStream;
        #[proc_macro]
        pub fn remove(_: TokenStream) -> TokenStream {
            let removed=std::fs::remove_file("fixture").is_ok();
            std::fs::write("fixture","temporary").unwrap();
            std::fs::remove_file("fixture").unwrap();
            removed.to_string().parse().unwrap()
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){println!("{}",macros::remove!());}"#,
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"false\n");
    p.clean();
    write(p.root.join("fixture"), "present");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"true\n");
    assert!(!p.root.join("fixture").exists());
}

#[test]
fn what_a_proc_macro_reads_is_an_input_of_the_crate_using_it() {
    if !observes() {
        return;
    }
    let p = Project::new();
    add_macros(&p.root);
    // The application reaches the macros through a library that re-exports
    // them, so it has no direct dependency on the macro crate.
    write(
        p.root.join("leaf/Cargo.toml"),
        "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='../macros'}\n",
    );
    write(p.root.join("leaf/src/lib.rs"), "pub use macros::*;");
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{} {}\", leaf::hidden!(), leaf::names!()); }",
    );
    write(p.root.join("hidden.txt"), "first");
    write(p.root.join("assets/a"), "");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"first a\n");
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"first a\n"));
    assert_eq!((hits, misses), (3, 0), "{}", p.stats());

    // Cargo does not know about either input, so the crate has to be
    // touched for Cargo to run the compiler at all. Jato must then notice
    // what Cargo could not.
    let touch = || {
        let main = p.root.join("src/main.rs");
        let text = fs::read_to_string(&main).unwrap();
        write(&main, &format!("{text} "));
        write(&main, &text);
    };
    write(p.root.join("hidden.txt"), "second");
    touch();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"second a\n");
    write(p.root.join("assets/b"), "");
    touch();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"second a,b\n");
    write(p.root.join("assets/user.jato-migration"), "");
    touch();
    assert_eq!(
        p.run(&["run", "-q"]).stdout,
        b"second a,b,user.jato-migration\n"
    );
    fs::remove_file(p.root.join("assets/user.jato-migration")).unwrap();
    // Back to a state seen before.
    fs::remove_file(p.root.join("assets/b")).unwrap();
    touch();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"second a\n"));
    assert_eq!((hits, misses), (1, 0), "{}", p.stats());
}

#[test]
fn a_variable_a_proc_macro_reads_can_be_declared() {
    if !observes() {
        return;
    }
    let p = Project::new();
    add_macros(&p.root);
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='macros'}\n",
    );
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}\", macros::setting!()); }",
    );
    let run = |value: &str| {
        let main = p.root.join("src/main.rs");
        let text = fs::read_to_string(&main).unwrap();
        write(&main, &format!("{text} "));
        write(&main, &text);
        let out = success(
            p.command()
                .env("JATO_KEY_ENV", "MACRO_SETTING")
                .env("MACRO_SETTING", value)
                .args(["run", "-q"]),
        );
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(run("a"), "a\n");
    assert_eq!(run("b"), "b\n");
    let (hits, _) = p.during(|| assert_eq!(run("a"), "a\n"));
    assert_eq!(hits, 1);
}

#[test]
fn generated_text_has_the_roots_of_the_build_reading_it() {
    if !observes() {
        return;
    }
    let p = Project::named("alpha");
    let other = p.temp.path().join("bravo");
    let out = p.temp.path().join("out");
    let nested = out.join("nested");
    for (name, root) in [("alpha", &p.root), ("bravo", &other)] {
        write(
            root.join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(root.join("src/main.rs"), "fn main() {}\n");
    }
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("probe.txt");
        std::fs::write(path,format!("{}/test", env!("CARGO_MANIFEST_DIR"))).unwrap();
        println!("cargo:rerun-if-changed=build.rs");
    }"#,
    );
    let build = |root: &Path, target: &Path| {
        success(
            p.command_in(root)
                .args(["build", "--offline"])
                .env("CARGO_TARGET_DIR", target)
                .env("CARGO_INCREMENTAL", "0"),
        );
    };
    build(&p.root, &nested);
    let probe = nested.join(
        files_of(&nested)
            .into_iter()
            .find(|p| p.ends_with("probe.txt"))
            .unwrap(),
    );
    assert_eq!(
        fs::read_to_string(&probe).unwrap(),
        format!("{}/test", p.root.display())
    );
    // The second build sees alpha's literal path. Only bravo's own
    // paths can be normalized in its inputs, even for the same inode.
    write(
        other.join("src/main.rs"),
        &format!(
            r#"fn main() {{ println!("{{}}", include_str!({probe:?}).starts_with(env!("CARGO_MANIFEST_DIR"))); }}"#
        ),
    );
    let read = || {
        build(&other, &out);
        success(Command::new(out.join("debug/bravo")).current_dir(&other)).stdout
    };
    assert_eq!(read(), b"false\n");
    write(&probe, &format!("{}/test", other.display()));
    assert_eq!(read(), b"true\n");
}

#[test]
fn packed_build_restores_an_object_shared_by_binary_and_relocated_text() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let script = p.root.join("build.rs");
    let seed = r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    std::fs::write(out.join("literal.data"), b"\0jato:work\0/generated/file\n".repeat(2048)).unwrap();
"#;
    let build = || {
        success(
            p.command()
                .env("JATO_STORAGE", "packed")
                .env("CARGO_INCREMENTAL", "0")
                .arg("build"),
        );
    };
    // Publish the raw binary first, so the marked text resolves to its
    // already compressed object regardless of staging order.
    write(&script, &format!("{seed}}}"));
    build();
    p.clean();
    write(
        &script,
        &format!(
            r#"{seed}
    let path = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    std::fs::write(out.join("placed.data"), format!("{{path}}/generated/file\n").repeat(2048)).unwrap();
}}"#
        ),
    );
    build();
    p.clean();
    let hits = p.count("build_hit");
    build();
    assert_eq!(p.count("build_hit"), hits + 1);
    let data = |name: &str| {
        let entry = ignore::WalkBuilder::new(p.root.join("target"))
            .standard_filters(false)
            .build()
            .map(Result::unwrap)
            .find(|entry| entry.file_name() == name)
            .unwrap();
        fs::read(entry.path()).unwrap()
    };
    assert!(data("literal.data") == b"\0jato:work\0/generated/file\n".repeat(2048));
    let expected = format!(
        "{}/generated/file\n",
        p.root.canonicalize().unwrap().display()
    );
    assert!(data("placed.data") == expected.repeat(2048).as_bytes());
}

#[test]
fn literal_binary_input_does_not_match_a_marked_path() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let input = p.root.join("target/data");
    write(&input, &format!("{}/test", p.root.display()));
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
        println!("{}", include_bytes!("../target/data").contains(&0));
    }"#,
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"false\n");
    fs::write(&input, b"\0jato:work\0/test").unwrap();
    assert_eq!(p.run(&["run", "-q"]).stdout, b"true\n");
}

#[test]
fn generated_sources_follow_their_build_script() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("leaf/build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-changed=seed.txt");
    let seed = std::fs::read_to_string("seed.txt").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/generated.rs"), format!("pub const SEED: &str = {:?};", seed.trim())).unwrap();
}"#,
    );
    write(p.root.join("leaf/seed.txt"), "alpha");
    write(
        p.root.join("leaf/src/value.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\")); pub fn value() -> String { SEED.to_owned() }",
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"alpha\n");
    // Only the consumer of the absolute OUT_DIR has to compile in t2.
    // A fresh restore at the same location can reuse that compilation.
    let other = p.temp.path().join("t2");
    let run_other = || {
        let out = success(
            p.command()
                .env("CARGO_TARGET_DIR", &other)
                .args(["run", "-q"]),
        );
        assert_eq!(out.stdout, b"alpha\n");
    };
    let (hits, misses) = p.during(run_other);
    assert_eq!(misses, 1, "{}", p.stats());
    assert!(hits >= 2, "{}", p.stats());
    fs::remove_dir_all(&other).unwrap();
    let (hits, misses) = p.during(run_other);
    assert_eq!(misses, 0, "{}", p.stats());
    assert!(hits >= 3, "{}", p.stats());
    write(p.root.join("leaf/seed.txt"), "beta");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"beta\n");
    assert_eq!(
        success(
            p.command()
                .env("CARGO_TARGET_DIR", &other)
                .args(["run", "-q"])
        )
        .stdout,
        b"beta\n"
    );
}

#[test]
fn features_and_compiler_settings_are_part_of_a_command() {
    let p = Project::new();
    for (path, features) in [
        (
            p.root.join("Cargo.toml"),
            "[features]\nfast=['leaf/fast']\n",
        ),
        (p.root.join("leaf/Cargo.toml"), "[features]\nfast=[]\n"),
    ] {
        let manifest = fs::read_to_string(&path).unwrap();
        write(path, &format!("{manifest}\n{features}"));
    }
    write(
        p.root.join("leaf/src/value.rs"),
        "pub fn value() -> &'static str { if cfg!(feature = \"fast\") { \"fast\" } else if cfg!(debug_assertions) { \"debug\" } else { \"release\" } }",
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"debug\n");
    assert_eq!(
        p.run(&["run", "-q", "--features", "fast"]).stdout,
        b"fast\n"
    );
    assert_eq!(p.run(&["run", "-q", "--release"]).stdout, b"release\n");
    p.clean();
    let (_, misses) = p.during(|| {
        assert_eq!(p.run(&["run", "-q", "--release"]).stdout, b"release\n");
        assert_eq!(
            p.run(&["run", "-q", "--features", "fast"]).stdout,
            b"fast\n"
        );
        assert_eq!(p.run(&["run", "-q"]).stdout, b"debug\n");
    });
    if observes() {
        assert_eq!(misses, 0, "{}", p.stats());
    }
    // Flags reach the compiler as arguments and select other results.
    let flagged = success(
        p.command()
            .env("RUSTFLAGS", "--cfg feature=\"fast\"")
            .args(["run", "-q"]),
    );
    assert_eq!(flagged.stdout, b"fast\n");
}

#[test]
fn tests_and_executables_are_restored_with_their_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new();
    write(
        p.root.join("leaf/src/lib.rs"),
        "mod value; pub use value::value;\n#[test] fn works() { assert_eq!(value(), \"one:none\"); }",
    );
    let passed = |out: &Output| String::from_utf8_lossy(&out.stdout).contains("1 passed");
    assert!(passed(&p.run(&["test", "-p", "leaf"])));
    p.clean();
    let (hits, misses) = p.during(|| assert!(passed(&p.run(&["test", "-p", "leaf"]))));
    if observes() {
        assert_eq!(misses, 0, "{}", p.stats());
        assert!(hits >= 2);
    }
    p.run(&["build", "-q"]);
    let mode = fs::metadata(p.root.join("target/debug/app"))
        .unwrap()
        .permissions()
        .mode();
    p.clean();
    p.run(&["build", "-q"]);
    let restored = fs::metadata(p.root.join("target/debug/app")).unwrap();
    assert_eq!(restored.permissions().mode(), mode);
    assert_ne!(mode & 0o111, 0);
}

#[test]
fn the_same_compilation_started_twice_runs_once() {
    if !observes() {
        return;
    }
    let p = Project::new();
    // Slow enough to compile that the builds overlap.
    let mut body = String::from("pub fn value() -> String { let mut n = 0u64;\n");
    for i in 0..3000 {
        body.push_str(&format!("n = n.wrapping_mul(31).wrapping_add({i});\n"));
    }
    body.push_str("n.to_string() }");
    write(p.root.join("leaf/src/value.rs"), &body);
    success(p.command().args(["cargo", "generate-lockfile"]));
    let builds: Vec<_> = (0..4)
        .map(|i| {
            let mut cmd = p.command();
            cmd.env("CARGO_TARGET_DIR", p.temp.path().join(format!("t{i}")))
                .args(["build", "-q", "--release"]);
            cmd.spawn().unwrap()
        })
        .collect();
    for mut build in builds {
        assert!(build.wait().unwrap().success());
    }
    let outputs: Vec<_> = (0..4)
        .map(|i| {
            let app = p.temp.path().join(format!("t{i}/release/app"));
            success(&mut Command::new(app)).stdout
        })
        .collect();
    assert!(outputs.iter().all(|o| *o == outputs[0] && !o.is_empty()));
    // Two crates, each compiled once; the other six restored.
    let stats = p.stats();
    assert_eq!(stats["counters"]["stored"], 2, "{stats}");
    assert_eq!(stats["counters"]["hit"], 6, "{stats}");
}

/// Make the project an application over twelve libraries that Cargo can
/// compile all at once.
fn twelve_parts(p: &Project) {
    let mut manifest =
        String::from("[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\n");
    let mut main = String::from("fn main() { let mut n = 0;\n");
    for i in 0..12 {
        manifest.push_str(&format!("part{i}={{path='part{i}'}}\n"));
        main.push_str(&format!("n += part{i}::value();\n"));
        write(
            p.root.join(format!("part{i}/Cargo.toml")),
            &format!("[package]\nname='part{i}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(
            p.root.join(format!("part{i}/src/lib.rs")),
            &format!("pub fn value() -> u32 {{ {i} }}"),
        );
    }
    main.push_str("println!(\"{n}\"); }");
    write(p.root.join("Cargo.toml"), &manifest);
    write(p.root.join("src/main.rs"), &main);
}

#[test]
fn compiler_permits_follow_process_death_while_another_build_remains_active() {
    if !observes() {
        return;
    }
    let temp = scratch();
    success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/permits.py"))
            .arg(env!("CARGO_BIN_EXE_jato"))
            .arg(temp.path()),
    );
}

#[test]
fn builds_sharing_a_cache_take_turns_at_the_processors() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    twelve_parts(&p);
    // One place: Cargo starts twelve compilers and they run one at a time,
    // whether a build's supervisor hands out the work or each compiler's
    // wrapper is on its own.
    success(
        p.command()
            .env("JATO_JOBS", "1")
            .args(["build", "-j", "12"]),
    );
    let stats = p.stats();
    assert_eq!(stats["counters"]["stored"], 13, "{stats}");
    let queued = stats["counters"]["queued"].as_u64().unwrap_or(0);
    assert!(queued >= 6, "{stats}");
    for i in 0..12 {
        write(
            p.root.join(format!("part{i}/src/lib.rs")),
            &format!("pub fn value() -> u32 {{ {i} + 1 }}"),
        );
    }
    let out = success(
        p.command()
            .env("JATO_JOBS", "1")
            .env("JATO_WHOLE_BUILDS", "0")
            .args(["run", "-q", "-j", "12"]),
    );
    assert_eq!(out.stdout, b"78\n");
    let stats = p.stats();
    assert_eq!(stats["counters"]["stored"], 26, "{stats}");
    assert!(
        stats["counters"]["queued"].as_u64().unwrap_or(0) >= queued + 6,
        "{stats}"
    );
    // Without a limit nothing waits.
    p.clean();
    for i in 0..12 {
        write(
            p.root.join(format!("part{i}/src/lib.rs")),
            &format!("pub fn value() -> u32 {{ {i} + 2 }}"),
        );
    }
    let before = p.count("queued");
    success(
        p.command()
            .env("JATO_JOBS", "0")
            .args(["build", "-j", "12"]),
    );
    assert_eq!(p.count("queued"), before, "{}", p.stats());
}

#[test]
fn compilations_finishing_together_in_one_build_are_all_stored() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    twelve_parts(&p);
    p.run(&["build", "-j", "12"]);
    let stats = p.stats();
    assert_eq!(stats["counters"]["stored"], 13, "{stats}");
    assert_eq!(
        stats["counters"]["uncacheable"].as_u64().unwrap_or(0),
        0,
        "{stats}"
    );
    assert_eq!(stats["counters"]["build_stored"], 1, "{stats}");
    p.clean();
    let (hits, misses) = p.during(|| {
        let out = success(
            p.command()
                .env("JATO_WHOLE_BUILDS", "0")
                .args(["run", "-q", "-j", "12"]),
        );
        assert_eq!(out.stdout, b"66\n");
    });
    assert_eq!((hits, misses), (13, 0), "{}", p.stats());
}

#[test]
fn a_large_restore_keeps_all_paths_for_repeated_objects() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            for i in 0..513 {
                let data = if i % 7 == 0 { 42 } else { i };
                std::fs::write(dir.join(format!("leaf-{i:03}")), data.to_string()).unwrap();
            }
            println!("cargo:rerun-if-changed=build.rs");
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { print!("{}", include_str!(concat!(env!("OUT_DIR"), "/leaf-511"))); }"#,
    );
    p.run(&["build"]);
    let target = p.root.join("target");
    let dir = ignore::WalkBuilder::new(&target)
        .standard_filters(false)
        .build()
        .flatten()
        .find(|e| e.file_name() == "leaf-000")
        .unwrap()
        .into_path()
        .parent()
        .unwrap()
        .to_owned();
    p.clean();
    let hits = p.count("build_hit");
    p.run(&["build"]);
    assert_eq!(p.count("build_hit"), hits + 1);
    for i in 0..513 {
        let want = if i % 7 == 0 { 42 } else { i };
        assert_eq!(
            fs::read_to_string(dir.join(format!("leaf-{i:03}"))).unwrap(),
            want.to_string()
        );
    }
    assert_eq!(
        success(&mut Command::new(target.join("debug/app"))).stdout,
        b"42"
    );
}

#[test]
fn a_link_in_place_of_an_object_is_a_miss_even_when_its_bytes_match() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["build", "-q"]);
    let binary = p.root.join("target/debug/app");
    let digest = blake3::hash(&fs::read(&binary).unwrap()).to_hex();
    let base = p
        .temp
        .path()
        .join("cache/objects")
        .join(&digest[..2])
        .join(&digest[2..]);
    let object = if base.is_file() {
        base
    } else {
        base.with_extension("zst")
    };
    let saved = p.temp.path().join("saved");
    fs::rename(&object, &saved).unwrap();
    let before = saved.metadata().unwrap().modified().unwrap();
    std::os::unix::fs::symlink(&saved, &object).unwrap();
    let hits = p.count("build_hit");
    p.clean();
    p.run(&["build", "-q"]);
    assert_eq!(p.count("build_hit"), hits);
    assert_eq!(success(&mut Command::new(&binary)).stdout, b"one:none\n");
    assert_eq!(saved.metadata().unwrap().modified().unwrap(), before);
    p.clean();
    p.run(&["build", "-q"]);
    assert_eq!(p.count("build_hit"), hits + 1);
}

#[test]
fn a_damaged_or_missing_object_is_compiled_again() {
    if !observes() {
        return;
    }
    let p = Project::new();
    p.run(&["build", "-q"]);
    let objects = p.temp.path().join("cache/objects");
    let mut files = Vec::new();
    for shard in fs::read_dir(&objects).unwrap() {
        let shard = shard.unwrap().path();
        if shard.is_dir() {
            files.extend(fs::read_dir(shard).unwrap().map(|f| f.unwrap().path()));
        }
    }
    assert!(files.len() >= 4, "{files:?}");
    // Remove one object and change the length of another.
    files.sort_by_key(|f| fs::metadata(f).unwrap().len());
    fs::remove_file(&files[0]).unwrap();
    let largest = files.last().unwrap();
    let mut permissions = fs::metadata(largest).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o600);
    fs::set_permissions(largest, permissions).unwrap();
    let mut bytes = fs::read(largest).unwrap();
    bytes.truncate(bytes.len() / 2);
    fs::write(largest, bytes).unwrap();
    p.clean();
    let (_, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n"));
    assert!(misses >= 1, "{}", p.stats());
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
}

#[test]
fn the_budget_is_kept_with_the_cache_and_gc_evicts_to_a_size() {
    let p = Project::new();
    p.run(&["build", "-q"]);
    let limit = |args: &[&str]| String::from_utf8(p.run(args).stdout).unwrap();
    assert_eq!(limit(&["limit", "64MiB"]), "67108864 bytes\n");
    assert_eq!(
        String::from_utf8(success(p.command().env("JATO_MAX_SIZE", "1MiB").args(["limit"])).stdout)
            .unwrap(),
        "67108864 bytes\n"
    );
    if observes() {
        assert!(p.stats()["entries"].as_u64().unwrap() >= 2);
        // Everything stored so far fits, so nothing goes.
        assert_eq!(p.run(&["gc"]).stdout, b"Evicted 0 results\n");
        let before = p.stats();
        let trace = p.temp.path().join("gc-evict.log");
        let out = success(p.command().env("JATO_LOG", &trace).args(["gc", "0"]));
        assert!(out.stdout.starts_with(b"Evicted "), "{out:?}");
        let stats = p.stats();
        let log = fs::read_to_string(trace).unwrap();
        let trim = log
            .lines()
            .find(|line| line.contains("[index-trim] operation=prune "))
            .unwrap_or_else(|| panic!("{log}"));
        assert!(before["objects"].as_u64().unwrap() > 0);
        for name in ["unlinks", "unlink_us", "close_us"] {
            let key = format!("index_{name}");
            let delta = stats["counters"][&key].as_u64().unwrap_or(0)
                - before["counters"][&key].as_u64().unwrap_or(0);
            assert_eq!(delta, writer_field(trim, name), "{key}: {trim}");
            if name == "unlinks" {
                assert_eq!(delta, before["objects"].as_u64().unwrap());
            }
        }
        assert_eq!(stats["entries"], 0, "{stats}");
        assert_eq!(stats["objects"], 0, "{stats}");
        assert_eq!(stats["stored_bytes"], 0, "{stats}");
        let left: usize = fs::read_dir(p.temp.path().join("cache/objects"))
            .unwrap()
            .map(|d| fs::read_dir(d.unwrap().path()).map_or(1, |files| files.count()))
            .sum();
        assert_eq!(left, 0);
        p.clean();
        assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    }
    assert_ne!(limit(&["limit", "--unset"]), "67108864 bytes\n");
    assert!(
        p.command()
            .args(["limit", "many"])
            .output()
            .unwrap()
            .status
            .code()
            == Some(1)
    );
}

#[test]
fn a_small_budget_keeps_only_recent_results() {
    if !observes() {
        return;
    }
    let p = Project::new();
    // Each revision embeds a megabyte the compressor cannot shrink.
    let revision = |n: u64| {
        let mut state = n.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut text = String::with_capacity(1 << 20);
        while text.len() < 1 << 20 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            text.push_str(&format!("{state:016x}"));
        }
        write(p.root.join("leaf/src/text file"), &text);
        text
    };
    p.run(&["limit", "12MiB"]);
    let first = revision(1);
    p.run(&["build", "-q"]);
    for n in 2..12 {
        revision(n);
        p.run(&["build", "-q"]);
    }
    let stats = p.stats();
    assert!(
        stats["stored_bytes"].as_u64().unwrap() <= 12 << 20,
        "{stats}"
    );
    assert!(
        stats["counters"]["evicted"].as_u64().unwrap() > 0,
        "{stats}"
    );
    // The latest revision is still there. The first is not, and builds.
    p.clean();
    let (_, misses) = p.during(|| drop(p.run(&["build", "-q"])));
    assert_eq!(misses, 0, "{}", p.stats());
    write(p.root.join("leaf/src/text file"), &first);
    let out = p.run(&["run", "-q"]);
    assert!(String::from_utf8_lossy(&out.stdout).starts_with(&first[..64]));
}

#[test]
fn a_command_that_uses_the_network_is_run_and_never_stored() {
    if !observes() {
        return;
    }
    let p = Project::new();
    add_macros(&p.root);
    write(
        p.root.join("macros/src/lib.rs"),
        r#"use proc_macro::TokenStream;
#[proc_macro]
pub fn online(_: TokenStream) -> TokenStream {
    let _ = std::net::TcpStream::connect("127.0.0.1:9");
    "1".parse().unwrap()
}"#,
    );
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='macros'}\n",
    );
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}\", macros::online!()); }",
    );
    let out = success(p.command().env("JATO_LOG", "debug").args(["run", "-q"]));
    assert_eq!(out.stdout, b"1\n");
    assert!(
        decisions(&out, "app")
            .iter()
            .any(|d| d.contains("it used the network")),
        "{:?}",
        decisions(&out, "app")
    );
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"1\n"));
    // The macro library is restored. The crate that runs the macro is not.
    assert_eq!((hits, misses), (1, 1), "{}", p.stats());
}

#[test]
fn a_compiler_started_by_a_build_script_is_served_too() {
    let p = Project::new();
    // The way autocfg and many build scripts ask what the compiler supports.
    write(
        p.root.join("leaf/build.rs"),
        r#"use std::process::Command;
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/probe.rs"), "pub fn probe() {}").unwrap();
    let rustc = std::env::var("RUSTC").unwrap();
    let mut cmd = match std::env::var("RUSTC_WRAPPER") {
        Ok(wrapper) if !wrapper.is_empty() => { let mut c = Command::new(wrapper); c.arg(rustc); c }
        _ => Command::new(rustc),
    };
    let status = cmd.args(["--crate-name", "probe", "--crate-type", "lib", "--emit", "metadata", "--out-dir", &out])
        .arg(format!("{out}/probe.rs")).status().unwrap();
    assert!(status.success());
    assert!(std::path::Path::new(&format!("{out}/libprobe.rmeta")).is_file());
    println!("cargo:rustc-cfg=probed");
}"#,
    );
    write(
        p.root.join("leaf/src/value.rs"),
        "pub fn value() -> &'static str { if cfg!(probed) { \"probed\" } else { \"plain\" } }",
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"probed\n");
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(p.run(&["run", "-q"]).stdout, b"probed\n"));
    if observes() {
        assert_eq!(misses, 0, "{}", p.stats());
        // The script, the probe it compiles, the library and the program.
        assert!(hits >= 4, "{}", p.stats());
    }
}

#[test]
fn compiler_queries_are_answered_as_the_compiler_answers_them() {
    let p = Project::new();
    let rustc = {
        let out = success(Command::new(env!("CARGO")).args(["--version", "--verbose"]));
        assert!(!out.stdout.is_empty());
        // Cargo names the compiler it runs in RUSTC for build scripts; ask
        // rustup's or the system's rustc the same way Cargo would.
        std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into())
    };
    let direct = success(Command::new(&rustc).arg("-vV"));
    if observes() {
        use std::os::fd::AsRawFd;
        // Hold the index as another build would. Wait for the actual
        // answer, with a deadline just to release the lock on regression.
        let _ = p.stats();
        let gate = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(p.temp.path().join("cache/locks/index-writer.lock"))
            .unwrap();
        // SAFETY: gate is open for writing at offset zero.
        assert_eq!(
            unsafe { libc::lockf(gate.as_raw_fd(), libc::F_TLOCK, 1) },
            0
        );
        let log = p.temp.path().join("version.log");
        let mut probe = p
            .command()
            .env("JATO_LOG", &log)
            .args([&rustc, "-vV"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
        while probe.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let done = probe.try_wait().unwrap().is_some();
        drop(gate);
        let answer = probe.wait_with_output().unwrap();
        let trace = fs::read_to_string(log).unwrap();
        assert!(done && answer.status.success(), "{trace}");
        assert_eq!(answer.stdout, direct.stdout);
        assert_eq!(answer.stderr, direct.stderr);
        assert!(
            trace.contains(
                "index writer busy during compiler version query, running rustc directly"
            ),
            "{trace}"
        );
        assert_eq!(p.count("query_stored"), 0);
    }
    for _ in 0..2 {
        let wrapped = success(p.command().args([&rustc, "-vV"]));
        assert_eq!(wrapped.stdout, direct.stdout);
        assert_eq!(wrapped.stderr, direct.stderr);
    }
    if observes() {
        assert_eq!(p.count("query_hit"), 1);
    }
    // A failing query is passed on as it is.
    let bad = p
        .command()
        .args([&rustc, "--print", "nonsense"])
        .output()
        .unwrap();
    let plain = Command::new(&rustc)
        .args(["--print", "nonsense"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), plain.status.code());
    assert_eq!(bad.stderr, plain.stderr);
}

#[test]
fn disabling_jato_runs_the_compiler_directly() {
    let p = Project::new();
    let out = success(
        p.command()
            .env("JATO_DISABLE", "1")
            .env("JATO_LOG", "debug")
            .args(["run", "-q"]),
    );
    assert_eq!(out.stdout, b"one:none\n");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("jato ["));
    assert_eq!(p.hits() + p.misses(), 0);
}

#[test]
fn compressed_storage_restores_the_same_bytes() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let packed = || {
        let mut cmd = p.command();
        cmd.env("JATO_STORAGE", "packed");
        cmd
    };
    assert_eq!(success(packed().args(["run", "-q"])).stdout, b"one:none\n");
    let original = fs::read(p.root.join("target/debug/app")).unwrap();
    p.clean();
    assert_eq!(success(packed().args(["run", "-q"])).stdout, b"one:none\n");
    assert_eq!(fs::read(p.root.join("target/debug/app")).unwrap(), original);
    let stats = p.stats();
    assert_eq!(stats["counters"]["hit"], 2, "{stats}");
    // The store holds less than the files it can reproduce.
    assert!(
        stats["stored_bytes"].as_u64().unwrap() < stats["artifact_bytes"].as_u64().unwrap(),
        "{stats}"
    );
    assert!(
        packed()
            .env("JATO_STORAGE", "bogus")
            .arg("stats")
            .output()
            .unwrap()
            .status
            .code()
            == Some(1)
    );
}

#[test]
fn forwarded_test_and_program_arguments_keep_their_boundaries() {
    let p = Project::new();
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{:?}\", std::env::args().skip(1).collect::<Vec<_>>()); }",
    );
    assert_eq!(
        p.run(&["run", "-q", "--", "two words", "--flag"]).stdout,
        b"[\"two words\", \"--flag\"]\n"
    );
    let out = p
        .command()
        .args([OsStr::new("test"), OsStr::new("--"), OsStr::new("--list")])
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[test]
fn another_wrapper_named_for_the_workspace_still_runs() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new();
    let helper = p.temp.path().join("my-driver");
    let mark = p.temp.path().join("driver-ran");
    // The driver leaves a file behind. That is part of what running the
    // command does, so a reused result leaves it too.
    let driver = |note: &str| {
        write(
            &helper,
            &format!("#!/bin/sh\nprintf '{note} %s\\n' \"$1\" > \"$DRIVER_MARK\"\nexec \"$@\"\n"),
        );
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    };
    driver("ran");
    let mut paths = vec![p.temp.path().to_owned()];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let build = || {
        success(
            p.command()
                .env("PATH", std::env::join_paths(&paths).unwrap())
                .env("RUSTC_WORKSPACE_WRAPPER", "my-driver")
                .env("DRIVER_MARK", &mark)
                .args(["run", "-q"]),
        )
    };
    assert_eq!(build().stdout, b"one:none\n");
    let ran = fs::read_to_string(&mark).unwrap();
    assert!(
        ran.starts_with("ran ") && ran.trim_end().ends_with("rustc"),
        "{ran}"
    );
    if observes() {
        fs::remove_file(&mark).unwrap();
        p.clean();
        let (hits, misses) = p.during(|| assert_eq!(build().stdout, b"one:none\n"));
        assert_eq!((hits, misses), (2, 0), "{}", p.stats());
        assert_eq!(fs::read_to_string(&mark).unwrap(), ran);
        // The driver's own contents are an input of the command it ran.
        // Cargo does not use it for the library, which is not a member.
        driver("again");
        p.clean();
        let (hits, misses) = p.during(|| assert_eq!(build().stdout, b"one:none\n"));
        assert_eq!((hits, misses), (1, 1), "{}", p.stats());
        assert!(fs::read_to_string(&mark).unwrap().starts_with("again "));
    }
}

#[test]
fn a_program_found_earlier_on_path_is_noticed() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::new();
    let mut search = std::env::var_os("PATH").unwrap();
    if let Some(stand_ins) = std::env::var_os("JATO_STAND_INS") {
        let kept = std::env::split_paths(&search).filter(|dir| dir.as_os_str() != stand_ins);
        search = std::env::join_paths(kept).unwrap();
    }
    let Some(system_cc) = std::env::split_paths(&search)
        .map(|dir| dir.join("cc"))
        .find(|cc| {
            cc.is_file()
                && !cc.canonicalize().is_ok_and(|real| {
                    real.file_name()
                        .is_some_and(|n| n == "ccache" || n == "sccache")
                })
        })
    else {
        return;
    };
    let build = |extra: Option<&Path>| {
        let mut paths: Vec<PathBuf> = extra.into_iter().map(Path::to_owned).collect();
        paths.extend(std::env::split_paths(&search));
        let mut cmd = p.command();
        // Link through the C compiler found on PATH.
        cmd.env("PATH", std::env::join_paths(paths).unwrap())
            .env("RUSTFLAGS", format!("-Clinker=cc {}", system_linker()))
            .args(["run", "-q"]);
        success(&mut cmd)
    };
    assert_eq!(build(None).stdout, b"one:none\n");
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(build(None).stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
    // An unrelated directory in front changes nothing.
    let empty = p.temp.path().join("empty-bin");
    fs::create_dir_all(&empty).unwrap();
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(build(Some(&empty)).stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
    // Another `cc` in front is a different linker for the program. The
    // library never ran one and is restored.
    let shim = p.temp.path().join("shim-bin");
    write(
        shim.join("cc"),
        &format!("#!/bin/sh\nexec {} \"$@\"\n", system_cc.display()),
    );
    fs::set_permissions(shim.join("cc"), fs::Permissions::from_mode(0o755)).unwrap();
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(build(Some(&shim)).stdout, b"one:none\n"));
    assert_eq!((hits, misses), (1, 1), "{}", p.stats());
}

#[test]
fn fast_development_profile_keeps_project_settings_and_argument_boundaries() {
    let p = Project::new();
    let manifest = p.root.join("Cargo.toml");
    let mut contents = fs::read_to_string(&manifest).unwrap();
    contents.push_str("\n[profile.dev]\nopt-level=1\n");
    write(&manifest, &contents);
    write(
        p.root.join("src/main.rs"),
        "fn main(){println!(\"{} {:?}\",cfg!(debug_assertions), std::env::args().skip(1).collect::<Vec<_>>());}",
    );
    let build = p.run(&["dev", "--message-format=json"]);
    let artifacts: Vec<_> = String::from_utf8(build.stdout)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact")
        .collect();
    let app = artifacts
        .iter()
        .find(|v| v["target"]["name"] == "app")
        .unwrap();
    let leaf = artifacts
        .iter()
        .find(|v| v["target"]["name"] == "leaf")
        .unwrap();
    assert_eq!(app["profile"]["debuginfo"], "line-tables-only");
    assert_eq!(leaf["profile"]["debuginfo"], 0);
    assert_eq!(app["profile"]["opt_level"], "1");
    assert_eq!(app["profile"]["debug_assertions"], true);
    assert!(p.root.join("target/jato-dev/app").is_file());
    // Workspace debug info must be emitted as unpacked `.dwo` companions
    // beside the objects instead of copied into the linked executable.
    fn has_dwo_in(dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && has_dwo_in(&path) {
                return true;
            }
            if path.extension().is_some_and(|ext| ext == "dwo") {
                return true;
            }
        }
        false
    }
    assert!(
        has_dwo_in(&p.root.join("target/jato-dev")),
        "jato dev should emit unpacked split-debuginfo .dwo files"
    );
    assert_eq!(
        p.run(&["dev", "run", "-q", "--", "--profile=release", "two words"])
            .stdout,
        b"true [\"--profile=release\", \"two words\"]\n"
    );
    assert_eq!(
        p.run(&["dev", "cargo", "--offline", "run", "-qr"]).stdout,
        b"false []\n"
    );
    assert!(p.root.join("target/release/app").is_file());
    p.run(&["dev", "test", "-q", "--", "--list"]);
    p.run(&["dev", "cargo", "clean"]);
    assert!(!p.root.join("target/jato-dev/app").exists());
    assert!(p.root.join("target/release/app").is_file());
}

#[test]
fn watcher_checks_edited_package_then_workspace_and_ignores_build_outputs() {
    check_watcher(false);
}

#[test]
fn fast_profile_watcher_runs_focused_and_workspace_checks() {
    check_watcher(true);
}

fn check_watcher(fast: bool) {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let p = Project::new();
    let manifest = p.root.join("Cargo.toml");
    let mut contents = fs::read_to_string(&manifest).unwrap();
    contents.push_str("\n[workspace]\nmembers=['leaf','plugins/*']\n");
    write(
        p.root.join("plugins/base/Cargo.toml"),
        "[package]\nname='base'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(p.root.join("plugins/base/src/lib.rs"), "");
    write(manifest, &contents);
    p.run(&["check", "--workspace"]); // establish lockfile and initial target
    let mut cmd = p.command();
    if fast {
        cmd.arg("dev");
    }
    let mut child = cmd
        .args(["watch", "--debounce", "40"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    struct Guard(std::process::Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Guard(child);
    let wait = |marker: &str| {
        let until = Instant::now() + Duration::from_secs(60);
        let mut seen = String::new();
        loop {
            let line = recv
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!("expected {marker:?}: {e}\n{seen}"));
            if line.contains(marker) {
                break;
            }
            seen.push_str(&line);
            seen.push('\n');
        }
    };
    wait("finished in");
    #[cfg(target_os = "linux")]
    {
        // The watcher itself keeps MDBX open between saves. A check
        // process keeping its install lock here would stall an upgrade.
        let files: Vec<_> = fs::read_dir(format!("/proc/{}/fd", child.0.id()))
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .collect();
        assert!(
            files.iter().any(|p| p.ends_with("index-v3.mdbx-lck")),
            "{files:?}"
        );
        assert!(
            !files.iter().any(|p| p.ends_with("install.lock")),
            "{files:?}"
        );
    }
    if fast {
        assert!(p.root.join("target/jato-dev").is_dir());
    }
    write(p.root.join("target/ignored"), "build output");
    assert!(recv.recv_timeout(Duration::from_millis(180)).is_err());
    write(p.root.join("leaf/src/text file"), "edited");
    wait("cargo check -p leaf");
    wait("cargo check --workspace");
    wait("finished in");
    // A populated directory can be renamed in before any watch on its
    // children exists. Preserve its ignore rules, and follow later moves.
    let stage = p.temp.path().join("incoming");
    write(stage.join(".ignore"), "*.tmp\n!important.tmp\n");
    write(stage.join("nested/ignored.tmp"), "before");
    write(stage.join("nested/important.tmp"), "before");
    let arrived = p.root.join("leaf/assets");
    fs::rename(&stage, &arrived).unwrap();
    let finish_leaf = || {
        wait("cargo check -p leaf");
        wait("cargo check --workspace");
        wait("finished in");
    };
    finish_leaf();
    write(arrived.join("nested/ignored.tmp"), "ignored");
    assert!(recv.recv_timeout(Duration::from_millis(180)).is_err());
    write(arrived.join("nested/important.tmp"), "included");
    finish_leaf();
    let moved = p.root.join("leaf/moved");
    fs::rename(&arrived, &moved).unwrap();
    finish_leaf();
    write(moved.join("nested/important.tmp"), "edited after move");
    finish_leaf();
    // An arriving workspace member can introduce a dependency outside
    // every previous watch root. Cargo must re-resolve this topology.
    let external = p.temp.path().join("external");
    write(
        external.join("Cargo.toml"),
        "[package]\nname='external'\nversion='0.1.0'\nedition='2021'\n",
    );
    let external_src = external.join("src/lib.rs");
    write(&external_src, "pub fn source(){}");
    write(
        stage.join("Cargo.toml"),
        &format!(
            "[package]\nname='discovered'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nexternal={{path={external:?}}}\n"
        ),
    );
    write(
        stage.join("src/lib.rs"),
        "pub fn external(){external::source();}",
    );
    fs::rename(&stage, p.root.join("plugins/new")).unwrap();
    wait("Checking discovered");
    wait("finished in");
    // Let Cargo's own lockfile update finish before the external edit.
    let end = Instant::now() + Duration::from_secs(20);
    while recv.recv_timeout(Duration::from_millis(180)).is_ok() {
        assert!(Instant::now() < end);
    }
    write(&external_src, "pub fn source(){missing_external();}");
    wait("error[E0425]");
    wait("exit 101");
    write(&external_src, "pub fn source(){}");
    wait("exit 0");
    unsafe {
        libc::kill(child.0.id() as i32, libc::SIGINT);
    }
    assert_eq!(child.0.wait().unwrap().code(), Some(130));
}

#[test]
fn watcher_restarts_a_running_program_and_preserves_custom_arguments() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let p = Project::new();
    let log = p.temp.path().join("starts");
    let source = p.root.join("src/main.rs");
    let main = r#"use std::{env, fs::OpenOptions, io::Write, time::Duration};
        fn main() {
            let mut log = OpenOptions::new().append(true).create(true).open(env::var_os("WATCH_STARTS").unwrap()).unwrap();
            writeln!(log, "{} {}", std::process::id(), env::args().nth(1).unwrap()).unwrap();
            std::thread::sleep(Duration::from_secs(30));
        }"#;
    write(&source, main);
    p.run(&["build", "-q"]);
    let mut child = p
        .command()
        .env("WATCH_STARTS", &log)
        .current_dir(p.temp.path())
        .args([
            "watch",
            "--debounce",
            "25",
            "--",
            "run",
            "-q",
            "--manifest-path",
        ])
        .arg(p.root.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(p.root.join("custom output"))
        .args(["--", "two words"])
        .stderr(Stdio::from(
            fs::File::create(p.temp.path().join("watch.log")).unwrap(),
        ))
        .spawn()
        .unwrap();
    struct StopOnDrop(u32);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    libc::kill(self.0 as i32, libc::SIGTERM);
                }
            }
        }
    }
    let mut guard = StopOnDrop(child.id());
    // writeln! may expose just the PID before it writes the argument.
    // A trailing fragment counts as a line to str::lines().
    let ready = |runs: &str, count: usize| runs.ends_with('\n') && runs.lines().count() >= count;
    assert!(!ready("123 two words\n456", 2));
    let wait_for_runs = |count| {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let runs = fs::read_to_string(&log).unwrap_or_default();
            if ready(&runs, count) {
                return runs;
            }
            assert!(Instant::now() < end, "watch did not start run {count}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for_runs(1);
    std::thread::sleep(Duration::from_millis(180));
    assert_eq!(
        fs::read_to_string(&log).unwrap().lines().count(),
        1,
        "{}",
        fs::read_to_string(p.temp.path().join("watch.log")).unwrap()
    );
    write(&source, &format!("{main}\n// save"));
    let runs = wait_for_runs(2);
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    assert_eq!(child.wait().unwrap().code(), Some(130));
    guard.0 = 0;
    for run in runs.lines() {
        let (pid, arg) = run.split_once(' ').unwrap();
        assert_eq!(arg, "two words");
        #[cfg(target_os = "linux")]
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            assert!(stat.contains(") Z "), "program still running: {stat}");
        }
    }
}

/// Link with mold, which replaces its output by moving the previous one
/// aside, and finishes in a process that outlives the one rustc waits for.
#[test]
fn mold_links_are_restored_and_relinked_over_earlier_output() {
    let Some(mold) = std::env::var_os("JATO_TEST_MOLD") else {
        return;
    };
    let p = Project::new();
    add_macros(&p.root);
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\nmacros={path='macros'}\n",
    );
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{} {}\", leaf::value(), macros::hidden!()); }",
    );
    write(p.root.join("hidden.txt"), "h");
    let bin = p.temp.path().join("mold-bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&mold, bin.join("ld.mold")).unwrap();
    let mut paths = vec![bin];
    paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let build = || {
        let mut cmd = p.command();
        cmd.env("PATH", std::env::join_paths(&paths).unwrap())
            .env(
                "RUSTFLAGS",
                format!("-Clinker=cc {} -Clink-arg=-fuse-ld=mold", system_linker()),
            )
            .args(["run", "-q"]);
        success(&mut cmd)
    };
    assert_eq!(build().stdout, b"one:none h\n");
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(build().stdout, b"one:none h\n"));
    assert_eq!((hits, misses), (3, 0), "{}", p.stats());
    // Relink over the executable that is already there, twice, and return.
    for text in ["two", "three", "one"] {
        write(p.root.join("leaf/src/text file"), text);
        assert_eq!(build().stdout, format!("{text}:none h\n").as_bytes());
    }
    let stats = p.stats();
    assert_eq!(
        stats["counters"]["uncacheable"].as_u64().unwrap_or(0),
        0,
        "{stats}"
    );
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(build().stdout, b"one:none h\n"));
    assert_eq!((hits, misses), (3, 0), "{}", p.stats());
}

/// Nightly Cargo keeps a library's metadata beside it and passes unstable
/// options. None of that needs special treatment.
#[test]
fn nightly_split_metadata_and_unstable_options_are_ordinary_commands() {
    let Some(rustc) = std::env::var_os("JATO_TEST_NIGHTLY") else {
        return;
    };
    let cargo = Path::new(&rustc).with_file_name("cargo");
    let p = Project::new();
    let build = |flags: &str| {
        let mut cmd = p.command();
        cmd.env("CARGO", &cargo)
            .env("RUSTC", &rustc)
            .env("RUSTFLAGS", flags)
            .env_remove("RUSTUP_TOOLCHAIN")
            .args(["run", "-q"]);
        success(&mut cmd)
    };
    assert_eq!(build("-Zthreads=4").stdout, b"one:none\n");
    p.clean();
    let (hits, misses) = p.during(|| assert_eq!(build("-Zthreads=4").stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
    // An option Jato has never heard of is simply part of the command.
    assert_eq!(build("-Zthreads=4 -Zmacro-backtrace").stdout, b"one:none\n");
    p.clean();
    let (hits, misses) =
        p.during(|| assert_eq!(build("-Zthreads=4 -Zmacro-backtrace").stdout, b"one:none\n"));
    assert_eq!((hits, misses), (2, 0), "{}", p.stats());
}

/// Real-world build script cases across checkouts:
/// 1. A build script invoking `git rev-parse HEAD` (like ripgrep/cargo/rust-analyzer/nushell)
///    still starts from an earlier build in a new git worktree (rerunning only that script).
/// 2. A build script printing `cargo:rerun-if-changed=<abs path>` relocates Cargo's binary
///    `dep-*` fingerprint so Cargo does not rerun the script after a restore in another checkout.
/// 3. A build script rewriting `conftest.c` between `cc -c` runs (like autoconf/jemalloc)
///    is still recorded as a whole build.
/// 4. A `cc`-style hashed object name (`<16-hex>-foo.o`) hits cache under a different hash.
#[test]
fn real_world_build_scripts_work_across_worktrees() {
    if !observes() {
        return;
    }
    // 1. Build script calling git rev-parse HEAD + absolute rerun-if-changed path.
    let p = Project::whole();
    write(p.root.join("data.txt"), "hello");
    write(
        p.root.join("build.rs"),
        r#"use std::process::Command;
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let abs = format!("{dir}/data.txt");
    println!("cargo:rerun-if-changed={abs}");
    let data = std::fs::read_to_string(&abs).unwrap();
    let rev = Command::new("git")
        .args(["rev-parse", "--short=8", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    println!("cargo:rustc-env=GIT_REV={rev}");
    println!("cargo:rustc-env=DATA_VAL={}", data.trim());
}
"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{} {} {}", env!("GIT_REV"), env!("DATA_VAL"), leaf::value()); }"#,
    );
    write(p.root.join(".gitignore"), "/target\n");
    p.run(&["cargo", "generate-lockfile"]);
    git(&p.root, &["init", "-q", "-b", "main"]);
    git(&p.root, &["config", "user.email", "t@example.com"]);
    git(&p.root, &["config", "user.name", "t"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-q", "-m", "init"]);

    let rev1 = String::from_utf8(
        success(
            Command::new("git")
                .current_dir(&p.root)
                .args(["rev-parse", "--short=8", "HEAD"]),
        )
        .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let out1 = p.run(&["run", "-q"]);
    assert_eq!(
        String::from_utf8_lossy(&out1.stdout),
        format!("{rev1} hello one:none\n")
    );
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // A new worktree at the same commit: `.git` is a file pointing to `a/.git/worktrees/wt1`.
    // The build MUST start from `p.root`'s recorded build (`build_near == 1`) instead of cold.
    let wt1 = p.temp.path().join("wt1");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt1.to_str().unwrap(),
            "HEAD",
        ],
    );
    let out_wt1 = success(p.command_in(&wt1).args(["run", "-q"]));
    assert_eq!(
        String::from_utf8_lossy(&out_wt1.stdout),
        format!("{rev1} hello one:none\n")
    );
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());

    // A third worktree with an edit to `leaf`: MUST also start from a recorded build.
    let wt2 = p.temp.path().join("wt2");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt2.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(wt2.join("leaf/src/text file"), "edited");
    let out_wt2 = success(p.command_in(&wt2).args(["run", "-q"]));
    assert_eq!(
        String::from_utf8_lossy(&out_wt2.stdout),
        format!("{rev1} hello edited:none\n")
    );
    assert_eq!(p.count("build_near"), 2, "{}", p.stats());

    // 2. Absolute `rerun-if-changed`: build in `c1`, restore in `c2`, remove `c1`,
    // and verify Cargo alone sees 0 stale crates in `c2`!
    let q = Project::whole();
    add_side(&q.root);
    success(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(&q.root),
    );
    let setup_abs = |root: &Path| {
        write(root.join("data.txt"), "v1");
        write(
            root.join("build.rs"),
            r#"fn main() {
    let abs = format!("{}/data.txt", std::env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rerun-if-changed={abs}");
    let v = std::fs::read_to_string(&abs).unwrap();
    println!("cargo:rustc-env=DATA_VAL={}", v.trim());
}
"#,
        );
        write(
            root.join("src/main.rs"),
            r#"fn main() { println!("{}", env!("DATA_VAL")); }"#,
        );
    };
    let c1 = checkout(&q, "c1");
    setup_abs(&c1);
    assert_eq!(
        success(q.command_in(&c1).args(["run", "-q"])).stdout,
        b"v1\n"
    );
    let c2 = checkout(&q, "c2");
    setup_abs(&c2);
    let hits = q.count("build_hit");
    assert_eq!(
        success(q.command_in(&c2).args(["run", "-q"])).stdout,
        b"v1\n"
    );
    assert_eq!(q.count("build_hit"), hits + 1, "{}", q.stats());
    fs::remove_dir_all(&c1).unwrap();
    assert_eq!(
        q.stale_for_cargo(&c2, &c2.join("target")),
        0,
        "absolute rerun-if-changed should be relocated in dep-*"
    );

    // 3 & 4. Build script rewriting `conftest.c` + compiling a hashed `-o <16-hex>-foo.o`.
    let r = Project::whole();
    add_side(&r.root);
    success(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(&r.root),
    );
    let setup_c = |root: &Path, hash_hex: &str| {
        write(
            root.join("build.rs"),
            &format!(
                r#"use std::process::Command;
fn main() {{
    let out = std::env::var("OUT_DIR").unwrap();
    // Simulate autoconf rewriting conftest.c between two cc calls.
    let conf = format!("{{out}}/conftest.c");
    std::fs::write(&conf, "int f(void) {{ return 1; }}\n").unwrap();
    let st1 = Command::new("cc").args(["-c", &conf, "-o", &format!("{{out}}/c1.o")]).status().unwrap();
    assert!(st1.success());
    std::fs::write(&conf, "int g(void) {{ return 2; }}\n").unwrap();
    let st2 = Command::new("cc").args(["-c", &conf, "-o", &format!("{{out}}/c2.o")]).status().unwrap();
    assert!(st2.success());
    let _ = std::fs::remove_file(&conf);
    // Simulate cc crate hashing OUT_DIR into the .o filename.
    let gen = format!("{{out}}/gen.c");
    std::fs::write(&gen, "int answer(void) {{ return 42; }}\n").unwrap();
    let obj = format!("{{out}}/{hash_hex}-gen.o");
    let st3 = Command::new("cc").args(["-c", &gen, "-o", &obj]).status().unwrap();
    assert!(st3.success());
    let lib = format!("{{out}}/libgen.a");
    let st4 = Command::new("ar").args(["crs", &lib, &obj]).status().unwrap();
    assert!(st4.success());
    println!("cargo:rustc-link-search=native={{out}}");
    println!("cargo:rustc-link-lib=static=gen");
}}
"#
            ),
        );
        write(
            root.join("src/main.rs"),
            "unsafe extern \"C\" { fn answer() -> i32; }\nfn main() { println!(\"{}\", unsafe { answer() }); }\n",
        );
    };
    let s1 = checkout(&r, "s1");
    setup_c(&s1, "1111222233334444");
    assert_eq!(
        success(r.command_in(&s1).args(["run", "-q"])).stdout,
        b"42\n"
    );
    assert_eq!(r.count("build_stored"), 1, "{}", r.stats());
    // In a second checkout with a DIFFERENT 16-hex hash prefix, compiling `gen.c` MUST hit cache!
    let s2 = checkout(&r, "s2");
    setup_c(&s2, "aaaabbbbccccdddd");
    let tool_hits_before = r.count("tool_hit");
    let mut cmd = r.command_in(&s2);
    cmd.env("JATO_WHOLE_BUILDS", "0").args(["run", "-q"]);
    assert_eq!(success(&mut cmd).stdout, b"42\n");
    assert!(
        r.count("tool_hit") > tool_hits_before,
        "hashed cc -o should hit cache under another 16-hex prefix: {}",
        r.stats()
    );
}

/// Recompiling an incremental library from identical sources produces a
/// different `.rlib` byte-for-byte on rustc (random CGU session suffix),
/// yet downstream linking must still hit the cache without relinking.
#[test]
fn downstream_binary_hits_cache_across_recompiled_incremental_rlib() {
    let Some(rustc) = std::env::var_os("JATO_TEST_NIGHTLY") else {
        return;
    };
    if !observes() {
        return;
    }
    let cargo = Path::new(&rustc).with_file_name("cargo");
    let p = Project::new();
    let run_in = |target: &Path, extra_env: Option<(&str, &str)>| {
        let mut cmd = p.command();
        cmd.env("CARGO", &cargo)
            .env("RUSTC", &rustc)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_INCREMENTAL", "1")
            .env_remove("RUSTUP_TOOLCHAIN");
        if let Some((k, v)) = extra_env {
            cmd.env(k, v);
        }
        cmd.args(["run", "-q"]);
        success(&mut cmd)
    };
    // Build once with Jato into `t1` (records `leaf` and `app`).
    let t1 = p.temp.path().join("t1");
    assert_eq!(run_in(&t1, None).stdout, b"one:none\n");

    // Build `leaf` fresh into `t2` with a separate empty cache so rustc
    // runs with the same `--remap-path-prefix` flags and generates a fresh
    // random incremental CGU session suffix inside `libleaf-*.rlib`.
    let t2 = p.temp.path().join("t2");
    let mut fresh = p.command();
    fresh
        .env("CARGO", &cargo)
        .env("RUSTC", &rustc)
        .env("CARGO_TARGET_DIR", &t2)
        .env("JATO_CACHE_DIR", p.temp.path().join("other-cache"))
        .env("CARGO_INCREMENTAL", "1")
        .env_remove("RUSTUP_TOOLCHAIN")
        .args(["build", "-p", "leaf", "-q"]);
    success(&mut fresh);

    // Confirm rustc actually wrote different raw bytes for `libleaf-*.rlib`.
    let find_rlib = |dir: &Path| -> Vec<u8> {
        let mut stack = vec![dir.to_owned()];
        while let Some(d) = stack.pop() {
            for entry in fs::read_dir(d).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|n| n.starts_with("libleaf-") && n.ends_with(".rlib"))
                {
                    return fs::read(&path).unwrap();
                }
            }
        }
        panic!("no libleaf rlib in {}", dir.display());
    };
    assert_ne!(
        find_rlib(&t1),
        find_rlib(&t2),
        "rustc incremental builds should produce distinct raw .rlib bytes"
    );

    // Now build `app` in `t2` WITH Jato's original cache: `app` links against
    // the freshly compiled `libleaf-*.rlib` and MUST get a cache hit!
    let (hits, misses) = p.during(|| {
        assert_eq!(run_in(&t2, None).stdout, b"one:none\n");
    });
    assert!(
        hits >= 1 && misses == 0,
        "expected app to hit cache across recompiled incremental rlib: hits={hits} misses={misses} {}",
        p.stats()
    );
}

#[test]
fn an_empty_target_is_seeded_from_another_command_s_build_and_unused_parts_are_pruned() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    // Check both forms of build-script output. Pass the number directly
    // so the library stays portable across target paths, then check the
    // generated file separately on a whole-build hit.
    let setup = |root: &Path| {
        write(
            root.join("leaf/build.rs"),
            r#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/number"), "7").unwrap();
    println!("cargo:rustc-env=NUMBER=7");
}
"#,
        );
        write(
            root.join("leaf/src/lib.rs"),
            r#"pub fn extra() -> u32 { env!("NUMBER").parse().unwrap() }
/// ```
/// assert_eq!(leaf::extra(), 7);
/// ```
pub fn value() -> &'static str { include_str!("text file").trim() }
#[test]
fn unit_ok() { assert_eq!(extra(), 7); }
"#,
        );
    };
    setup(&p.root);
    success(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(&p.root),
    );

    // 1. Record `jato build --workspace` in `c1`.
    let c1 = checkout(&p, "c1");
    setup(&c1);
    success(p.command_in(&c1).args(["build", "--workspace", "-q"]));
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // 2. In a brand-new checkout `c2` (empty target), run `jato test -p leaf --no-run`.
    // It MUST seed from `c1`'s `build --workspace` without rerunning `leaf`'s build script!
    let c2 = checkout(&p, "c2");
    setup(&c2);
    let log2 = p.temp.path().join("c2.log");
    success(
        p.command_in(&c2)
            .env("JATO_LOG", &log2)
            .args(["test", "-p", "leaf", "--no-run", "-q"]),
    );
    let log2_text = fs::read_to_string(&log2).unwrap();
    assert_eq!(p.count("build_seeded"), 1, "{log2_text}\n{}", p.stats());
    let report = String::from_utf8(
        success(p.command_in(&c2).args(["why", "--target-dir", "target"])).stdout,
    )
    .unwrap();
    assert!(
        report.contains("seeding empty target from another command's build"),
        "{report}"
    );
    assert_eq!(p.count("build_stored"), 2, "{log2_text}\n{}", p.stats());
    assert!(
        !log2_text.contains("[build_script_build]"),
        "seeded target should reuse leaf's build script without compiling/running it:\n{log2_text}"
    );
    assert!(
        !c2.join("target/debug/app").exists(),
        "unused app binary from seed build should be pruned"
    );

    // 3. In a third checkout `c3`, `jato test -p leaf --no-run` hits whole-build cache!
    let c3 = checkout(&p, "c3");
    setup(&c3);
    let hits = p.count("build_hit");
    success(
        p.command_in(&c3)
            .args(["test", "-p", "leaf", "--no-run", "-q"]),
    );
    assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());

    let target = c3.join("target");
    let number = files_of(&target)
        .into_iter()
        .find(|path| path.ends_with("out/number"))
        .unwrap();
    assert_eq!(fs::read(target.join(number)).unwrap(), b"7");

    // 4. In a fourth checkout `c4` (empty target), `jato test --doc -p leaf`
    // warms/seeds the library ahead of Cargo and passes without rerunning build.rs!
    let c4 = checkout(&p, "c4");
    setup(&c4);
    let log4 = p.temp.path().join("c4.log");
    let doc_out = success(
        p.command_in(&c4)
            .env("JATO_LOG", &log4)
            .args(["test", "--doc", "-p", "leaf"]),
    );
    let log4_text = fs::read_to_string(&log4).unwrap();
    assert!(
        String::from_utf8_lossy(&doc_out.stdout).contains("1 passed"),
        "{}",
        String::from_utf8_lossy(&doc_out.stdout)
    );
    assert!(
        !log4_text.contains("[build_script_build]"),
        "test --doc should seed leaf's build script from the workspace build:\n{log4_text}"
    );

    // 5. In a fifth checkout `c5` with an edited `leaf`, `jato run -p app`
    // seeds `side` & `leaf`'s build script, recompiles only `leaf` + `app`.
    let c5 = checkout(&p, "c5");
    setup(&c5);
    write(c5.join("leaf/src/text file"), "updated");
    let log5 = p.temp.path().join("c5.log");
    let seeded_before = p.count("build_seeded");
    assert_eq!(
        success(
            p.command_in(&c5)
                .env("JATO_LOG", &log5)
                .args(["run", "-p", "app", "-q"]),
        )
        .stdout,
        b"updated 5\n"
    );
    let log5_text = fs::read_to_string(&log5).unwrap();
    assert!(
        p.count("build_seeded") > seeded_before,
        "expected run -p app to seed from workspace build:\n{log5_text}\n{}",
        p.stats()
    );
    assert!(
        !log5_text.contains("[side]") && !log5_text.contains("[build_script_build]"),
        "expected side and build script to be reused from seed:\n{log5_text}"
    );
}

#[test]
fn a_build_script_writing_a_pinned_output_still_lets_another_checkout_start_from_it() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    let setup = |root: &Path| {
        write(
            root.join("leaf/build.rs"),
            r#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    // Write a binary file embedding OUT_DIR (like jemalloc's libjemalloc.a)
    // and read a generated header via `sub/../gen.h`.
    let sub = format!("{out}/sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(format!("{out}/gen.h"), "42").unwrap();
    let val = std::fs::read_to_string(format!("{sub}/../gen.h")).unwrap();
    let mut bin = vec![0u8, 1, 2, 3];
    bin.extend_from_slice(out.as_bytes());
    std::fs::write(format!("{out}/pinned.bin"), bin).unwrap();
    std::fs::write(format!("{out}/val.rs"), format!("pub const V: u32 = {val};\n")).unwrap();
}
"#,
        );
        write(
            root.join("leaf/src/lib.rs"),
            "include!(concat!(env!(\"OUT_DIR\"), \"/val.rs\"));\npub fn value() -> u32 { V }\n",
        );
        write(
            root.join("src/main.rs"),
            "fn main() { println!(\"{} {}\", leaf::value(), side::side()); }\n",
        );
    };
    setup(&p.root);
    success(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(&p.root),
    );
    let c1 = checkout(&p, "c1");
    setup(&c1);
    assert_eq!(
        success(p.command_in(&c1).args(["run", "-q"])).stdout,
        b"42 5\n"
    );
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // In `c2`, the build MUST start from `c1` (`build_near == 1`), rerunning only
    // `leaf`'s build script rather than falling back to a full cold build!
    let c2 = checkout(&p, "c2");
    setup(&c2);
    assert_eq!(
        success(p.command_in(&c2).args(["run", "-q"])).stdout,
        b"42 5\n"
    );
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());
}

#[test]
fn rebuilding_a_test_keeps_its_executable_available() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let source = p.root.join("tests/scenario.rs");
    let args = [
        "test",
        "--test",
        "scenario",
        "--no-run",
        "--message-format=json",
    ];
    let old = "#[test] fn old_scenario() {}";
    write(&source, old);
    let built = p.run(&args);
    let exe = String::from_utf8(built.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|m| {
            (m["target"]["name"] == "scenario")
                .then(|| PathBuf::from(m["executable"].as_str().unwrap()))
        })
        .unwrap();
    let listed = || String::from_utf8(success(Command::new(&exe).arg("--list")).stdout).unwrap();

    // A front-end error stops rustc before it can link. The old program
    // must still run at Cargo's published path after this failed build.
    write(
        &source,
        &format!("const _: &[u8] = include_bytes!({exe:?}); compile_error!(\"before linking\");"),
    );
    make_old(&source);
    let failed = p.command().args(args).output().unwrap();
    assert!(!failed.status.success());
    let diagnostics = String::from_utf8(failed.stdout).unwrap();
    let errors: Vec<_> = diagnostics
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|m| m["message"]["level"] == "error")
        .map(|m| m["message"]["message"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(errors, ["before linking"]);
    assert!(listed().contains("old_scenario: test"));

    write(&source, "#[test] fn new_scenario() {}");
    make_old(&source);
    p.run(&args);
    assert!(listed().contains("new_scenario: test"));

    // An exact restore must replace the executable at the same path.
    write(&source, old);
    let hits = p.count("build_hit");
    p.run(&args);
    assert_eq!(p.count("build_hit"), hits + 1);
    assert!(listed().contains("old_scenario: test"));
}

#[test]
fn a_populated_target_never_decides_a_changed_test_by_source_mtime() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let source = "tests/verdict.rs";
    write(
        p.root.join(source),
        "#[test] fn current() { assert!(true); }",
    );
    let other = p.temp.path().join("other");
    populate(&other);
    write(
        other.join(source),
        "#[test] fn current() { panic!(\"current-source\"); }",
    );
    make_old(&other.join(source));
    let target = p.temp.path().join("shared-target");
    let run = |root: &Path, args: &[&str]| {
        p.command_in(root)
            .env("CARGO_TARGET_DIR", &target)
            .env("JATO_EDIT_WINDOW", "600")
            .env("JATO_BUSY", "0.00001")
            .env("JATO_CACHE_TESTS", "0")
            .args(args)
            .output()
            .unwrap()
    };
    let args = ["test", "--test", "verdict"];
    assert!(run(&p.root, &args).status.success());
    let fail = run(&other, &args);
    assert!(
        !fail.status.success(),
        "stale passing test: {}",
        String::from_utf8_lossy(&fail.stdout)
    );
    assert!(String::from_utf8_lossy(&fail.stdout).contains("current-source"));
    // Cargo also considers an older edit to the same checkout fresh.
    write(
        other.join(source),
        "#[test] fn current() { assert!(true); }",
    );
    make_old(&other.join(source));
    let pass = run(&other, &args);
    assert!(
        pass.status.success(),
        "stale failing test: {}",
        String::from_utf8_lossy(&pass.stdout)
    );
    write(
        other.join(source),
        "compile_error!(\"current compile error\");",
    );
    make_old(&other.join(source));
    let broken = run(&other, &args);
    assert!(!broken.status.success());
    assert!(String::from_utf8_lossy(&broken.stderr).contains("current compile error"));
    assert!(!String::from_utf8_lossy(&broken.stdout).contains("running 1 test"));
}

/// Cargo has already compiled an old library into a target Jato has never
/// seen. Even a newly compiled test would link that old library by mtime.
#[test]
fn an_absent_fingerprint_does_not_discredit_verified_test_dependencies() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Cargo can probe for a separate test unit without ever building it.
    // After an edit the unrelated library's restored fingerprint is valid.
    fs::remove_file(p.root.join("src/main.rs")).unwrap();
    write(
        p.root.join("src/lib.rs"),
        r#"pub fn value() -> String { leaf::value() }"#,
    );
    let args = ["test", "--no-run"];
    p.run(&args);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    p.clean();
    write(
        p.root.join("src/lib.rs"),
        r#"pub fn value() -> String { leaf::value() + "!" }"#,
    );
    let out = p.run(&args);
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());
    assert_eq!(
        p.count("test_build_rechecked"),
        0,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("so Cargo runs once more"));
    p.clean();
    p.run(&args);
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
}

#[test]
fn a_fingerprint_read_by_a_script_does_not_discredit_verified_test_units() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // A different Cargo project has left a real dep-info file in this
    // target. Only the script looks at it during the test selection.
    let other = p.temp.path().join("other");
    write(
        other.join("Cargo.toml"),
        "[package]\nname='other'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(other.join("src/lib.rs"), "pub fn other() {}");
    let target = p.root.join("target");
    success(
        p.command_in(&other)
            .env("CARGO_TARGET_DIR", &target)
            .env("JATO_DISABLE", "1")
            .arg("build"),
    );
    let marker = files_of(&target)
        .into_iter()
        .find(|p| p.ends_with("dep-lib-other"))
        .unwrap();
    let marker = target.join(marker);
    write(
        p.root.join("leaf/build.rs"),
        &format!(
            r#"
        fn main() {{
            println!("cargo:rerun-if-changed=build.rs");
            assert!(!std::fs::read({marker:?}).unwrap().is_empty());
        }}
    "#
        ),
    );
    write(
        p.root.join("src/lib.rs"),
        "pub fn a() -> String { leaf::value() }",
    );
    let args = ["test", "--lib", "--no-run", "-q"];
    p.run(&args);
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    write(
        p.root.join("src/lib.rs"),
        "pub fn b() -> String { leaf::value() }",
    );
    p.run(&args);
    let report = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    assert!(
        report.contains("partial restore from this recipe"),
        "{report}"
    );
    assert_eq!(report.matches("Cargo ran cargo_ms=").count(), 1, "{report}");
    assert_eq!(p.count("test_build_rechecked"), 0, "{report}");
    assert!(marker.is_file());
    // The script still depends on the bytes it read. Removing the file
    // must run the script and surface the failed read.
    fs::remove_file(&marker).unwrap();
    let failed = p.command().args(args).output().unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("build.rs"));
}

#[test]
fn test_preparation_rechecks_an_unverified_dependency_and_publishes_only_the_rebuild() {
    recheck_unverified_dependency(false);
}

#[test]
fn cargo_rechecks_an_unverified_dependency_during_its_first_selection() {
    recheck_unverified_dependency(true);
}

fn recheck_unverified_dependency(early: bool) {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let fixture = p.root.join("leaf/src/text file");
    write(&fixture, "old");
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn content() { assert_eq!(leaf::value(), "new:none"); }"#,
    );
    success(
        p.command()
            .env("JATO_DISABLE", "1")
            .args(["test", "--test", "content", "--no-run"]),
    );
    write(&fixture, "new");
    make_old(&fixture);
    // Recompile the integration test itself. Its pre-existing dependency
    // still looks fresh to Cargo.
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn changed_test() { assert_eq!(leaf::value(), "new:none"); }"#,
    );
    let args = [
        "test",
        "--test",
        "content",
        "--no-run",
        "--message-format=json",
    ];
    let build = || {
        let mut command = p.command();
        if !early {
            command.env("JATO_EARLY_RECHECK", "0");
        }
        success(command.args(args))
    };
    let built = build();
    // Only a real second pass should explain the retry on stderr.
    let report = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    let retries = u64::from(!early);
    assert_eq!(
        report.matches("Cargo ran cargo_ms=").count(),
        1 + retries as usize,
        "{report}"
    );
    assert_eq!(
        report.contains("rechecking Cargo fingerprints during selection"),
        early,
        "{report}"
    );
    assert_eq!(
        report.contains("no verified starting build"),
        !early,
        "{report}"
    );
    let told = |stderr: &[u8]| {
        String::from_utf8_lossy(stderr)
            .lines()
            .filter(|line| {
                line.starts_with("jato: Cargo used a pre-existing freshness record at ")
                    && line.ends_with("so Cargo runs once more")
            })
            .count()
    };
    assert_eq!(
        told(&built.stderr),
        retries as usize,
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let messages: Vec<Value> = String::from_utf8(built.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(
        messages
            .iter()
            .filter(|v| v["reason"] == "build-finished")
            .count(),
        1
    );
    assert_eq!(p.count("test_build_rechecked"), retries, "{}", p.stats());
    // Exercise the prepared executable itself, before another Cargo run
    // gets a chance to repair anything.
    let exe = messages
        .iter()
        .find(|v| v["target"]["name"] == "content")
        .unwrap()["executable"]
        .as_str()
        .unwrap();
    success(&mut Command::new(exe));
    let again = build();
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    assert_eq!(p.count("test_build_rechecked"), retries, "{}", p.stats());
    // A build that rechecks nothing says nothing of it.
    assert_eq!(
        told(&again.stderr),
        0,
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
}

/// A manifest edit selects a dependency which Cargo has already built
/// for a different feature set. Its source is older than its artifacts.
/// Waiting until Cargo succeeds to recheck would either link twice or
/// surface an error for the missing API before we could recheck it.
#[test]
fn replanned_test_rechecks_a_new_dependency_before_compiling_the_consumer() {
    recheck_new_dependency(false);
}

#[test]
fn an_inherited_marker_does_not_disable_rechecks_during_selection() {
    recheck_new_dependency(true);
}

fn recheck_new_dependency(nested: bool) {
    if !observes() {
        return;
    }
    for new_api in [false, true] {
        let p = Project::whole();
        let manifest = |features: &str| {
            write(
                p.root.join("Cargo.toml"),
                &format!(
                    "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n\
                         [dependencies]\nleaf={{path='leaf', optional=true}}\n\
                         [features]\ndefault=[{features}]\n"
                ),
            );
        };
        manifest("");
        write(p.root.join("src/main.rs"), "fn main() {}");
        let leaf = p.root.join("leaf/src/lib.rs");
        let test = p.root.join("tests/content.rs");
        write(&leaf, "pub fn value() -> i32 { 1 }");
        // The test includes a nested build's real dep-info as data.
        // It remains an input even when the outer Cargo rechecks leaf.
        let marker = if nested {
            let inner = p.temp.path().join("inner");
            write(
                inner.join("Cargo.toml"),
                "[package]\nname='inner'\nversion='0.1.0'\nedition='2021'\n",
            );
            write(inner.join("src/lib.rs"), "pub fn inner() {}");
            let target = p.root.join("target/inner/tree");
            success(
                p.command_in(&inner)
                    .env("CARGO_TARGET_DIR", &target)
                    .env("JATO_DISABLE", "1")
                    .args(["build", "--release"]),
            );
            let path = target.join(
                files_of(&target)
                    .into_iter()
                    .find(|p| p.ends_with("dep-lib-inner"))
                    .unwrap(),
            );
            let contents = fs::read(&path).unwrap();
            Some((path, contents))
        } else {
            None
        };
        let include = marker.as_ref().map_or_else(String::new, |(path, _)| {
            format!("assert!(!include_bytes!({path:?}).is_empty());")
        });
        write(&test, &format!("#[test] fn content() {{ {include} }}"));
        let args = [
            "test",
            "--test",
            "content",
            "--no-run",
            "--message-format=json",
        ];
        let build = || {
            let mut cmd = p.command();
            cmd.env("CARGO_INCREMENTAL", "0").args(args);
            cmd
        };
        success(&mut build());
        success(
            build()
                .env("JATO_DISABLE", "1")
                .args(["--features", "leaf"]),
        );
        write(
            &leaf,
            "pub fn value() -> i32 { 2 } pub fn newer() -> i32 { 2 }",
        );
        make_old(&leaf);
        manifest("'leaf'");
        let function = if new_api { "newer" } else { "value" };
        write(
            &test,
            &format!("#[test] fn content() {{ {include} assert_eq!(leaf::{function}(), 2); }}"),
        );
        let built = success(&mut build());
        let why = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
        assert!(why.contains("starting from an earlier build"), "{why}");
        assert!(why.contains("Cargo plans the build again"), "{why}");
        assert!(
            why.contains("rechecking Cargo fingerprints during selection"),
            "{why}"
        );
        assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
        let exe = String::from_utf8(built.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|message| message["target"]["name"] == "content")
            .unwrap();
        success(&mut Command::new(exe["executable"].as_str().unwrap()));
        if let Some((path, bytes)) = marker {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }
}

/// A previous build of this exact test command saw the fingerprints its
/// Cargo wrote. Even if that build cannot be restored, asking for those
/// units up front lets Cargo link the changed dependency on the first pass.
#[test]
fn previous_test_selection_rechecks_a_populated_target_in_one_cargo_pass() {
    use std::os::unix::fs::PermissionsExt;

    if !observes() {
        return;
    }
    let p = Project::whole();
    let config = p.root.join(".cargo/config.toml");
    write(&config, "# original\n");
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn content() { assert_eq!(leaf::value(), "new:none"); }"#,
    );
    write(p.root.join("tests/other.rs"), "#[test] fn other() {}");
    let args = [
        "test",
        "--test",
        "content",
        "--no-run",
        "--message-format=json",
    ];
    p.run(&args);
    assert!(p.count("build_stored") > 0);
    success(
        p.command()
            .env("JATO_DISABLE", "1")
            .args(["test", "--test", "other", "--no-run"]),
    );
    let target = p.root.join("target");
    let marker = |name: &str| {
        target.join(
            files_of(&target)
                .into_iter()
                .find(|p| p.file_name() == Some(OsStr::new(name)))
                .unwrap(),
        )
    };
    let other = marker("dep-test-integration-test-other");
    let other_time = fs::metadata(&other).unwrap().modified().unwrap();
    let fixture = p.root.join("leaf/src/text file");
    write(&fixture, "new");
    make_old(&fixture);
    // Cargo's settings are an input which Jato cannot replan.
    write(&config, "# changed\n");
    let built = p.run(&args);
    let run_prepared = |built: &Output| {
        let artifacts: Vec<Value> = std::str::from_utf8(&built.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let exe = artifacts
            .iter()
            .find(|v| v["target"]["name"] == "content")
            .unwrap()["executable"]
            .as_str()
            .unwrap();
        success(&mut Command::new(exe));
    };
    run_prepared(&built);
    let why = || String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    let report = why();
    assert!(
        report.contains("fingerprints from the previous selection"),
        "{report}"
    );
    assert_eq!(report.matches("Cargo ran cargo_ms=").count(), 1, "{report}");
    assert_eq!(
        fs::metadata(&other).unwrap().modified().unwrap(),
        other_time
    );
    assert_eq!(
        p.count("test_build_rechecked"),
        0,
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );

    // A marker with a different mode still looks fresh to Cargo. The
    // historical hint skips it and the post-build check catches it.
    let leaf = marker("dep-lib-leaf");
    let mode = fs::metadata(&leaf).unwrap().permissions().mode() ^ 0o100;
    fs::set_permissions(&leaf, fs::Permissions::from_mode(mode)).unwrap();
    write(&config, "# changed again\n");
    write(&fixture, "third");
    make_old(&fixture);
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn content() { assert_eq!(leaf::value(), "third:none"); }"#,
    );
    run_prepared(&p.run(&args));
    assert_eq!(p.count("test_build_rechecked"), 1, "{}", why());
}

#[test]
fn recheck_uses_an_older_local_selection_if_the_last_build_is_unavailable() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let config = p.root.join(".cargo/config.toml");
    write(&config, "# original\n");
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn content() { assert_eq!(leaf::value(), "new:none"); }"#,
    );
    let args = [
        "test",
        "--test",
        "content",
        "--no-run",
        "--message-format=json",
    ];
    p.run(&args);
    assert!(p.count("build_stored") > 0);
    // Leave a more recent build from a different cache in this same target.
    // Only the older selection can be read when we switch back.
    write(&config, "# second\n");
    let second = p.temp.path().join("second");
    success(p.command().env("JATO_CACHE_DIR", &second).args(args));
    let fixture = p.root.join("leaf/src/text file");
    write(&fixture, "new");
    make_old(&fixture);
    write(&config, "# third\n");
    let out = p.run(&args);
    let exe = std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|v| v["target"]["name"] == "content")
        .unwrap();
    success(&mut Command::new(exe["executable"].as_str().unwrap()));
    let report = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    assert_eq!(report.matches("Cargo ran cargo_ms=").count(), 1, "{report}");
    // Cargo 1.89 may reorder leaf's source paths in binary dep-info. The
    // older hint can still remove the matching single-source fingerprints.
    // Any remaining dep-info must be rechecked during this same pass.
    assert!(
        report.contains("fingerprints from the previous selection"),
        "{report}"
    );
    assert!(report.contains("older selection"), "{report}");
}

#[test]
fn test_only_dependencies_are_rechecked_alongside_verified_server_outputs() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let config = p.root.join(".cargo/config.toml");
    write(&config, "# original\n");
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['bdd']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(
        p.root.join("bdd/Cargo.toml"),
        "[package]\nname='bdd'\nversion='0.1.0'\nedition='2021'\n[dev-dependencies]\napp={path='..'}\ntestonly={path='../testonly'}\n",
    );
    write(p.root.join("src/lib.rs"), "pub use leaf::value;");
    write(
        p.root.join("testonly/Cargo.toml"),
        "[package]\nname='testonly'\nversion='0.1.0'\nedition='2021'\n",
    );
    let fixture = p.root.join("testonly/src/value");
    write(&fixture, "old");
    write(
        p.root.join("testonly/src/lib.rs"),
        "pub const VALUE: &str = include_str!(\"value\");",
    );
    write(
        p.root.join("bdd/tests/bdd.rs"),
        "#[test] fn content() { assert_eq!(testonly::VALUE, app::value()); }",
    );
    let server = ["build", "--bin", "app"];
    let bdd = [
        "test",
        "-p",
        "bdd",
        "--test",
        "bdd",
        "--no-run",
        "--message-format=json",
    ];
    p.run(&server);
    let trace = p.temp.path().join("bdd.log");
    success(p.command().env("JATO_LOG", &trace).args(bdd));
    let log = fs::read_to_string(trace).unwrap();
    let (_, tail) = log
        .rsplit_once("[index-writer] operation=publish ")
        .unwrap_or_else(|| panic!("{log}"));
    assert!(tail.contains("whole-build recording "), "{tail}");
    for operation in [
        "aux",
        "check_plans",
        "compiler_mark",
        "compiler_probe",
        "script_inputs",
        "script_invalidate",
    ] {
        assert!(
            !tail.contains(&format!("[index-writer] operation={operation} ")),
            "{tail}"
        );
    }
    let target = p.root.join("target");
    let marker = |name: &str| {
        target.join(
            files_of(&target)
                .into_iter()
                .find(|path| path.file_name() == Some(OsStr::new(name)))
                .unwrap(),
        )
    };
    let server_only = marker("dep-bin-app");
    let shared = marker("dep-lib-leaf");
    write(&fixture, "new");
    make_old(&fixture);
    write(
        p.root.join("src/lib.rs"),
        "pub fn value() -> &'static str { \"new\" }",
    );
    p.run(&server);
    let mtime = |file: &Path| fs::metadata(file).unwrap().modified().unwrap();
    let shared_time = mtime(&shared);
    let server_time = mtime(&server_only);
    let result = p.run(&bdd);
    let report = || String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    let why = report();
    assert!(
        why.contains("verified files from another Cargo command"),
        "{why}"
    );
    assert!(
        why.contains("fingerprints from the previous selection"),
        "{why}"
    );
    assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
    assert_eq!(mtime(&shared), shared_time);
    let exe: PathBuf = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|value| value["target"]["name"] == "bdd")
        .unwrap()["executable"]
        .as_str()
        .unwrap()
        .into();
    success(&mut Command::new(exe));

    // Without a usable server build, preflight still only invalidates what
    // BDD selected. Its record includes the server binary's fingerprint too.
    write(&config, "# changed\n");
    p.run(&bdd);
    let why = report();
    assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
    assert_eq!(mtime(&server_only), server_time);
}

#[test]
fn first_test_selection_keeps_verified_server_units_and_rechecks_only_the_rest() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['testonly']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n[dev-dependencies]\ntestonly={path='testonly'}\n",
    );
    write(
        p.root.join("testonly/Cargo.toml"),
        "[package]\nname='testonly'\nversion='0.1.0'\nedition='2021'\n",
    );
    let fixture = p.root.join("testonly/src/data");
    write(&fixture, "old");
    write(
        p.root.join("testonly/src/lib.rs"),
        r#"pub const DATA: &str = include_str!("data");"#,
    );
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn content() { assert_eq!(leaf::value(), "one:none"); assert_eq!(testonly::DATA, "new"); }"#,
    );

    // A plain build left a fresh-looking test-only library behind. Jato
    // then observed the server but has never observed this test selection.
    success(
        p.command()
            .env("JATO_DISABLE", "1")
            .args(["build", "-p", "testonly"]),
    );
    p.run(&["build", "--bin", "app"]);
    let target = p.root.join("target");
    let shared = target.join(
        files_of(&target)
            .into_iter()
            .find(|path| path.ends_with("dep-lib-leaf"))
            .unwrap(),
    );
    let before = fs::metadata(&shared).unwrap().modified().unwrap();
    write(&fixture, "new");
    make_old(&fixture);
    let prepare = || {
        let out = p.run(&[
            "test",
            "--test",
            "content",
            "--no-run",
            "--message-format=json",
        ]);
        let artifact = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .filter_map(|s| serde_json::from_str::<Value>(s).ok())
            .find(|v| v["target"]["name"] == "content")
            .unwrap();
        success(&mut Command::new(artifact["executable"].as_str().unwrap()));
        String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap()
    };
    let why = prepare();
    assert!(
        why.contains("verified files from another Cargo command"),
        "{why}"
    );
    assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
    assert!(
        why.contains("rechecking Cargo fingerprints during selection"),
        "{why}"
    );
    assert_eq!(fs::metadata(&shared).unwrap().modified().unwrap(), before);
    p.clean();
    let restored = prepare();
    assert!(
        restored.contains("restored the complete build"),
        "{restored}"
    );
}

#[test]
fn evicted_test_build_can_still_request_its_units_on_the_first_pass() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['bdd','loops']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(p.root.join("src/lib.rs"), "pub const VALUE: u8 = 1;");
    write(
        p.root.join("bdd/Cargo.toml"),
        "[package]\nname='bdd'\nversion='0.1.0'\nedition='2021'\n[dev-dependencies]\napp={path='..'}\ncommon={path='../common'}\n",
    );
    write(
        p.root.join("loops/Cargo.toml"),
        "[package]\nname='loops'\nversion='0.1.0'\nedition='2021'\n[dev-dependencies]\ncommon={path='../common'}\n",
    );
    write(
        p.root.join("common/Cargo.toml"),
        "[package]\nname='common'\nversion='0.1.0'\nedition='2021'\n",
    );
    let fixture = p.root.join("common/src/data");
    write(&fixture, "old");
    write(
        p.root.join("common/src/lib.rs"),
        r#"pub const DATA: &str = include_str!("data");"#,
    );
    write(p.root.join("loops/tests/evals.rs"), "#[test] fn evals() {}");
    write(
        p.root.join("bdd/tests/bdd.rs"),
        r#"#[test] fn content() { assert_eq!((app::VALUE, common::DATA), (2, "new")); }"#,
    );
    let server = ["build", "--bin", "app"];
    let bdd = [
        "test",
        "-p",
        "bdd",
        "--test",
        "bdd",
        "--no-run",
        "--message-format=json",
    ];
    p.run(&server);
    p.run(&bdd);
    p.run(&["test", "-q", "-p", "loops", "--test", "evals", "--no-run"]);
    let target = p.root.join("target");
    let marker = |name: &str| {
        target.join(
            files_of(&target)
                .into_iter()
                .find(|file| file.file_name() == Some(OsStr::new(name)))
                .unwrap(),
        )
    };
    let other = marker("dep-test-integration-test-evals");
    let mtime = |file: &Path| fs::metadata(file).unwrap().modified().unwrap();
    let other_time = mtime(&other);
    p.run(&["gc", "0"]);
    // Give the server a complete fresh build. BDD has to recheck its
    // own dependency even though Cargo sees no newer source there.
    fs::remove_file(marker("dep-lib-leaf")).unwrap();
    write(p.root.join("src/lib.rs"), "pub const VALUE: u8 = 2;");
    write(&fixture, "new");
    make_old(&fixture);
    p.run(&server);
    let shared = marker("dep-lib-leaf");
    let shared_time = mtime(&shared);
    let result = p.run(&bdd);
    let report = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    assert!(
        report.contains("verified files from another Cargo command"),
        "{report}"
    );
    assert_eq!(report.matches("Cargo ran cargo_ms=").count(), 1, "{report}");
    assert!(
        report.contains("fingerprints from the previous selection"),
        "{report}"
    );
    assert_eq!(mtime(&shared), shared_time);
    assert_eq!(mtime(&other), other_time);
    let exe: PathBuf = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|v| v["target"]["name"] == "bdd")
        .unwrap()["executable"]
        .as_str()
        .unwrap()
        .into();
    success(&mut Command::new(exe));
}

#[test]
fn diag_follows_a_replanned_lockfile_only_for_verified_test_units() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['other']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(p.root.join("other/src/lib.rs"), "pub fn other() {}");
    let version = |v: &str| {
        write(
            p.root.join("other/Cargo.toml"),
            &format!("[package]\nname='other'\nversion='{v}'\nedition='2021'\n"),
        );
        success(
            Command::new(env!("CARGO"))
                .current_dir(&p.root)
                .args(["generate-lockfile", "--offline"]),
        );
    };
    version("0.1.0");
    write(
        p.root.join("tests/content.rs"),
        "#[test] fn content() {assert_eq!(leaf::value(), \"one:none\");}",
    );
    let bdd = ["test", "-p", "app", "--test", "content", "--no-run"];
    let diag = |file: &str| {
        let out = p
            .command()
            .args(["diag", "--json", "--no-fallback", file])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    p.run(&["build", "-p", "other"]);
    p.run(&bdd);
    let leaf = "leaf/src/lib.rs";
    let initial = diag(leaf);
    assert_eq!(initial["compiler_check"], "passed", "{initial}");
    version("0.1.1");
    let before = diag(leaf);
    assert_eq!(before["guard_path"], "Cargo.lock", "{before}");
    p.run(&bdd);
    let why = String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    assert!(why.contains("Cargo plans the build again"), "{why}");
    let after = diag(leaf);
    assert_eq!(after["compiler_check"], "passed", "{after}\n{why}");
    assert_eq!(after["source"], "rustc-direct");
    let other = diag("other/src/lib.rs");
    assert_eq!(other["compiler_check"], "incomplete", "{other}");
    version("0.1.2");
    let changed = diag(leaf);
    assert_eq!(changed["guard_path"], "Cargo.lock", "{changed}");
}

#[test]
fn repeated_test_selection_keeps_real_compiler_probes_fresh() {
    check_compiler_probes(true);
}

#[test]
fn repeated_test_selection_keeps_real_compiler_probes_fresh_after_a_second_pass() {
    check_compiler_probes(false);
}

fn check_compiler_probes(early: bool) {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("leaf/build.rs"),
        r#"use std::io::Write;
use std::process::{Command, Stdio};

fn main() {
    let rustc = std::env::var_os("RUSTC").unwrap();
    let out = std::env::var_os("OUT_DIR").unwrap();
    let out_path = std::path::Path::new(&out);
    let previous = std::fs::metadata(out_path.join("librust_out.rmeta"));
    let previous = if previous.is_ok_and(|meta| meta.len() == 0) { "empty" } else { "normal" };
    let marker = out_path.join("probe.marker");
    let supplied = marker.is_file() && std::fs::read(&marker).unwrap() == b"supplied";
    std::fs::write(&marker, "generated").unwrap();
    for source in ["pub fn first() {}", "pub fn second() {}"] {
        let mut cmd = match std::env::var_os("RUSTC_WRAPPER").filter(|w| !w.is_empty()) {
            Some(wrapper) => {
                let mut cmd = Command::new(wrapper);
                cmd.arg(&rustc);
                cmd
            }
            None => Command::new(&rustc),
        };
        let mut child = cmd.args(["--crate-type=rlib", "--emit=metadata", "--out-dir"])
            .arg(&out).arg("-").stdin(Stdio::piped()).spawn().unwrap();
        writeln!(child.stdin.take().unwrap(), "{source}").unwrap();
        assert!(child.wait().unwrap().success());
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=PROBE_RESULT={previous}, supplied={supplied}");
}"#,
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"pub fn value() -> &'static str { env!("PROBE_RESULT") }"#,
    );
    for name in ["first", "second"] {
        write(
            p.root.join(format!("tests/{name}.rs")),
            r#"#[test] fn sees_the_probe() { println!("probe target was {}", leaf::value()); }"#,
        );
    }

    let args = [
        "test",
        "--test",
        "first",
        "--test",
        "second",
        "--",
        "--show-output",
    ];
    success(p.command().env("JATO_DISABLE", "1").args(args));
    let run_tests = |previous| {
        let output = success(
            p.command()
                .env("JATO_EARLY_RECHECK", if early { "1" } else { "0" })
                .env("JATO_CACHE_TESTS", "0")
                .env("JATO_TEST_EVENT_LIMIT", "0")
                .args(args),
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.matches("1 passed").count(), 2, "{stdout}");
        assert_eq!(
            stdout
                .matches(&format!("probe target was {previous}"))
                .count(),
            2,
            "{stdout}"
        );
    };
    run_tests("normal, supplied=false");
    let rechecked = p.count("test_build_rechecked");
    let why = || String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    let initial = why();
    assert_eq!(rechecked, u64::from(!early), "{initial}");
    assert_eq!(
        initial.matches("Cargo ran cargo_ms=").count(),
        if early { 1 } else { 2 },
        "{initial}"
    );
    run_tests("normal, supplied=false");
    let report = why();
    assert!(
        report.contains("partial restore from this recipe"),
        "{report}"
    );
    assert!(
        report.contains("starting from an earlier build"),
        "{report}"
    );
    assert!(report.contains("compilations to make again"), "{report}");
    assert_eq!(p.count("test_build_rechecked"), rechecked, "{report}");

    let target = p.root.join("target");
    let files = files_of(&target);
    let output = |name| {
        target.join(
            files
                .iter()
                .find(|path| path.file_name() == Some(OsStr::new(name)))
                .unwrap(),
        )
    };
    fs::write(output("librust_out.rmeta"), []).unwrap();
    fs::write(output("probe.marker"), "supplied").unwrap();
    run_tests("empty, supplied=true");
    assert_eq!(p.count("test_build_rechecked"), rechecked, "{}", why());
}

/// A rechecked build starts Cargo a second time in one process. A stop
/// that comes during the second run goes to that Cargo. The handler was
/// once set at the first run alone, with the first Cargo's process id, so
/// the second Cargo ran on and Jato waited for it.
/// Where each thread of process `pid` waits, and what it started: for a
/// test's message when the process should have ended.
fn where_it_waits(pid: u32) -> String {
    let mut said = String::new();
    let read = |path: String| fs::read_to_string(path).unwrap_or_default();
    for task in fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = task.path();
        let call = read(format!("{}/syscall", dir.display()));
        // The call's first argument is a file descriptor for the calls a
        // thread waits in (read, poll's is not): say what it is open on.
        let on = call
            .split_whitespace()
            .nth(1)
            .and_then(|arg| u64::from_str_radix(arg.trim_start_matches("0x"), 16).ok())
            .and_then(|fd| fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok());
        said.push_str(&format!(
            "thread {} in call {} on {:?}\n",
            read(format!("{}/comm", dir.display())).trim(),
            call.trim(),
            on
        ));
    }
    for other in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let stat = read(format!("{}/stat", other.path().display()));
        let Some((_, rest)) = stat.rsplit_once(") ") else {
            continue;
        };
        if rest.split_whitespace().nth(1) == Some(pid.to_string().as_str()) {
            said.push_str(&format!(
                "child {} {:?}: {}\n",
                other.file_name().to_string_lossy(),
                fs::read_link(other.path().join("exe")),
                rest.split_whitespace().next().unwrap_or_default()
            ));
        }
    }
    said
}

#[test]
fn a_stop_during_a_rechecked_builds_second_cargo_run_ends_that_cargo() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    if !observes() {
        return;
    }
    let p = Project::whole();
    let runs = p.temp.path().join("script runs");
    let slow = p.temp.path().join("slow");
    // The build script notes the Cargo above it: its parent, or further up
    // where Jato runs the script from a process of its own. While `slow` is
    // there it then stays for as long as that Cargo lives, 90 s at most.
    write(
        p.root.join("build.rs"),
        r#"use std::{env, fs, fs::OpenOptions, io::Write, path::Path, thread::sleep, time::{Duration, Instant}};
        unsafe extern "C" { fn getppid() -> i32; }
        // A process's name, its state and its parent, from /proc.
        fn of(pid: i32) -> Option<(String, String, i32)> {
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (head, rest) = stat.rsplit_once(") ")?;
            let mut rest = rest.split_whitespace();
            Some((head.split_once('(')?.1.to_owned(), rest.next()?.to_owned(), rest.next()?.parse().ok()?))
        }
        fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            let mut cargo = unsafe { getppid() };
            loop {
                let (name, _, parent) = of(cargo).expect("a process above the build script");
                if name == "cargo" {
                    break;
                }
                assert!(parent > 1, "no Cargo above the build script");
                cargo = parent;
            }
            let mut runs = OpenOptions::new().append(true).create(true).open(env::var_os("SCRIPT_RUNS").unwrap()).unwrap();
            writeln!(runs, "{cargo}").unwrap();
            let slow = env::var_os("SCRIPT_SLOW").unwrap();
            let end = Instant::now() + Duration::from_secs(90);
            let lives = || of(cargo).is_some_and(|(name, state, _)| name == "cargo" && state != "Z");
            while Path::new(&slow).exists() && lives() && Instant::now() < end {
                sleep(Duration::from_millis(20));
            }
        }"#,
    );
    let fixture = p.root.join("leaf/src/text file");
    write(&fixture, "old");
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn content() { assert_eq!(leaf::value(), "new:none"); }"#,
    );
    let args = ["test", "--test", "content", "--no-run"];
    let command = || {
        let mut cmd = p.command();
        cmd.env("JATO_EARLY_RECHECK", "0")
            .env("SCRIPT_RUNS", &runs)
            .env("SCRIPT_SLOW", &slow)
            .args(args);
        cmd
    };
    success(command().env("JATO_DISABLE", "1"));
    let script_runs = || {
        fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .map(|pid| pid.parse::<i32>().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(script_runs().len(), 1);
    // As in the test above: Cargo calls the old library fresh, Jato cannot
    // verify that, and Cargo runs once more.
    write(&fixture, "new");
    make_old(&fixture);
    write(
        p.root.join("tests/content.rs"),
        r#"#[test] fn changed_test() { assert_eq!(leaf::value(), "new:none"); }"#,
    );
    write(&slow, "");
    let log = p.temp.path().join("stop.log");
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = KillOnDrop(
        command()
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
    );
    let said = || fs::read_to_string(&log).unwrap_or_default();
    // The script's second run is in Cargo's second: a first Cargo run that
    // started it would never end to be followed by another.
    let end = Instant::now() + Duration::from_secs(120);
    while !(said().contains("so Cargo runs once more") && script_runs().len() == 2) {
        assert!(
            Instant::now() < end && child.0.try_wait().unwrap().is_none(),
            "no second Cargo run with the build script in it: script runs {:?}\n{}",
            script_runs(),
            said()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let second_cargo = script_runs()[1];
    assert!(
        Path::new(&format!("/proc/{second_cargo}")).exists(),
        "{}",
        said()
    );
    // To Jato alone: a terminal's Ctrl-C reaches Cargo by itself.
    unsafe {
        libc::kill(child.0.id() as i32, libc::SIGTERM);
    }
    let stopped = Instant::now();
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            stopped.elapsed() < Duration::from_secs(30),
            "Jato still runs 30 s after its stop, its second Cargo alive: {}\n{}\n{}",
            Path::new(&format!("/proc/{second_cargo}")).exists(),
            where_it_waits(child.0.id()),
            said()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    // A build alone (`--no-run`) ends as the Cargo it stopped did: 128 + SIGTERM.
    assert_eq!(status.code(), Some(143), "{}", said());
    assert!(
        !Path::new(&format!("/proc/{second_cargo}")).exists(),
        "the second Cargo outlived Jato: exe {:?}, stat {:?}",
        fs::read_link(format!("/proc/{second_cargo}/exe")),
        fs::read_to_string(format!("/proc/{second_cargo}/stat"))
    );
    assert_eq!(script_runs().len(), 2, "{}", said());
}

#[test]
fn merged_doctests_finish_before_rustdoc_removes_their_binaries() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::new();
    // Keep both parallel slots occupied until rustdoc returns. If rustdoc's
    // runner acknowledges a queued test, its temporary binary is gone by
    // the time a worker can start it.
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='doclife'\nversion='0.1.0'\nedition='2024'\nautobins=false\n[lib]\ntest=false\n",
    );
    let waits = r#"#[test] fn waits_for_docs() {
        let gate = std::path::PathBuf::from(std::env::var_os("DOC_FINISHED").unwrap());
        let start = std::time::Instant::now();
        while !gate.is_file() {
            assert!(start.elapsed().as_secs() < 30, "rustdoc never finished");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }"#;
    write(p.root.join("tests/first.rs"), waits);
    write(p.root.join("tests/second.rs"), waits);
    let wrapper = p.temp.path().join("rustdoc-wrapper");
    write(
        &wrapper,
        r#"#!/bin/sh
case " $* " in
    *" --test "*) "$REAL_RUSTDOC" "$@"; code=$?; touch "$DOC_FINISHED"; exit "$code" ;;
    *) exec "$REAL_RUSTDOC" "$@" ;;
esac
"#,
    );
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let selected = std::env::var_os("JATO_TEST_NIGHTLY")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO")).with_file_name("rustc"));
    let gate = p.temp.path().join("doc-finished");
    let tests = p.root.join("src/lib.rs");
    let ignored = "//! ```ignore\n//! assert!(false);\n//! ```\n//!\n".repeat(7);
    write(&tests, &ignored);
    let run = || {
        p.command()
            .env("CARGO", selected.with_file_name("cargo"))
            .env("RUSTC", &selected)
            .env("RUSTDOC", &wrapper)
            .env("REAL_RUSTDOC", selected.with_file_name("rustdoc"))
            .env("DOC_FINISHED", &gate)
            .env("JATO_PARALLEL_TESTS", "2")
            .env("JATO_CACHE_TESTS", "0")
            .args(["test", "--no-fail-fast"])
            .output()
            .unwrap()
    };
    let passed = run();
    let stdout = String::from_utf8_lossy(&passed.stdout);
    assert!(
        passed.status.success() && stdout.contains("7 ignored"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&passed.stderr)
    );
    fs::remove_file(&gate).unwrap();
    write(
        &tests,
        &format!("{ignored}//! ```\n//! panic!(\"intentional doctest failure\");\n//! ```\n"),
    );
    let failed = run();
    let stdout = String::from_utf8_lossy(&failed.stdout);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        !failed.status.success() && stdout.contains("intentional doctest failure"),
        "{stdout}\n{stderr}"
    );
    assert!(!stderr.contains("No such file or directory"), "{stderr}");
}

#[test]
fn only_reading_directory_entries_makes_their_names_test_inputs() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let dir = p.root.join("fixtures");
    fs::create_dir(&dir).unwrap();
    write(
        p.root.join("tests/names.rs"),
        r#"
        #[test] fn sync_or_list() {
            if std::env::var_os("READ_NAMES").is_some() {
                let names: Vec<_> = std::fs::read_dir("fixtures").unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        assert!(entry.file_type().unwrap().is_file());
                        entry.file_name()
                    }).collect();
                assert!(!names.iter().any(|name| name == "reject"));
            } else {
                std::fs::File::open("fixtures").unwrap().sync_all().unwrap();
            }
        }"#,
    );
    let run = |list: bool| {
        let mut cmd = p.command();
        cmd.env_remove("READ_NAMES")
            .args(["test", "--test", "names"]);
        if list {
            cmd.env("READ_NAMES", "1");
        }
        cmd.output().unwrap()
    };
    assert!(run(false).status.success());
    write(dir.join("added"), "");
    assert!(run(false).status.success());
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());
    assert!(run(true).status.success());
    assert!(run(true).status.success());
    assert_eq!(p.count("test_hit"), 2, "{}", p.stats());
    fs::remove_file(dir.join("added")).unwrap();
    fs::create_dir(dir.join("added")).unwrap();
    assert!(!run(true).status.success());
    fs::remove_dir(dir.join("added")).unwrap();
    write(dir.join("added"), "");
    write(dir.join("reject"), "");
    assert!(!run(true).status.success());
}

#[test]
fn changing_only_the_elf_loader_invalidates_scripts_builds_and_test_passes() {
    use std::io::Write;
    if !observes() {
        return;
    }
    let p = Project::whole();
    let headers = success(
        Command::new("readelf")
            .args(["-lW", "/bin/sh"])
            .env("LC_ALL", "C"),
    );
    let headers = String::from_utf8(headers.stdout).unwrap();
    let system_loader = headers
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("[Requesting program interpreter: ")?
                .strip_suffix(']')
        })
        .expect("dynamic /bin/sh");
    let loader = p.temp.path().join("loader.so");
    fs::copy(system_loader, &loader).unwrap();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join("src/lib.rs"),
        r#"#[test] fn uses_its_own_loader() {
            if let Some(dir) = std::env::var_os("LOADER_GATE") {
                let dir = std::path::Path::new(&dir);
                std::fs::write(dir.join("started"), "").unwrap();
                std::fs::File::open(dir.join("gate")).unwrap().lock_shared().unwrap();
                std::fs::remove_file(dir.join("started")).unwrap();
            }
        }"#,
    );
    write(
        p.root.join("build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }",
    );
    let command = || {
        let mut cmd = p.command();
        cmd.env(
            "RUSTFLAGS",
            format!("-C link-arg=-Wl,--dynamic-linker,{}", loader.display()),
        )
        .env("JATO_NEAR", "0")
        .env("JATO_SEED", "0")
        .env_remove("LOADER_GATE")
        .args(["test", "--lib"]);
        cmd
    };
    let run = || success(&mut command());
    run();
    assert_eq!(p.count("test_stored"), 1, "{}", p.stats());
    assert_eq!(p.count("script_stored"), 1, "{}", p.stats());
    run();
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());

    // Leave every source and the executable bytes alone. Its interpreter
    // still runs normally after this edit, but the old pass is invalid.
    fs::OpenOptions::new()
        .append(true)
        .open(&loader)
        .unwrap()
        .write_all(b"updated")
        .unwrap();
    fs::remove_dir_all(p.root.join("target")).unwrap();
    let before = p.count("build_hit");
    run();
    assert_eq!(p.count("build_hit"), before, "{}", p.stats());
    assert_eq!(p.count("script_miss"), 2, "{}", p.stats());
    assert_eq!(p.count("test_miss"), 2, "{}", p.stats());
    run();
    assert_eq!(p.count("test_hit"), 2, "{}", p.stats());
    // Replace the loader after the test started but before it exits.
    // Its successful run saw the old loader and cannot publish a new pass.
    let dir = p.temp.path();
    let gate = fs::File::create(dir.join("gate")).unwrap();
    gate.lock().unwrap();
    let mut child = command()
        .env("LOADER_GATE", dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let begun = std::time::Instant::now();
    while !dir.join("started").exists() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "test exited before opening the gate"
        );
        assert!(
            begun.elapsed() < std::time::Duration::from_secs(60),
            "test did not reach the gate"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let next = dir.join("next.so");
    fs::copy(&loader, &next).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&next)
        .unwrap()
        .write_all(b"new")
        .unwrap();
    fs::rename(next, &loader).unwrap();
    drop(gate);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(p.count("test_stored"), 2, "{}", p.stats());
    success(command().env("LOADER_GATE", dir));
    assert_eq!(p.count("test_stored"), 3, "{}", p.stats());
}

#[test]
fn a_test_can_use_its_location_without_opening_a_file() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let source = r#"
        #[test]
        fn runtime_directory() {
            assert!(!std::env::current_dir().unwrap().ends_with("different"));
        }
        #[test]
        fn cargo_environment() {
            assert!(!std::env::var("CARGO_MANIFEST_DIR").unwrap().ends_with("different"));
        }
    "#;
    write(p.root.join("src/main.rs"), source);
    let args = ["test", "--bin", "app"];
    success(p.command().args(args));
    success(p.command().args(args));
    let hits = p.count("test_hit");
    assert!(hits > 0, "{}", p.stats());
    let other = p.temp.path().join("different");
    populate(&other);
    fs::copy(p.root.join("Cargo.lock"), other.join("Cargo.lock")).unwrap();
    write(other.join("src/main.rs"), source);
    let result = output_retry_etxtbsy(p.command_in(&other).args(args));
    let out = String::from_utf8_lossy(&result.stdout);
    assert!(!result.status.success(), "{out}");
    for name in ["runtime_directory", "cargo_environment"] {
        assert!(out.contains(&format!("{name} ... FAILED")), "{out}");
    }
    assert_eq!(p.count("test_hit"), hits, "{}", p.stats());
}

#[test]
fn test_runs_are_cached_per_checkout_and_invalidated_by_fixtures_and_env() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    let setup = |root: &Path| {
        write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\".\", \"leaf\", \"side\"]\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\nside={path='side'}\n",
        );
        write(root.join("leaf/fixture.txt"), "expected-v1\n");
        write(
            root.join("leaf/src/lib.rs"),
            r#"pub fn value() -> &'static str { include_str!("text file").trim() }
#[cfg(test)]
mod tests {
    #[test]
    fn reads_fixture_and_env_and_cleans_temp() {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let got = std::fs::read_to_string(format!("{dir}/fixture.txt")).unwrap();
        let mode = std::env::var("TEST_MODE").unwrap_or_else(|_| "v1".into());
        assert_eq!(got.trim(), format!("expected-{mode}"));
        // Temporary file created and removed before exit must stay cacheable.
        let tmp = std::env::temp_dir().join(format!("jato-test-tmp-{}", std::process::id()));
        std::fs::write(&tmp, "scratch").unwrap();
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "scratch");
        std::fs::remove_file(&tmp).unwrap();
    }
}
"#,
        );
        write(
            root.join("tests/runs_app.rs"),
            r#"#[test]
fn integration_runs_binary() {
    let exe = std::env::current_exe().unwrap();
    let bin = exe
        .ancestors()
        .find_map(|d| {
            let p = d.join("app");
            p.is_file().then_some(p)
        })
        .unwrap();
    let out = std::process::Command::new(bin).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "one 5");
}
"#,
        );
    };
    setup(&p.root);
    success(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(&p.root),
    );

    let c1 = checkout(&p, "c1");
    setup(&c1);
    let out1 = success(p.command_in(&c1).args(["test", "--workspace"]));
    let s1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        s1.contains("reads_fixture_and_env_and_cleans_temp ... ok"),
        "{s1}"
    );
    assert!(s1.contains("integration_runs_binary ... ok"), "{s1}");
    let misses1 = p.count("test_miss");
    let stored1 = p.count("test_stored");
    assert!(misses1 >= 2 && stored1 >= 2, "{}", p.stats());

    // Re-running in `c1` must hit cache for every test binary!
    let out2 = success(p.command_in(&c1).args(["test", "--workspace"]));
    let s2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        s2.contains("reads_fixture_and_env_and_cleans_temp ... ok"),
        "{s2}"
    );
    assert!(s2.contains("integration_runs_binary ... ok"), "{s2}");
    assert_eq!(p.count("test_miss"), misses1, "{}", p.stats());
    assert!(p.count("test_hit") >= 2, "{}", p.stats());

    // A new checkout can reuse the build but must run the tests once.
    let c2 = checkout(&p, "c2");
    setup(&c2);
    let hits_before_c2 = p.count("test_hit");
    let out3 = success(p.command_in(&c2).args(["test", "--workspace"]));
    let s3 = String::from_utf8_lossy(&out3.stdout);
    assert!(
        s3.contains("reads_fixture_and_env_and_cleans_temp ... ok"),
        "{s3}"
    );
    assert!(s3.contains("integration_runs_binary ... ok"), "{s3}");
    let misses2 = p.count("test_miss");
    assert!(misses2 >= misses1 + 2, "{}", p.stats());
    assert_eq!(p.count("test_hit"), hits_before_c2, "{}", p.stats());
    success(p.command_in(&c2).args(["test", "--workspace"]));
    assert_eq!(p.count("test_miss"), misses2, "{}", p.stats());
    assert!(p.count("test_hit") >= hits_before_c2 + 2, "{}", p.stats());

    // Editing only `fixture.txt` (no .rs changes!) MUST invalidate `leaf`'s test!
    write(c2.join("leaf/fixture.txt"), "expected-v2\n");
    let failed = p
        .command_in(&c2)
        .args(["test", "-p", "leaf"])
        .output()
        .unwrap();
    assert!(
        !failed.status.success(),
        "edited fixture must cause test to rerun and fail"
    );
    assert!(p.count("test_miss") > misses2, "{}", p.stats());

    // Setting `TEST_MODE=v2` makes it pass again AND caches the new env variant!
    let misses_before_env = p.count("test_miss");
    success(
        p.command_in(&c2)
            .env("TEST_MODE", "v2")
            .args(["test", "-p", "leaf"]),
    );
    assert_eq!(p.count("test_miss"), misses_before_env + 1, "{}", p.stats());
    let hits_before_env = p.count("test_hit");
    success(
        p.command_in(&c2)
            .env("TEST_MODE", "v2")
            .args(["test", "-p", "leaf"]),
    );
    assert_eq!(p.count("test_hit"), hits_before_env + 1, "{}", p.stats());

    // Sync `--nocapture` mode also caches and replays cleanly.
    let misses_nc = p.count("test_miss");
    success(p.command_in(&c2).env("TEST_MODE", "v2").args([
        "test",
        "-p",
        "leaf",
        "--",
        "--nocapture",
    ]));
    assert_eq!(p.count("test_miss"), misses_nc + 1, "{}", p.stats());
    let hits_nc = p.count("test_hit");
    success(p.command_in(&c2).env("TEST_MODE", "v2").args([
        "test",
        "-p",
        "leaf",
        "--",
        "--nocapture",
    ]));
    assert_eq!(p.count("test_hit"), hits_nc + 1, "{}", p.stats());
}

#[test]
fn uncacheable_tests_are_never_cached_and_parallel_tests_execute_concurrently() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // 1. Network-using test must NOT be cached.
    write(
        p.root.join("tests/net_test.rs"),
        r#"#[test]
fn connects_loopback() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _client = std::net::TcpStream::connect(addr).unwrap();
}
"#,
    );
    // 2. Persistent side-effecting test must NOT be cached.
    let artifact = p.temp.path().join("side-effect.txt");
    write(
        p.root.join("tests/side_effect.rs"),
        &format!(
            r#"#[test]
fn leaves_file_behind() {{
    std::fs::write({:?}, "written").unwrap();
}}
"#,
            artifact.to_str().unwrap()
        ),
    );
    // 3. Four independent test binaries that run in parallel and cache cleanly.
    for i in 1..=4 {
        write(
            p.root.join(format!("tests/par_{i}.rs")),
            &format!(
                r#"#[test]
fn par_ok_{i}() {{
    std::thread::sleep(std::time::Duration::from_millis(60));
    assert_eq!({i} + 1, {});
}}
"#,
                i + 1
            ),
        );
    }

    // Network test: passes, marked uncacheable, misses again on second run.
    success(p.command().args(["test", "--test", "net_test"]));
    let u1 = p.count("test_uncacheable");
    assert!(u1 >= 1, "network test must be uncacheable: {}", p.stats());
    let m1 = p.count("test_miss");
    success(p.command().args(["test", "--test", "net_test"]));
    assert_eq!(p.count("test_miss"), m1 + 1, "{}", p.stats());

    // Side-effecting test: passes, marked uncacheable, misses again on second run.
    success(p.command().args(["test", "--test", "side_effect"]));
    assert!(
        p.count("test_uncacheable") > u1,
        "side-effecting test must be uncacheable: {}",
        p.stats()
    );
    assert!(artifact.is_file());
    let m2 = p.count("test_miss");
    success(p.command().args(["test", "--test", "side_effect"]));
    assert_eq!(p.count("test_miss"), m2 + 1, "{}", p.stats());

    assert_eq!(p.count("test_side_effect"), 1);
    assert_eq!(p.count("test_unobserved"), 2); // repeated network and side-effect runs
    // Parallel binaries: all 4 run, pass, store, and then all 4 hit on repeat.
    let out = success(p.command().args([
        "test", "--test", "par_1", "--test", "par_2", "--test", "par_3", "--test", "par_4",
    ]));
    let text = String::from_utf8_lossy(&out.stdout);
    for i in 1..=4 {
        assert!(text.contains(&format!("par_ok_{i} ... ok")), "{text}");
    }
    let hits_before = p.count("test_hit");
    let misses_before = p.count("test_miss");
    let out2 = success(p.command().args([
        "test", "--test", "par_1", "--test", "par_2", "--test", "par_3", "--test", "par_4",
    ]));
    let text2 = String::from_utf8_lossy(&out2.stdout);
    for i in 1..=4 {
        assert!(text2.contains(&format!("par_ok_{i} ... ok")), "{text2}");
    }
    assert_eq!(p.count("test_miss"), misses_before, "{}", p.stats());
    assert_eq!(p.count("test_hit"), hits_before + 4, "{}", p.stats());
}

#[test]
fn expensive_tests_run_once_and_an_unobserved_repeat_still_reports_failure() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("tests/prefix.rs"),
        r#"#[test]
fn heavy() {
    for _ in 0..40000 {
        assert!(std::fs::metadata("Cargo.toml").unwrap().is_file());
    }
    check_tail();
}
#[test]
fn processes() {
    assert!(std::fs::read_dir("/proc").unwrap().next().is_some());
    check_tail();
}
#[test]
fn light() {}
fn check_tail() {
    // Detect a restart of the first run as well as replay of the second.
    let path = std::path::Path::new("runs");
    let n = std::fs::read_to_string(path).unwrap_or_default().len();
    std::fs::write(path, "x".repeat(n + 1)).unwrap();
    assert_eq!(n, 0, "test ran again");
}
"#,
    );
    for (filter, reason) in [
        ("heavy", "test_event_limit"),
        ("processes", "test_process_table"),
    ] {
        let args = ["test", "--test", "prefix", filter];
        success(p.command().args(args));
        assert_eq!(p.count(reason), 1, "{}", p.stats());
        let again = p.command().args(args).output().unwrap();
        assert!(!again.status.success());
        let why = String::from_utf8(p.run(&["why"]).stdout).unwrap();
        assert!(
            why.lines().any(|line| line.contains("[test:prefix-")
                && line.contains("recent uncacheable observation:")),
            "{why}"
        );
        assert!(String::from_utf8_lossy(&again.stdout).contains("test ran again"));
        assert_eq!(fs::read(p.root.join("runs")).unwrap(), b"xx");
        fs::remove_file(p.root.join("runs")).unwrap();
    }
    assert_eq!(p.count("test_unobserved"), 2, "{}", p.stats());
    assert_eq!(p.count("test_failed"), 2);
    assert_eq!(p.count("test_hit"), 0);
    success(p.command().args(["test", "--test", "prefix", "light"]));
    success(p.command().args(["test", "--test", "prefix", "light"]));
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());

    // A limit change is visible to the test. With a zero limit the new
    // invocation executes without observation. Forced runs still execute.
    let args = ["test", "--test", "prefix", "light"];
    success(p.command().env("JATO_TEST_EVENT_LIMIT", "0").args(args));
    assert_eq!(p.count("test_hit"), 1);
    assert_eq!(p.count("test_unobserved"), 3);
    success(
        p.command()
            .env("JATO_TEST_EVENT_LIMIT", "0")
            .env("JATO_CACHE_TESTS", "0")
            .args(args),
    );
    assert_eq!(p.count("test_unobserved"), 4);
    assert_eq!(p.count("test_stored"), 1);
    success(p.command().args(args));
    assert_eq!(p.count("test_hit"), 2);
}

#[test]
fn identical_programs_launch_with_their_own_build_environment() {
    if !observes() {
        return;
    }
    for source in ["description", "config", "script"] {
        let p = Project::whole();
        let install = |value: &str| {
            let desc = if source == "description" {
                value
            } else {
                "fixed"
            };
            write(
                p.root.join("Cargo.toml"),
                &format!(
                    "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\ndescription='{desc}'\n"
                ),
            );
            if source == "config" {
                write(
                    p.root.join(".cargo/config.toml"),
                    &format!("[env]\nFIXTURE_FLAVOR='{value}'\n"),
                );
            }
            if source == "script" {
                write(p.root.join("value"), value);
            }
        };
        install("blue");
        if source == "script" {
            write(
                p.root.join("build.rs"),
                r#"fn main(){
                println!("cargo:rerun-if-changed=value");
                println!("cargo:rustc-env=FIXTURE_FLAVOR={}",std::fs::read_to_string("value").unwrap());
            }"#,
            );
        }
        let var = if source == "description" {
            "CARGO_PKG_DESCRIPTION"
        } else {
            "FIXTURE_FLAVOR"
        };
        let show = format!(r#"println!("observed={{}}",std::env::var("{var}").unwrap());"#);
        write(p.root.join("src/main.rs"), &format!("fn main(){{{show}}}"));
        write(
            p.root.join("tests/live.rs"),
            &format!("#[test]fn live(){{{show}}}"),
        );
        success(
            p.command_with(Path::new(env!("CARGO")), &p.root)
                .arg("generate-lockfile"),
        );
        for args in [
            &["run", "-q"][..],
            &["test", "-q", "--test", "live", "--", "--nocapture"],
        ] {
            let hits = p.count("build_hit");
            for (i, value) in ["blue", "red", "blue", "red"].into_iter().enumerate() {
                install(value);
                let result = success(
                    p.command()
                        .env_remove("FIXTURE_FLAVOR")
                        .env("JATO_CACHE_TESTS", "0")
                        .env("JATO_DIRECT_TEST", "0")
                        .env("CARGO_INCREMENTAL", "0")
                        .env("CARGO_PROFILE_DEV_DEBUG", "0")
                        .args(args),
                );
                let stdout = String::from_utf8(result.stdout).unwrap();
                assert!(
                    stdout.contains(&format!("observed={value}")),
                    "{source} {args:?} #{i} {stdout}"
                );
                fs::rename(
                    p.root.join("target"),
                    p.temp.path().join(format!("{}-{i}", args[0])),
                )
                .unwrap();
            }
            assert!(
                p.count("build_hit") > hits,
                "no replay for {source} {args:?}: {}",
                p.stats()
            );
        }
    }
}

#[test]
fn direct_launches_match_cargos_native_and_toolchain_search_paths() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main(){
        println!("cargo:rerun-if-changed=build.rs");
        let out=std::env::var("OUT_DIR").unwrap();
        std::fs::create_dir_all(format!("{out}/z")).unwrap();
        for entry in ["z","absent","z"] {
            println!("cargo:rustc-link-search=native={out}/{entry}");
        }
        println!("cargo:rustc-link-search={out}/raw");
        println!("cargo:rustc-flags=-L native={out}/extra");
        println!("cargo:rustc-link-search=dependency={out}/dep");
        println!("cargo:rustc-link-search=all={out}/duplicate");
        println!("cargo:rustc-link-search=native={out}/duplicate");
        println!("cargo:rustc-link-search=native={}",std::env::var("CARGO_MANIFEST_DIR").unwrap());
    }"#,
    );
    let show = r#"println!("libsearch={}",std::env::var("LD_LIBRARY_PATH").unwrap());"#;
    write(p.root.join("src/main.rs"), &format!("fn main(){{{show}}}"));
    write(
        p.root.join("tests/path.rs"),
        &format!("#[test]fn path(){{{show}}}"),
    );
    let fake = p.temp.path().join("inherited");
    fs::create_dir_all(fake.join("rustlib/unrelated/lib")).unwrap();
    let launch = |args: &[&str], plain: bool| {
        let mut cmd = if plain {
            p.command_with(Path::new(env!("CARGO")), &p.root)
        } else {
            p.command()
        };
        let root = p.root.join(if plain { "plain" } else { "target" });
        let out = success(
            cmd.env("CARGO_TARGET_DIR", &root)
                .env("JATO_CACHE_TESTS", "0")
                .env(
                    "LD_LIBRARY_PATH",
                    format!("{}::{}:", fake.display(), fake.display()),
                )
                .args(args),
        );
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .find_map(|l| l.strip_prefix("libsearch="))
            .expect("printed loader path")
            .replace(root.to_str().unwrap(), "TARGET")
    };
    for args in [
        &["run", "-q"][..],
        &["test", "--test", "path", "--", "--nocapture"],
    ] {
        let cargo = launch(args, true);
        assert!(!cargo.contains("unrelated"), "{cargo}");
        for _ in 0..2 {
            assert_eq!(launch(args, false), cargo, "{args:?}");
        }
    }
    assert!(p.count("direct_exec") >= 1, "{}", p.stats());
}

#[test]
fn rustflags_never_add_runtime_search_paths() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){println!("{}",std::env::var("LD_LIBRARY_PATH").unwrap_or_default());}"#,
    );
    let flag = p.root.join("target/debug/user");
    let flags = format!("-L native={}", flag.display());
    let launch = |program: &Path| {
        success(
            p.command_with(program, &p.root)
                .env("RUSTFLAGS", &flags)
                .args(["run", "-q"]),
        )
        .stdout
    };
    let cargo = launch(Path::new(env!("CARGO")));
    assert!(!String::from_utf8_lossy(&cargo).contains("/debug/user"));
    fs::rename(p.root.join("target"), p.temp.path().join("reference")).unwrap();
    for _ in 0..2 {
        let actual = launch(Path::new(env!("CARGO_BIN_EXE_jato")));
        assert_eq!(
            String::from_utf8(actual).unwrap(),
            String::from_utf8_lossy(&cargo)
        );
    }
}

#[test]
fn live_test_library_paths_keep_duplicate_and_empty_entries() {
    if !observes() {
        return;
    }
    for p in [Project::whole(), Project::new()] {
        write(
            p.root.join("tests/path.rs"),
            r#"#[test] fn path() {
                let value=std::env::var("LD_LIBRARY_PATH").unwrap();
                assert!(value.ends_with(":some:some::other:"), "{value}");
                assert!(!value.contains(":other::some:"), "{value}");
            }"#,
        );
        let run = || {
            let mut c = p.command();
            let mut value = std::env::var_os("LD_LIBRARY_PATH").unwrap_or_default();
            value.push(":some:some::other:");
            c.env("LD_LIBRARY_PATH", value)
                .env("JATO_CACHE_TESTS", "0")
                .args(["test", "--test", "path"]);
            c
        };
        success(&mut run());
        success(&mut run());
        assert!(p.count("direct_exec") > 0, "{}", p.stats());
    }
}

#[test]
fn cargo_test_dispatch_restores_the_callers_wrapper_before_lookup_and_launch() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("tests/wrapper.rs"),
        r#"#[test] fn pass() {
            assert!(std::env::var_os("RUSTC_WRAPPER").is_none());
        }"#,
    );
    for workers in ["1", "2"] {
        let run = || {
            let mut c = p.command();
            c.env("JATO_DIRECT_TEST", "0")
                .env("JATO_DIRECT_EXEC", "0")
                .env("JATO_PARALLEL_TESTS", workers)
                .args(["test", "--test", "wrapper"]);
            c
        };
        success(&mut run());
        let hits = p.count("test_hit");
        success(&mut run());
        assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());
        // An explicit empty wrapper disables a configured one. Cargo
        // exposes it as an empty value, distinct from an unset variable.
        let changed = output_retry_etxtbsy(run().env("RUSTC_WRAPPER", ""));
        assert_eq!(changed.status.code(), Some(101), "{workers} {changed:?}");
        assert!(
            String::from_utf8_lossy(&changed.stdout).contains("pass ... FAILED"),
            "{workers} {changed:?}"
        );
    }
}

#[test]
fn a_test_can_read_shell_and_build_values_without_opening_a_file() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("tests/shell.rs"),
        r#"
#[test]
fn shell() {
    for key in ["PWD", "OLDPWD", "_", "MFLAGS", "MAKEFLAGS", "CARGO_MAKEFLAGS", "LD_LIBRARY_PATH"] {
        assert!(!std::env::var(key).unwrap_or_default().contains("jato-reject"), "{key}");
    }
    assert_ne!(std::env::var("SHLVL").as_deref(), Ok("923"));
}
"#,
    );
    let run = || {
        let mut c = p.command();
        c.env("SHLVL", "921").args(["test", "--test", "shell"]);
        c
    };
    success(&mut run());
    success(&mut run());
    let hits = p.count("test_hit");
    assert!(hits > 0, "{}", p.stats());
    let value = p.root.join("jato-reject");
    for key in [
        "PWD",
        "OLDPWD",
        "_",
        "MFLAGS",
        "MAKEFLAGS",
        "CARGO_MAKEFLAGS",
        "LD_LIBRARY_PATH",
        "SHLVL",
    ] {
        let mut cmd = run();
        if key == "SHLVL" {
            cmd.env(key, "923");
        } else if key == "LD_LIBRARY_PATH" {
            let old = std::env::var_os(key).unwrap_or_default();
            cmd.env(
                key,
                std::env::join_paths(
                    std::iter::once(value.clone()).chain(std::env::split_paths(&old)),
                )
                .unwrap(),
            );
        } else {
            cmd.env(key, &value);
        }
        let out = output_retry_etxtbsy(&mut cmd);
        assert_eq!(out.status.code(), Some(101), "{key}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("shell ... FAILED"),
            "{key}: {out:?}"
        );
    }
    assert_eq!(p.count("test_hit"), hits);
    success(&mut run());
    assert_eq!(p.count("test_hit"), hits + 1);
}

#[test]
fn a_forced_test_pass_cannot_answer_an_ordinary_run() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("tests/settings.rs"),
        r#"
#[test]
fn forced() { assert_eq!(std::env::var("JATO_CACHE_TESTS").as_deref(), Ok("0")); }
#[test]
fn visible() { assert_eq!(std::env::var("JATO_CASE").as_deref(), Ok("green")); }
"#,
    );
    for workers in ["0", "2"] {
        let run = |filter: &str| {
            let mut c = p.command();
            c.env_remove("JATO_CASE")
                .env("JATO_DIRECT_TEST", "0")
                .env("JATO_DIRECT_EXEC", "0")
                .env("JATO_PARALLEL_TESTS", workers)
                .args(["test", "--test", "settings", filter]);
            c
        };
        let stored = p.count("test_stored");
        success(run("forced").env("JATO_CACHE_TESTS", "0"));
        let ordinary = run("forced").output().unwrap();
        assert!(
            String::from_utf8_lossy(&ordinary.stdout).contains("forced ... FAILED"),
            "{ordinary:?}"
        );
        assert!(!ordinary.status.success());
        assert_eq!(p.count("test_stored"), stored);

        success(run("visible").env("JATO_CASE", "green"));
        let hits = p.count("test_hit");
        success(run("visible").env("JATO_CASE", "green"));
        assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());
        let red = run("visible").env("JATO_CASE", "red").output().unwrap();
        assert!(!red.status.success(), "{red:?}");
        assert_eq!(p.count("test_hit"), hits + 1);
    }
}

#[test]
fn cargo_env_cannot_enable_test_replay_for_a_forced_caller() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nJATO_CACHE_TESTS={value='1',force=true}\n",
    );
    write(
        p.root.join("tests/override.rs"),
        r#"#[test] fn reads_config() {
            assert_eq!(std::env::var("JATO_CACHE_TESTS").as_deref(), Ok("1"));
        }"#,
    );
    for workers in ["0", "2"] {
        let run = || {
            let mut c = p.command();
            c.env("JATO_DIRECT_TEST", "0")
                .env("JATO_DIRECT_EXEC", "0")
                .env("JATO_PARALLEL_TESTS", workers)
                .args(["test", "--test", "override"]);
            c
        };
        success(&mut run());
        let hits = p.count("test_hit");
        let forced = p.count("test_forced");
        success(run().env("JATO_CACHE_TESTS", "0"));
        assert_eq!(p.count("test_hit"), hits);
        assert_eq!(p.count("test_forced"), forced + 1);
        success(&mut run());
        assert_eq!(p.count("test_hit"), hits + 1);
    }
}

/// `JATO_CACHE_TESTS=0` runs every test binary and replays no cached pass,
/// and it keeps the parallel runner: the switch was handed to Cargo whole,
/// which ran the binaries one after another — a forced run (a measurement,
/// a fail-first) lost the suite's parallelism with its cache.
#[test]
fn forcing_a_test_run_replays_nothing_and_keeps_the_parallel_runner() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    for i in 1..=3 {
        write(
            p.root.join(format!("tests/forced_{i}.rs")),
            &format!(
                r#"#[test]
fn forced_ok_{i}() {{
    assert_eq!({i} + 1, {});
}}
"#,
                i + 1
            ),
        );
    }
    let args = [
        "test", "--test", "forced_1", "--test", "forced_2", "--test", "forced_3",
    ];
    // (Built, run and stored once.)
    success(p.command().args(args));
    let hits = p.count("test_hit");
    let misses = p.count("test_miss");
    let stored = p.count("test_stored");
    let unobserved = p.count("test_unobserved");
    let out = success(
        p.command()
            .env("JATO_CACHE_TESTS", "0")
            .env("JATO_LOG", "debug")
            .args(args),
    );
    let text = String::from_utf8_lossy(&out.stdout);
    for i in 1..=3 {
        assert!(text.contains(&format!("forced_ok_{i} ... ok")), "{text}");
    }
    assert_eq!(
        p.count("test_hit"),
        hits,
        "a forced run replayed a cached pass: {}",
        p.stats()
    );
    assert!(
        p.count("test_miss") >= misses + 3,
        "a forced run didn't run every test binary: {}",
        p.stats()
    );
    assert_eq!(p.count("test_stored"), stored);
    assert_eq!(p.count("test_unobserved"), unobserved + 3);
    // (The runner, not Cargo, ran them, and it had more than one worker.)
    let said = String::from_utf8_lossy(&out.stderr);
    let binaries = said
        .lines()
        .find_map(|line| line.split("concurrency: binaries=").nth(1))
        .and_then(|rest| rest.split(',').next())
        .and_then(|n| n.trim().parse::<usize>().ok())
        .unwrap_or_else(|| panic!("a forced run went to Cargo instead of the runner: {said}"));
    assert!(
        binaries > 1,
        "a forced run was serial ({binaries} binary at a time): {said}"
    );
}

#[test]
fn memory_hot_tier_parallel_verification_and_why_command_work() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    add_side(&p.root);
    // Create 600 included files so the build manifest exceeds 512 inputs and
    // exercises parallel `holds_parallel` and `differences_parallel`.
    let mut includes = String::from("pub fn sum() -> usize {\n    0");
    for i in 0..600 {
        write(p.root.join(format!("leaf/src/f_{i}.txt")), &format!("{i}"));
        includes.push_str(&format!(" + include_str!(\"f_{i}.txt\").len()"));
    }
    includes
        .push_str("\n}\npub fn value() -> &'static str { include_str!(\"text file\").trim() }\n");
    write(p.root.join("leaf/src/lib.rs"), &includes);
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{} {} {}\", leaf::value(), leaf::sum(), side::side()); }\n",
    );
    success(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(&p.root),
    );

    // Configure the RAM hot tier via `jato memory`.
    let mem_out = success(p.command().args(["memory", "1GiB"]));
    assert_eq!(
        String::from_utf8_lossy(&mem_out.stdout).trim(),
        format!("{} bytes", 1u64 << 30)
    );
    let stats = p.stats();
    assert_eq!(stats["memory_bytes"].as_u64(), Some(1 << 30), "{stats}");

    // Build with `JATO_VERIFY=1`: stores uncompressed hot objects and verifies
    // single-pass restored bytes in a second checkout (exercising `holds_parallel`).
    let out1 = success(p.command().env("JATO_VERIFY", "1").args(["run", "-q"]));
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    let stats_after = p.stats();
    assert!(
        stats_after["hot_bytes"].as_u64().unwrap_or(0) > 0,
        "expected uncompressed hot objects: {stats_after}"
    );

    // Copy checkout with all 600 files so `holds_parallel` gets an exact hit.
    let c2 = p.temp.path().join("c2");
    fs::create_dir_all(c2.join("leaf/src")).unwrap();
    fs::create_dir_all(c2.join("side/src")).unwrap();
    fs::create_dir_all(c2.join("src")).unwrap();
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "src/main.rs",
        "leaf/Cargo.toml",
        "leaf/src/lib.rs",
        "leaf/src/text file",
        "side/Cargo.toml",
        "side/src/lib.rs",
    ] {
        fs::copy(p.root.join(rel), c2.join(rel)).unwrap();
    }
    for i in 0..600 {
        let rel = format!("leaf/src/f_{i}.txt");
        fs::copy(p.root.join(&rel), c2.join(&rel)).unwrap();
    }
    let out2 = success(
        p.command_in(&c2)
            .env("JATO_VERIFY", "1")
            .args(["run", "-q"]),
    );
    assert_eq!(out2.stdout, out1.stdout);
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());

    // Edit one of the 600 files in a third checkout -> exercises `differences_parallel`!
    let c3 = p.temp.path().join("c3");
    fs::create_dir_all(c3.join("leaf/src")).unwrap();
    fs::create_dir_all(c3.join("side/src")).unwrap();
    fs::create_dir_all(c3.join("src")).unwrap();
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "src/main.rs",
        "leaf/Cargo.toml",
        "leaf/src/lib.rs",
        "leaf/src/text file",
        "side/Cargo.toml",
        "side/src/lib.rs",
    ] {
        fs::copy(p.root.join(rel), c3.join(rel)).unwrap();
    }
    for i in 0..600 {
        let rel = format!("leaf/src/f_{i}.txt");
        fs::copy(p.root.join(&rel), c3.join(&rel)).unwrap();
    }
    write(c3.join("leaf/src/f_321.txt"), "edited-longer");
    let out3 = success(p.command_in(&c3).args(["run", "-q"]));
    assert_ne!(out3.stdout, out1.stdout);
    assert_eq!(p.count("build_near"), 1, "{}", p.stats());

    // `jato why` and `jato memory --unset` work cleanly.
    let why = success(p.command().arg("why"));
    assert!(
        String::from_utf8_lossy(&why.stdout).contains("Last build recorded cleanly"),
        "{}",
        String::from_utf8_lossy(&why.stdout)
    );
    let unset = success(p.command().args(["memory", "--unset"]));
    assert_eq!(String::from_utf8_lossy(&unset.stdout).trim(), "0 bytes");
}

#[test]
fn edits_in_a_built_target_record_a_whole_build_and_catch_hidden_inputs() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Initial cold build records whole build B0.
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // Edit in-place in the already-built target (no `cargo clean`!).
    // Jato continues from B0 in-place and records B1 as a whole build.
    write(p.root.join("leaf/src/text file"), "edited-in-place");
    assert_eq!(p.run(&["run", "-q"]).stdout, b"edited-in-place:none\n");
    assert_eq!(p.count("build_continued"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());

    let why = p.run(&["why", "--target-dir", "target"]);
    let report = String::from_utf8_lossy(&why.stdout);
    let line = report
        .lines()
        .find(|line| line.contains("continuing in-place from recorded build"))
        .unwrap_or_else(|| panic!("{report}"));
    for phase in [
        "inputs",
        "selection",
        "profile_lock",
        "target_inputs",
        "check_outputs",
        "cleanup",
        "plans",
    ] {
        writer_field(line, &format!("{phase}_ms"));
    }
    writer_field(line, "output_hashed_bytes");
    assert!(writer_field(line, "outputs") > 0);

    // A brand-new checkout with the edited sources gets an instant whole-build
    // hit for B1 with zero compilations!
    let other = p.temp.path().join("second/checkout");
    populate(&other);
    fs::copy(p.root.join("Cargo.lock"), other.join("Cargo.lock")).unwrap();
    write(other.join("leaf/src/text file"), "edited-in-place");
    let before_hits = p.count("build_hit");
    let (hits, misses) = p.during(|| {
        let out = success(p.command_in(&other).args(["run", "-q"]));
        assert_eq!(out.stdout, b"edited-in-place:none\n");
    });
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), before_hits + 1, "{}", p.stats());

    // Verify hidden input detection in an already-built target: a file only a
    // proc macro reads changes while Cargo thinks the crate is up to date.
    let pm = Project::whole();
    add_macros(&pm.root);
    write(
        pm.root.join("leaf/Cargo.toml"),
        "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='../macros'}\n",
    );
    write(pm.root.join("leaf/src/lib.rs"), "pub use macros::*;");
    write(
        pm.root.join("src/main.rs"),
        "fn main() { println!(\"{}\", leaf::hidden!()); }",
    );
    write(pm.root.join("hidden.txt"), "secret-v1");
    assert_eq!(pm.run(&["run", "-q"]).stdout, b"secret-v1\n");
    assert_eq!(pm.count("build_stored"), 1, "{}", pm.stats());
    // Change ONLY the hidden file read by the proc macro (even with an older mtime!).
    write(pm.root.join("hidden.txt"), "secret-v2");
    make_old(&pm.root.join("hidden.txt"));
    assert_eq!(pm.run(&["run", "-q"]).stdout, b"secret-v2\n");
    assert_eq!(pm.count("build_continued"), 1, "{}", pm.stats());
    assert_eq!(pm.count("build_stored"), 2, "{}", pm.stats());
}

#[test]
fn build_scripts_are_cached_deterministically_across_checkouts_and_invalidated() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let setup = |root: &Path, schema: &str, suffix: &str| {
        write(root.join("leaf/schema.txt"), schema);
        write(
            root.join("leaf/build.rs"),
            r#"use std::time::{SystemTime, UNIX_EPOCH};
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    let schema = std::fs::read_to_string("schema.txt").unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::fs::write(
        format!("{out}/gen.rs"),
        format!("pub const GENERATED: &str = \"{}:{}\";\n", schema.trim(), nonce),
    )
    .unwrap();
    println!("cargo:rustc-env=JATO_OUT_ECHO={out}");
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
        );
        write(
            root.join("leaf/src/lib.rs"),
            r#"include!(concat!(env!("OUT_DIR"), "/gen.rs"));
pub fn value() -> (&'static str, &'static str) {
    (GENERATED, env!("JATO_OUT_ECHO"))
}
"#,
        );
        write(
            root.join("src/main.rs"),
            &format!(
                "fn main() {{ let (g, o) = leaf::value(); println!(\"{{g}}|{{o}}|{suffix}\"); }}\n"
            ),
        );
    };
    setup(&p.root, "schema-v1", "one");
    let first = String::from_utf8(p.run(&["run", "-q"]).stdout).unwrap();
    let parts1: Vec<&str> = first.trim().split('|').collect();
    assert_eq!(parts1.len(), 3, "{first}");
    assert!(parts1[0].starts_with("schema-v1:"), "{first}");
    assert!(parts1[1].starts_with(p.root.to_str().unwrap()), "{first}");
    assert_eq!(parts1[2], "one");
    assert_eq!(p.count("script_miss"), 1, "{}", p.stats());
    assert_eq!(p.count("script_stored"), 1, "{}", p.stats());

    // In a second checkout with a changed `src/main.rs` and `JATO_NEAR=0`
    // (forcing Cargo to run the build script), the cached build script replays
    // deterministically with the EXACT same nonce AND relocates `OUT_DIR` in
    // stdout directives to the new checkout, so `leaf` also hits the compiler cache!
    let second = p.temp.path().join("second/checkout");
    populate(&second);
    setup(&second, "schema-v1", "two");
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    let out2 = String::from_utf8(
        success(
            p.command_in(&second)
                .env("JATO_NEAR", "0")
                .args(["run", "-q"]),
        )
        .stdout,
    )
    .unwrap();
    let parts2: Vec<&str> = out2.trim().split('|').collect();
    assert_eq!(parts2.len(), 3, "{out2}");
    assert_eq!(
        parts2[0], parts1[0],
        "cached build script must replay deterministic output"
    );
    assert!(
        parts2[1].starts_with(second.to_str().unwrap()),
        "cached stdout directive must relocate OUT_DIR to second checkout: {out2}"
    );
    assert_eq!(parts2[2], "two");
    assert_eq!(p.count("script_hit"), 1, "{}", p.stats());

    // Build-script caching works even with `JATO_NOTES=0`.
    let third = p.temp.path().join("third/checkout");
    populate(&third);
    setup(&third, "schema-v1", "three");
    fs::copy(p.root.join("Cargo.lock"), third.join("Cargo.lock")).unwrap();
    let out3 = String::from_utf8(
        success(
            p.command_in(&third)
                .env("JATO_NEAR", "0")
                .env("JATO_NOTES", "0")
                .args(["run", "-q"]),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(out3.trim().split('|').next(), Some(parts1[0]));
    assert_eq!(p.count("script_hit"), 2, "{}", p.stats());

    // Changing the untracked file read by the build script invalidates both
    // the in-place whole build (catching hidden inputs even with an older
    // mtime) AND the cached build script itself.
    write(third.join("leaf/schema.txt"), "schema-v2");
    make_old(&third.join("leaf/schema.txt"));
    let out4 = String::from_utf8(success(p.command_in(&third).args(["run", "-q"])).stdout).unwrap();
    assert!(
        out4.starts_with("schema-v2:"),
        "changed input must invalidate cached build script: {out4}"
    );
    assert_eq!(p.count("script_miss"), 2, "{}", p.stats());
    assert_eq!(p.count("script_stored"), 2, "{}", p.stats());

    // And in a fresh checkout with `JATO_NEAR=0` and `schema-v3`, Cargo runs
    // the build script directly and the script cache misses on `schema.txt`.
    let fourth = p.temp.path().join("fourth/checkout");
    populate(&fourth);
    setup(&fourth, "schema-v3", "four");
    fs::copy(p.root.join("Cargo.lock"), fourth.join("Cargo.lock")).unwrap();
    let out5 = String::from_utf8(
        success(
            p.command_in(&fourth)
                .env("JATO_NEAR", "0")
                .args(["run", "-q"]),
        )
        .stdout,
    )
    .unwrap();
    assert!(
        out5.starts_with("schema-v3:"),
        "changed input in fresh checkout must invalidate cached build script: {out5}"
    );
    assert_eq!(p.count("script_miss"), 3, "{}", p.stats());
    assert_eq!(p.count("script_stored"), 3, "{}", p.stats());

    // A build script that writes outside OUT_DIR is never cached.
    let side_fx = Project::whole();
    write(
        side_fx.root.join("leaf/build.rs"),
        r#"fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    std::fs::write(format!("{dir}/side_effect.txt"), "touched").unwrap();
}
"#,
    );
    assert_eq!(side_fx.run(&["run", "-q"]).stdout, b"one:none\n");
    assert_eq!(side_fx.count("script_stored"), 0, "{}", side_fx.stats());
    assert_eq!(
        side_fx.count("script_uncacheable"),
        1,
        "{}",
        side_fx.stats()
    );
}

#[test]
fn watcher_routes_through_jato_and_gets_whole_build_hit_on_undo() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    if !observes() {
        return;
    }
    let p = Project::whole();
    let manifest = p.root.join("Cargo.toml");
    let mut contents = fs::read_to_string(&manifest).unwrap();
    contents.push_str("\n[workspace]\nmembers=['leaf']\n");
    write(manifest, &contents);
    p.run(&["check", "--workspace"]);
    let mut child = p
        .command()
        .args(["watch", "--focus-only", "--debounce", "40"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let (send, recv) = mpsc::channel();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    struct Guard(std::process::Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Guard(child);
    let wait = |marker: &str| {
        let until = Instant::now() + Duration::from_secs(60);
        let mut seen = String::new();
        loop {
            let line = recv
                .recv_timeout(until.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!("expected {marker:?}: {e}\n{seen}"));
            if line.contains(marker) {
                break;
            }
            seen.push_str(&line);
            seen.push('\n');
        }
    };
    // Initial check records a whole build (`cargo check --workspace`).
    wait("finished in");
    assert!(p.count("build_stored") >= 1, "{}", p.stats());

    // Edit `leaf` -> runs focused `cargo check -p leaf` and records whole build.
    write(p.root.join("leaf/src/text file"), "edited-in-watch");
    wait("cargo check -p leaf");
    wait("finished in");

    // Edit again, then revert to `"edited-in-watch"` -> `jato watch` routes
    // through `jato cargo check -p leaf` and gets a whole-build hit!
    write(p.root.join("leaf/src/text file"), "edited-second");
    wait("cargo check -p leaf");
    wait("finished in");
    let hits_before = p.count("build_hit");
    write(p.root.join("leaf/src/text file"), "edited-in-watch");
    wait("cargo check -p leaf");
    wait("finished in");
    assert!(
        p.count("build_hit") > hits_before,
        "reverting an edit in jato watch should hit the whole-build cache: {}",
        p.stats()
    );

    unsafe {
        libc::kill(child.0.id() as i32, libc::SIGINT);
    }
    let _ = child.0.wait();
}

#[test]
fn remote_cache_shares_whole_builds_over_file_and_http_and_rejects_corruption() {
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    if !observes() {
        return;
    }

    // 1. `file://` shared remote + `jato remote` CLI + `JATO_REMOTE_READONLY=1`.
    let shared = tempfile::tempdir().unwrap();
    let shared_url = format!("file://{}", shared.path().display());
    let cargo_home = shared.path().join("cargo-home");
    fs::create_dir_all(&cargo_home).unwrap();

    let p1 = Project::whole();
    let set_out = success(p1.command().args(["remote", &shared_url]));
    assert_eq!(String::from_utf8_lossy(&set_out.stdout).trim(), shared_url);
    assert_eq!(
        success(
            p1.command()
                .env("CARGO_HOME", &cargo_home)
                .args(["run", "-q"])
        )
        .stdout,
        b"one:none\n"
    );
    assert_eq!(p1.count("build_stored"), 1, "{}", p1.stats());
    assert!(p1.count("remote_push") >= 1, "{}", p1.stats());

    // Brand-new checkout with a completely empty local cache pulls the whole
    // build from the `file://` remote with ZERO compilations!
    let p2 = Project::whole();
    let out2 = success(
        p2.command()
            .env("CARGO_HOME", &cargo_home)
            .env("JATO_REMOTE", &shared_url)
            .env("JATO_REMOTE_READONLY", "1")
            .args(["run", "-q"]),
    );
    assert_eq!(out2.stdout, b"one:none\n");
    assert_eq!(p2.count("build_hit"), 1, "{}", p2.stats());
    assert_eq!(p2.count("remote_hit"), 1, "{}", p2.stats());
    assert_eq!(p2.count("remote_push"), 0, "{}", p2.stats());
    assert_eq!(p2.count("miss"), 0, "{}", p2.stats());

    let remote_space: Value =
        serde_json::from_slice(&p2.run(&["stats", "--storage", "--json"]).stdout).unwrap();
    let writes = remote_space["recent_storage"]["admissions"]
        .as_array()
        .unwrap();
    assert!(
        writes
            .iter()
            .all(|row| row["producer"] == "remote fetch"
                && row["checkout"] == p2.root.to_str().unwrap()),
        "{writes:?}"
    );
    assert_eq!(
        writes
            .iter()
            .map(|r| r["bytes"].as_u64().unwrap())
            .sum::<u64>(),
        remote_space["stored_bytes"].as_u64().unwrap()
    );

    // `jato remote --unset` clears the stored URL.
    let unset_out = success(p1.command().args(["remote", "--unset"]));
    assert_eq!(String::from_utf8_lossy(&unset_out.stdout).trim(), "none");

    // 2. Live HTTP/1.1 remote CAS server (PUT / HEAD / GET with Bearer token)
    //    plus cryptographic rejection of corrupted remote objects!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let blobs: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let blobs_srv = blobs.clone();
    let stop_srv = stop.clone();
    let srv = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(std::sync::atomic::Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(2));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
            let mut len = 0usize;
            let mut auth_ok = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        len = v.trim().parse().unwrap_or(0);
                    } else if k.trim().eq_ignore_ascii_case("authorization")
                        && v.trim() == "Bearer secret-token"
                    {
                        auth_ok = true;
                    }
                }
            }
            if !auth_ok {
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                continue;
            }
            match method.as_str() {
                "PUT" => {
                    let mut body = vec![0u8; len];
                    if reader.read_exact(&mut body).is_ok() {
                        blobs_srv.lock().unwrap().insert(path, body);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
                "HEAD" => {
                    let exists = blobs_srv.lock().unwrap().contains_key(&path);
                    let status = if exists { "200 OK" } else { "404 Not Found" };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
                "GET" => {
                    if let Some(body) = blobs_srv.lock().unwrap().get(&path).cloned() {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(&body);
                    } else {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
                _ => {
                    let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            }
        }
    });

    let http_url = format!("http://127.0.0.1:{port}/cas");
    let h1 = Project::whole();
    assert_eq!(
        success(
            h1.command()
                .env("CARGO_HOME", &cargo_home)
                .env("JATO_REMOTE", &http_url)
                .env("JATO_REMOTE_TOKEN", "secret-token")
                .args(["run", "-q"]),
        )
        .stdout,
        b"one:none\n"
    );
    assert!(h1.count("remote_push") >= 1, "{}", h1.stats());

    // Empty local cache pulls the whole build over HTTP/1.1 with zero misses!
    let h2 = Project::whole();
    assert_eq!(
        success(
            h2.command()
                .env("CARGO_HOME", &cargo_home)
                .env("JATO_REMOTE", &http_url)
                .env("JATO_REMOTE_TOKEN", "secret-token")
                .args(["run", "-q"]),
        )
        .stdout,
        b"one:none\n"
    );
    assert_eq!(h2.count("build_hit"), 1, "{}", h2.stats());
    assert_eq!(h2.count("remote_hit"), 1, "{}", h2.stats());
    assert_eq!(h2.count("miss"), 0, "{}", h2.stats());

    // Corrupt a remote object blob and verify Jato rejects it cryptographically
    // and falls back cleanly to compiling locally!
    {
        let mut map = blobs.lock().unwrap();
        for (k, v) in map.iter_mut() {
            if k.contains("/v1/objects/") {
                *v = zstd::bulk::compress(b"corrupted-payload", 3).unwrap();
            }
        }
    }
    let h3 = Project::whole();
    assert_eq!(
        success(
            h3.command()
                .env("CARGO_HOME", &cargo_home)
                .env("JATO_REMOTE", &http_url)
                .env("JATO_REMOTE_TOKEN", "secret-token")
                .env("JATO_REMOTE_READONLY", "1")
                .args(["run", "-q"]),
        )
        .stdout,
        b"one:none\n"
    );
    assert_eq!(h3.count("build_hit"), 0, "{}", h3.stats());
    assert_eq!(h3.count("hit"), 0, "{}", h3.stats());
    assert_eq!(h3.count("miss"), 2, "{}", h3.stats());
    assert_eq!(h3.count("build_stored"), 1, "{}", h3.stats());

    stop.store(true, std::sync::atomic::Ordering::Release);
    let _ = srv.join();
}

#[test]
fn a_custom_cargo_runner_can_reject_warm_tests_and_programs() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    for name in ["one", "two"] {
        write(
            p.root.join(format!("tests/{name}.rs")),
            "#[test] fn passed() {}",
        );
    }
    let tests = ["test", "--test", "one", "--test", "two"];
    success(p.command().args(tests));
    success(p.command().args(tests));
    success(p.command().arg("run"));
    let hits = p.count("test_hit");
    let runner = r#"["sh", "-c", "echo rejected-by-runner >&2; exit 42"]"#;
    for (path, key, args) in [
        (".cargo/config", "[target.'cfg(unix)']\nrunner", &tests[..]),
        (
            ".cargo/config.toml",
            "[target.\"cfg(unix)\"]\nrunner",
            &tests[..],
        ),
        (
            ".cargo/config.toml",
            "target.'cfg(unix)'.runner",
            &["test", "--test", "one"][..],
        ),
        (
            ".cargo/config.toml",
            "target.'cfg(unix)'.runner",
            &["run"][..],
        ),
    ] {
        let config = p.root.join(path);
        write(&config, &format!("{key} = {runner}\n"));
        let out = p.command().args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.lines().any(|line| line == "rejected-by-runner"),
            "{path} {key} {args:?}: {stderr}"
        );
        fs::remove_file(config).unwrap();
    }
    assert_eq!(p.count("test_hit"), hits);
}

#[test]
fn parallel_test_binaries_share_cpus_unless_cargo_sets_threads() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let source = r#"#[test]
fn threads() {
    println!("threads={}", std::env::var("RUST_TEST_THREADS").unwrap_or_else(|_| "unset".into()));
}
"#;
    for name in ["one", "two"] {
        write(p.root.join(format!("tests/{name}.rs")), source);
    }
    let run = |workers: &str, expected: &str| {
        let output = success(p.command().env("JATO_PARALLEL_TESTS", workers).args([
            "test",
            "--test",
            "one",
            "--test",
            "two",
            "--",
            "--show-output",
        ]));
        let output = String::from_utf8_lossy(&output.stdout);
        let expected = format!("threads={expected}");
        assert_eq!(
            output.lines().filter(|line| *line == expected).count(),
            2,
            "{output}"
        );
    };
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let shared = ((cpus / 2).max(1)).to_string();
    run("2", &shared);
    let hits = p.count("test_hit");
    // Observe the warmed command only. Include closes so that two
    // consecutive opens cannot coalesce into a single inotify event.
    #[cfg(target_os = "linux")]
    let mut watch = {
        let watch = inotify::Inotify::init().unwrap();
        watch
            .watches()
            .add(
                p.temp.path().join("cache"),
                inotify::WatchMask::OPEN | inotify::WatchMask::CLOSE,
            )
            .unwrap();
        watch
    };
    run("2", &shared);
    #[cfg(target_os = "linux")]
    {
        let mut buf = [0; 16384];
        let opens = watch
            .read_events(&mut buf)
            .unwrap()
            .filter(|event| {
                event.name == Some(OsStr::new("index-v3.mdbx-lck"))
                    && event.mask.contains(inotify::EventMask::OPEN)
            })
            .count();
        assert_eq!(opens, 1, "the test pool must reuse the prebuild index");
    }
    assert_eq!(p.count("test_hit"), hits + 2);
    run("1", "unset");
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nRUST_TEST_THREADS='7'\n",
    );
    run("2", "7");
}

#[test]
fn test_concurrency_can_be_configured_per_project_and_per_run() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        r#"[workspace]
members = [".", "leaf"]

[workspace.metadata.jato]
parallel-tests = 2
test-threads = 3

[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
leaf = { path = "leaf" }
"#,
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"mod value;
pub use value::value;

#[test]
fn checks_inherited_threads() {
    if let Ok(expected) = std::env::var("EXPECT_THREADS") {
        let actual = std::env::var("RUST_TEST_THREADS").unwrap_or_else(|_| "unset".into());
        assert_eq!(actual, expected);
    }
}
"#,
    );
    // Four integration test binaries that track real simultaneous binary
    // execution via a shared lock file (which also keeps them uncacheable so
    // every concurrency setting exercises fresh execution).
    for i in 1..=4 {
        write(
            p.root.join(format!("tests/slot_{i}.rs")),
            &format!(
                r#"#[test]
fn slot_test_{i}() {{
    if let Ok(expected) = std::env::var("EXPECT_THREADS") {{
        let actual = std::env::var("RUST_TEST_THREADS").unwrap_or_else(|_| "unset".into());
        assert_eq!(actual, expected);
    }}
    let dir = std::path::PathBuf::from(std::env::var("CONCURRENCY_DIR").unwrap());
    let lock_path = dir.join("lock");
    let state_path = dir.join("state");
    let bump = |delta: isize| {{
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        f.lock().unwrap();
        let text = std::fs::read_to_string(&state_path).unwrap_or_else(|_| "0 0".into());
        let mut parts = text.split_whitespace();
        let active: isize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let peak: isize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let next = active + delta;
        let next_peak = peak.max(next);
        std::fs::write(&state_path, format!("{{next}} {{next_peak}}")).unwrap();
    }};
    bump(1);
    std::thread::sleep(std::time::Duration::from_millis(150));
    bump(-1);
}}
"#
            ),
        );
    }
    // A hermetic test binary to confirm test caching still works with metadata set.
    write(
        p.root.join("tests/hermetic.rs"),
        r#"#[test]
fn hermetic_ok() {
    assert_eq!(std::env::var("RUST_TEST_THREADS").as_deref(), Ok("3"));
}
"#,
    );

    let slot_args = [
        "test", "--test", "slot_1", "--test", "slot_2", "--test", "slot_3", "--test", "slot_4",
    ];
    let run_slots = |extra: &[(&str, &str)]| -> usize {
        let track = tempfile::tempdir_in(p.temp.path()).unwrap();
        let mut cmd = p.command();
        cmd.env("JATO_JOBS", "4")
            .env("CONCURRENCY_DIR", track.path())
            .args(slot_args);
        for (k, v) in extra {
            cmd.env(k, v);
        }
        success(&mut cmd);
        let text = fs::read_to_string(track.path().join("state")).unwrap();
        text.split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };

    // 1. [workspace.metadata.jato] caps binaries at 2 and sets RUST_TEST_THREADS=3.
    let peak = run_slots(&[("EXPECT_THREADS", "3")]);
    assert_eq!(peak, 2, "expected parallel-tests = 2 cap, got peak {peak}");

    // 2. JATO_PARALLEL_TESTS=1 forces serial execution; JATO_TEST_THREADS=2 overrides threads.
    let peak = run_slots(&[
        ("JATO_PARALLEL_TESTS", "1"),
        ("JATO_TEST_THREADS", "2"),
        ("EXPECT_THREADS", "2"),
    ]);
    assert_eq!(peak, 1, "expected serial execution, got peak {peak}");

    // 3. JATO_PARALLEL_TESTS=4 overrides project cap upward; JATO_TEST_THREADS=0 unsets threads.
    let peak = run_slots(&[
        ("JATO_PARALLEL_TESTS", "4"),
        ("JATO_TEST_THREADS", "0"),
        ("EXPECT_THREADS", "unset"),
    ]);
    assert!(
        (3..=4).contains(&peak),
        "expected JATO_PARALLEL_TESTS=4 to exceed project cap of 2, got peak {peak}"
    );

    // 4. Standard RUST_TEST_THREADS overrides Cargo.toml test-threads when JATO_TEST_THREADS is unset.
    let peak = run_slots(&[("RUST_TEST_THREADS", "5"), ("EXPECT_THREADS", "5")]);
    assert_eq!(peak, 2, "expected parallel-tests = 2 cap, got peak {peak}");

    // 5. Running from member directory `leaf/` inherits [workspace.metadata.jato].
    success(
        p.command_in(&p.root.join("leaf"))
            .env("EXPECT_THREADS", "3")
            .args(["test", "--lib"]),
    );

    // 6. Member [package.metadata.jato] overrides workspace settings when run in `leaf/`.
    write(
        p.root.join("leaf/Cargo.toml"),
        "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n\n[package.metadata.jato]\ntest-threads = 2\n",
    );
    success(
        p.command_in(&p.root.join("leaf"))
            .env("EXPECT_THREADS", "2")
            .args(["test", "--lib"]),
    );

    // 7. Hermetic tests still cache cleanly under project concurrency metadata.
    let m0 = p.count("test_miss");
    let h0 = p.count("test_hit");
    success(p.command().args(["test", "--test", "hermetic"]));
    assert_eq!(p.count("test_miss"), m0 + 1, "{}", p.stats());
    success(p.command().args(["test", "--test", "hermetic"]));
    assert_eq!(p.count("test_hit"), h0 + 1, "{}", p.stats());
    assert_eq!(p.count("test_miss"), m0 + 1, "{}", p.stats());
}

#[cfg(target_os = "linux")]
#[test]
fn rust_analyzer_shares_backends_across_worktrees_hibernates_and_shims() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Child, Stdio};

    // Skip gracefully on machines without rust-analyzer installed.
    let has_ra = Command::new(env!("CARGO_BIN_EXE_jato"))
        .args(["rust-analyzer", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_ra {
        return;
    }

    struct Lsp {
        child: Child,
        stdin: std::process::ChildStdin,
        stdout: BufReader<std::process::ChildStdout>,
        next_id: u64,
    }
    impl Lsp {
        fn spawn(bin: &Path, cwd: &Path, cache: &Path, path_env: &OsStr, idle_secs: &str) -> Self {
            let mut cmd = Command::new(bin);
            cmd.current_dir(cwd)
                .env("JATO_CACHE_DIR", cache)
                .env("PATH", path_env)
                .env("JATO_RA_CHECK_ON_SAVE", "0")
                .env("JATO_RA_IDLE_SECS", idle_secs)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = cmd.spawn().unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap());
            Self {
                child,
                stdin,
                stdout,
                next_id: 1,
            }
        }
        fn send(&mut self, msg: &Value) {
            let body = serde_json::to_vec(msg).unwrap();
            write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
            self.stdin.write_all(&body).unwrap();
            self.stdin.flush().unwrap();
        }
        fn recv(&mut self) -> Option<Value> {
            let mut len = None;
            let mut line = String::new();
            loop {
                line.clear();
                let n = self.stdout.read_line(&mut line).ok()?;
                if n == 0 {
                    return None;
                }
                let t = line.trim_end_matches(['\r', '\n']);
                if t.is_empty() {
                    break;
                }
                if let Some((k, v)) = t.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    len = v.trim().parse::<usize>().ok();
                }
            }
            let mut buf = vec![0u8; len?];
            self.stdout.read_exact(&mut buf).ok()?;
            serde_json::from_slice(&buf).ok()
        }
        fn request(&mut self, method: &str, params: Value) -> Value {
            let id = self.next_id;
            self.next_id += 1;
            self.send(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }));
            while let Some(m) = self.recv() {
                if m.get("id").and_then(Value::as_u64) == Some(id) {
                    return m;
                }
            }
            panic!("EOF waiting for {method}");
        }
        fn init(&mut self, root: &Path) {
            let uri = format!("file://{}", root.display());
            let name = root.file_name().unwrap().to_string_lossy().into_owned();
            let res = self.request(
                "initialize",
                serde_json::json!({
                    "processId": std::process::id(),
                    "rootUri": uri,
                    "workspaceFolders": [{ "uri": uri, "name": name }],
                    "capabilities": { "workspace": { "workspaceFolders": true, "configuration": true } }
                }),
            );
            assert!(
                res.pointer("/result/capabilities").is_some(),
                "bad initialize: {res}"
            );
            self.send(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }));
        }
        fn did_open(&mut self, file: &Path, text: &str) {
            self.send(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": format!("file://{}", file.display()),
                        "languageId": "rust",
                        "version": 1,
                        "text": text
                    }
                }
            }));
        }
        fn close(mut self) {
            let _ = self.request("shutdown", Value::Null);
            self.send(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "exit",
                "params": null
            }));
            drop(self.stdin);
            let _ = self.child.wait();
        }
    }

    let tmp = scratch();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let cache = base.join("cache");
    let shim_dir = base.join("bin");
    fs::create_dir_all(&shim_dir).unwrap();
    let jato = Path::new(env!("CARGO_BIN_EXE_jato"));
    let path_env = {
        let mut entries = vec![shim_dir.clone()];
        if let Some(p) = std::env::var_os("PATH") {
            entries.extend(std::env::split_paths(&p));
        }
        std::env::join_paths(entries).unwrap()
    };

    // Build a real 2-worktree git repo so worktree grouping is exercised end-to-end.
    let wt1 = base.join("repo");
    let wt2 = base.join("wt2");
    write(
        wt1.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(wt1.join("src/helper.rs"), "pub fn answer() -> u32 { 42 }\n");
    write(
        wt1.join("src/lib.rs"),
        "mod helper;\npub fn run() -> u32 { helper::answer() }\n",
    );
    success(Command::new("git").args(["init", "-q"]).current_dir(&wt1));
    success(
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&wt1),
    );
    success(
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&wt1),
    );
    success(Command::new("git").args(["add", "."]).current_dir(&wt1));
    success(
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&wt1),
    );
    success(
        Command::new("git")
            .args([
                "worktree",
                "add",
                "-q",
                "--detach",
                wt2.to_str().unwrap(),
                "HEAD",
            ])
            .current_dir(&wt1),
    );

    // 1. Install transparent shim and verify non-LSP passthrough (`--version`, `parse`).
    success(
        Command::new(jato)
            .env("JATO_CACHE_DIR", &cache)
            .env("PATH", &path_env)
            .args([
                "rust-analyzer",
                "shim",
                "install",
                "--dir",
                shim_dir.to_str().unwrap(),
            ]),
    );
    let shim_bin = shim_dir.join("rust-analyzer");
    let ver = success(
        Command::new(&shim_bin)
            .env("JATO_CACHE_DIR", &cache)
            .env("PATH", &path_env)
            .arg("--version"),
    );
    assert!(
        String::from_utf8_lossy(&ver.stdout).contains("rust-analyzer"),
        "{}",
        String::from_utf8_lossy(&ver.stdout)
    );

    let ra_status = |cache: &Path| -> Value {
        let out = success(Command::new(jato).env("JATO_CACHE_DIR", cache).args([
            "rust-analyzer",
            "status",
            "--json",
        ]));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 2. Connect 3 clients (2 in wt1, 1 in wt2) lazily -> 0 backends, 0 B RSS.
    let mut c1 = Lsp::spawn(&shim_bin, &wt1, &cache, &path_env, "3");
    let mut c2 = Lsp::spawn(&shim_bin, &wt1, &cache, &path_env, "3");
    let mut c3 = Lsp::spawn(&shim_bin, &wt2, &cache, &path_env, "3");
    c1.init(&wt1);
    c2.init(&wt1);
    c3.init(&wt2);
    let st_lazy = ra_status(&cache);
    assert_eq!(st_lazy["clients_connected"].as_u64(), Some(3), "{st_lazy}");
    assert_eq!(st_lazy["clients_dormant"].as_u64(), Some(3), "{st_lazy}");
    assert_eq!(
        st_lazy["backends"].as_array().unwrap().len(),
        0,
        "{st_lazy}"
    );
    assert_eq!(st_lazy["total_rss_bytes"].as_u64(), Some(0), "{st_lazy}");

    // 3. Open files and query hover + definition across all 3 clients -> 1 shared backend!
    let f1 = wt1.join("src/lib.rs");
    let f2 = wt2.join("src/lib.rs");
    let text_wt1 = "mod helper;\npub fn run() -> u32 { helper::answer() }\npub fn only_in_wt1() -> u32 { 7 }\nfn use_wt1() -> u32 { only_in_wt1() }\n";
    let text_wt2 = fs::read_to_string(&f2).unwrap();
    c1.did_open(&f1, text_wt1);
    c2.did_open(&f1, text_wt1);
    c3.did_open(&f2, &text_wt2);

    for (client, file, root) in [
        (&mut c1, &f1, &wt1),
        (&mut c2, &f1, &wt1),
        (&mut c3, &f2, &wt2),
    ] {
        let def = client.request(
            "textDocument/definition",
            serde_json::json!({
                "textDocument": { "uri": format!("file://{}", file.display()) },
                "position": { "line": 1, "character": 32 }
            }),
        );
        let s = def.to_string();
        assert!(
            s.contains(&format!("file://{}/src/helper.rs", root.display())),
            "definition should resolve inside own worktree {}: {s}",
            root.display()
        );
    }
    let st_shared = ra_status(&cache);
    assert_eq!(
        st_shared["backends"].as_array().unwrap().len(),
        1,
        "all 3 clients across 2 worktrees must share 1 backend: {st_shared}"
    );
    assert_eq!(
        st_shared["backends"][0]["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "{st_shared}"
    );
    assert!(
        st_shared["backends_reused"].as_u64().unwrap_or(0) >= 2,
        "{st_shared}"
    );

    // Closing c1 keeps c2's shared document & backend intact; closing c3 leaves c2 working.
    c1.close();
    c3.close();
    let hov_before = c2.request(
        "textDocument/hover",
        serde_json::json!({
            "textDocument": { "uri": format!("file://{}", f1.display()) },
            "position": { "line": 3, "character": 25 }
        }),
    );
    assert!(
        hov_before.to_string().contains("only_in_wt1"),
        "c2 hover after c1 closed: {hov_before}"
    );

    // 4. Wait for idle hibernation (idle=3s) -> 0 backends, 0 B RSS, then seamlessly auto-wake!
    std::thread::sleep(std::time::Duration::from_secs(5));
    let st_hib = ra_status(&cache);
    assert_eq!(st_hib["backends"].as_array().unwrap().len(), 0, "{st_hib}");
    assert_eq!(st_hib["total_rss_bytes"].as_u64(), Some(0), "{st_hib}");
    assert!(
        st_hib["backends_hibernated"].as_u64().unwrap_or(0) >= 1,
        "{st_hib}"
    );

    let hov_wake = c2.request(
        "textDocument/hover",
        serde_json::json!({
            "textDocument": { "uri": format!("file://{}", f1.display()) },
            "position": { "line": 3, "character": 25 }
        }),
    );
    assert!(
        hov_wake.to_string().contains("only_in_wt1"),
        "seamless wake must replay unsaved buffer: {hov_wake}"
    );
    c2.close();

    // 5. Stop daemon synchronously and uninstall shim cleanly.
    success(
        Command::new(jato)
            .env("JATO_CACHE_DIR", &cache)
            .args(["rust-analyzer", "stop"]),
    );
    success(
        Command::new(jato)
            .env("JATO_CACHE_DIR", &cache)
            .env("PATH", &path_env)
            .args([
                "rust-analyzer",
                "shim",
                "uninstall",
                "--dir",
                shim_dir.to_str().unwrap(),
            ]),
    );
    assert!(!shim_bin.exists());
}

// Fast deterministic chaos mock LSP server written in Python 3.
// Supports:
//  - Recording every received backend message into `LOG_FILE` (JSONL)
//  - Out-of-order delayed responses (`slow_ms` param)
//  - Transient `-32801` ContentModified errors (`fail_32801` times per key)
//  - Notification flooding (`flood` param -> emits N publishDiagnostics)
//  - Returning the backend's current open document text (`method == "chaos/docText"`)
//  - Returning backend PID + call counters (`method == "chaos/stats"`)
const CHAOS_SCRIPT: &str = r#"#!/usr/bin/env python3
import json, os, sys, threading, time

log_path = os.environ["CHAOS_LOG"]
startup = os.environ.get("CHAOS_STARTUP")
log_lock = threading.Lock()
out_lock = threading.Lock()
state_lock = threading.Lock()

docs = {}
folders = set()
counts = {"hover": 0, "documentSymbol": 0, "didChangeWorkspaceFolders": 0, "cancel": 0, "init": 0}
fail_counts = {}
next_delay = 0

def log(ev):
    with log_lock:
        with open(log_path, "a") as f:
            f.write(json.dumps(ev) + "\n")

def send(msg):
    body = json.dumps(msg).encode("utf-8")
    frame = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii") + body
    with out_lock:
        try:
            sys.stdout.buffer.write(frame)
            sys.stdout.buffer.flush()
        except BrokenPipeError:
            pass

def read_msg():
    cl = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", "replace").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            cl = int(s.split(":", 1)[1].strip())
    if cl is None:
        return None
    body = sys.stdin.buffer.read(cl)
    if len(body) < cl:
        return None
    return json.loads(body.decode("utf-8"))

def handle_request(msg):
    rid = msg["id"]
    method = msg.get("method", "")
    params = msg.get("params") or {}
    if method == "initialize":
        with state_lock:
            counts["init"] += 1
            for wf in params.get("workspaceFolders") or []:
                folders.add(wf["uri"])
        log({"pid": os.getpid(), "ev": "initialize", "folders": sorted(folders)})
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "capabilities": {
                    "hoverProvider": True,
                    "definitionProvider": True,
                    "documentSymbolProvider": True,
                    "textDocumentSync": 2
                },
                "serverInfo": {"name": "chaos-ra", "version": "1.0"}
            }
        })
        return
    if method == "textDocument/references":
        with state_lock:
            counts["refs"] = n = counts.get("refs", 0) + 1
        log({"ev": "refs", "n": n})
        if startup == "reload" and n == 1:
            send({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": {"quiescent": False}})
            send({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": {"quiescent": True}})
        send({"jsonrpc": "2.0", "id": rid, "result": []})
        return
    if method == "shutdown":
        send({"jsonrpc": "2.0", "id": rid, "result": None})
        return

    delay_ms = int(params.get("delay_ms", 0))
    if delay_ms > 0:
        time.sleep(delay_ms / 1000.0)

    if method == "textDocument/hover":
        key = params.get("retry_key")
        need_fails = int(params.get("fail_32801", 0))
        if key and need_fails > 0:
            with state_lock:
                seen = fail_counts.get(key, 0)
                if seen < need_fails:
                    fail_counts[key] = seen + 1
                    log({"pid": os.getpid(), "ev": "retry_32801", "key": key, "n": seen + 1})
                    send({
                        "jsonrpc": "2.0",
                        "id": rid,
                        "error": {"code": -32801, "message": "content modified"}
                    })
                    return
        with state_lock:
            counts["hover"] += 1
            n = counts["hover"]
            uri = (params.get("textDocument") or {}).get("uri", "")
            doc_text = docs.get(uri)
        log({"pid": os.getpid(), "ev": "hover", "n": n, "tag": params.get("tag")})
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {"contents": f"hover:{params.get('tag','ok')}:call={n}:doc={doc_text}"}
        })
        return

    if method == "textDocument/documentSymbol":
        uri = (params.get("textDocument") or {}).get("uri", "")
        with state_lock:
            counts["documentSymbol"] += 1
            n = counts["documentSymbol"]
            text = docs.get(uri)
        if text is None and uri.startswith("file://"):
            try:
                with open(uri[len("file://"):], "r") as f:
                    text = f.read()
            except OSError:
                text = ""
        log({"pid": os.getpid(), "ev": "documentSymbol", "n": n, "uri": uri})
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "result": [{"name": (text or "").strip(), "call": n}]
        })
        return

    if method == "chaos/flood":
        n = int(params.get("count", 1500))
        uri = params["uri"]
        for i in range(n):
            send({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {"uri": uri, "diagnostics": [{"message": f"d-{i}"}]}
            })
        send({"jsonrpc": "2.0", "id": rid, "result": {"flooded": n}})
        return

    if method == "chaos/stats":
        with state_lock:
            snap = {
                "pid": os.getpid(),
                "counts": dict(counts),
                "folders": sorted(folders),
                "docs": dict(docs)
            }
        send({"jsonrpc": "2.0", "id": rid, "result": snap})
        return

    send({"jsonrpc": "2.0", "id": rid, "result": {"echo": method, "params": params}})

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    params = msg.get("params") or {}
    if "id" in msg and method:
        threading.Thread(target=handle_request, args=(msg,), daemon=True).start()
        continue
    if method == "initialized":
        if startup != "idle":
            send({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": {"quiescent": False}})
        if startup != "busy":
            status = {"quiescent": True}
            if startup == "failed":
                status.update(health="error", message="workspace loading failed")
            send({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": status})
    elif method == "workspace/didChangeWorkspaceFolders":
        ev = params.get("event") or {}
        with state_lock:
            counts["didChangeWorkspaceFolders"] += 1
            for a in ev.get("added") or []:
                folders.add(a["uri"])
            for r in ev.get("removed") or []:
                folders.discard(r["uri"])
        log({"pid": os.getpid(), "ev": "folders", "added": ev.get("added"), "removed": ev.get("removed")})
        send({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": {"quiescent": False}})
        send({"jsonrpc": "2.0", "method": "experimental/serverStatus", "params": {"quiescent": True}})
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        with state_lock:
            docs[td["uri"]] = td["text"]
        log({"pid": os.getpid(), "ev": "didOpen", "uri": td["uri"], "text": td["text"]})
    elif method == "textDocument/didChange":
        td = params["textDocument"]
        uri = td["uri"]
        with state_lock:
            cur = docs.get(uri, "")
            for ch in params.get("contentChanges") or []:
                if "range" not in ch:
                    cur = ch["text"]
                else:
                    # Simple line 0 col 0 prepend/insert used in test
                    r = ch["range"]
                    lines = cur.splitlines(True)
                    sl, sc = r["start"]["line"], r["start"]["character"]
                    el, ec = r["end"]["line"], r["end"]["character"]
                    def off(l, c):
                        return sum(len(x) for x in lines[:l]) + c
                    s, e = off(sl, sc), off(el, ec)
                    cur = cur[:s] + ch["text"] + cur[e:]
            docs[uri] = cur
        log({"pid": os.getpid(), "ev": "didChange", "uri": uri, "text": docs[uri]})
    elif method == "textDocument/didClose":
        uri = params["textDocument"]["uri"]
        with state_lock:
            docs.pop(uri, None)
        log({"pid": os.getpid(), "ev": "didClose", "uri": uri})
    elif method == "$/cancelRequest":
        with state_lock:
            counts["cancel"] += 1
        log({"pid": os.getpid(), "ev": "cancel", "id": params.get("id")})
    elif method == "exit":
        break
"#;

#[test]
fn rust_analyzer_state_remembers_each_shim_across_working_directories() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let p = Project::new();
    let t = p.temp.path();
    let exe = t.join("rust-analyzer");
    write(&exe, CHAOS_SCRIPT);
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    let first = p.root.join("one");
    let second = p.root.join("two");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    symlink(&exe, first.join("rust-analyzer")).unwrap();
    // Keep the second destination empty even though it has a rustup sibling.
    write(second.join("rustup"), "");
    for name in ["one", "two"] {
        success(p.command().env("JATO_RUST_ANALYZER", &exe).args([
            "rust-analyzer",
            "shim",
            "install",
            "--dir",
            name,
        ]));
        assert!(p.root.join(name).join("rust-analyzer").is_symlink());
    }
    success(
        p.command_in(t)
            .args(["rust-analyzer", "shim", "uninstall", "--dir"])
            .arg(&first),
    );
    assert_eq!(fs::read_link(first.join("rust-analyzer")).unwrap(), exe);
    success(p.command_in(t).args(["rust-analyzer", "shim", "uninstall"]));
    assert!(!second.join("rust-analyzer").is_symlink());
    assert!(!t.join("cache/rust-analyzer/shim.json").exists());
}

#[test]
fn rust_analyzer_state_protects_the_backend_log_and_shim_backup() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let p = Project::new();
    let t = p.temp.path();
    let backend = t.join("rust-analyzer");
    write(&backend, CHAOS_SCRIPT);
    fs::set_permissions(&backend, fs::Permissions::from_mode(0o755)).unwrap();
    let state = t.join("cache/rust-analyzer");
    fs::create_dir_all(&state).unwrap();
    let saved = t.join("saved");
    write(&saved, "keep");
    let log = state.join("backend-1.log");
    symlink(&saved, &log).unwrap();
    let query = p
        .command()
        .env("JATO_RUST_ANALYZER", &backend)
        .env("CHAOS_LOG", t.join("requests"))
        .env("CHAOS_STARTUP", "idle")
        .env("JATO_RA_SYSTEMD_SCOPE", "0")
        .env("JATO_RA_SEED", "0")
        .args(["refs", "--json", "--timeout", "15", "src/main.rs:1:4"])
        .output()
        .unwrap();
    success(p.command().args(["rust-analyzer", "stop"]));
    assert!(query.status.success(), "{query:?}");
    assert_eq!(fs::read(&saved).unwrap(), b"keep");
    let bin = t.join("bin");
    fs::create_dir_all(&bin).unwrap();
    symlink(&backend, bin.join("rust-analyzer")).unwrap();
    fs::hard_link(&saved, state.join("shim.json")).unwrap();
    for verb in ["install", "uninstall"] {
        success(
            p.command()
                .env("JATO_RUST_ANALYZER", &backend)
                .args(["rust-analyzer", "shim", verb, "--dir"])
                .arg(&bin),
        );
        assert_eq!(fs::read(&saved).unwrap(), b"keep");
    }
    assert_eq!(fs::read_link(bin.join("rust-analyzer")).unwrap(), backend);
}

#[test]
fn rust_analyzer_cli_waits_for_analysis_and_retries_reloads() {
    use std::os::unix::fs::PermissionsExt;

    for (status, queries) in [("idle", 1), ("reload", 2), ("failed", 0), ("busy", 0)] {
        let p = Project::new();
        let backend = p.temp.path().join("rust-analyzer");
        let log = p.temp.path().join("requests");
        write(&backend, CHAOS_SCRIPT);
        fs::set_permissions(&backend, fs::Permissions::from_mode(0o755)).unwrap();
        let mut cmd = p.command();
        let result = cmd
            .env("JATO_RUST_ANALYZER", &backend)
            .env("CHAOS_LOG", &log)
            .env("CHAOS_STARTUP", status)
            .env("JATO_RA_SYSTEMD_SCOPE", "0")
            .env("JATO_RA_SEED", "0")
            .args([
                "refs",
                "--json",
                "--timeout",
                if status == "busy" { "3" } else { "15" },
                "src/main.rs:1:4",
            ])
            .output()
            .unwrap();
        success(p.command().args(["rust-analyzer", "stop"]));
        let err = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.success(), queries > 0, "{status} {result:?}");
        match status {
            "busy" => assert!(
                err.contains("while waiting for workspace analysis"),
                "{err}"
            ),
            "failed" => assert!(err.contains("workspace loading failed"), "{err}"),
            _ => assert!(
                serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()
                    == serde_json::json!([]),
                "{result:?}"
            ),
        }
        let requests = fs::read_to_string(log).unwrap();
        assert_eq!(
            requests.matches(r#""ev": "refs""#).count(),
            queries,
            "{status} {requests}"
        );
    }
}

#[test]
fn rust_analyzer_adversarial_chaos_coalescing_cache_and_recovery() {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, ChildStdin, ChildStdout, Stdio};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    struct Client {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }
    impl Client {
        fn spawn(
            jato: &Path,
            cwd: &Path,
            cache: &Path,
            chaos_bin: &Path,
            log_file: &Path,
            idle_secs: &str,
        ) -> Self {
            let mut child = Command::new(jato)
                .arg("rust-analyzer")
                .current_dir(cwd)
                .env("JATO_CACHE_DIR", cache)
                .env("JATO_RUST_ANALYZER", chaos_bin)
                .env("CHAOS_LOG", log_file)
                .env("JATO_RA_IDLE_SECS", idle_secs)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap());
            Self {
                child,
                stdin,
                stdout,
            }
        }
        fn send_raw(&mut self, bytes: &[u8]) {
            self.stdin.write_all(bytes).unwrap();
            self.stdin.flush().unwrap();
        }
        fn send(&mut self, msg: &Value) {
            let body = serde_json::to_vec(msg).unwrap();
            write!(self.stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
            self.stdin.write_all(&body).unwrap();
            self.stdin.flush().unwrap();
        }
        fn recv(&mut self) -> Option<Value> {
            let mut len = None;
            let mut line = String::new();
            loop {
                line.clear();
                let n = self.stdout.read_line(&mut line).ok()?;
                if n == 0 {
                    return None;
                }
                let t = line.trim_end_matches(['\r', '\n']);
                if t.is_empty() {
                    break;
                }
                if let Some((k, v)) = t.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    len = v.trim().parse::<usize>().ok();
                }
            }
            let mut buf = vec![0u8; len?];
            self.stdout.read_exact(&mut buf).ok()?;
            serde_json::from_slice(&buf).ok()
        }
        fn wait_id(&mut self, id: &Value) -> Value {
            while let Some(m) = self.recv() {
                if m.get("id") == Some(id) {
                    return m;
                }
            }
            panic!("EOF waiting for id {id}");
        }
        fn req(&mut self, id: Value, method: &str, params: Value) -> Value {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params
            }));
            self.wait_id(&id)
        }
        fn init(&mut self, root: &Path) {
            let uri = format!("file://{}", root.display());
            let name = root.file_name().unwrap().to_string_lossy().into_owned();
            let r = self.req(
                json!(1),
                "initialize",
                json!({
                    "processId": std::process::id(),
                    "rootUri": uri,
                    "workspaceFolders": [{ "uri": uri, "name": name }],
                    "capabilities": {}
                }),
            );
            assert!(r.pointer("/result/capabilities").is_some(), "bad init: {r}");
            self.send(&json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }));
        }
        fn close(mut self) {
            let _ = self.req(json!(9999), "shutdown", Value::Null);
            self.send(&json!({ "jsonrpc": "2.0", "method": "exit", "params": null }));
            drop(self.stdin);
            drop(self.stdout);
            let _ = self.child.wait();
        }
    }

    let tmp = scratch();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let cache = base.join("cache");
    let cache_hib = base.join("cache-hib");
    let log_file = base.join("chaos.jsonl");
    let chaos_bin = base.join("chaos-ra.py");
    write(&chaos_bin, CHAOS_SCRIPT);
    fs::set_permissions(&chaos_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let jato = Path::new(env!("CARGO_BIN_EXE_jato"));

    struct StopGuard(PathBuf, Vec<PathBuf>);
    impl Drop for StopGuard {
        fn drop(&mut self) {
            for c in &self.1 {
                let _ = Command::new(&self.0)
                    .env("JATO_CACHE_DIR", c)
                    .args(["rust-analyzer", "stop"])
                    .output();
            }
        }
    }
    let _guard = StopGuard(jato.to_path_buf(), vec![cache.clone(), cache_hib.clone()]);

    // Create a 3-worktree git repo.
    let wt1 = base.join("wt1");
    let wt2 = base.join("wt2");
    let wt3 = base.join("wt3");
    write(
        wt1.join("Cargo.toml"),
        "[package]\nname='chaos'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(wt1.join("src/lib.rs"), "pub fn v1() {}\n");
    success(Command::new("git").args(["init", "-q"]).current_dir(&wt1));
    success(
        Command::new("git")
            .args(["config", "user.email", "t@e.com"])
            .current_dir(&wt1),
    );
    success(
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&wt1),
    );
    success(Command::new("git").args(["add", "."]).current_dir(&wt1));
    success(
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&wt1),
    );
    for wt in [&wt2, &wt3] {
        success(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    wt.to_str().unwrap(),
                    "HEAD",
                ])
                .current_dir(&wt1),
        );
    }

    let ra_status = |cache: &Path| -> Value {
        let out = success(Command::new(jato).env("JATO_CACHE_DIR", cache).args([
            "rust-analyzer",
            "status",
            "--json",
        ]));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. THUNDERING HERD COLD START: 8 clients start simultaneously -> 1 daemon, 1 cap probe, 8/8 init ok.
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let b = barrier.clone();
        let j = jato.to_path_buf();
        let w = [wt1.clone(), wt2.clone(), wt3.clone()][i % 3].clone();
        let c = cache.clone();
        let cb = chaos_bin.clone();
        let lf = log_file.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            let mut cl = Client::spawn(&j, &w, &c, &cb, &lf, "0");
            cl.init(&w);
            cl.close();
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    let log_after_herd = fs::read_to_string(&log_file).unwrap_or_default();
    let probe_inits = log_after_herd
        .lines()
        .filter(|l| l.contains("\"ev\": \"initialize\""))
        .count();
    assert_eq!(
        probe_inits, 1,
        "thundering herd must coalesce into 1 capability probe, got {probe_inits}:\n{log_after_herd}"
    );

    // 2. PROTOCOL EDGE CASES: request before initialize (-32002) and duplicate initialize (-32600).
    let mut c1 = Client::spawn(jato, &wt1, &cache, &chaos_bin, &log_file, "0");
    let pre_init = c1.req(json!(0), "textDocument/hover", json!({}));
    assert_eq!(
        pre_init.pointer("/error/code").and_then(Value::as_i64),
        Some(-32002),
        "{pre_init}"
    );
    c1.init(&wt1);
    let dup_init = c1.req(json!(2), "initialize", json!({}));
    assert_eq!(
        dup_init.pointer("/error/code").and_then(Value::as_i64),
        Some(-32600),
        "{dup_init}"
    );

    // 3. COLLIDING CLIENT IDs (`0`, `"str-id"`) + OUT-OF-ORDER RESPONSES across 2 clients.
    let mut c2 = Client::spawn(jato, &wt2, &cache, &chaos_bin, &log_file, "0");
    c2.init(&wt2);
    c1.send(&json!({
        "jsonrpc": "2.0", "id": 0, "method": "textDocument/hover",
        "params": { "tag": "c1-slow", "delay_ms": 180 }
    }));
    c1.send(&json!({
        "jsonrpc": "2.0", "id": "str-id", "method": "textDocument/hover",
        "params": { "tag": "c1-fast", "delay_ms": 10 }
    }));
    c2.send(&json!({
        "jsonrpc": "2.0", "id": 0, "method": "textDocument/hover",
        "params": { "tag": "c2-zero", "delay_ms": 20 }
    }));
    c2.send(&json!({
        "jsonrpc": "2.0", "id": "str-id", "method": "textDocument/hover",
        "params": { "tag": "c2-str", "delay_ms": 30 }
    }));
    let r1a = c1.recv().unwrap();
    let r1b = c1.recv().unwrap();
    let mut c1_map = std::collections::HashMap::new();
    c1_map.insert(
        r1a["id"].to_string(),
        r1a["result"]["contents"].as_str().unwrap().to_owned(),
    );
    c1_map.insert(
        r1b["id"].to_string(),
        r1b["result"]["contents"].as_str().unwrap().to_owned(),
    );
    assert!(c1_map["0"].contains("c1-slow"), "{c1_map:?}");
    assert!(c1_map["\"str-id\""].contains("c1-fast"), "{c1_map:?}");

    let r2a = c2.recv().unwrap();
    let r2b = c2.recv().unwrap();
    let mut c2_map = std::collections::HashMap::new();
    c2_map.insert(
        r2a["id"].to_string(),
        r2a["result"]["contents"].as_str().unwrap().to_owned(),
    );
    c2_map.insert(
        r2b["id"].to_string(),
        r2b["result"]["contents"].as_str().unwrap().to_owned(),
    );
    assert!(c2_map["0"].contains("c2-zero"), "{c2_map:?}");
    assert!(c2_map["\"str-id\""].contains("c2-str"), "{c2_map:?}");

    // 4. SINGLEFLIGHT COALESCING: 6 identical slow hovers sent together -> backend executes ONCE!
    let stats_before = c1.req(json!(10), "chaos/stats", json!({}));
    let hovers_before = stats_before["result"]["counts"]["hover"].as_u64().unwrap();
    let mut sf_clients: Vec<Client> = (0..6)
        .map(|_| {
            let mut cl = Client::spawn(jato, &wt1, &cache, &chaos_bin, &log_file, "0");
            cl.init(&wt1);
            cl
        })
        .collect();
    let shared_uri = format!("file://{}/src/lib.rs", wt1.display());
    for (idx, cl) in sf_clients.iter_mut().enumerate() {
        cl.send(&json!({
            "jsonrpc": "2.0",
            "id": 50 + idx,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": shared_uri },
                "position": { "line": 0, "character": 0 },
                "tag": "coalesce-me",
                "delay_ms": 220
            }
        }));
    }
    for (idx, cl) in sf_clients.iter_mut().enumerate() {
        let r = cl.wait_id(&json!(50 + idx));
        assert!(
            r["result"]["contents"]
                .as_str()
                .unwrap()
                .contains("coalesce-me"),
            "{r}"
        );
    }
    let stats_after = c1.req(json!(11), "chaos/stats", json!({}));
    let hovers_after = stats_after["result"]["counts"]["hover"].as_u64().unwrap();
    assert_eq!(
        hovers_after - hovers_before,
        1,
        "6 concurrent identical hovers must coalesce to 1 backend call (got {})",
        hovers_after - hovers_before
    );
    let st_sf = ra_status(&cache);
    assert!(
        st_sf["requests_coalesced"].as_u64().unwrap_or(0) >= 5,
        "{st_sf}"
    );

    // 5. SOUND SINGLE-FILE SYNTAX CACHE + EXTERNAL DISK INVALIDATION + OPEN/EDIT INVALIDATION.
    let sym1 = c1.req(
        json!(20),
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": shared_uri } }),
    );
    assert_eq!(sym1["result"][0]["name"], "pub fn v1() {}", "{sym1}");
    let call1 = sym1["result"][0]["call"].as_u64().unwrap();
    let sym2 = sf_clients[0].req(
        json!(21),
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": shared_uri } }),
    );
    assert_eq!(
        sym2["result"][0]["call"].as_u64(),
        Some(call1),
        "2nd call must hit syntax cache: {sym2}"
    );
    let st_cache = ra_status(&cache);
    assert!(
        st_cache["cache_hits"].as_u64().unwrap_or(0) >= 1,
        "{st_cache}"
    );

    // External on-disk modification (no LSP notification!) MUST invalidate cache immediately.
    write(wt1.join("src/lib.rs"), "pub fn v2_external_edit() {}\n");
    let sym3 = c1.req(
        json!(22),
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": shared_uri } }),
    );
    assert_eq!(
        sym3["result"][0]["name"], "pub fn v2_external_edit() {}",
        "{sym3}"
    );
    assert_eq!(
        sym3["result"][0]["call"].as_u64(),
        Some(call1 + 1),
        "{sym3}"
    );

    // Open buffer shadows disk -> cache miss, repeat -> cache hit, didChange -> cache miss.
    c1.send(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": shared_uri, "languageId": "rust", "version": 1, "text": "pub fn open_a() {}\n" } }
    }));
    let sym4 = c1.req(
        json!(23),
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": shared_uri } }),
    );
    assert_eq!(sym4["result"][0]["name"], "pub fn open_a() {}", "{sym4}");
    let sym5 = sf_clients[0].req(
        json!(24),
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": shared_uri } }),
    );
    assert_eq!(
        sym5["result"][0]["call"], sym4["result"][0]["call"],
        "open-doc repeat should hit cache"
    );

    // 6. MULTI-CLIENT DIVERGENT BUFFER CLOSE RESTORATION.
    sf_clients[0].send(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": shared_uri, "languageId": "rust", "version": 1, "text": "pub fn diverged_b() {}\n" } }
    }));
    let st_div = sf_clients[0].req(json!(25), "chaos/stats", json!({}));
    assert_eq!(
        st_div["result"]["docs"][&shared_uri],
        "pub fn diverged_b() {}\n"
    );
    // When sf_clients[0] closes, backend MUST restore c1's `"pub fn open_a() {}\n"`!
    sf_clients[0].send(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didClose",
        "params": { "textDocument": { "uri": shared_uri } }
    }));
    let st_restored = sf_clients[0].req(json!(26), "chaos/stats", json!({}));
    assert_eq!(
        st_restored["result"]["docs"][&shared_uri], "pub fn open_a() {}\n",
        "closing second holder must restore remaining holder's buffer"
    );

    // 7. `-32801` AUTOMATIC RETRY + PARTIAL & FULL `$/cancelRequest` (in-flight and mid-retry).
    let retry_ok = c1.req(
        json!(30),
        "textDocument/hover",
        json!({ "tag": "retry-pass", "retry_key": "k1", "fail_32801": 2 }),
    );
    assert!(
        retry_ok["result"]["contents"]
            .as_str()
            .unwrap()
            .contains("retry-pass"),
        "{retry_ok}"
    );

    // Cancel while sleeping inside `-32801` retry backoff -> must NOT retry again!
    c1.send(&json!({
        "jsonrpc": "2.0", "id": 301, "method": "textDocument/hover",
        "params": { "tag": "cancel-mid-retry", "retry_key": "k-cancel", "fail_32801": 5 }
    }));
    std::thread::sleep(Duration::from_millis(80));
    c1.send(&json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 301 } }));
    std::thread::sleep(Duration::from_millis(450));
    let log_retry = fs::read_to_string(&log_file).unwrap_or_default();
    let k_cancel_hits = log_retry
        .lines()
        .filter(|l| l.contains("\"key\": \"k-cancel\""))
        .count();
    assert_eq!(
        k_cancel_hits, 1,
        "cancelled -32801 retry must not re-fire (got {k_cancel_hits})"
    );

    // Partial cancel on a 2-waiter coalesced request: cancelling waiter 1 must NOT cancel waiter 2!
    c1.send(&json!({
        "jsonrpc": "2.0", "id": 31, "method": "textDocument/hover",
        "params": { "tag": "partial-cancel", "delay_ms": 250 }
    }));
    sf_clients[0].send(&json!({
        "jsonrpc": "2.0", "id": 32, "method": "textDocument/hover",
        "params": { "tag": "partial-cancel", "delay_ms": 250 }
    }));
    std::thread::sleep(Duration::from_millis(40));
    c1.send(&json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 31 } }));
    let w2_res = sf_clients[0].wait_id(&json!(32));
    assert!(
        w2_res["result"]["contents"]
            .as_str()
            .unwrap()
            .contains("partial-cancel"),
        "{w2_res}"
    );

    // Full cancel on a solo in-flight request MUST forward `$/cancelRequest` to backend.
    let cancel_before = c1.req(json!(33), "chaos/stats", json!({}))["result"]["counts"]["cancel"]
        .as_u64()
        .unwrap();
    c1.send(&json!({
        "jsonrpc": "2.0", "id": 34, "method": "textDocument/hover",
        "params": { "tag": "solo-cancel", "delay_ms": 300 }
    }));
    std::thread::sleep(Duration::from_millis(40));
    c1.send(&json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": 34 } }));
    std::thread::sleep(Duration::from_millis(60));
    let cancel_after = c1.req(json!(35), "chaos/stats", json!({}))["result"]["counts"]["cancel"]
        .as_u64()
        .unwrap();
    assert!(
        cancel_after > cancel_before,
        "solo cancel must reach backend"
    );

    // 8. ROGUE CLIENT PROTECTIONS:
    //  (a) Cannot unload sibling's workspace folder via didChangeWorkspaceFolders
    let wt2_uri = format!("file://{}", wt2.display());
    c1.send(&json!({
        "jsonrpc": "2.0",
        "method": "workspace/didChangeWorkspaceFolders",
        "params": { "event": { "added": [], "removed": [{ "uri": wt2_uri, "name": "wt2" }] } }
    }));
    let st_folders = c1.req(json!(36), "chaos/stats", json!({}));
    assert!(
        st_folders["result"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u.as_str() == Some(wt2_uri.as_str())),
        "rogue client must not unload sibling workspace folder: {st_folders}"
    );

    //  (b) Malformed LSP framing from rogue clients (giant header, header flood, non-object JSON)
    for bad in [
        format!("X-Huge: {}\r\n\r\n", "A".repeat(9000)).into_bytes(),
        format!("{}Content-Length: 2\r\n\r\n{{}}", "X: 1\r\n".repeat(40)).into_bytes(),
        b"Content-Length: 3\r\n\r\n123".to_vec(),
    ] {
        let mut rogue = Client::spawn(jato, &wt1, &cache, &chaos_bin, &log_file, "0");
        rogue.send_raw(&bad);
        drop(rogue.stdin);
        let _ = rogue.child.wait();
    }
    let alive_after_rogue = c2.req(
        json!(37),
        "textDocument/hover",
        json!({ "tag": "post-rogue" }),
    );
    assert!(
        alive_after_rogue["result"]["contents"]
            .as_str()
            .unwrap()
            .contains("post-rogue")
    );

    //  (c) SIGSTOP wedged client backpressure: flooding 1,500 diagnostics to a SIGSTOP'd client
    //      must NOT stall healthy sibling clients!
    let mut wedged = sf_clients.pop().unwrap();
    let wedged_pid = wedged.child.id() as libc::pid_t;
    unsafe {
        libc::kill(wedged_pid, libc::SIGSTOP);
    }
    let _ = c1.req(
        json!(38),
        "chaos/flood",
        json!({ "uri": shared_uri, "count": 1500 }),
    );
    let t0 = Instant::now();
    let fast_sib = c2.req(
        json!(39),
        "textDocument/hover",
        json!({ "tag": "unblocked" }),
    );
    assert!(
        fast_sib["result"]["contents"]
            .as_str()
            .unwrap()
            .contains("unblocked")
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "healthy sibling stalled by SIGSTOP'd client: {:?}",
        t0.elapsed()
    );
    unsafe {
        libc::kill(wedged_pid, libc::SIGCONT);
        libc::kill(wedged_pid, libc::SIGKILL);
    }
    let _ = wedged.child.wait();

    //  (d) Abrupt client SIGKILL mid-request -> sibling remains healthy.
    let mut doomed = sf_clients.pop().unwrap();
    doomed.send(&json!({
        "jsonrpc": "2.0", "id": 40, "method": "textDocument/hover",
        "params": { "tag": "killed-client", "delay_ms": 200 }
    }));
    let _ = doomed.child.kill();
    let _ = doomed.child.wait();
    let sib_ok = c1.req(
        json!(41),
        "textDocument/hover",
        json!({ "tag": "after-kill" }),
    );
    assert!(
        sib_ok["result"]["contents"]
            .as_str()
            .unwrap()
            .contains("after-kill")
    );

    // 9. BACKEND SIGKILL CRASH MID-REQUEST + SEAMLESS AUTO-RECOVERY WITH DOC REPLAY.
    let old_backend_pid = c1.req(json!(42), "chaos/stats", json!({}))["result"]["pid"]
        .as_u64()
        .unwrap() as libc::pid_t;
    c1.send(&json!({
        "jsonrpc": "2.0", "id": 43, "method": "textDocument/hover",
        "params": { "tag": "mid-crash", "delay_ms": 2000 }
    }));
    std::thread::sleep(Duration::from_millis(60));
    unsafe {
        libc::kill(old_backend_pid, libc::SIGKILL);
    }
    let crash_err = c1.wait_id(&json!(43));
    assert_eq!(
        crash_err.pointer("/error/code").and_then(Value::as_i64),
        Some(-32603),
        "backend crash must immediately fail in-flight request cleanly: {crash_err}"
    );
    // Next request on the SAME client transparently spawns a new backend and replays open docs!
    let recovered = c1.req(json!(44), "chaos/stats", json!({}));
    let new_backend_pid = recovered["result"]["pid"].as_u64().unwrap() as libc::pid_t;
    assert_ne!(new_backend_pid, old_backend_pid);
    assert_eq!(
        recovered["result"]["docs"][&shared_uri], "pub fn open_a() {}\n",
        "auto-recovery must replay open docs to new backend: {recovered}"
    );

    // 10. PROXY EXITS PROMPTLY ON `jato rust-analyzer stop` EVEN WITH STDIN STILL OPEN.
    let mut open_stdin_client = Client::spawn(jato, &wt1, &cache, &chaos_bin, &log_file, "0");
    open_stdin_client.init(&wt1);
    for cl in sf_clients {
        cl.close();
    }
    c1.close();
    c2.close();
    let t_stop = Instant::now();
    success(
        Command::new(jato)
            .env("JATO_CACHE_DIR", &cache)
            .args(["rust-analyzer", "stop"]),
    );
    // Intentionally keep `open_stdin_client.stdin` (and `stdout`) open and verify proxy exits promptly!
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    let mut exited = false;
    while Instant::now() < wait_deadline {
        if matches!(open_stdin_client.child.try_wait(), Ok(Some(_))) {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        exited,
        "proxy hung on open stdin after `jato rust-analyzer stop` ({:?})",
        t_stop.elapsed()
    );
    drop(open_stdin_client.stdin);
    drop(open_stdin_client.stdout);

    // 11. HIBERNATION + WAKE VIA INCREMENTAL `didChange` MUST NOT DOUBLE-APPLY THE EDIT.
    let mut ch = Client::spawn(jato, &wt1, &cache_hib, &chaos_bin, &log_file, "2");
    ch.init(&wt1);
    ch.send(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didOpen",
        "params": { "textDocument": { "uri": shared_uri, "languageId": "rust", "version": 1, "text": "fn main() {}\n" } }
    }));
    let before_hib = ch.req(json!(1), "chaos/stats", json!({}));
    assert_eq!(before_hib["result"]["docs"][&shared_uri], "fn main() {}\n");
    // Let another worktree's request cross the idle deadline. Detaching ch
    // or removing its folder here changes the crate graph during that query.
    let mut sibling = Client::spawn(jato, &wt2, &cache_hib, &chaos_bin, &log_file, "2");
    sibling.init(&wt2);
    let during = sibling.req(json!(2), "chaos/stats", json!({"delay_ms": 3500}));
    assert_eq!(
        during["result"]["docs"][&shared_uri], "fn main() {}\n",
        "{during}"
    );
    assert_eq!(
        during["result"]["folders"].as_array().unwrap().len(),
        2,
        "{during}"
    );
    sibling.close();
    std::thread::sleep(Duration::from_secs(4));
    let st_h = ra_status(&cache_hib);
    assert_eq!(st_h["backends"].as_array().unwrap().len(), 0, "{st_h}");
    // Wake client by sending an incremental `didChange` prepending `// hdr\n` at (0,0)!
    ch.send(&json!({
        "jsonrpc": "2.0", "method": "textDocument/didChange",
        "params": {
            "textDocument": { "uri": shared_uri, "version": 2 },
            "contentChanges": [{
                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                "text": "// hdr\n"
            }]
        }
    }));
    let after_wake = ch.req(json!(2), "chaos/stats", json!({}));
    assert_eq!(
        after_wake["result"]["docs"][&shared_uri], "// hdr\nfn main() {}\n",
        "waking via incremental didChange must apply the edit exactly once: {after_wake}"
    );
    ch.close();
    success(
        Command::new(jato)
            .env("JATO_CACHE_DIR", &cache_hib)
            .args(["rust-analyzer", "stop"]),
    );
}

#[test]
fn a_queued_test_survives_replacing_the_installed_wrapper() {
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};
    if !observes() {
        return;
    }
    let p = Project::whole();
    let dir = p.temp.path();
    let installed = dir.join("jato");
    fs::copy(env!("CARGO_BIN_EXE_jato"), &installed).unwrap();
    write(p.root.join("tests/bdd.rs"), "#[test] fn scenario() {}");
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-env-changed=CHECK_GATE");
            println!("cargo:rerun-if-changed=build.rs");
            if let Some(gate) = std::env::var_os("CHECK_GATE") {
                let gate = std::path::Path::new(&gate);
                std::fs::write(gate.with_extension("ready"), "").unwrap();
                std::fs::File::open(gate).unwrap().lock_shared().unwrap();
            }
            // A rejected compiler feature probe is a normal build-script input.
            let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
            let probe = out.join("probe.rs");
            std::fs::write(&probe, "compile_error!(\"unsupported feature\");").unwrap();
            let result = std::process::Command::new(std::env::var_os("RUSTC_WRAPPER").unwrap())
                .arg(std::env::var_os("RUSTC").unwrap())
                .args(["--crate-type=lib", "--emit=metadata", "--out-dir"])
                .arg(out).arg(probe).output().unwrap();
            assert!(!result.status.success());
            assert!(String::from_utf8_lossy(&result.stderr).contains("unsupported feature"));
        }"#,
    );
    let wait_for = |child: &mut Child, what: &str, ready: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ready() {
            assert!(child.try_wait().unwrap().is_none(), "exited before {what}");
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let gate_path = dir.join("gate");
    let gate = fs::File::create(&gate_path).unwrap();
    gate.lock().unwrap();
    let mut check_cmd = p.command_with(&installed, &p.root);
    check_cmd
        .env("CHECK_GATE", &gate_path)
        .args(["check", "--tests"])
        .stderr(Stdio::piped());
    let mut check = spawn_retry_etxtbsy(&mut check_cmd);
    wait_for(&mut check, "check to start its build script", &|| {
        gate_path.with_extension("ready").exists()
    });
    let log = dir.join("test.log");
    let mut test_cmd = p.command_with(&installed, &p.root);
    test_cmd
        .env_remove("CHECK_GATE")
        .env("JATO_LOG", "debug")
        .args(["test", "--test", "bdd"])
        .stdout(Stdio::piped())
        .stderr(fs::File::create(&log).unwrap());
    let mut test = spawn_retry_etxtbsy(&mut test_cmd);
    wait_for(&mut test, "test to queue for the same target", &|| {
        fs::read_to_string(&log)
            .unwrap()
            .contains("waiting for another jato build")
    });
    let next = dir.join("new-jato");
    fs::copy(&installed, &next).unwrap();
    fs::rename(next, &installed).unwrap();
    drop(gate);
    let checked = check.wait_with_output().unwrap();
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    let tested = test.wait_with_output().unwrap();
    assert!(
        tested.status.success(),
        "{}",
        fs::read_to_string(&log).unwrap()
    );
    assert!(String::from_utf8_lossy(&tested.stdout).contains("1 passed"));
    assert_eq!(p.count("test_stored"), 1, "{}", p.stats());
}

#[test]
fn a_test_build_reports_the_program_and_call_it_could_not_verify() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["check"]);
    write(
        p.root.join("tests/guard.rs"),
        "#[test] fn should_never_run() {}",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            unsafe extern "C" { fn unshare(flags: i32) -> i32; }
            const CLONE_NEWNS: i32 = 0x0002_0000;
            unsafe { unshare(CLONE_NEWNS); }
        }"#,
    );
    let result = p
        .command()
        .args(["test", "--test", "guard"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    let err = String::from_utf8_lossy(&result.stderr);
    assert!(err.lines().filter_map(|line| line.strip_prefix("jato: could not verify the existing test build: ")).any(|reason|
        reason.contains("/build") && reason.contains("called unshare")), "{err}");
    assert!(!String::from_utf8_lossy(&result.stdout).contains("should_never_run"));
    assert_eq!(p.count("test_miss"), 0);
}

#[test]
fn concurrent_builds_in_same_target_and_poisoned_cargo_env_do_not_spin() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let jato = env!("CARGO_BIN_EXE_jato");

    // 1. Reproduce `cargo watch` exporting `CARGO` and a hook script doing
    //    `CARGO=$(command -v jato); "$CARGO" build -q` in two simultaneous
    //    processes sharing the exact same checkout and target directory.
    //    Neither may self-exec loop or race restoring/unlinking `target/`.
    let mut children = Vec::new();
    for _ in 0..2 {
        let mut cmd = p.command();
        cmd.env("CARGO", jato).args(["build", "-q"]);
        children.push(cmd.spawn().unwrap());
    }
    for mut child in children {
        let status = child.wait().unwrap();
        assert!(status.success(), "concurrent jato build failed: {status}");
    }
    // The first build records the whole build; the second waits on the target
    // lock and immediately hits the freshly recorded whole build.
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());
    assert!(p.count("build_hit") >= 1, "{}", p.stats());

    // 2. Same with `CARGO=jato` (bare name) and `jato test` (`cargo_host_triple`).
    let jato_dir = Path::new(jato).parent().unwrap();
    let path_with_jato = std::env::join_paths(std::iter::once(jato_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let out = success(
        p.command()
            .env("PATH", &path_with_jato)
            .env("CARGO", "jato")
            .args(["test", "-q"]),
    );
    assert!(out.status.success());

    // 3. Edit and trigger two concurrent builds in the already-built target:
    //    both must succeed cleanly with zero target corruption.
    edit_leaf(&p.root, "concurrent-edit");
    let mut children = Vec::new();
    for _ in 0..2 {
        let mut cmd = p.command();
        cmd.env("CARGO", jato).args(["build", "-q"]);
        children.push(cmd.spawn().unwrap());
    }
    for mut child in children {
        let status = child.wait().unwrap();
        assert!(
            status.success(),
            "concurrent edited jato build failed: {status}"
        );
    }
    let out = success(p.command().env("CARGO", jato).args(["run", "-q"]));
    assert_eq!(out.stdout, b"concurrent-edit\n");
}

#[test]
fn rust_analyzer_cache_seeding_check_override_and_cli_semantic_queries() {
    if !observes() {
        return;
    }
    let jato = env!("CARGO_BIN_EXE_jato");
    let has_ra = Command::new(jato)
        .args(["rust-analyzer", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_ra {
        return;
    }

    // All 5 CLI semantic commands must respond cleanly to --help without touching any daemon.
    for sub in ["diag", "def", "refs", "hover", "symbols"] {
        let out = Command::new(jato).args([sub, "--help"]).output().unwrap();
        assert!(out.status.success(), "{sub} --help failed");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Usage:"),
            "{sub} --help missing Usage"
        );
    }

    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let repo = tmp.path().join("repo");
    let wt2 = tmp.path().join("wt2");
    fs::create_dir_all(repo.join("src")).unwrap();

    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"semq\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("build.rs"),
        "fn main() { println!(\"cargo:rustc-cfg=seeded_ok\"); }\n",
    )
    .unwrap();
    let math_src = "\
/// Multiplies `x` by two.
pub fn double_val(x: i32) -> i32 {
    x * 2
}

pub trait Compute {
    fn compute(&self) -> i32;
}

pub struct Counter {
    pub value: i32,
}

impl Compute for Counter {
    fn compute(&self) -> i32 {
        double_val(self.value)
    }
}
";
    let lib_src = "\
pub mod math;

// emoji comment 🦀 to exercise UTF-16 columns
pub fn run_calc(n: i32) -> i32 {
    let c = math::Counter { value: n };
    math::double_val(c.value) + math::Compute::compute(&c)
}
";
    fs::write(repo.join("src/math.rs"), math_src).unwrap();
    fs::write(repo.join("src/lib.rs"), lib_src).unwrap();

    // Initialize git repo + sibling worktree so worktree sharing & git-modified `jato diag` work.
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
    ] {
        success(Command::new("git").current_dir(&repo).args(args));
    }
    success(Command::new("git").current_dir(&repo).args([
        "worktree",
        "add",
        "-q",
        "-b",
        "feat",
        wt2.to_str().unwrap(),
    ]));

    struct DaemonGuard<'a> {
        jato: &'a str,
        cache: PathBuf,
    }
    impl Drop for DaemonGuard<'_> {
        fn drop(&mut self) {
            let _ = Command::new(self.jato)
                .env("JATO_CACHE_DIR", &self.cache)
                .args(["rust-analyzer", "stop"])
                .output();
        }
    }
    let _daemon_guard = DaemonGuard {
        jato,
        cache: cache.clone(),
    };

    // 1. Run `jato check --workspace --all-targets` first so Jato has a recorded whole build.
    let target = tmp.path().join("cargo-target");
    success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .env("CARGO_TARGET_DIR", &target)
            .env("JATO_WHOLE_BUILDS", "1")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .args(["check", "--workspace", "--all-targets"]),
    );

    // 2. Run `jato diag src/lib.rs --json` — must use direct incremental `rustc`
    //    via the recorded `CheckPlan` WITHOUT starting the rust-analyzer daemon!
    let diag_clean = Command::new(jato)
        .current_dir(&repo)
        .env("JATO_CACHE_DIR", &cache)
        .env("CARGO_TARGET_DIR", &target)
        .env("JATO_WHOLE_BUILDS", "1")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .args(["diag", "src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(
        diag_clean.status.success(),
        "clean diag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&diag_clean.stdout),
        String::from_utf8_lossy(&diag_clean.stderr)
    );
    let diag_json: Value = serde_json::from_slice(&diag_clean.stdout).unwrap();
    assert_eq!(diag_json["errors"], 0, "{diag_json}");
    assert_eq!(diag_json["mode"], "rustc-direct", "{diag_json}");
    assert_eq!(diag_json["compiler_check"], "passed", "{diag_json}");
    assert_eq!(diag_json["unverified_files"], serde_json::json!([]));

    // Verify `jato diag` did NOT start the rust-analyzer daemon at all!
    let status_before = success(Command::new(jato).env("JATO_CACHE_DIR", &cache).args([
        "rust-analyzer",
        "status",
        "--json",
    ]));
    let status_before: Value = serde_json::from_slice(&status_before.stdout).unwrap();
    assert_eq!(
        status_before["running"], false,
        "jato diag must not start RA: {status_before}"
    );

    // Warm the shared rust-analyzer daemon via `jato symbols`, and verify
    // cache-backed, jato-check, pre-seeded target, and CLI query count!
    success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["symbols", "src/lib.rs", "--json"]),
    );
    let status_out = success(Command::new(jato).env("JATO_CACHE_DIR", &cache).args([
        "rust-analyzer",
        "status",
        "--json",
    ]));
    let status: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status["backends"].as_array().unwrap().len(), 1, "{status}");
    assert_eq!(status["backends"][0]["cache_backed"], true, "{status}");
    assert_eq!(status["backends"][0]["check_via_jato"], true, "{status}");
    assert!(
        status["backends"][0]["seeded_files"].as_u64().unwrap_or(0) > 0,
        "expected pre-seeded files from recorded whole build: {status}"
    );
    assert!(
        status["backends_seeded"].as_u64().unwrap_or(0) >= 1,
        "{status}"
    );
    assert!(status["cli_queries"].as_u64().unwrap_or(0) >= 1, "{status}");

    // 3. Introduce a type error in `src/lib.rs`: `jato diag` with explicit file AND with no args
    //    (auto-detecting git-modified `.rs` files) must both catch it and exit 1!
    let broken_lib = lib_src.replace(
        "math::double_val(c.value) + math::Compute::compute(&c)",
        "\"not an i32\"",
    );
    fs::write(repo.join("src/lib.rs"), &broken_lib).unwrap();
    let diag_err = Command::new(jato)
        .current_dir(&repo)
        .env("JATO_CACHE_DIR", &cache)
        .env("CARGO_TARGET_DIR", &target)
        .args(["diag", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        diag_err.status.code(),
        Some(1),
        "expected exit 1 on type error: stdout={} stderr={}",
        String::from_utf8_lossy(&diag_err.stdout),
        String::from_utf8_lossy(&diag_err.stderr)
    );
    let err_json: Value = serde_json::from_slice(&diag_err.stdout).unwrap();
    assert!(
        err_json["errors"].as_u64().unwrap_or(0) >= 1,
        "expected error diagnostic: {err_json}"
    );
    assert!(
        err_json["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["file"] == "src/lib.rs" && d["severity"] == "error"),
        "{err_json}"
    );

    // Restore clean `src/lib.rs` -> `jato diag` returns exit 0 again.
    fs::write(repo.join("src/lib.rs"), lib_src).unwrap();
    let diag_fixed = Command::new(jato)
        .current_dir(&repo)
        .env("JATO_CACHE_DIR", &cache)
        .env("CARGO_TARGET_DIR", &target)
        .args(["diag", "src/lib.rs"])
        .output()
        .unwrap();
    assert!(
        diag_fixed.status.success(),
        "diag after fix failed: {}",
        String::from_utf8_lossy(&diag_fixed.stdout)
    );

    // 4. `jato diag --check` catches rustc borrow-checker errors (`E0499`) via Jato-cached `jato check`,
    //    and works with a relative `--manifest-path` from a parent directory.
    let borrow_lib = format!(
        "{lib_src}\npub fn bad_borrow() {{ let mut x = 1; let a = &mut x; let b = &mut x; *a = 2; *b = 3; }}\n"
    );
    fs::write(repo.join("src/lib.rs"), &borrow_lib).unwrap();
    let check_err = Command::new(jato)
        .current_dir(tmp.path())
        .env("JATO_CACHE_DIR", &cache)
        .env("CARGO_TARGET_DIR", &target)
        .args([
            "diag",
            "--check",
            "--manifest-path",
            "repo/Cargo.toml",
            "repo/src/lib.rs",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(check_err.status.code(), Some(1));
    let check_json: Value = serde_json::from_slice(&check_err.stdout).unwrap();
    assert_eq!(check_json["mode"], "check");
    assert_eq!(check_json["other_files_failed"], false, "{check_json}");
    assert!(
        check_json["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E0499"),
        "expected E0499 borrowck diagnostic from --check: {check_json}"
    );

    // 4b. Verify an LSP editor client gets BOTH `check.overrideCommand` (`jato check`
    //     in `<ra-target>-check` publishing rustc `E0499`) AND native push diagnostics!
    {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::process::Stdio;
        let mut child = Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_WHOLE_BUILDS", "1")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .arg("rust-analyzer")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let send = |w: &mut std::process::ChildStdin, msg: &Value| {
            let b = serde_json::to_vec(msg).unwrap();
            write!(w, "Content-Length: {}\r\n\r\n", b.len()).unwrap();
            w.write_all(&b).unwrap();
            w.flush().unwrap();
        };
        let canon_repo = fs::canonicalize(&repo).unwrap();
        let root_uri = format!("file://{}", canon_repo.display());
        let lib_uri = format!("{root_uri}/src/lib.rs");
        send(
            &mut stdin,
            &serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {
                    "processId": std::process::id(),
                    "rootUri": root_uri,
                    "workspaceFolders": [{ "uri": root_uri, "name": "repo" }],
                    "capabilities": { "textDocument": { "publishDiagnostics": {} } }
                }
            }),
        );
        let recv_one = |r: &mut BufReader<std::process::ChildStdout>| -> Option<Value> {
            let mut len = None;
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).ok()? == 0 {
                    return None;
                }
                let t = line.trim_end_matches(['\r', '\n']);
                if t.is_empty() {
                    break;
                }
                if let Some((k, v)) = t.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    len = v.trim().parse::<usize>().ok();
                }
            }
            let mut buf = vec![0u8; len?];
            r.read_exact(&mut buf).ok()?;
            serde_json::from_slice(&buf).ok()
        };
        let init_resp = recv_one(&mut stdout).unwrap();
        assert_eq!(init_resp["id"], 1);
        send(
            &mut stdin,
            &serde_json::json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
        );
        send(
            &mut stdin,
            &serde_json::json!({
                "jsonrpc": "2.0", "method": "textDocument/didOpen",
                "params": { "textDocument": { "uri": lib_uri, "languageId": "rust", "version": 1, "text": borrow_lib } }
            }),
        );
        send(
            &mut stdin,
            &serde_json::json!({
                "jsonrpc": "2.0", "method": "textDocument/didSave",
                "params": { "textDocument": { "uri": lib_uri } }
            }),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            while let Some(m) = recv_one(&mut stdout) {
                if tx.send(m).is_err() {
                    break;
                }
            }
        });
        let mut saw_e0499 = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(m) = rx.recv_timeout(rem) else {
                break;
            };
            if m.get("method").and_then(Value::as_str) == Some("textDocument/publishDiagnostics")
                && m.pointer("/params/diagnostics")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|d| d["code"] == "E0499"))
            {
                saw_e0499 = true;
                break;
            }
        }
        send(
            &mut stdin,
            &serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null }),
        );
        send(
            &mut stdin,
            &serde_json::json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
        );
        drop(stdin);
        let _ = child.wait();
        let _ = reader_thread.join();
        assert!(
            saw_e0499,
            "expected checkOnSave overrideCommand (`jato check`) to publish E0499 via publishDiagnostics"
        );
        // Verify isolated sibling `<ra-target>-check` dir was populated without touching `repo/target`.
        let ra_tdir = status["backends"][0]["target_dir"].as_str().unwrap();
        assert!(
            Path::new(&format!("{ra_tdir}-check")).is_dir(),
            "expected isolated check target dir {ra_tdir}-check"
        );
        assert!(
            !repo.join("target").exists(),
            "checkOnSave via jato must not pollute workspace target/"
        );
    }

    fs::write(repo.join("src/lib.rs"), lib_src).unwrap();

    // 5. `jato def`, `jato def --type`, `jato def --impl`, `jato refs`, `jato hover`, `jato symbols`.
    // In `src/lib.rs` line 6: `    math::double_val(c.value) + math::Compute::compute(&c)`
    // `double_val` starts at column 11 (1-based).
    let def_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["def", "src/lib.rs:6:12", "--json"]),
    );
    let def_json: Value = serde_json::from_slice(&def_out.stdout).unwrap();
    assert!(
        def_json
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["file"] == "src/math.rs" && l["line"] == 2),
        "expected def to point to src/math.rs:2: {def_json}"
    );

    // `jato def --type` on `c` at line 6 col 22 (`c.value`) -> `struct Counter` in src/math.rs:10.
    let typedef_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["def", "--type", "src/lib.rs:6:22", "--json"]),
    );
    let typedef_json: Value = serde_json::from_slice(&typedef_out.stdout).unwrap();
    assert!(
        typedef_json
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["file"] == "src/math.rs" && l["line"] == 10),
        "expected --type def to point to Counter at src/math.rs:10: {typedef_json}"
    );

    // `jato def --impl` on `trait Compute` at `src/math.rs:6:11` -> `impl Compute for Counter` at line 14.
    let impl_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["def", "--impl", "src/math.rs:6:11", "--json"]),
    );
    let impl_json: Value = serde_json::from_slice(&impl_out.stdout).unwrap();
    assert!(
        impl_json
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["file"] == "src/math.rs" && l["line"] == 14),
        "expected --impl to point to impl Compute at src/math.rs:14: {impl_json}"
    );

    // `jato refs` on `double_val` at `src/math.rs:2:8` (with and without `--no-decl`).
    let refs_all_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["refs", "src/math.rs:2:8", "--json"]),
    );
    let refs_all: Value = serde_json::from_slice(&refs_all_out.stdout).unwrap();
    let all_arr = refs_all.as_array().unwrap();
    assert!(
        all_arr.len() >= 3,
        "expected decl + 2 calls for double_val: {refs_all}"
    );
    let refs_nodecl_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["refs", "--no-decl", "src/math.rs", "2", "8", "--json"]),
    );
    let refs_nodecl: Value = serde_json::from_slice(&refs_nodecl_out.stdout).unwrap();
    assert!(
        refs_nodecl.as_array().unwrap().len() < all_arr.len(),
        "--no-decl should exclude declaration: {refs_nodecl} vs {refs_all}"
    );

    // `jato hover` on `double_val`.
    let hover_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["hover", "src/math.rs:2:8", "--json"]),
    );
    let hover_json: Value = serde_json::from_slice(&hover_out.stdout).unwrap();
    let hover_text = hover_json["contents"].as_str().unwrap_or("");
    assert!(
        hover_text.contains("pub fn double_val") && hover_text.contains("Multiplies"),
        "expected signature + doc comment in hover: {hover_json}"
    );

    // `jato symbols` document mode (twice so second hits syntax cache) + workspace search mode.
    let syms_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["symbols", "src/math.rs", "--json"]),
    );
    let syms_json: Value = serde_json::from_slice(&syms_out.stdout).unwrap();
    assert!(
        syms_json
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "double_val" && s["kind"] == "fn"),
        "{syms_json}"
    );
    let _ = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["symbols", "src/math.rs"]),
    );
    let wsyms_out = success(
        Command::new(jato)
            .current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .args(["symbols", "--query", "Counter", "--json"]),
    );
    let wsyms_json: Value = serde_json::from_slice(&wsyms_out.stdout).unwrap();
    assert!(
        wsyms_json
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "Counter"),
        "{wsyms_json}"
    );

    // 6. Sibling git worktree `wt2` reuses the SAME single backend and stays strictly worktree-isolated!
    let wt2_def_out = success(
        Command::new(jato)
            .current_dir(&wt2)
            .env("JATO_CACHE_DIR", &cache)
            .args(["def", "src/lib.rs:6:12", "--json"]),
    );
    let wt2_def: Value = serde_json::from_slice(&wt2_def_out.stdout).unwrap();
    assert!(
        wt2_def
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["file"] == "src/math.rs" && l["line"] == 2),
        "wt2 def should resolve inside wt2 (relative src/math.rs, not repo path): {wt2_def}"
    );
    let status2_out = success(Command::new(jato).env("JATO_CACHE_DIR", &cache).args([
        "rust-analyzer",
        "status",
        "--json",
    ]));
    let status2: Value = serde_json::from_slice(&status2_out.stdout).unwrap();
    assert_eq!(
        status2["backends"].as_array().unwrap().len(),
        1,
        "wt2 must share the single backend with repo: {status2}"
    );
    assert!(
        status2["cache_hits"].as_u64().unwrap_or(0) >= 1,
        "repeat documentSymbol should hit syntax cache: {status2}"
    );
}

#[test]
fn edited_checkouts_reuse_registry_dependencies_between_check_clippy_and_test_builds() {
    if !observes()
        || !Command::new("cargo")
            .args(["clippy", "--version"])
            .status()
            .is_ok_and(|s| s.success())
    {
        return;
    }
    let p = Project::whole();
    // A registry dependency vendored for a completely offline build.
    let vendor = p.temp.path().join("vendor");
    write(
        vendor.join("registry-dep/Cargo.toml"),
        "[package]\nname='registry-dep'\nversion='1.0.0'\nedition='2021'\n",
    );
    write(
        vendor.join("registry-dep/src/lib.rs"),
        "pub fn answer() -> i32 { 7 }",
    );
    write(
        vendor.join("registry-dep/.cargo-checksum.json"),
        r#"{"files":{},"package":null}"#,
    );
    let setup = |root: &Path, value: i32| {
        write(
            root.join(".cargo/config.toml"),
            &format!(
                "[source.crates-io]\nreplace-with='vendor'\n[source.vendor]\ndirectory={vendor:?}\n"
            ),
        );
        write(
            root.join("Cargo.toml"),
            "[package]\nname='consumer'\nversion='1.0.0'\nedition='2021'\n[dependencies]\nregistry-dep='=1.0.0'\n[profile.dev.package.'*']\nopt-level=3\n",
        );
        write(
            root.join("src/main.rs"),
            &format!(
                "fn main() {{ assert_eq!(registry_dep::answer()+{value}, {}); }}",
                value + 7
            ),
        );
    };
    for (case, first, second) in [
        ("check-clippy", "check", "clippy"),
        ("clippy-check", "clippy", "check"),
        ("test-test", "test", "test"),
        ("individual-test", "test", "test"),
    ] {
        let cache = p.temp.path().join(case);
        let build = |root: &Path, kind: &str, individual: bool| {
            let mut cmd = p.command_in(root);
            cmd.env("JATO_CACHE_DIR", &cache)
                .env("JATO_LOG", "debug")
                .env_remove("JATO_EDIT_WINDOW")
                .arg(kind);
            if individual {
                cmd.env("JATO_WHOLE_BUILDS", "0")
                    .env("JATO_TEST_THREADS", "4");
            } else if kind == "test" {
                cmd.arg("--no-run");
            }
            success(&mut cmd)
        };
        let a = p.temp.path().join(case.to_owned() + "-a");
        let b = p.temp.path().join(case.to_owned() + "-b");
        setup(&a, 1);
        let cold = build(&a, first, false);
        assert!(
            decisions(&cold, "registry_dep")
                .iter()
                .any(|s| s.starts_with("stored:")),
            "{}",
            String::from_utf8_lossy(&cold.stderr)
        );
        setup(&b, 2);
        fs::copy(a.join("Cargo.lock"), b.join("Cargo.lock")).unwrap();
        let warm = build(&b, second, case == "individual-test");
        let dep = decisions(&warm, "registry_dep");
        assert!(
            dep.iter().all(|s| s == "hit") && (case != "individual-test" || !dep.is_empty()),
            "{case}: {dep:?}\n{}",
            String::from_utf8_lossy(&warm.stderr)
        );
        assert!(
            decisions(&warm, "consumer")
                .iter()
                .any(|s| s.starts_with("stored:")),
            "{case}\n{}",
            String::from_utf8_lossy(&warm.stderr)
        );
    }
}

#[test]
fn consecutive_edits_are_recorded_by_default_and_why_names_the_changed_input() {
    if !observes() {
        return;
    }
    let p = Project::new();
    for state in ["one", "two", "three"] {
        write(p.root.join("leaf/src/text file"), state);
        success(p.command().env_remove("JATO_EDIT_WINDOW").arg("build"));
    }
    let why = String::from_utf8(p.run(&["why"]).stdout).unwrap();
    assert!(
        why.contains("[leaf] miss:") && why.contains("text file changed"),
        "{why}"
    );
    assert_eq!(p.count("continued"), 0);
    let before = p.count("miss");
    p.clean();
    write(p.root.join("leaf/src/text file"), "two");
    success(p.command().env_remove("JATO_EDIT_WINDOW").arg("build"));
    assert_eq!(before, p.count("miss"), "{}", p.stats());
    p.run(&["gc", "0"]);
    p.clean();
    success(p.command().env_remove("JATO_EDIT_WINDOW").arg("build"));
    let why = String::from_utf8(p.run(&["why"]).stdout).unwrap();
    assert!(
        why.contains("[leaf] miss: a prior result was evicted"),
        "{why}"
    );
}

#[test]
fn changing_test_selection_after_a_backdated_edit_preserves_unselected_dependency_correctness() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let manifest = p.root.join("Cargo.toml");
    let mut text = fs::read_to_string(&manifest).unwrap();
    text.push_str("\n[workspace]\nmembers=['leaf', 'sibling']\n");
    write(&manifest, &text);
    write(
        p.root.join("sibling/Cargo.toml"),
        "[package]\nname='sibling'\nversion='1.0.0'\nedition='2021'\n[dependencies]\nleaf={path='../leaf'}",
    );
    let test = r#"#[test] fn current() { let want = std::fs::read_to_string(std::env::var("FIXTURE").unwrap()).unwrap(); assert_eq!(leaf::value(), format!("{want}:none")); }"#;
    write(p.root.join("sibling/src/lib.rs"), test);
    write(p.root.join("tests/current.rs"), test);
    let fixture = p.root.join("leaf/src/text file");
    let run = |args: &[&str]| {
        success(
            p.command()
                .env("FIXTURE", &fixture)
                .env("JATO_CACHE_TESTS", "0")
                .args(args),
        )
    };
    run(&["test", "--workspace"]);
    write(&fixture, "new value");
    make_old(&fixture);
    run(&["test", "-p", "app", "--test", "current"]);
    run(&["test", "-p", "sibling", "--lib"]);
    p.clean();
    run(&["test", "-p", "app", "--test", "current"]);
    run(&["test", "--workspace"]);
}

#[test]
fn a_passing_test_replays_after_removing_jatos_own_compiler_directory_from_path() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("tests/env.rs"),
        r#"#[test] fn pass() {
            assert!(std::env::var_os("RUSTC_WRAPPER").is_none());
            assert!(std::env::var_os("JATO_STAND_INS").is_none());
            assert_eq!(std::env::var_os("PATH"), std::env::var_os("EXPECTED_PATH"));
        }"#,
    );
    let run = |tools: &str| {
        success(
            p.command()
                .env("JATO_TOOLS", tools)
                .env("EXPECTED_PATH", std::env::var_os("PATH").unwrap())
                .args(["test", "--test", "env"]),
        )
    };
    run("1");
    let stored = p.count("test_stored");
    let hits = p.count("test_hit");
    assert!(stored > 0, "{}", p.stats());
    run("1");
    assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());
    // The compiler directory is gone in both cases. JATO_TOOLS itself
    // is still visible to the executable, so the first switch runs it.
    run("0");
    assert_eq!(p.count("test_stored"), stored + 1);
    run("0");
    assert_eq!(p.count("test_hit"), hits + 2, "{}", p.stats());
}

#[test]
fn storage_can_measure_just_one_target_and_report_unknown_sharing() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["build"]);
    let target = p.temp.path().join("another target");
    success(p.command().env("CARGO_TARGET_DIR", &target).arg("build"));
    symlink(&target, p.root.join("alias")).unwrap();
    let all: Value =
        serde_json::from_slice(&p.run(&["stats", "--json", "--storage"]).stdout).unwrap();
    assert!(
        all["targets_storage"].as_array().unwrap().len() >= 2,
        "{all}"
    );

    // Even when the tool prints a plausible row before failing we cannot
    // claim every block under a checkout belongs to that checkout alone.
    let tools = p.temp.path().join("tools");
    let du = tools.join("btrfs");
    write(
        &du,
        "#!/bin/sh\nfor last do :; done\necho \"$last\" >> \"$0.calls\"\necho \"1024 512 512 $last\"\nexit 1\n",
    );
    fs::set_permissions(&du, fs::Permissions::from_mode(0o755)).unwrap();
    let result =
        success(
            p.command()
                .env("PATH", &tools)
                .args(["stats", "--target-dir", "alias", "--json"]),
        );
    let scoped: Value = serde_json::from_slice(&result.stdout).unwrap();
    let rows = scoped["targets_storage"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let canonical = target.canonicalize().unwrap();
    assert_eq!(rows[0]["path"], canonical.to_str().unwrap());
    assert_eq!(rows[0]["method"], "allocated blocks");
    assert!(rows[0]["total_bytes"].as_u64().unwrap() > 0);
    for field in ["exclusive_bytes", "shared_bytes"] {
        assert_eq!(rows[0].get(field), Some(&Value::Null));
    }
    if let Ok(calls) = fs::read_to_string(tools.join("btrfs.calls")) {
        assert_eq!(calls, format!("{}\n", canonical.display()));
    }
    assert_eq!(scoped["stored_bytes"], all["stored_bytes"]);
    assert!(scoped["recent_storage"].is_object());
    if let Some(rows) = scoped["targets_incremental"].as_array() {
        assert!(
            rows.iter()
                .all(|row| row["path"] == canonical.to_str().unwrap())
        );
    }
    let text = p.run(&["stats", "--storage", "--target-dir=../another target"]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("across 1 target(s)"));
    for args in [
        &["--target-dir"][..],
        &["--target-dir="],
        &["--target-dir", "--json"],
        &["--target-dir", "missing"],
        &["--target-dir", "Cargo.toml"],
        &["--target-dir", "alias", "--target-dir=target"],
    ] {
        assert!(
            !output_retry_etxtbsy(p.command().arg("stats").args(args))
                .status
                .success()
        );
    }
}

#[test]
fn storage_admissions_charge_new_content_once_and_survive_eviction() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let breakdown = || -> Value {
        serde_json::from_slice(&p.run(&["stats", "--storage", "--json"]).stdout).unwrap()
    };
    p.run(&["build"]);
    let before = breakdown();
    let rows = before["recent_storage"]["admissions"].as_array().unwrap();
    let sum = |objects_only: bool| {
        rows.iter()
            .filter(|r| !objects_only || r["artifact"] != "record")
            .map(|r| r["bytes"].as_u64().unwrap())
            .sum::<u64>()
    };
    assert_eq!(before["stored_bytes"], sum(false), "{before}");
    assert_eq!(before["object_stored_bytes"], sum(true), "{before}");
    assert!(
        rows.iter()
            .all(|r| r["checkout"] == p.root.to_str().unwrap()),
        "{rows:?}"
    );
    for producer in ["whole build", "Rust compiler"] {
        assert!(
            rows.iter()
                .any(|r| r["producer"] == producer && r["artifact"] == "record"),
            "{rows:?}"
        );
    }
    assert_eq!(before["churn"]["whole build"]["published"], 1);
    assert_eq!(before["churn"]["Rust compiler"]["published"], 2);
    p.clean();
    p.run(&["build"]);
    let hit = breakdown();
    assert_eq!(hit["counters"]["build_hit"], 1, "{hit}");
    assert_eq!(
        hit["recent_storage"]["admissions"],
        before["recent_storage"]["admissions"]
    );
    assert_eq!(hit["churn"], before["churn"]);
    p.run(&["gc", "0"]);
    let after = breakdown();
    let churn = after["churn"].as_object().unwrap();
    let sum = |field: &str| {
        churn
            .values()
            .map(|row| row[field].as_u64().unwrap())
            .sum::<u64>()
    };
    assert_eq!(after["counters"]["evicted"], sum("evicted"));
    assert_eq!(after["counters"]["evicted_bytes"], sum("evicted_bytes"));
    assert_eq!(after["churn"]["whole build"]["evicted"], 1);
    assert_eq!(after["churn"]["Rust compiler"]["evicted"], 2);
    assert_eq!(after["churn"]["unknown"]["evicted"], 0);
    assert_eq!(sum("reasked_1h"), 0);
    assert_eq!(after["stored_bytes"], 0);
    assert_eq!(after["counters"]["evicted_bytes"], before["stored_bytes"]);
    assert_eq!(
        after["recent_storage"]["admissions"],
        before["recent_storage"]["admissions"]
    );
    assert!(after["filesystem_available_bytes"].is_u64());
    assert!(after["disk_sample"].is_null());
    let copy = p.temp.path().join("another");
    populate(&copy);
    write(
        copy.join("tests/current.rs"),
        "#[test] fn current() { assert!(leaf::value().starts_with(\"one\")); }",
    );
    success(p.command_in(&copy).args(["test", "--test", "current"]));
    let second = breakdown();
    let added: Vec<_> = second["recent_storage"]["admissions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["checkout"] == copy.to_str().unwrap())
        .collect();
    assert_eq!(
        added
            .iter()
            .map(|r| r["bytes"].as_u64().unwrap())
            .sum::<u64>(),
        second["stored_bytes"].as_u64().unwrap(),
        "{second}"
    );
    assert!(
        added
            .iter()
            .any(|r| r["producer"] == "Rust test harness" && r["artifact"] == "executable"),
        "{second}"
    );
    assert!(
        added
            .iter()
            .any(|r| r["producer"] == "test run" && r["artifact"] == "record"),
        "{second}"
    );
}

#[cfg(target_os = "linux")]
fn cargo_contention(case: &str) {
    let temp = scratch();
    success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/contention.py"))
            .arg(case)
            .arg(temp.path())
            .arg(env!("CARGO_BIN_EXE_jato"))
            .arg(env!("CARGO")),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn concurrent_cache_writers_eventually_publish_and_restore() {
    cargo_contention("writers");
}

#[cfg(target_os = "linux")]
#[test]
fn a_plain_cargo_consumer_keeps_its_externs_during_a_restore_and_retry() {
    cargo_contention("targets");
}

#[test]
fn a_replayed_build_script_preserves_an_existing_probe_source() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("leaf/build.rs"),
        r#"
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let probe = out.join("flag_check.c");
    if !probe.exists() { std::fs::write(&probe, "first").unwrap(); }
    println!("cargo:rustc-env=PROBE={}", std::fs::read_to_string(probe).unwrap());
    println!("cargo:rerun-if-changed=build.rs");
}"#,
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"pub fn value() -> &'static str { concat!(env!("OUT_DIR"), "|", env!("PROBE")) }"#,
    );
    let run = |root: &Path| {
        String::from_utf8(
            success(p.command_in(root).env("JATO_NEAR", "0").args(["run", "-q"])).stdout,
        )
        .unwrap()
    };
    let first = run(&p.root);
    let (source, _) = first.trim().split_once('|').unwrap();
    let rel = Path::new(source).strip_prefix(&p.root).unwrap();
    let before = p.count("script_hit");
    for (i, value) in ["one", "one", "two"].iter().enumerate() {
        let root = p.temp.path().join(format!("probe-{i}"));
        populate(&root);
        for name in ["leaf/build.rs", "leaf/src/lib.rs", "Cargo.lock"] {
            fs::copy(p.root.join(name), root.join(name)).unwrap();
        }
        write(
            root.join("src/main.rs"),
            &format!("// checkout {i}\nfn main() {{ println!(\"{{}}\", leaf::value()); }}"),
        );

        let probe = root.join(rel).join("flag_check.c");
        write(&probe, value);
        assert_eq!(run(&root).trim().split_once('|').unwrap().1, *value);
        assert_eq!(fs::read_to_string(probe).unwrap(), *value);
    }
    assert_eq!(p.count("script_hit") - before, 1, "{}", p.stats());
}

#[cfg(target_os = "linux")]
#[test]
fn managed_install_waits_for_builds_native_tests_and_gate_identity_checks() {
    let temp = scratch();
    success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/install_lock.py"))
            .arg(temp.path())
            .arg(env!("CARGO_BIN_EXE_jato"))
            .arg(env!("CARGO")),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn edited_split_debug_units_keep_the_companions_referenced_by_the_linked_program() {
    if !observes() {
        return;
    }
    let temp = scratch();
    let out = success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/split_debug.py"))
            .arg(temp.path())
            .arg(env!("CARGO_BIN_EXE_jato"))
            .arg(env!("CARGO")),
    );
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if line.starts_with("not run here") {
            eprintln!("{line}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cli_diagnostics_reject_incomplete_or_outdated_answers() {
    let dir = scratch();
    success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ra_diag_freshness.py"))
            .arg(env!("CARGO_BIN_EXE_jato"))
            .arg(dir.path())
            .arg(env!("CARGO")),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cli_queries_distinguish_clean_and_unsaved_editor_buffers() {
    let jato = env!("CARGO_BIN_EXE_jato");
    if !Command::new(jato)
        .args(["rust-analyzer", "--version"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let dir = scratch();
    success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ra_buffers.py"))
            .arg(jato)
            .arg(dir.path()),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn orphaned_test_output_never_blocks_the_next_binary() {
    if !observes() {
        return;
    }
    let dir = scratch();
    success(
        Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/test_output.py"))
            .arg(env!("CARGO_BIN_EXE_jato"))
            .arg(dir.path())
            .arg(env!("CARGO")),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn scratch_cache_sweep_expires_only_registered_idle_objects() {
    use std::os::unix::fs::{DirBuilderExt, symlink};
    use std::process::Stdio;
    use std::time::{Duration, SystemTime};

    if !observes() {
        return;
    }
    let p = Project::whole();
    let tmp = p.temp.path().join("private-tmp");
    fs::DirBuilder::new().mode(0o700).create(&tmp).unwrap();
    let idle = tmp.join("build cache");
    // A builder may pre-create this directory with the ordinary mkdir mode.
    fs::DirBuilder::new().mode(0o755).create(&idle).unwrap();
    let outside = p.temp.path().join("persistent");
    let run = |cache: &Path| {
        let mut cmd = p.command();
        cmd.env("TMPDIR", &tmp)
            .env("JATO_CACHE_DIR", cache)
            .env_remove("JATO_SCRATCH_MAX_AGE");
        cmd
    };
    let sweep = |flags: &[&str]| -> Value {
        let out = success(run(&outside).args(["sweep", "--json"]).args(flags));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
        std::io::stdin().read_line(&mut String::new()).unwrap();
        println!("{}", leaf::value());
    }"#,
    );
    success(run(&idle).args(["build", "-q"]));
    let target = p.root.join("target");
    let mut exe = Command::new(target.join("debug/app"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let durable = tmp.join("long-lived");
    success(
        run(&durable)
            .env("JATO_SCRATCH_MAX_AGE", "0")
            .env("CARGO_TARGET_DIR", p.temp.path().join("long-lived-target"))
            .args(["check", "-q"]),
    );
    let marker = idle.join(".jato-scratch-cache-v1");
    let old = SystemTime::now() - Duration::from_secs(9 * 86400);
    fs::File::open(durable.join(".jato-scratch-cache-v1"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let held = fs::File::open(&marker).unwrap();

    assert_eq!(
        sweep(&["--dry-run"])["scratch_caches"],
        serde_json::json!([])
    );
    assert!(!outside.join(".jato-scratch-cache-v1").exists());
    held.lock_shared().unwrap();
    held.set_modified(old).unwrap();
    assert_eq!(sweep(&[])["scratch_caches"], serde_json::json!([]));
    held.unlock().unwrap();
    let away = tmp.join("moved");
    fs::rename(&idle, &away).unwrap();
    symlink(&away, &idle).unwrap();
    assert_eq!(sweep(&[])["scratch_caches"], serde_json::json!([]));
    fs::remove_file(&idle).unwrap();
    fs::rename(&away, &idle).unwrap();

    let keep = idle.join("objects/ab/persons-file");
    write(&keep, "keep");
    let dry = sweep(&["--dry-run"]);
    let candidate = &dry["scratch_caches"][0];
    assert_eq!(candidate["path"].as_str(), idle.to_str(), "{dry}");
    assert!(candidate["object_bytes"].as_u64().unwrap() > 0, "{dry}");
    assert_eq!(
        sweep(&["--dry-run"])["scratch_caches"],
        dry["scratch_caches"]
    );
    let live = sweep(&[]);
    assert_eq!(live["scratch_caches"], dry["scratch_caches"]);
    assert_eq!(sweep(&[])["scratch_caches"], serde_json::json!([]));
    assert_eq!(fs::read(&keep).unwrap(), b"keep");
    let stats: Value =
        serde_json::from_slice(&success(run(&outside).args(["stats", "--json"])).stdout).unwrap();
    assert_eq!(
        stats["counters"]["scratch_swept_bytes"],
        candidate["object_bytes"]
    );
    assert!(
        String::from_utf8(success(run(&outside).arg("stats")).stdout)
            .unwrap()
            .contains("idle private-cache entries")
    );
    drop(exe.stdin.take());
    let result = exe.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(result.stdout, b"one:none\n");
    assert!(target.join("debug/app").is_file());

    // Repopulate the retired cache and drive maintenance through a normal build.
    success(run(&idle).args(["cargo", "clean"]));
    success(run(&idle).args(["build", "-q"]));
    held.set_modified(old).unwrap();
    let stamp = tmp.join(".jato-scratch-caches-v1/.last-sweep");
    fs::File::open(stamp).unwrap().set_modified(old).unwrap();
    success(run(&outside).args(["check", "-q"]));
    assert_eq!(
        sweep(&["--dry-run"])["scratch_caches"],
        serde_json::json!([])
    );
    let after: Value =
        serde_json::from_slice(&success(run(&outside).args(["stats", "--json"])).stdout).unwrap();
    assert!(
        after["counters"]["scratch_swept_bytes"].as_u64().unwrap()
            > candidate["object_bytes"].as_u64().unwrap()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn explicit_sweep_excludes_exact_targets_by_real_path_for_one_invocation() {
    use std::time::{Duration, SystemTime};
    let p = Project::whole();
    let targets = ["qa build", "gate", "gate-peer"].map(|name| p.root.join(name));
    let sessions = targets.each_ref().map(|target| {
        success(
            p.command()
                .env("CARGO_TARGET_DIR", target)
                .env("CARGO_INCREMENTAL", "1")
                .args(["build", "--quiet"]),
        );
        let old = target.join("debug/incremental/previous-00000001a");
        fs::create_dir_all(&old).unwrap();
        fs::File::open(&old)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(86_400))
            .unwrap();
        old
    });
    std::os::unix::fs::symlink(&targets[0], p.root.join("alias")).unwrap();
    let sweep = |args: &[&str]| {
        let out = success(p.command().args(["sweep", "--json"]).args(args));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    for bad in ["--dry-run", "nonexistent", "Cargo.toml"] {
        let output = p
            .command()
            .args(["sweep", "--exclude-target", bad])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(sessions.iter().all(|s| s.exists()));
    }
    let flags = ["--exclude-target", "alias", "--exclude-target", "./gate"];
    let mut preview = flags.to_vec();
    preview.push("--dry-run");
    let dry = sweep(&preview);
    assert!(sessions.iter().all(|s| s.exists()));
    let live = sweep(&flags);
    for report in [dry, live] {
        assert_eq!(report["total_dirs"], 1, "{report}");
        let results = report["targets"].as_array().unwrap();
        for (i, target) in targets.iter().enumerate() {
            let path = target.canonicalize().unwrap();
            let row = results
                .iter()
                .find(|r| r["path"] == path.to_str().unwrap())
                .unwrap();
            assert_eq!(row["skipped_excluded"], i < 2);
            assert_eq!(row["skipped_busy"], false);
            assert_eq!(sessions[i].exists(), i < 2);
        }
    }
    assert_eq!(sweep(&[])["total_dirs"], 2);
    assert!(sessions.iter().all(|s| !s.exists()));
}

#[cfg(target_os = "linux")]
#[test]
fn automatic_incremental_sweep_bounds_target_dirs_and_reports_in_stats() {
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let p = Project::whole();
    // Run an initial build so target/debug/incremental exists.
    success(
        p.command()
            .env("CARGO_INCREMENTAL", "1")
            .args(["build", "-q"]),
    );
    let inc = p.root.join("target/debug/incremental");
    fs::create_dir_all(&inc).unwrap();

    let set_age = |path: &Path, secs_ago: u64| {
        let t = (SystemTime::now() - Duration::from_secs(secs_ago))
            .duration_since(UNIX_EPOCH)
            .unwrap();
        let ts = libc::timespec {
            tv_sec: t.as_secs() as _,
            tv_nsec: 0,
        };
        let times = [ts, ts];
        let cp = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, cp.as_ptr(), times.as_ptr(), 0) },
            0
        );
    };
    let plant = |name: &str, secs_ago: u64, working: bool| {
        let dir = inc.join(name);
        let sess = dir.join(if working {
            "s-abc-def-working"
        } else {
            "s-abc-def-finalized"
        });
        fs::create_dir_all(&sess).unwrap();
        let data = sess.join("dep-graph.bin");
        fs::write(&data, vec![42u8; 32 * 1024]).unwrap();
        let lock = dir.join("s-abc-def.lock");
        fs::write(&lock, b"").unwrap();
        set_age(&data, secs_ago);
        set_age(&sess, secs_ago);
        set_age(&lock, secs_ago);
        set_age(&dir, secs_ago);
        dir
    };

    let keep1 = plant("synthetic_crate-00000001a", 120, false);
    let keep2 = plant("synthetic_crate-00000002b", 240, false);
    let recent = plant("synthetic_crate-00000003c", 1800, false);
    let stale1 = plant("synthetic_crate-00000004d", 7200, false);
    let stale2 = plant("synthetic_crate-00000005e", 10800, false);
    let active = plant("synthetic_crate-00000006f", 7200, true);

    // Run a subsequent build with immediate sweep throttling enabled.
    success(
        p.command()
            .env("CARGO_INCREMENTAL", "1")
            .env("JATO_SWEEP_INTERVAL", "0")
            .env("JATO_KEEP_INCREMENTAL", "2")
            .env("JATO_INCREMENTAL_GRACE", "3600")
            .args(["build", "-q"]),
    );

    assert!(keep1.exists());
    assert!(keep2.exists());
    assert!(recent.exists(), "dir within 1h grace must be kept");
    assert!(active.exists(), "-working dir must never be swept");
    assert!(!stale1.exists(), "oldest excess dir must be swept");
    assert!(!stale2.exists(), "second oldest excess dir must be swept");

    let stats = p.stats();
    assert!(
        stats["counters"]["incremental_swept_dirs"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "{stats}"
    );
    assert!(
        stats["targets_incremental"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{stats}"
    );
    let text = String::from_utf8(p.run(&["stats"]).stdout).unwrap();
    assert!(text.contains("Targets    "), "{text}");
    assert!(text.contains("Swept      "), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn diag_explicit_files_scope_targets_and_chain_workspace_crates() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let ws = dir.path().join("ws");
    write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers=['crates/alpha','crates/beta']\nresolver='2'\n",
    );
    write(
        ws.join("crates/alpha/Cargo.toml"),
        "[package]\nname='alpha'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        ws.join("crates/alpha/src/lib.rs"),
        "pub fn ok() -> u32 { 1 }\n",
    );
    write(
        ws.join("crates/alpha/tests/broken_integ.rs"),
        "#[test]\nfn broken() { let _: u32 = \"nope\"; }\n",
    );
    write(
        ws.join("crates/beta/Cargo.toml"),
        "[package]\nname='beta'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nalpha={path='../alpha'}\n",
    );
    write(
        ws.join("crates/beta/src/lib.rs"),
        "pub fn beta() -> u32 { alpha::ok() + 1 }\n",
    );

    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "-qm",
            "init",
        ],
    ] {
        success(Command::new("git").args(args).current_dir(&ws));
    }

    let jato = env!("CARGO_BIN_EXE_jato");
    let cache = dir.path().join("cache");
    let target = dir.path().join("target");
    let base_cmd = || {
        let mut cmd = Command::new(jato);
        cmd.current_dir(&ws)
            .env("JATO_CACHE_DIR", &cache)
            .env("CARGO_TARGET_DIR", &target)
            .env("CARGO_HOME", dir.path().join("cargo-home"))
            .env("CARGO", env!("CARGO"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_WHOLE_BUILDS", "0");
        cmd
    };

    // 1. Checking alpha/src/lib.rs verifies via default lib target without
    //    building the unrelated broken integration test, and records CheckPlan.
    let out = base_cmd()
        .args(["diag", "crates/alpha/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["compiler_check"], "passed", "{val}");
    assert_eq!(val["unverified_files"], serde_json::json!([]), "{val}");

    // 2. Explicitly querying the broken integration test targets that test and
    //    reports its error.
    let out = base_cmd()
        .args(["diag", "crates/alpha/tests/broken_integ.rs", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["compiler_check"], "failed", "{val}");
    assert_eq!(val["errors"], 1, "{val}");

    // 3. Warm `beta` CheckPlan, then edit upstream `alpha/src/lib.rs` to return
    //    `&'static str` and query `crates/beta/src/lib.rs` directly: direct rustc
    //    must detect dirty upstream `alpha`, rebuild `alpha` first, and report
    //    the resulting type error in `beta` via `rustc-direct`!
    let out = base_cmd()
        .args(["diag", "crates/beta/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    write(
        ws.join("crates/alpha/src/lib.rs"),
        "pub fn ok() -> &'static str { \"str\" }\n",
    );
    let out = base_cmd()
        .args(["diag", "--no-fallback", "crates/beta/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        val["mode"], "rustc-direct",
        "chained edit must use rustc-direct: {val}"
    );
    assert!(val["errors"].as_u64().unwrap_or(0) >= 1, "{val}");

    // Restore alpha, then edit `Cargo.toml` -> guard invalidates CheckPlan and
    // automatically falls back to Cargo (`mode == "check"`), then the follow-up
    // edit hits `rustc-direct` again!
    write(
        ws.join("crates/alpha/src/lib.rs"),
        "pub fn ok() -> u32 { 2 }\n",
    );
    write(
        ws.join("crates/beta/Cargo.toml"),
        "[package]\nname='beta'\nversion='0.1.0'\nedition='2021'\ndescription='replan'\n[dependencies]\nalpha={path='../alpha'}\n",
    );
    let out = base_cmd()
        .args(["diag", "crates/beta/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        val["mode"], "check",
        "Cargo.toml change must auto-replan via Cargo: {val}"
    );

    write(
        ws.join("crates/beta/src/lib.rs"),
        "pub fn beta() -> u32 { alpha::ok() + 2 }\n",
    );
    let out = base_cmd()
        .args(["diag", "crates/beta/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        val["mode"], "rustc-direct",
        "post-replan edit must hit rustc-direct: {val}"
    );

    // 4. Inline `#[cfg(test)]` error is caught by `jato diag`!
    write(
        ws.join("crates/beta/src/lib.rs"),
        "pub fn beta() -> u32 { alpha::ok() + 2 }\n#[cfg(test)]\nmod tests { #[test] fn bad() { let _: u32 = \"nope\"; } }\n",
    );
    let out = base_cmd()
        .args(["diag", "crates/beta/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "inline #[cfg(test)] error must fail diag: {out:?}"
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        val["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E0308"),
        "{val}"
    );

    // 5. `jato diag --clippy` catches clippy lints and hits `clippy-direct` on subsequent edits!
    if Command::new(env!("CARGO"))
        .args(["clippy", "--version"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        write(
            ws.join("crates/beta/src/lib.rs"),
            "pub fn beta(flag: bool) -> bool { flag == true }\n",
        );
        let first = base_cmd()
            .args(["diag", "--clippy", "crates/beta/src/lib.rs", "--json"])
            .output()
            .unwrap();
        assert!(first.status.success(), "{first:?}");
        let v1: Value = serde_json::from_slice(&first.stdout).unwrap();
        assert!(
            v1["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"]
                    .as_str()
                    .is_some_and(|c| c.contains("bool_comparison"))),
            "expected clippy::bool_comparison warning: {v1}"
        );
        write(
            ws.join("crates/beta/src/lib.rs"),
            "pub fn beta(flag: bool) -> bool { flag == false }\n",
        );
        let second = base_cmd()
            .args(["diag", "--clippy", "crates/beta/src/lib.rs", "--json"])
            .output()
            .unwrap();
        assert!(second.status.success(), "{second:?}");
        let v2: Value = serde_json::from_slice(&second.stdout).unwrap();
        assert_eq!(
            v2["mode"], "clippy-direct",
            "second clippy diag should hit clippy-direct: {v2}"
        );
        assert!(
            v2["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"]
                    .as_str()
                    .is_some_and(|c| c.contains("bool_comparison"))),
            "{v2}"
        );
    }

    // Verify `diag_direct` and `diag_cargo` telemetry counters both recorded!
    let stats_out = success(base_cmd().args(["stats", "--json"]));
    let stats: Value = serde_json::from_slice(&stats_out.stdout).unwrap();
    assert!(
        stats["counters"]["diag_direct"].as_u64().unwrap_or(0) >= 2,
        "{stats}"
    );
    assert!(
        stats["counters"]["diag_cargo"].as_u64().unwrap_or(0) >= 2,
        "{stats}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn cold_linked_units_publish_their_plans_without_another_writer() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let trace = p.temp.path().join("writer.log");
    success(p.command().env("JATO_LOG", &trace).args(["build", "-q"]));
    let log = fs::read_to_string(trace).unwrap();
    assert!(log.contains("prepared CheckPlan pkg=leaf "), "{log}");
    assert!(log.contains("[index-trim] operation=publish "), "{log}");
    assert!(
        !log.contains("[index-writer] operation=check_plans "),
        "{log}"
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"one:none\n");
    let forced = p.count("index_forced_syncs");
    let trace = p.temp.path().join("gc.log");
    success(p.command().env("JATO_LOG", &trace).arg("gc"));
    let log = fs::read_to_string(trace).unwrap();
    let sync = log
        .lines()
        .find(|line| line.contains("[index-sync]") && line.contains(" reason=forced "))
        .unwrap_or_else(|| panic!("{log}"));
    let field = |prefix: &str| {
        sync.split_whitespace()
            .find_map(|word| word.strip_prefix(prefix))
            .unwrap()
            .parse::<u128>()
            .unwrap()
    };
    let _ = field("readers_cleared=");
    let phases = field("reader_check_us=") + field("env_sync_us=");
    assert!((phases..=phases + 1).contains(&field("sync_us=")), "{sync}");
    assert_eq!(p.count("index_forced_syncs"), forced + 1);
    assert!(p.count("index_syncs") > forced);
    assert_eq!(p.count("index_sync_failures"), 0);
}

fn writer_field(line: &str, name: &str) -> u64 {
    line.split_whitespace()
        .filter_map(|word| word.split_once('='))
        .find_map(|(field, value)| (field == name).then(|| value.parse().unwrap()))
        .unwrap_or_else(|| panic!("missing {name} in {line}"))
}

#[cfg(target_os = "linux")]
#[test]
fn maintenance_free_mdbx_storage_creates_zero_sqlite_or_per_key_lock_files() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let cache = p.temp.path().join("cache");

    // 1. Run builds, edits, restores, and saved-state handoff across two checkouts.
    let trace = p.temp.path().join("writer.log");
    success(p.command().env("JATO_LOG", &trace).args(["build", "-q"]));
    let log = fs::read_to_string(trace).unwrap();
    let publication = log
        .lines()
        .find(|line| {
            line.contains("[index-writer] operation=publish ") && line.ends_with(" committed=true")
        })
        .expect("missing index publication timing");
    let micros = |field: &str| writer_field(publication, field);
    let _ = micros("wait_us");
    assert!(
        micros("commit_us") + micros("sync_us") <= micros("held_us"),
        "{publication}"
    );
    let stats = p.stats();
    let count = |key: &str| stats["counters"][key].as_u64().unwrap_or(0);
    assert!(count("index_writes") > 0);
    assert!(count("index_held_us") >= count("index_publish_us"));
    // Compare these cold publications to their shared totals. Commands
    // nested in watched scripts can contribute unlogged transaction times.
    let mut covered = count("index_trim_us") + count("index_unlink_us");
    for phase in [
        "begin", "claim", "check", "insert", "link", "storage", "commit", "sync",
    ] {
        let field = format!("{phase}_us");
        let traced = log
            .lines()
            .filter(|line| line.contains("[index-writer] ") && line.ends_with(" committed=true"))
            .map(|line| writer_field(line, &field))
            .sum::<u64>();
        let total = count(&format!("index_{field}"));
        assert!(total >= traced, "{field} {total} < {traced}: {log}");
        covered += total;
    }
    assert!(covered <= count("index_held_us"), "{stats}");
    let second = p.temp.path().join("second");
    populate(&second);
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    success(p.command_in(&second).args(["build", "-q"]));
    write(
        second.join("src/main.rs"),
        "fn main() { println!(\"{}-1\", leaf::value()); }\n",
    );
    success(
        p.command_in(&second)
            .env("CARGO_INCREMENTAL", "1")
            .env("JATO_SWEEP_INTERVAL", "0")
            .args(["build", "-q"]),
    );

    // 2. Verify libmdbx + lock-free stamp cache exist and zero SQLite files exist.
    assert!(
        cache.join("index-v3.mdbx").is_file(),
        "index-v3.mdbx missing"
    );
    assert!(
        cache.join("stamps-v3.cache").is_file(),
        "stamps-v3.cache missing"
    );
    for entry in fs::read_dir(&cache).unwrap().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.contains("sqlite"),
            "unexpected sqlite file in cache: {name}"
        );
    }

    // 3. Verify locks/ stays flat: ONLY fixed pool `*.lock` files and `jobs/`.
    let mut lock_entries: Vec<String> = fs::read_dir(cache.join("locks"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    lock_entries.sort();
    for name in &lock_entries {
        assert!(
            name == "jobs" || name.ends_with(".lock"),
            "unexpected per-key file in locks/: {name} (all={lock_entries:?})"
        );
    }

    // 4. Plant legacy v2 SQLite, stamps-v2.cache, and per-key lock files;
    //    normal builds sweep them inline with zero manual `jato gc` call.
    let legacy_db = cache.join("index-v2.sqlite3");
    let legacy_stamps = cache.join("stamps-v1.sqlite3");
    let legacy_stamps_v2 = cache.join("stamps-v2.cache");
    let legacy_lock = cache.join("locks").join("a".repeat(40));
    let legacy_target_lock = cache.join("locks").join("target-0123456789abcdef");
    fs::write(&legacy_db, b"legacy v2 sqlite").unwrap();
    fs::write(&legacy_stamps, b"legacy v1 stamps").unwrap();
    fs::write(&legacy_stamps_v2, b"legacy v2 stamps").unwrap();
    fs::write(&legacy_lock, b"").unwrap();
    fs::write(&legacy_target_lock, b"").unwrap();

    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}-2\", leaf::value()); }\n",
    );
    success(
        p.command()
            .env("JATO_STRAY_GRACE_SECS", "0")
            .args(["build", "-q"]),
    );
    assert!(
        !legacy_db.exists(),
        "legacy index-v2.sqlite3 should auto-clean"
    );
    assert!(
        !legacy_stamps.exists(),
        "legacy stamps-v1.sqlite3 should auto-clean"
    );
    assert!(
        !legacy_stamps_v2.exists(),
        "legacy stamps-v2.cache should auto-clean"
    );
    assert!(
        !legacy_lock.exists(),
        "legacy 40-hex lock file should auto-clean"
    );
    assert!(
        !legacy_target_lock.exists(),
        "legacy target-<hash> lock file should auto-clean"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn saved_state_skips_fast_crates_and_external_cargo_dependencies() {
    if !observes() {
        return;
    }
    let p = Project::new();
    // 1. With a high `JATO_STATE_MIN_MS`, fast crates skip saved state.
    success(
        p.command()
            .env("CARGO_INCREMENTAL", "1")
            .env("JATO_SAVED_STATE", "1")
            .env("JATO_STATE_MIN_MS", "60000")
            .args(["build", "-q"]),
    );
    assert_eq!(
        p.count("state_saved"),
        0,
        "fast crate below JATO_STATE_MIN_MS must skip saved state: {}",
        p.stats()
    );

    // 2. Place a dependency under `$CARGO_HOME/registry/src/fake-reg/ext-0.1.0`
    //    and confirm workspace crates save state while the external dependency
    //    under CARGO_HOME skips saved state even with JATO_STATE_MIN_MS=0.
    let ext_dir = p.temp.path().join("cargo/registry/src/fake-reg/ext-0.1.0");
    write(
        ext_dir.join("Cargo.toml"),
        "[package]\nname = \"ext\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        ext_dir.join("src/lib.rs"),
        "pub fn ext_val() -> u32 { 7 }\n",
    );
    let manifest = fs::read_to_string(p.root.join("Cargo.toml")).unwrap();
    write(
        p.root.join("Cargo.toml"),
        &format!("{manifest}ext = {{ path = \"{}\" }}\n", ext_dir.display()),
    );
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}:{}\", leaf::value(), ext::ext_val()); }\n",
    );
    p.clean();
    success(
        p.command()
            .env("CARGO_INCREMENTAL", "1")
            .env("JATO_SAVED_STATE", "1")
            .env("JATO_STATE_MIN_MS", "0")
            .args(["build", "-q"]),
    );
    // Only workspace crates `leaf` and `app` save state (2); `ext` under
    // `$CARGO_HOME/registry/src/` must NOT save incremental state.
    assert_eq!(
        p.count("state_saved"),
        2,
        "external CARGO_HOME registry crate must skip saved state: {}",
        p.stats()
    );
}

#[test]
fn a_configured_compiler_wrapper_controls_cargo_and_focused_tests() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(p.root.join("tests/spec.rs"), "#[test] fn spec() {}");
    let wrapper = p.root.join("reject");
    write(&wrapper, "#!/bin/sh\necho driver-was-called >&2\nexit 3\n");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let run = || {
        let mut cmd = p.command();
        cmd.env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .args(["test", "-p", "app", "--test", "spec"]);
        cmd
    };
    let reject = |cmd: &mut Command| {
        let result = output_retry_etxtbsy(cmd);
        assert!(!result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("driver-was-called"),
            "{result:?}"
        );
    };
    success(&mut run());
    let before = p.count("direct_test_direct");
    success(&mut run());
    assert_eq!(p.count("direct_test_direct"), before + 1);
    let value = format!("build.rustc-wrapper='{}'", wrapper.display());
    let local = p.root.join(".cargo/config.toml");
    for (config, contents) in [
        (
            local.clone(),
            "[build]\nrustc-wrapper='./reject'".to_string(),
        ),
        (
            p.root.parent().unwrap().join(".cargo/config"),
            value.clone(),
        ),
        (
            p.temp.path().join("cargo/config.toml"),
            value.replace("rustc-wrapper", r#""rustc-\u0077rapper""#),
        ),
    ] {
        write(&config, &contents);
        reject(&mut run());
        reject(
            p.command()
                .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
                .arg("check"),
        );
        success(run().env("RUSTC_WRAPPER", ""));
        fs::remove_file(config).unwrap();
    }
    // A relative wrapper named jato can be a separate program.
    std::os::unix::fs::symlink(&wrapper, p.root.join("jato")).unwrap();
    write(&local, "build.rustc-wrapper='./jato'\n");
    reject(&mut run());
    fs::remove_file(&local).unwrap();
    reject(run().args(["--config", &value]));
    write(p.root.join("more.toml"), &value);
    reject(run().arg("--config=more.toml"));
    // The configuration bytes in this pipe can be read just once.
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = p
            .command()
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .args(["check", "--config=/proc/self/fd/0"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(value.as_bytes())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(!result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("driver-was-called"),
            "{result:?}"
        );
    }
    // Cargo gives the extensionless file priority.
    write(&local, &value);
    write(p.root.join(".cargo/config"), "[build]\njobs=1\n");
    success(&mut run());
}

#[test]
fn a_configured_compiler_wrapper_controls_direct_diagnostics() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    let run = || {
        let mut cmd = p.command();
        cmd.env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .args(["diag", "--json", "-p", "app"]);
        cmd
    };
    success(&mut run());
    success(run().arg("--no-fallback"));
    let wrapper = p.root.join("reject");
    write(&wrapper, "#!/bin/sh\necho driver-was-called >&2\nexit 3\n");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    write(
        p.root.join(".cargo/config.toml"),
        "[build]\nrustc-wrapper='./reject'\n",
    );
    let refused = output_retry_etxtbsy(run().arg("--no-fallback"));
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    let result = output_retry_etxtbsy(&mut run());
    assert!(!result.status.success(), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("driver-was-called")
            || String::from_utf8_lossy(&result.stdout).contains("driver-was-called"),
        "{result:?}"
    );
}

#[test]
fn a_focused_test_must_honor_a_caller_compiler_wrapper() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(p.root.join("tests/spec.rs"), "#[test] fn runs() {}");
    let run = || {
        let mut cmd = p.command();
        cmd.args(["test", "-p", "app", "--test", "spec"]);
        cmd
    };
    success(&mut run());
    success(&mut run());
    let wrapper = p.root.join("my-driver");
    write(&wrapper, "#!/bin/sh\necho caller-driver-ran >&2\nexit 1\n");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    for var in ["RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER"] {
        let failure = output_retry_etxtbsy(run().env(var, &wrapper));
        assert!(!failure.status.success(), "{var} {failure:?}");
        assert!(
            String::from_utf8_lossy(&failure.stderr).contains("caller-driver-ran"),
            "{var} {failure:?}"
        );
    }
    success(run().env("RUSTC_WRAPPER", env!("CARGO_BIN_EXE_jato")));
}

#[test]
fn focused_tests_recheck_inherited_cargo_configuration() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("tests/spec.rs"),
        r#"#[test] fn flags() {assert!(!cfg!(inherited_flags),"saw inherited flags");}"#,
    );
    let run = || {
        let mut cmd = p.command();
        cmd.env("JATO_CACHE_TESTS", "0")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_BUILD_RUSTFLAGS")
            .args(["test", "-p", "app", "--test", "spec"]);
        cmd
    };
    success(&mut run());
    let before = p.count("direct_test_direct");
    success(&mut run());
    assert_eq!(p.count("direct_test_direct"), before + 1);
    for config in [
        p.root.parent().unwrap().join(".cargo/config.toml"),
        p.temp.path().join("cargo/config"),
    ] {
        write(
            &config,
            r#"[build]
rustflags = ["--cfg", "inherited_flags"]"#,
        );
        let failed = output_retry_etxtbsy(&mut run());
        assert!(!failed.status.success(), "{config:?}: {failed:?}");
        assert!(
            String::from_utf8_lossy(&failed.stdout).contains("saw inherited flags"),
            "{failed:?}"
        );
        fs::remove_file(config).unwrap();
        success(&mut run());
    }
    for (key, value) in [
        ("CARGO_BUILD_RUSTC", "no-such-compiler-in-the-path"),
        ("CARGO_BUILD_JOBS", "0"),
    ] {
        let failure = output_retry_etxtbsy(run().env_remove("RUSTC").env(key, value));
        assert!(!failure.status.success(), "{key}: {failure:?}");
    }
}

#[test]
fn diagnostics_recheck_inherited_cargo_configuration() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\nautobins=false\n",
    );
    write(
        p.root.join("src/lib.rs"),
        r#"#[cfg(inherited_flags)] compile_error!("new settings");"#,
    );
    let run = || {
        let mut cmd = p.command();
        cmd.env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_BUILD_RUSTFLAGS")
            .args(["diag", "--json", "src/lib.rs"]);
        cmd
    };
    success(&mut run());
    success(run().arg("--no-fallback"));
    for config in [
        p.root.parent().unwrap().join(".cargo/config"),
        p.temp.path().join("cargo/config.toml"),
    ] {
        write(
            &config,
            r#"[build]
rustflags = ["--cfg", "inherited_flags"]"#,
        );
        let declined = output_retry_etxtbsy(run().arg("--no-fallback"));
        assert_eq!(declined.status.code(), Some(2), "{config:?}: {declined:?}");
        let failed = output_retry_etxtbsy(&mut run());
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        assert!(
            String::from_utf8_lossy(&failed.stdout).contains("new settings"),
            "{failed:?}"
        );
        fs::remove_file(config).unwrap();
        success(&mut run());
    }
}

#[test]
fn the_runner_captures_target_names_before_the_test_creates_one() {
    if !observes() {
        return;
    }
    for parallel in ["0", "2"] {
        let p = Project::new();
        write(
            p.root.join("tests/spec.rs"),
            r##"
#[test]
fn create_target() {
    std::fs::create_dir_all("src/bin").unwrap();
    std::fs::write("src/bin/added.rs",r#"compile_error!("added by test");"#).unwrap();
}"##,
        );
        let run = || {
            p.command()
                .env("JATO_CACHE_TESTS", "0")
                .env("JATO_WHOLE_BUILDS", "0")
                .env("JATO_PARALLEL_TESTS", parallel)
                .args(["test", "-p", "app", "--test", "spec"])
                .output()
                .unwrap()
        };
        let first = run();
        assert!(first.status.success(), "{first:?}");
        assert!(p.root.join("src/bin/added.rs").is_file());
        let second = run();
        assert!(!second.status.success(), "{parallel} {second:?}");
        assert!(
            String::from_utf8_lossy(&second.stderr).contains("added by test"),
            "{second:?}"
        );
    }
}

#[test]
fn a_focused_test_rechecks_cargo_workspace_discovery() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['steps/*']\n",
    );
    write(p.root.join("src/main.rs"), "fn main() {}");
    write(p.root.join("tests/spec.rs"), "#[test] fn works() {}");
    write(p.root.join("tests/next.rs"), "#[test] fn also_works() {}");
    let sibling = p.root.join("steps/sibling");
    let other = p.root.join("steps/other");
    let manifest = "[package]\nname='sibling'\nversion='0.1.0'\nedition='2021'\n";
    write(sibling.join("Cargo.toml"), manifest);
    write(sibling.join("src/lib.rs"), "");
    let run = || {
        let mut cmd = p.command();
        cmd.env("JATO_CACHE_TESTS", "0")
            .args(["test", "-p", "app", "--test", "spec"]);
        cmd
    };
    let reject = || {
        let result = output_retry_etxtbsy(&mut run());
        assert_eq!(result.status.code(), Some(101), "{result:?}");
        assert!(!String::from_utf8_lossy(&result.stdout).contains("works ... ok"));
    };
    success(&mut run());
    let log = p.temp.path().join("next.log");
    success(
        p.command()
            .env("JATO_CACHE_TESTS", "0")
            .env("JATO_LOG", &log)
            .args(["test", "-p", "app", "--test", "next"]),
    );
    let trace = fs::read_to_string(log).unwrap();
    assert!(
        trace.contains("reused verified workspace discovery"),
        "{trace}"
    );
    let direct = p.count("direct_test_direct");
    write(sibling.join("src/lib.rs"), "compile_error!(\"unused\");");
    success(&mut run());
    assert_eq!(p.count("direct_test_direct"), direct + 1);
    let direct = p.count("direct_test_direct");
    write(
        p.root.join("src/main.rs"),
        "compile_error!(\"broken binary\");",
    );
    reject();
    assert_eq!(p.count("direct_test_direct"), direct + 1);
    write(p.root.join("src/main.rs"), "fn main() {}");
    write(sibling.join("Cargo.toml"), "broken =");
    reject();
    write(sibling.join("Cargo.toml"), manifest);
    fs::remove_file(sibling.join("src/lib.rs")).unwrap();
    reject();
    write(sibling.join("src/lib.rs"), "");
    success(&mut run());
    write(other.join("src/lib.rs"), "");
    write(other.join("Cargo.toml"), "broken =");
    reject();
    write(other.join("Cargo.toml"), manifest);
    reject();
    write(
        other.join("Cargo.toml"),
        &manifest.replace("sibling", "other"),
    );
    success(&mut run());
}

#[test]
fn a_focused_test_notices_new_automatic_targets() {
    if !observes() {
        return;
    }
    for path in [
        "src/main.rs",
        "src/bin/tool.rs",
        "src/bin/tool/main.rs",
        "src/lib.rs",
    ] {
        let p = Project::whole();
        let root = p.temp.path().join("discover");
        write(
            root.join("Cargo.toml"),
            "[package]\nname='probe'\nversion='1.0.0'\nedition='2021'\n",
        );
        if path != "src/lib.rs" {
            write(root.join("src/lib.rs"), "");
        }
        if path.ends_with("tool/main.rs") {
            write(root.join("src/bin/tool/unused"), "");
        }
        write(root.join("tests/spec.rs"), "#[test] fn passes() {}");
        let run = || {
            p.command_in(&root)
                .env("JATO_CACHE_TESTS", "0")
                .args(["test", "-p", "probe", "--test", "spec"])
                .output()
                .unwrap()
        };
        let first = run();
        assert!(first.status.success(), "{first:?}");
        let before = p.count("direct_test_direct");
        assert!(run().status.success());
        assert_eq!(p.count("direct_test_direct"), before + 1, "{path}");
        let new = root.join(path);
        write(&new, r#"compile_error!("new target reached");"#);
        make_old(&new);
        for _ in 0..2 {
            let result = run();
            assert!(!result.status.success(), "{path} {result:?}");
            assert!(
                String::from_utf8_lossy(&result.stderr).contains("new target reached"),
                "{path} {result:?}"
            );
        }
    }
}

#[test]
fn a_focused_test_cannot_inherit_a_dependency_version_exception() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let manifest = p.root.join("leaf/Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    write(
        p.root.join("tests/spec.rs"),
        "#[test] fn runs() { let _ = leaf::value(); }",
    );
    let run = |opts: &[&str]| {
        p.command()
            .env("JATO_CACHE_TESTS", "0")
            .args(["test", "-p", "app", "--test", "spec"])
            .args(opts)
            .output()
            .unwrap()
    };
    assert!(run(&[]).status.success());
    let before = p.count("direct_test_direct");
    assert!(run(&[]).status.success());
    assert_eq!(p.count("direct_test_direct"), before + 1);
    write(
        &manifest,
        &text.replace("[package]", "[package]\nrust-version='1.230'"),
    );
    make_old(&manifest);
    assert!(run(&["--ignore-rust-version"]).status.success());
    let ordinary = run(&[]);
    assert!(!ordinary.status.success(), "{ordinary:?}");
    assert!(String::from_utf8_lossy(&ordinary.stderr).contains("1.230"));
}

#[cfg(target_os = "linux")]
#[test]
fn focused_tests_skip_unrelated_plan_inputs_when_ranking() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let root = p.temp.path().join("ranking");
    write(
        root.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='1.0.0'\nedition='2021'\n",
    );
    write(root.join("src/lib.rs"), "");
    let other = root.join("tests/other.rs");
    let test = "#[test] fn passes() {}";
    write(&other, test);
    write(root.join("tests/selected.rs"), test);
    let run = |name: &str| {
        success(
            p.command_in(&root)
                .env("JATO_CACHE_TESTS", "0")
                .args(["test", "-p", "probe", "--test", name]),
        )
    };
    run("other");
    run("selected");
    let direct = p.count("direct_test_direct");
    // Make sure an accidental ranking read cannot use a previous stamp.
    write(&other, "#[test] fn edited() { panic!(\"unrelated\"); }");
    let mut watch = inotify::Inotify::init().unwrap();
    watch
        .watches()
        .add(&other, inotify::WatchMask::OPEN)
        .unwrap();
    run("selected");
    assert_eq!(p.count("direct_test_direct"), direct + 1);
    let mut buf = [0; 1024];
    match watch.read_events(&mut buf) {
        Ok(events) => assert_eq!(events.count(), 0, "opened another test's source"),
        Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
    }
    let failed = p
        .command_in(&root)
        .env("JATO_CACHE_TESTS", "0")
        .args(["test", "-p", "probe", "--test", "other"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stdout).contains("unrelated"));
}

#[test]
fn direct_test_patterns_must_reach_other_harnesses_after_a_failure() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let root = p.temp.path().join("pattern");
    write(
        root.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='1.0.0'\nedition='2021'\n",
    );
    write(root.join("src/lib.rs"), "");
    for name in ["spec1", "spec2"] {
        write(
            root.join(format!("tests/{name}.rs")),
            &format!(r#"#[test] fn runs() {{ panic!("{name} failed"); }}"#),
        );
    }
    let run = || {
        p.command_in(&root)
            .env("JATO_CACHE_TESTS", "1")
            .env("JATO_PARALLEL_TESTS", "0")
            .args(["test", "-p", "probe", "--test", "spec*"])
            .output()
            .unwrap()
    };
    // With Cargo's fail-fast behavior only one program reaches the
    // runner. Fixing that one still leaves another failing program.
    let first = run();
    assert!(!first.status.success());
    let out = String::from_utf8_lossy(&first.stdout);
    let (fixed, other) = if out.contains("spec1 failed") {
        ("spec1", "spec2")
    } else {
        assert!(out.contains("spec2 failed"), "{first:?}");
        ("spec2", "spec1")
    };
    write(
        root.join(format!("tests/{fixed}.rs")),
        "#[test] fn runs() {}",
    );
    let second = run();
    assert!(!second.status.success(), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stdout).contains(&format!("{other} failed")),
        "{second:?}"
    );
}

#[test]
fn direct_tests_do_not_bypass_cargo_option_validation() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let root = p.temp.path().join("options");
    write(
        root.join("Cargo.toml"),
        r#"[package]
name = "probe"
version = "1.0.0"
edition = "2021"
[profile.test]
debug-assertions = false
[profile.dev]
debug-assertions = true
"#,
    );
    write(
        root.join("src/lib.rs"),
        r#"#[test] fn check() { println!("debug={}", cfg!(debug_assertions)); }"#,
    );
    let run = |opts: &[&str]| {
        p.command_in(&root)
            .env("JATO_CACHE_TESTS", "0")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("CARGO_PROFILE_TEST_DEBUG_ASSERTIONS")
            .env_remove("CARGO_PROFILE_DEV_DEBUG_ASSERTIONS")
            .args(["test", "-p", "probe", "--lib"])
            .args(opts)
            .args(["--", "--nocapture"])
            .output()
            .unwrap()
    };
    for flags in [&[][..], &["--profile", "dev"], &["--profile", "test"], &[]] {
        let result = run(flags);
        let out = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success(), "{flags:?} {result:?}");
        assert!(
            out.contains(if flags.ends_with(&["dev"]) {
                "debug=true"
            } else {
                "debug=false"
            }),
            "{flags:?} {out}"
        );
    }
    for flags in [
        &["--color", "invalid"][..],
        &["--jobs", "0"],
        &["--profile", "dev", "--profile", "test"],
    ] {
        let result = run(flags);
        assert!(!result.status.success(), "{flags:?} {result:?}");
        assert!(!String::from_utf8_lossy(&result.stdout).contains("debug="));
    }
    // Preserve the profile and test stem. A second Cargo selection
    // can refresh the plan without replacing the old default binding.
    let path = root.join("Cargo.toml");
    let original = fs::read_to_string(&path).unwrap();
    write(
        &path,
        &original.replace("[package]", "[package]\nrust-version = '1.230'"),
    );
    assert!(run(&["--ignore-rust-version"]).status.success());
    let checked = run(&[]);
    assert!(!checked.status.success(), "{checked:?}");
    assert!(String::from_utf8_lossy(&checked.stderr).contains("1.230"));
}

#[test]
fn a_direct_test_needs_the_requested_feature_set_and_exact_target_name() {
    if !observes() {
        return;
    }
    for compile_only in [false, true] {
        let p = Project::whole();
        let root = p.temp.path().join("selector");
        write(
            root.join("Cargo.toml"),
            r#"[package]
name = "probe"
version = "1.0.0"
edition = "2021"
[features]
green = []
[[test]]
name = "gated"
path = "tests/gated.rs"
required-features = ["green"]
"#,
        );
        write(root.join("src/lib.rs"), "");
        write(
            root.join("tests/dry-run.rs"),
            r#"#[test]
fn color() {
    println!("green={}", cfg!(feature = "green"));
    assert!(cfg!(feature = "green"));
}"#,
        );
        write(root.join("tests/gated.rs"), "#[test] fn runs() {}");
        let run = |name: &str| {
            let mut cmd = p.command_in(&root);
            cmd.env("JATO_CACHE_TESTS", "0")
                .env_remove("RUSTFLAGS")
                .env_remove("CARGO_ENCODED_RUSTFLAGS")
                .args(["test", "-p", "probe", "--test", name]);
            cmd
        };
        let mut green = run("dry-run");
        green.args(["--features", "green"]);
        if compile_only {
            green.arg("--no-run");
        }
        success(&mut green);
        let unknown = run("dry_run").output().unwrap();
        assert!(!unknown.status.success());
        let stderr = String::from_utf8_lossy(&unknown.stderr);
        assert!(
            stderr.contains("dry_run") && stderr.contains("no test target"),
            "{stderr}"
        );
        // Cargo has only ever built this test with the feature enabled.
        // Even a unique plan with a matching rustc crate name is insufficient.
        for _ in 0..2 {
            let result = run("dry-run").args(["--", "--nocapture"]).output().unwrap();
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(stdout.contains("green=false"), "{stdout}");
            assert!(!result.status.success());
        }
        let again = || success(run("dry-run").args(["--features", "green", "--", "--nocapture"]));
        again();
        let before = p.count("direct_test_direct");
        assert!(String::from_utf8_lossy(&again().stdout).contains("green=true"));
        assert_eq!(p.count("direct_test_direct"), before + 1);
        success(run("gated").args(["--features", "green"]));
        let disabled = run("gated").output().unwrap();
        assert!(!disabled.status.success());
        assert!(String::from_utf8_lossy(&disabled.stderr).contains("green"));
    }
}

#[test]
fn implicit_test_selection_must_include_every_default_member() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let root = p.temp.path().join("defaults");
    for name in ["aaa", "zzz"] {
        let package = root.join(name);
        let custom = if name == "zzz" {
            r#"[[test]]
name = "spec"
path = "tests/spec.rs"
harness = false
"#
        } else {
            ""
        };
        write(
            package.join("Cargo.toml"),
            &format!(
                r#"[package]
name = "{name}"
version = "1.0.0"
edition = "2021"
{custom}"#
            ),
        );
        write(package.join("src/lib.rs"), "");
    }
    write(
        root.join("aaa/tests/spec.rs"),
        r#"#[test] fn runs() { println!("first harness ran"); }"#,
    );
    write(
        root.join("zzz/tests/spec.rs"),
        r#"fn main() { eprintln!("second harness ran"); std::process::exit(1); }"#,
    );
    let run = |flags: &[&str]| {
        p.command_in(&root)
            .env("JATO_CACHE_TESTS", "0")
            .args(["test", "-q"])
            .args(flags)
            .args(["--test", "spec", "--", "--nocapture"])
            .output()
            .unwrap()
    };
    for package in [
        "",
        "[package]\nname = 'root'\nversion = '1.0.0'\nedition = '2021'\n",
    ] {
        write(
            root.join("Cargo.toml"),
            &format!(
                r#"[workspace]
members = ["aaa", "zzz"]
default-members = ["aaa", "zzz"]
resolver = "2"
{package}"#
            ),
        );
        write(root.join("src/lib.rs"), "");
        // Prime the successful harness alone. The other member has
        // harness = false and has no ordinary rustc test plan.
        let first = run(&["-p", "aaa"]);
        assert!(first.status.success(), "{first:?}");
        for _ in 0..2 {
            let both = run(&[]);
            assert!(!both.status.success(), "{both:?}");
            assert!(
                String::from_utf8_lossy(&both.stdout).contains("first harness ran"),
                "{both:?}"
            );
            assert!(
                String::from_utf8_lossy(&both.stderr).contains("second harness ran"),
                "{both:?}"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn direct_exec_skips_second_cargo_for_run_and_single_target_test() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let setup_files = |root: &Path| {
        write(
            root.join("build.rs"),
            r#"fn main() {
    println!("cargo:rustc-env=DIRECT_BUILD_VAL=baked42");
}
"#,
        );
        write(
            root.join("src/lib.rs"),
            r#"/// ```
/// assert_eq!(app::doctest_val(), 99);
/// ```
pub fn doctest_val() -> u32 { 99 }
"#,
        );
        write(
            root.join("src/main.rs"),
            r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--fail") {
        std::process::exit(17);
    }
    println!(
        "pkg={} mdir={} build={} cwd={} args={}",
        std::env::var("CARGO_PKG_NAME").unwrap_or_default(),
        std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default(),
        std::env::var("DIRECT_BUILD_VAL").unwrap_or_default(),
        std::env::current_dir().unwrap().display(),
        args.join(","),
    );
}
"#,
        );
        write(
            root.join("tests/it.rs"),
            r#"#[test]
fn env_and_bin_work() {
    let mdir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let cwd = std::env::current_dir().unwrap().display().to_string();
    assert_eq!(mdir, cwd);
    assert_eq!(std::env::var("DIRECT_BUILD_VAL").unwrap(), "baked42");
    let bin = env!("CARGO_BIN_EXE_app");
    let out = std::process::Command::new(bin)
        .args(["from-it"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("args=from-it"), "{text}");
}

#[test]
fn other_case() {
    assert_eq!(1 + 1, 2);
}
"#,
        );
    };
    setup_files(&p.root);

    // 1. Cold `jato run -q -- a b`: 1 watched build + direct exec (no 2nd Cargo!).
    let canon_root = fs::canonicalize(&p.root).unwrap();
    let trace = p.temp.path().join("direct.log");
    let out = success(
        p.command()
            .env("JATO_LOG", &trace)
            .args(["run", "-q", "--", "a", "b"]),
    );
    let log = fs::read_to_string(trace).unwrap();
    let (_, tail) = log
        .rsplit_once("whole-build recording ")
        .unwrap_or_else(|| panic!("{log}"));
    assert!(
        !tail.contains("[index-writer] operation=check_plans "),
        "{tail}"
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!(
            "pkg=app mdir={} build=baked42 cwd={} args=a,b",
            canon_root.display(),
            canon_root.display()
        )),
        "unexpected jato run stdout: {text}"
    );
    assert_eq!(
        p.count("direct_exec"),
        1,
        "cold jato run should direct-exec after ready(): {}",
        p.stats()
    );

    // 2. Non-zero exit status propagates faithfully via direct exec.
    let fail = p
        .command()
        .args(["run", "-q", "--", "--fail"])
        .output()
        .unwrap();
    assert_eq!(fail.status.code(), Some(17));
    assert_eq!(p.count("direct_exec"), 2, "{}", p.stats());

    // 3. Running from a subdirectory of the package preserves caller cwd while keeping CARGO_MANIFEST_DIR.
    let subdir = p.root.join("src");
    let canon_sub = fs::canonicalize(&subdir).unwrap();
    let sub_out = success(
        p.command()
            .current_dir(&subdir)
            .args(["run", "-q", "--", "sub"]),
    );
    let sub_text = String::from_utf8_lossy(&sub_out.stdout);
    assert!(
        sub_text.contains(&format!(
            "pkg=app mdir={} build=baked42 cwd={} args=sub",
            canon_root.display(),
            canon_sub.display()
        )),
        "unexpected subdir jato run stdout: {sub_text}"
    );
    assert_eq!(p.count("direct_exec"), 3, "{}", p.stats());

    // 4. Whole-build cache HIT in a copied checkout relocates env & skips Cargo completely!
    let copy = p.temp.path().join("direct-copy");
    populate(&copy);
    setup_files(&copy);
    if p.root.join("Cargo.lock").is_file() {
        fs::copy(p.root.join("Cargo.lock"), copy.join("Cargo.lock")).unwrap();
    }
    let canon_copy = fs::canonicalize(&copy).unwrap();
    let copy_out = success(p.command_in(&copy).args(["run", "-q", "--", "reloc"]));
    let copy_text = String::from_utf8_lossy(&copy_out.stdout);
    assert!(
        copy_text.contains(&format!(
            "pkg=app mdir={} build=baked42 cwd={} args=reloc",
            canon_copy.display(),
            canon_copy.display()
        )),
        "relocated jato run stdout: {copy_text}"
    );
    assert_eq!(p.count("direct_exec"), 4, "{}", p.stats());

    // 5. Single-target `jato test --test it` skips 2nd Cargo and caches via tests_cache!
    let t1 = success(
        p.command()
            .args(["test", "--test", "it", "env_and_bin_work"]),
    );
    let t1_out = String::from_utf8_lossy(&t1.stdout);
    let t1_err = String::from_utf8_lossy(&t1.stderr);
    assert!(t1_out.contains("test env_and_bin_work ... ok"), "{t1_out}");
    assert!(t1_err.contains("Running tests/it.rs"), "{t1_err}");
    assert_eq!(p.count("direct_exec"), 5, "{}", p.stats());
    assert_eq!(p.count("test_miss"), 1, "{}", p.stats());

    // 6. Repeat `jato test --test it` hits BOTH whole-build cache AND test cache with 0 Cargo!
    let t2 = success(
        p.command()
            .args(["test", "--test", "it", "env_and_bin_work"]),
    );
    assert!(
        String::from_utf8_lossy(&t2.stdout).contains("test env_and_bin_work ... ok"),
        "{}",
        String::from_utf8_lossy(&t2.stdout)
    );
    assert_eq!(p.count("direct_exec"), 6, "{}", p.stats());
    assert_eq!(p.count("test_hit"), 1, "{}", p.stats());

    // 7. Relocated single-target `jato test --test it` in copied checkout works with CARGO_BIN_EXE_app!
    let t3 = success(
        p.command_in(&copy)
            .args(["test", "--test", "it", "env_and_bin_work"]),
    );
    assert!(
        String::from_utf8_lossy(&t3.stdout).contains("test env_and_bin_work ... ok"),
        "{}",
        String::from_utf8_lossy(&t3.stdout)
    );
    assert_eq!(p.count("direct_exec"), 7, "{}", p.stats());

    // 8. Bare `jato test` (no target selector) MUST still run doctests via Cargo!
    let all = success(p.command().args(["test"]));
    let all_err = String::from_utf8_lossy(&all.stderr);
    assert!(
        all_err.contains("Doc-tests app"),
        "bare `jato test` must not skip doctests: stderr={all_err}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn diag_handles_build_script_rustc_env_and_sibling_worktree_merge() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let repo = dir.path().join("repo");
    let wt2 = dir.path().join("wt2");
    let jato = env!("CARGO_BIN_EXE_jato");

    write(
        repo.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/db\", \"crates/app\"]\n",
    );
    write(
        repo.join("crates/db/Cargo.toml"),
        "[package]\nname = \"db\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo.join("crates/db/build.rs"),
        "fn main() {\n    println!(\"cargo:rustc-env=DB_BUILD_TABLES=users posts\");\n}\n",
    );
    write(
        repo.join("crates/db/src/lib.rs"),
        "pub const TABLES: &str = env!(\"DB_BUILD_TABLES\");\npub fn count() -> usize { TABLES.len() }\n",
    );
    write(
        repo.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndb = { path = \"../db\" }\n[[test]]\nname = \"bdd\"\npath = \"tests/bdd.rs\"\nharness = false\n",
    );
    write(
        repo.join("crates/app/src/lib.rs"),
        "pub fn run() -> usize { db::count() + 1 }\n",
    );
    write(
        repo.join("crates/app/tests/bdd.rs"),
        "fn main() { assert!(app::run() > 0); }\n",
    );

    // Initialize git repo + sibling worktree sharing `.git`.
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test"],
        &["add", "."],
        &["commit", "-q", "-m", "init"],
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    ] {
        success(Command::new("git").current_dir(&repo).args(args));
    }

    let cmd_in = |ws: &Path| {
        let mut c = Command::new(jato);
        c.current_dir(ws)
            .env("CARGO_TARGET_DIR", ws.join("target"))
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_WHOLE_BUILDS", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env_remove("DB_BUILD_TABLES");
        c
    };

    // 1. Warm CheckPlans in `repo` via `jato check --workspace --all-targets`.
    success(cmd_in(&repo).args(["check", "--workspace", "--all-targets"]));

    // 2. Edit `db/src/lib.rs` (which uses `env!("DB_BUILD_TABLES")` from `build.rs`
    //    `cargo:rustc-env=`) and run `jato diag` -> MUST hit `rustc-direct`, NOT
    //    fall back to Cargo!
    write(
        repo.join("crates/db/src/lib.rs"),
        "pub const TABLES: &str = env!(\"DB_BUILD_TABLES\");\npub fn count() -> usize { TABLES.len() + 2 }\n",
    );
    let out = cmd_in(&repo)
        .args([
            "diag",
            "crates/db/src/lib.rs",
            "crates/app/src/lib.rs",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        val["mode"], "rustc-direct",
        "cargo:rustc-env= must not invalidate direct CheckPlan: {val}"
    );
    assert!(val.get("fallback_reason").is_none(), "{val}");

    // 3. Create an untracked Cargo target dir (`target-lint` with `CACHEDIR.TAG`)
    //    holding a generated `.rs` file inside `wt2`, and edit `crates/app/src/lib.rs`
    //    -> bare `jato diag --json` must ignore `target-lint/` and hit `rustc-direct`
    //    using the sibling `SCOPE_REPO` CheckPlan!
    write(
        wt2.join("target-lint/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    write(
        wt2.join("target-lint/debug/build/fake/out/gen.rs"),
        "pub fn ignored() {}\n",
    );
    write(
        wt2.join("crates/app/src/lib.rs"),
        "pub fn run() -> usize { db::count() + 10 }\n",
    );
    let out = cmd_in(&wt2).args(["diag", "--json"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        val["mode"], "rustc-direct",
        "sibling worktree with untracked target-lint/ must inherit REPO plan directly: {val}"
    );

    // 4. Stale workspace plan in `wt2` vs newer matching `SCOPE_REPO` plan in `repo`:
    //    warm `wt2` workspace plan on old `Cargo.toml`, then update `Cargo.toml` comment
    //    in BOTH `repo` and `wt2`, rebuild in `repo` (updating `SCOPE_REPO`), and run
    //    `jato diag` in `wt2` -> must prefer the valid `SCOPE_REPO` plan over `wt2`'s
    //    stale `SCOPE_WORKSPACE` plan and hit `rustc-direct`!
    success(cmd_in(&wt2).args(["check", "-p", "app"]));
    let updated_toml =
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/db\", \"crates/app\"]\n# merged main\n";
    write(repo.join("Cargo.toml"), updated_toml);
    write(wt2.join("Cargo.toml"), updated_toml);
    success(cmd_in(&repo).args(["check", "--workspace", "--all-targets"]));
    let out = cmd_in(&wt2)
        .args(["diag", "crates/app/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        val["mode"], "rustc-direct",
        "stale workspace plan must merge with valid sibling REPO plan: {val}"
    );

    // 5. Real `build.rs` change triggers fallback with `fallback_reason` reported in JSON.
    write(
        repo.join("crates/db/build.rs"),
        "fn main() {\n    println!(\"cargo:rustc-env=DB_BUILD_TABLES=users posts items\");\n}\n",
    );
    let skipped = cmd_in(&repo)
        .args(["diag", "--no-fallback", "crates/db/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert_eq!(skipped.status.code(), Some(2), "{skipped:?}");
    let skipped: Value = serde_json::from_slice(&skipped.stdout).unwrap();
    assert_eq!(skipped["compiler_check"], "incomplete");
    assert_eq!(skipped["fallback_reason"], "structural guard file changed");
    assert_eq!(skipped["guard_path"], "crates/db/build.rs", "{skipped}");
    assert_eq!(skipped["guard_package"], "db", "{skipped}");
    assert_eq!(skipped["guard_crate"], "db", "{skipped}");
    assert_eq!(skipped["guard_target_kind"], "lib", "{skipped}");
    let text = cmd_in(&repo)
        .args([
            "diag",
            "--no-fallback",
            "--errors-only",
            "crates/db/src/lib.rs",
        ])
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(2), "{text:?}");
    assert!(
        String::from_utf8_lossy(&text.stderr)
            .contains("crates/db/build.rs for package db (lib db)"),
        "{text:?}"
    );
    let out = cmd_in(&repo)
        .args(["diag", "crates/db/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = success(cmd_in(&repo).arg("why"));
    let report = String::from_utf8(report.stdout).unwrap();
    assert!(
        report
            .contains("Cargo fallback: structural guard file changed package=db crate=db kind=lib"),
        "{report}"
    );
    assert!(!report.contains("users posts items"), "{report}");
    assert_eq!(val["guard_path"], "crates/db/build.rs", "{val}");
    assert_eq!(val["mode"], "check", "{val}");
    assert_eq!(
        val["fallback_reason"], "structural guard file changed",
        "{val}"
    );
}

#[test]
fn diag_primary_package_marker_follows_the_selected_package_after_an_edit() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let work = p.temp.path().join("workspace");
    write(
        work.join("Cargo.toml"),
        "[workspace]\nresolver='2'\nmembers=['app','dep']\n",
    );
    write(
        work.join("app/Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ndep={path='../dep'}\n",
    );
    write(
        work.join("dep/Cargo.toml"),
        "[package]\nname='dep'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(work.join("app/src/lib.rs"), "pub use dep::N;\n");
    let dep = work.join("dep/src/lib.rs");
    write(&dep, "pub const N: usize = 0;\n");
    let cmd = || {
        let mut c = p.command_in(&work);
        c.env_remove("CARGO_PRIMARY_PACKAGE");
        c
    };
    success(cmd().args(["check", "-p", "app"]));
    write(
        &dep,
        r#"pub const N: usize = if option_env!("CARGO_PRIMARY_PACKAGE").is_some() { 1 } else { 0 };
pub const CHECK: [u8; 0] = [0; N];"#,
    );
    for selection in [&["-p", "dep"][..], &["dep/src/lib.rs"][..]] {
        let output = cmd()
            .args(["diag", "--no-fallback", "--json"])
            .args(selection)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["mode"], "rustc-direct", "{report}");
        assert!(report.to_string().contains("E0308"), "{report}");
    }
    let output = success(cmd().args(["diag", "--no-fallback", "--json", "-p", "app"]));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["mode"], "rustc-direct", "{report}");
}

#[test]
fn configured_primary_package_marker_reaches_edited_dependencies() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let work = p.temp.path().join("configured");
    write(
        work.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ndep={path='dep'}\n",
    );
    write(
        work.join("dep/Cargo.toml"),
        "[package]\nname='dep'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        work.join(".cargo/config.toml"),
        "env.CARGO_PRIMARY_PACKAGE = {value='configured', force=true}\n",
    );
    write(work.join("src/lib.rs"), "pub use dep::N;\n");
    let dep = work.join("dep/src/lib.rs");
    write(&dep, "pub const N: usize = 0;\n");
    let cmd = || {
        let mut c = p.command_in(&work);
        c.env_remove("CARGO_PRIMARY_PACKAGE")
            .env("JATO_DIRECT_TEST", "1")
            .env("JATO_WHOLE_BUILDS", "1");
        c
    };
    success(cmd().arg("check"));
    success(cmd().args(["test", "--lib"]));
    write(
        &dep,
        r#"pub const N: usize = option_env!("CARGO_PRIMARY_PACKAGE").is_some() as usize;
pub const CHECK: [u8; 0] = [0; N];"#,
    );
    let direct = cmd()
        .args(["diag", "--no-fallback", "--json", "-p", "app"])
        .output()
        .unwrap();
    assert_eq!(direct.status.code(), Some(2), "{direct:?}");
    let report: Value = serde_json::from_slice(&direct.stdout).unwrap();
    assert_eq!(
        report["fallback_reason"], "Cargo must resolve the configured package environment",
        "{report}"
    );
    for args in [&["diag", "--json", "-p", "app"][..], &["test", "--lib"][..]] {
        let out = cmd().args(args).output().unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("E0308")
                || String::from_utf8_lossy(&out.stderr).contains("E0308"),
            "{out:?}"
        );
    }
}

#[test]
fn direct_test_primary_package_marker_preserves_cargo_and_script_values() {
    if !observes() {
        return;
    }
    for expected in ["1", "script"] {
        let p = Project::new();
        if expected == "script" {
            write(
                p.root.join("build.rs"),
                r#"fn main() {println!("cargo:rustc-env=CARGO_PRIMARY_PACKAGE=script");}"#,
            );
        }
        let src = p.root.join("src/lib.rs");
        write(&src, "#[test] fn marker() {}\n");
        let test = || {
            let mut c = p.command();
            c.env_remove("CARGO_PRIMARY_PACKAGE")
                .env("JATO_DIRECT_TEST", "1")
                .env("JATO_WHOLE_BUILDS", "1")
                .args(["test", "--lib", "--", "--nocapture"]);
            c
        };
        success(&mut test());
        let before = p.count("direct_test_direct");
        write(
            &src,
            r#"#[test] fn marker() {
            println!("package={}", option_env!("CARGO_PRIMARY_PACKAGE").unwrap_or("missing"));
            assert!(option_env!("CARGO_PRIMARY_PACKAGE").is_none());
        }"#,
        );
        let output = test().output().unwrap();
        assert_eq!(output.status.code(), Some(101), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("package={expected}")),
            "{output:?}"
        );
        assert_eq!(p.count("direct_test_direct"), before + 1);
    }
}

#[test]
fn diag_compares_shared_script_inputs_against_each_plan() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::new();
    let work = p.temp.path().join("workspace");
    write(
        work.join("Cargo.toml"),
        "[workspace]\nresolver='2'\nmembers=['first','second']\n",
    );
    let input = work.join("shared/data");
    write(&input, "before");
    for name in ["first", "second"] {
        let dir = work.join(name);
        write(
            dir.join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(
            dir.join("src/lib.rs"),
            r#"pub const VALUE: &str = env!("VALUE");"#,
        );
        write(
            dir.join("build.rs"),
            r#"
fn main() {
    let mut value = String::new();
    for entry in std::fs::read_dir("../shared").unwrap() {
        value += &std::fs::read_to_string(entry.unwrap().path()).unwrap();
    }
    println!("cargo:rerun-if-changed=../shared");
    println!("cargo:rustc-env=VALUE={value}");
}"#,
        );
    }
    git(&work, &["init", "-q"]);
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "initial"]);
    let cmd = || p.command_in(&work);
    success(cmd().args(["check", "-p", "first"]));
    write(&input, "after");
    success(cmd().args(["check", "-p", "second"]));
    let verify = |pkg: &str, valid: bool| {
        let output = cmd()
            .args(["diag", "--no-fallback", "--json", "-p", pkg])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if valid { 0 } else { 2 }),
            "{output:?}"
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        if valid {
            assert_eq!(report["mode"], "rustc-direct", "{report}");
        } else {
            assert_eq!(
                report["fallback_reason"], "structural guard file changed",
                "{report}"
            );
            assert_eq!(report["guard_package"], pkg, "{report}");
        }
    };
    verify("first", false);
    verify("second", true);
    write(&input, "before");
    verify("first", true);
    verify("second", false);
    write(work.join("shared/extra"), "");
    verify("first", false);
}

#[test]
fn diag_recovers_the_first_plan_from_a_fresh_artifact_after_an_unrelated_lock_change() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::new();
    let a = p.temp.path().join("first");
    let b = p.temp.path().join("second");
    write(
        a.join("Cargo.toml"),
        "[workspace]\nresolver='2'\nmembers=['tiny','other']\n",
    );
    for name in ["tiny", "other"] {
        write(
            a.join(name).join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(
            a.join(name).join("src/lib.rs"),
            "pub fn answer() -> usize { 42 }\n",
        );
    }
    // cargo check emits zero-length metadata for these binaries.
    // Each target still needs its own plan after a fresh fallback.
    for name in ["one", "two", "three"] {
        write(a.join(format!("tiny/src/bin/{name}.rs")), "fn main() {}\n");
    }
    success(
        Command::new(env!("CARGO"))
            .current_dir(&a)
            .arg("generate-lockfile"),
    );
    git(&a, &["init", "-q"]);
    git(&a, &["add", "Cargo.toml", "Cargo.lock", "tiny", "other"]);
    git(&a, &["commit", "-qm", "initial"]);
    git(
        &a,
        &["worktree", "add", "-q", "--detach", b.to_str().unwrap()],
    );
    let check = ["check", "-p", "tiny", "--locked", "-q"];
    success(p.command_in(&a).args(check));
    // The second target already contains a fresh artifact, but this cache
    // has no local plan for it and no variant under the new lockfile.
    success(
        p.command_in(&b)
            .env("JATO_CACHE_DIR", p.temp.path().join("other-cache"))
            .args(check),
    );
    write(
        b.join("other/Cargo.toml"),
        "[package]\nname='other'\nversion='0.1.1'\nedition='2021'\n",
    );
    success(
        Command::new(env!("CARGO"))
            .current_dir(&b)
            .arg("generate-lockfile"),
    );
    let direct = ["diag", "--json", "--no-fallback", "-p", "tiny"];
    let first = p.command_in(&b).args(direct).output().unwrap();
    assert_eq!(first.status.code(), Some(2), "{first:?}");
    let log = p.temp.path().join("refresh.log");
    let fallback = success(
        p.command_in(&b)
            .env("JATO_LOG", &log)
            .args(["diag", "--json", "-p", "tiny"]),
    );
    let report: Value = serde_json::from_slice(&fallback.stdout).unwrap();
    assert_eq!(
        report["fallback_reason"], "no recorded CheckPlan",
        "{report}"
    );
    let trace = fs::read_to_string(log).unwrap();
    assert!(!trace.contains("[tiny] stored:"), "{trace}");
    let second = success(p.command_in(&b).args(direct));
    let report: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(report["mode"], "rustc-direct", "{report}");
    assert_eq!(
        report["targets_checked"].as_array().unwrap().len(),
        4,
        "the direct run must cover the library and every binary: {report}"
    );
    for name in ["one", "two", "three"] {
        let out = success(p.command_in(&b).args([
            "diag",
            "--json",
            "--no-fallback",
            &format!("tiny/src/bin/{name}.rs"),
        ]));
        let single: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(single["mode"], "rustc-direct", "{single}");
    }
}

#[test]
fn diag_refreshes_fresh_workspace_plans_in_bounded_batches() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::new();
    let work = p.temp.path().join("workspace");
    let manifest = "[workspace]\nresolver='2'\nmembers=['leaf*']\n";
    write(work.join("Cargo.toml"), manifest);
    for i in 0..17 {
        let name = format!("leaf{i}");
        write(
            work.join(&name).join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n"),
        );
        write(work.join(name).join("src/lib.rs"), "pub fn leaf() {}");
    }
    git(&work, &["init", "-q"]);
    git(&work, &["add", "."]);
    git(&work, &["commit", "-qm", "initial"]);
    let cmd = || p.command_in(&work);
    success(cmd().args(["check", "--workspace", "-q"]));
    // A guard changed, but Cargo has no new compiler invocations. Each
    // verified rmeta still has to refresh the plan in this checkout.
    write(
        work.join("Cargo.toml"),
        &format!("{manifest}[workspace.metadata]\niteration=1\n"),
    );
    let diag = ["diag", "--no-fallback", "--workspace", "--json"];
    let before = cmd().args(diag).output().unwrap();
    assert_eq!(before.status.code(), Some(2), "{before:?}");
    let log = p.temp.path().join("refresh.log");
    success(
        cmd()
            .env("JATO_LOG", &log)
            .args(["diag", "--check", "--workspace", "--json"]),
    );
    let report = fs::read_to_string(log).unwrap();
    let after = success(cmd().args(diag));
    let result: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_eq!(result["mode"], "rustc-direct", "{result}");
    let writes = report
        .matches("[index-writer] operation=check_plans ")
        .count();
    assert_eq!(writes, 2, "{report}");
}

#[test]
fn file_diagnostics_require_a_valid_cargo_workspace_even_on_a_verdict_hit() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let sibling = p.root.join("steps/sibling");
    let manifest = "[package]\nname='sibling'\nversion='0.1.0'\nedition='2021'\n";
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['steps/*']\n",
    );
    write(p.root.join("src/main.rs"), "fn main() {}");
    write(sibling.join("Cargo.toml"), manifest);
    write(sibling.join("src/lib.rs"), "");
    p.run(&["check", "-p", "app"]);
    let log = p.temp.path().join("workspace.log");
    let diag = |scope: &[&str]| {
        let mut cmd = p.command();
        cmd.env("JATO_LOG", &log)
            .args(["diag", "--json", "--no-fallback"])
            .args(scope);
        let out = output_retry_etxtbsy(&mut cmd);
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        (out.status.code(), report)
    };
    let file = &["src/main.rs"][..];
    let reject = || {
        let (code, report) = diag(file);
        assert_eq!(code, Some(2), "{report}");
        assert_eq!(report["compiler_check"], "incomplete", "{report}");
        assert_eq!(
            report["fallback_reason"], "could not verify Cargo targets",
            "{report}"
        );
        assert_eq!(report["files_checked"], 0);
        let out = output_retry_etxtbsy(p.command().args(["diag", "--json", "src/main.rs"]));
        assert!(!out.status.success(), "{out:?}");
    };
    let accept = |scope: &[&str]| {
        let (code, report) = diag(scope);
        assert_eq!(code, Some(0), "{report}");
        assert_eq!(report["compiler_check"], "passed", "{report}");
        assert_eq!(report["mode"], "rustc-direct", "{report}");
    };
    accept(file);
    write(sibling.join("src/lib.rs"), "compile_error!(\"unrelated\");");
    accept(file);
    accept(&["-p", "app"]);
    let trace = fs::read_to_string(&log).unwrap();
    assert!(
        trace.matches("reused verified Cargo target list").count() >= 2,
        "{trace}"
    );
    // A torn local list cannot authorize a verdict. Relearn the workspace
    // even when the selected file and all inputs in the plan still match.
    let inventory = fs::read_dir(p.temp.path().join("cache/diag"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path().join("inventory")))
        .find(|path| path.is_file())
        .unwrap();
    let mut bytes = fs::read(&inventory).unwrap();
    bytes[0] ^= 1;
    fs::write(&inventory, &bytes).unwrap();
    accept(file);
    assert_ne!(fs::read(inventory).unwrap(), bytes);
    write(sibling.join("Cargo.toml"), "broken=");
    reject();
    write(sibling.join("Cargo.toml"), manifest);
    fs::remove_file(sibling.join("src/lib.rs")).unwrap();
    reject();
    write(sibling.join("src/lib.rs"), "");
    accept(file);
    let other = p.root.join("steps/new");
    write(other.join("Cargo.toml"), "broken=");
    reject();
    write(other.join("src/lib.rs"), "");
    write(other.join("Cargo.toml"), manifest);
    reject();
    write(
        other.join("Cargo.toml"),
        &manifest.replace("sibling", "new"),
    );
    accept(file);
}

#[test]
fn diag_keeps_workspace_scope_with_a_file_filter() {
    if !observes() {
        return;
    }
    for warm in [false, true] {
        let p = Project::new();
        write(
            p.root.join("Cargo.toml"),
            "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['leaf']\n",
        );
        write(p.root.join("src/main.rs"), "fn main() {}");
        if warm {
            p.run(&["check", "--workspace"]);
        }
        write(
            p.root.join("leaf/src/lib.rs"),
            "compile_error!(\"sibling failed\");",
        );
        for flag in ["--workspace", "--all"] {
            let out =
                output_retry_etxtbsy(p.command().args(["diag", "--json", flag, "src/main.rs"]));
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(out.status.code(), Some(1), "{report}");
            assert_eq!(report["compiler_check"], "failed", "{report}");
            assert_eq!(report["other_files_failed"], true, "{report}");
        }
        success(p.command().args(["diag", "-p", "app", "src/main.rs"]));
    }
}

#[test]
fn diag_reports_only_files_the_selected_targets_covered() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['leaf']\n",
    );
    write(
        p.root.join("src/main.rs"),
        "mod included; fn main() { included::call() }",
    );
    write(p.root.join("src/included.rs"), "pub fn call(){}");
    write(
        p.root.join("src/orphan.rs"),
        "compile_error!(\"never compiled\");",
    );
    let check = |args: &[&str], code: i32, status: &str, count: usize| {
        let out = output_retry_etxtbsy(p.command().args(["diag", "--json"]).args(args));
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        assert_eq!(out.status.code(), Some(code), "{report}");
        assert_eq!(report["compiler_check"], status, "{report}");
        assert_eq!(report["files_checked"], count, "{report}");
        report
    };
    for _ in 0..2 {
        for args in [
            &["src/orphan.rs"][..],
            &["--check", "src/orphan.rs"][..],
            &["-p", "app", "src/orphan.rs"][..],
            &["-p", "app", "leaf/src/lib.rs"][..],
            &["--check", "src/included.rs", "src/orphan.rs"][..],
            &["src/main.rs", "src/orphan.rs"][..],
        ] {
            let count = usize::from(args.iter().filter(|f| f.ends_with(".rs")).count() == 2);
            let report = check(args, 2, "incomplete", count);
            assert_eq!(
                report["unverified_files"],
                serde_json::json!([args.last().unwrap()]),
                "{report}"
            );
        }
        check(
            &["--check", "src/included.rs", "leaf/src/lib.rs"],
            0,
            "passed",
            2,
        );
        check(&["-p", "app", "src/main.rs"], 0, "passed", 1);
    }
    write(
        p.root.join("src/main.rs"),
        "fn main() {} #[cfg(test)] compile_error!(\"test config\");",
    );
    check(&["-p", "app", "src/main.rs"], 1, "failed", 1);
    write(p.root.join("leaf/Cargo.toml"), "broken=");
    let report = check(&["src/main.rs"], 1, "incomplete", 0);
    assert_eq!(report["mode"], "diagnostic-error", "{report}");
    assert_eq!(
        report["fallback_reason"], "could not verify Cargo targets",
        "{report}"
    );
    assert!(
        report["error"].as_str().unwrap().contains("Cargo.toml"),
        "{report}"
    );
}

#[test]
fn diag_reuses_the_workspace_discovered_for_a_file_fallback() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[workspace]\nmembers=['leaf']\n",
    );
    write(p.root.join("src/main.rs"), "fn main() {}");
    let run = |name: &str, args: &[&str], expected: i32| {
        let log = p.temp.path().join(name);
        let mut cmd = p.command();
        cmd.env("JATO_LOG", &log)
            .args(["diag", "--json"])
            .args(args);
        let out = output_retry_etxtbsy(&mut cmd);
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        let trace = fs::read_to_string(log).unwrap_or_default();
        (report, trace.contains("reused verified Cargo target list"))
    };
    let (cold, reused) = run("cold", &["src/main.rs"], 0);
    assert_eq!(cold["mode"], "check", "{cold}");
    assert!(!reused);
    let (warm, reused) = run("warm", &["--no-fallback", "src/main.rs"], 0);
    assert_eq!(warm["mode"], "rustc-direct", "{warm}");
    assert!(reused);
    let (forced, reused) = run("forced", &["--check", "src/main.rs"], 0);
    assert_eq!(forced["mode"], "check", "{forced}");
    assert!(reused);
    let (_, reused) = run(
        "manifest",
        &["--manifest-path", "Cargo.toml", "--check", "src/main.rs"],
        0,
    );
    assert!(!reused);
    write(
        p.root.join("tests/later.rs"),
        "compile_error!(\"new test\");",
    );
    let (added, _) = run("added", &["tests/later.rs"], 1);
    // Discovery must run before the fallback can reuse the new list.
    let trace = fs::read_to_string(p.temp.path().join("added")).unwrap();
    let (before, after) = trace
        .split_once("observing Cargo target list")
        .unwrap_or_else(|| panic!("{trace}"));
    assert!(
        !before.contains("reused verified Cargo target list"),
        "{trace}"
    );
    assert!(
        after.contains("reused verified Cargo target list"),
        "{trace}"
    );
    assert_eq!(added["compiler_check"], "failed", "{added}");
    assert!(
        added["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["message"] == "new test"),
        "{added}"
    );
}

#[test]
fn file_diagnostics_use_the_workspace_cargo_found_for_the_member() {
    if !observes() {
        return;
    }
    for (header, description) in [
        ("[ workspace ]", "plain"),
        ("[\"workspace\"]", "plain"),
        ("[workspace]", "example\n[workspace]\ntext"),
    ] {
        let p = Project::new();
        write(
            p.root.join("Cargo.toml"),
            &format!("{header}\nmembers=['leaf']\nresolver='2'\n"),
        );
        write(
            p.root.join("leaf/Cargo.toml"),
            &format!(
                "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\ndescription='''{description}'''\n"
            ),
        );
        p.run(&["check", "-p", "leaf"]);
        for selection in [&["-p", "leaf"][..], &["leaf/src/lib.rs"][..]] {
            let out = success(
                p.command()
                    .args(["diag", "--json", "--no-fallback"])
                    .args(selection),
            );
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["mode"], "rustc-direct", "{report}");
            assert_eq!(
                report["targets_checked"].as_array().unwrap().len(),
                1,
                "{report}"
            );
        }
    }
}

#[test]
fn diag_reports_the_decision_to_run_cargo_and_preserves_the_build() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let why = || String::from_utf8(p.run(&["why"]).stdout).unwrap();
    let target = || String::from_utf8(p.run(&["why", "--target-dir", "target"]).stdout).unwrap();
    let diag = ["diag", "--no-fallback", "src/main.rs"];
    let cold = p.command().args(diag).output().unwrap();
    assert_eq!(cold.status.code(), Some(2), "{cold:?}");
    let first = why();
    assert!(first.contains("Jato diag\n"), "{first}");
    assert!(first.contains("[diag] phase=plans elapsed_ms="), "{first}");
    assert!(
        first.contains("incomplete: no recorded CheckPlan"),
        "{first}"
    );
    assert!(target().contains("No retained Jato build report"));

    p.run(&["diag", "src/main.rs"]);
    let built = target();
    for report in [why(), built.clone()] {
        assert!(
            report.contains("[diag] Cargo fallback: no recorded CheckPlan"),
            "{report}"
        );
        assert!(
            report.contains("local=0 repo=0 repo_scope=none"),
            "{report}"
        );
        assert!(report.contains("read_errors=0"), "{report}");
        assert!(report.contains("before_cargo_ms="), "{report}");
        assert!(report.contains("[cargo] build setup_ms="), "{report}");
    }
    p.run(&diag);
    let direct = why();
    assert!(direct.contains("mode=rustc-direct"), "{direct}");
    assert!(!direct.contains("Cargo fallback"), "{direct}");
    assert_eq!(target(), built);

    p.run(&["diag", "--check", "src/main.rs"]);
    let forced = why();
    assert!(forced.contains("Cargo requested by --check"), "{forced}");
    assert!(!forced.contains("Cargo fallback"), "{forced}");

    p.run(&["check"]);
    for report in [why(), target()] {
        assert!(report.contains("Cargo check\n"), "{report}");
        assert!(!report.contains("[diag]"), "{report}");
    }
}

#[test]
fn diag_no_fallback_leaves_cargo_build_scripts_for_an_explicit_check() {
    let p = Project::new();
    let marker = p.root.join("build-script-ran");
    write(
        p.root.join("build.rs"),
        r#"fn main() { std::fs::write("build-script-ran", "ran").unwrap(); }"#,
    );

    let cold = p
        .command()
        .args([
            "diag",
            "--no-fallback",
            "--errors-only",
            "--json",
            "src/main.rs",
        ])
        .output()
        .unwrap();
    assert_eq!(cold.status.code(), Some(2), "{cold:?}");
    let report: Value = serde_json::from_slice(&cold.stdout).unwrap();
    assert_eq!(report["compiler_check"], "incomplete");
    assert_eq!(report["fallback_reason"], "no recorded CheckPlan");
    assert_eq!(
        report["plan_lookup"],
        serde_json::json!({
            "local":0, "repo":0, "repo_scope":"none", "rejected":0,
            "expired":0, "absent":0, "read_errors":0
        })
    );
    assert_eq!(
        report["unverified_files"],
        serde_json::json!(["src/main.rs"])
    );
    assert_eq!(report["files_checked"], 0);

    let clippy = p
        .command()
        .args(["diag", "--clippy", "--no-fallback", "-p", "app"])
        .output()
        .unwrap();
    assert_eq!(clippy.status.code(), Some(2), "{clippy:?}");
    assert!(String::from_utf8_lossy(&clippy.stderr).contains("no recorded CheckPlan"));
    for flag in ["--check", "--rustc"] {
        let conflict = p
            .command()
            .args(["diag", flag, "--no-fallback"])
            .output()
            .unwrap();
        assert!(!conflict.status.success());
        assert!(String::from_utf8_lossy(&conflict.stderr).contains("--no-fallback conflicts"));
    }
    assert!(!marker.exists());
    assert_eq!(p.count("diag_cargo"), 0);

    let checked = p.run(&["diag", "--json", "src/main.rs"]);
    let report: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(report["compiler_check"], "passed");
    assert_eq!(report["fallback_reason"], "no recorded CheckPlan");
    assert!(marker.exists());
    assert_eq!(report["plan_lookup"]["local"], 0);
    assert_eq!(report["plan_lookup"]["read_errors"], 0);
    assert!(p.count("diag_cargo") > 0);
}

#[test]
fn diag_recovers_a_missing_cached_dependency_only_from_verified_live_bytes() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        println!("cargo:rerun-if-changed=build.rs");
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        std::fs::write(out.join("generated.rs"), "const VALUE:u32=123;").unwrap();
    }"#,
    );
    let edit = |delta: u32| {
        write(
            p.root.join("src/main.rs"),
            &format!(
                r#"
            include!(concat!(env!("OUT_DIR"),"/generated.rs"));
            fn main() {{ println!("{{}}", VALUE + {delta}); }}
        "#
            ),
        );
    };
    edit(0);
    p.run(&["check"]);
    let diag = ["diag", "--no-fallback", "--json", "src/main.rs"];
    let first: Value = serde_json::from_slice(&p.run(&diag).stdout).unwrap();
    assert_eq!(first["mode"], "rustc-direct");
    let target = p.root.join("target");
    let generated = ignore::WalkBuilder::new(&target)
        .standard_filters(false)
        .build()
        .flatten()
        .find(|entry| entry.file_name() == "generated.rs")
        .unwrap()
        .into_path();
    let copy = generated.with_extension("copy");
    fs::copy(&generated, &copy).unwrap();
    fs::rename(copy, &generated).unwrap();
    fs::rename(
        p.temp.path().join("cache/objects"),
        p.temp.path().join("old-objects"),
    )
    .unwrap();
    edit(1);
    let replay: Value = serde_json::from_slice(&p.run(&diag).stdout).unwrap();
    assert_eq!(replay["compiler_check"], "passed");
    assert_eq!(replay["mode"], "rustc-direct");

    edit(2);
    write(&generated, "const VALUE:u32=456;");
    let refused = p.command().args(diag).output().unwrap();
    assert_eq!(refused.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(
        report["fallback_reason"],
        "missing dependency object in CAS"
    );
    assert_eq!(
        report["missing_dependency"],
        generated.strip_prefix(target).unwrap().to_str().unwrap()
    );
    assert_eq!(p.count("diag_cargo"), 0);
}

#[test]
fn diag_rejects_stale_cargo_flags_and_confirms_crate_collisions_with_cargo() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    let main = p.root.join("src/main.rs");
    write(&main, "fn main() {}");
    let build = |alias: &str, value: u32, metadata: &str| {
        let src = p.temp.path().join(format!("{alias}.rs"));
        let lib = p.temp.path().join(format!("lib{alias}.rlib"));
        write(&src, &format!("pub fn read() -> u32 {{ {value} }}"));
        success(
            Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
                .current_dir(&p.root)
                .args(["--crate-type=rlib", "--crate-name=common"])
                .arg(format!("-Cmetadata={metadata}"))
                .arg(src)
                .arg("-o")
                .arg(&lib),
        );
        lib
    };
    let one = build("one", 1, "same");
    let two = build("two", 2, "same");
    let fixed = build("fixed", 2, "different");
    let command = |second: &Path| {
        let mut cmd = p.command();
        cmd.env(
            "CARGO_ENCODED_RUSTFLAGS",
            format!(
                "--extern\x1fone={}\x1f--extern\x1ftwo={}",
                one.display(),
                second.display()
            ),
        );
        cmd
    };
    // Both libraries are unused during the original check. The edit asks
    // rustc to load both for the first time.
    success(command(&two).arg("check"));
    write(
        &main,
        "extern crate one; extern crate two; fn main(){ let _ = one::read() + two::read(); }",
    );
    let direct = |second: &Path| -> Value {
        let out = output_retry_etxtbsy(command(second).args([
            "diag",
            "--json",
            "--no-fallback",
            "src/main.rs",
        ]));
        assert_eq!(
            out.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let ambiguous = direct(&two);
    assert_eq!(ambiguous["compiler_check"], "incomplete");
    assert!(
        ambiguous["direct_compiler_error"]["message"]
            .as_str()
            .unwrap()
            .contains("colliding StableCrateId")
    );
    let changed = direct(&fixed);
    assert_eq!(
        changed["fallback_reason"],
        "Cargo build environment changed"
    );
    assert!(changed.get("direct_compiler_error").is_none());
    assert_eq!(p.count("diag_cargo"), 0);
    // A genuine collision must still be visible in Cargo's verdict.
    let args = ["diag", "--json", "src/main.rs"];
    let real = output_retry_etxtbsy(command(&two).args(args));
    assert_eq!(real.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(report["compiler_check"], "failed");
    assert!(
        report["diagnostics"]
            .to_string()
            .contains("colliding StableCrateId")
    );
    let repaired = success(command(&fixed).args(args));
    let report: Value = serde_json::from_slice(&repaired.stdout).unwrap();
    assert_eq!(report["compiler_check"], "passed");
    assert!(report["diagnostics"].as_array().unwrap().is_empty());
    success(command(&fixed).args(["diag", "--no-fallback", "src/main.rs"]));
}

#[test]
fn diag_retries_an_incremental_ice_once_without_losing_a_source_error() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    let main = p.root.join("src/main.rs");
    write(&main, "fn main() {}");
    // Let rustc produce a real diagnostic. Simulate the additional ICE
    // reported with E0425, only when using the original incremental path.
    let wrapper = p.temp.path().join("trace-rustc");
    let attempts = p.temp.path().join("attempts");
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let script = r#"#!/bin/sh
'@rustc@' "$@"
status=$?
[ "$status" != 0 ] || exit 0
for a do
    case "$a" in
        *incremental=*) dir=${a#*incremental=} ;;
    esac
done
printf '%s\n' "$dir" >>'@attempts@'
case "$dir" in
    */incremental|*/inc) ;;
    *) [ -f '@persistent@' ] || exit "$status" ;;
esac
echo '{"$message_type":"diagnostic","message":"internal compiler error: encountered incremental compilation error with evaluate_obligation(fixture)","level":"error","code":null,"spans":[],"children":[],"rendered":"error: internal compiler error: encountered incremental compilation error with evaluate_obligation(fixture)"}' >&2
exit 101
"#;
    let persistent = p.temp.path().join("persistent");
    write(
        &wrapper,
        &script
            .replace("@rustc@", compiler.to_str().unwrap())
            .replace("@attempts@", attempts.to_str().unwrap())
            .replace("@persistent@", persistent.to_str().unwrap()),
    );
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let command = || {
        let mut cmd = p.command();
        cmd.env("RUSTC", &wrapper)
            .env("CARGO_INCREMENTAL", "1")
            .env("JATO_DIAG_VERDICT_CACHE", "0")
            .env("JATO_LOG", p.temp.path().join("diag.log"));
        cmd
    };
    success(command().arg("check"));
    write(
        &main,
        r#"fn main(){ let _ = days; const _: &str = env!("CARGO_INCREMENTAL"); }"#,
    );
    let run = |mode: &str| {
        write(&attempts, "");
        let out = output_retry_etxtbsy(command().args(["diag", mode, "--json", "src/main.rs"]));
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        let paths = fs::read_to_string(&attempts).unwrap();
        assert_eq!(paths.lines().count(), 2, "{paths:?}: {report}");
        let mut paths = paths.lines();
        let first = paths.next().unwrap();
        let fresh = paths.next().unwrap();
        assert!(!fresh.is_empty() && first != fresh, "{first:?} {fresh:?}");
        assert!(!Path::new(fresh).exists(), "leaked {fresh}");
        assert_eq!(out.status.code(), Some(1), "{report}");
        assert_eq!(report["compiler_check"], "failed");
        assert_eq!(report["incremental_retries"], 1, "{report}");
        assert!(
            report["diagnostics"].to_string().contains("E0425"),
            "{report}"
        );
        report
    };
    let recovered = run("--check");
    assert_eq!(recovered["errors"], 1, "{recovered}");
    let direct = run("--no-fallback");
    assert_eq!(direct["mode"], "rustc-direct");
    assert_eq!(direct["errors"], 1, "{direct}");
    write(&persistent, "");
    let repeated = run("--check");
    assert!(
        repeated["diagnostics"]
            .to_string()
            .contains("evaluate_obligation"),
        "{repeated}"
    );
}

#[test]
fn diag_does_not_import_a_rejected_incremental_session_on_the_next_edit() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    let main = p.root.join("src/main.rs");
    let wrapper = p.temp.path().join("trace-rustc");
    let seen = p.temp.path().join("seen");
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let script = r#"#!/bin/sh
for a do
    case "$a" in
        *incremental=*/inc) dir=${a#*incremental=} ;;
        *main.rs) src=$a ;;
    esac
done
if [ -n "$dir" ] && [ -n "$src" ]; then
    for graph in "$dir"/app-*/s-*/dep-graph.bin; do
        [ -f "$graph" ] || continue
        echo "$graph" >>'@seen@'
        if grep -q reject "$src"; then
            echo '{"$message_type":"diagnostic","message":"encountered incremental compilation error with fixture","level":"error: internal compiler error","code":null,"spans":[],"children":[],"rendered":"ICE"}' >&2
            exit 101
        fi
    done
fi
exec '@rustc@' "$@"
"#;
    write(
        &wrapper,
        &script
            .replace("@rustc@", compiler.to_str().unwrap())
            .replace("@seen@", seen.to_str().unwrap()),
    );
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let command = || {
        let mut cmd = p.command();
        cmd.env("RUSTC", &wrapper)
            .env("CARGO_INCREMENTAL", "1")
            .env("JATO_DIAG_VERDICT_CACHE", "0");
        cmd
    };
    write(&main, "fn main() {}");
    success(command().arg("check"));
    let edit = |body: &str, status: i32, retries: u64| {
        write(&seen, "");
        write(&main, body);
        let out = output_retry_etxtbsy(command().args([
            "diag",
            "--no-fallback",
            "--json",
            "src/main.rs",
        ]));
        let report: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"));
        assert_eq!(out.status.code(), Some(status), "{report}");
        assert_eq!(
            report["incremental_retries"].as_u64().unwrap_or(0),
            retries,
            "{report}"
        );
        fs::read_to_string(&seen).unwrap()
    };
    let first = edit("fn main() { let _ = 1; } // reject", 0, 1);
    assert!(!first.is_empty());
    let recovered = edit("fn main() { let _ = 2; }", 0, 0);
    assert!(!recovered.is_empty());
    assert_ne!(
        first, recovered,
        "imported the rejected Cargo session again"
    );
    edit("fn main() { let _ = unknown; } // reject", 1, 1);
    assert!(edit("fn main() { let _ = 3; }", 0, 0).is_empty());
    assert!(!edit("fn main() { let _ = 4; }", 0, 0).is_empty());
}

#[test]
fn diag_clippy_retry_leaves_the_cargo_incremental_directory_alone() {
    if !observes()
        || !Path::new(env!("CARGO"))
            .with_file_name("clippy-driver")
            .exists()
    {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(p.root.join("src/main.rs"), "fn main() {}");
    let log = p.temp.path().join("clippy.log");
    success(
        p.command()
            .env("JATO_LOG", &log)
            .env("CARGO_INCREMENTAL", "1")
            .arg("__diag-retry")
            .arg(p.temp.path())
            .args(["clippy", "--no-deps", "--", "-D", "warnings"]),
    );
    let lines = fs::read_to_string(log).unwrap();
    assert!(
        lines.contains("[app] retrying with fresh incremental state"),
        "{lines}"
    );
    let inc = p.root.join("target/debug/incremental");
    if inc.exists() {
        assert!(fs::read_dir(inc).unwrap().next().is_none());
    }
}

#[test]
fn direct_runs_and_tests_distinguish_cargo_defaults_from_overrides() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nAPP_DEFAULT='default'\nAPP_FIXED={value='fixed', force=true}\nAPP_SCRIPT='from-configuration'\n",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=APP_SCRIPT=generated");
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
            for name in ["APP_DEFAULT", "APP_FIXED", "APP_SCRIPT"] {
                println!("{}", std::env::var(name).unwrap());
            }
        }"#,
    );
    write(
        p.root.join("tests/env.rs"),
        r#"#[test] fn sees_settings() {
            assert_eq!(std::env::var("APP_DEFAULT"), std::env::var("APP_EXPECTED"));
            assert_eq!(std::env::var("APP_FIXED").unwrap(), "fixed");
            assert_eq!(std::env::var("APP_SCRIPT").unwrap(), "generated");
        }"#,
    );
    for args in [&["run", "-q"][..], &["test", "-q", "--test", "env"]] {
        for value in [None, Some("caller"), None] {
            let expected = value.unwrap_or("default");
            let mut c = p.command();
            c.args(args)
                .env("JATO_DIRECT_TEST", "1")
                .env("APP_EXPECTED", expected)
                .env("APP_FIXED", expected)
                .env("APP_SCRIPT", expected)
                .env_remove("APP_DEFAULT");
            if let Some(value) = value {
                c.env("APP_DEFAULT", value);
            }
            let out = success(&mut c);
            if args[0] == "run" {
                assert_eq!(
                    out.stdout,
                    format!("{expected}\nfixed\ngenerated\n").as_bytes()
                );
            }
        }
    }
    assert!(p.count("direct_exec") >= 3, "{}", p.stats());
    assert!(p.count("direct_test_direct") >= 2, "{}", p.stats());
}

#[test]
fn explicitly_exported_settings_reach_direct_programs_and_tests() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='settings'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nDEP_CASE='default'\nJATO_CASE={value='configured',force=true}\nRUSTC_CASE='ignored'\n",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=RUSTC_CASE=script");
            println!("cargo::rustc-env=CARGO_CFG_CASE=generated");
        }"#,
    );
    let body = r#"{
        assert_eq!(std::env::var("DEP_CASE"),std::env::var("EXPECTED"));
        assert_eq!(std::env::var("RUSTC_CASE").as_deref(),Ok("script"));
        assert_eq!(std::env::var("CARGO_CFG_CASE").as_deref(),Ok("generated"));
        assert_eq!(std::env::var("JATO_CASE").as_deref(),Ok("configured"));
    }"#;
    write(p.root.join("src/main.rs"), &format!("fn main(){body}"));
    write(p.root.join("src/lib.rs"), &format!("#[test] fn t(){body}"));
    for args in [&["run", "-q"][..], &["test", "-q", "--lib"]] {
        for value in [None, Some("changed"), None] {
            let mut c = p.command();
            c.env_remove("DEP_CASE")
                .env("EXPECTED", value.unwrap_or("default"))
                .env("RUSTC_CASE", "caller")
                .env("CARGO_CFG_CASE", "caller")
                .env("JATO_CASE", "caller")
                .env("JATO_CACHE_TESTS", "0");
            if let Some(value) = value {
                c.env("DEP_CASE", value);
            }
            success(c.args(args));
        }
    }
    assert!(p.count("direct_exec") >= 3, "{}", p.stats());
    assert!(p.count("direct_test_direct") >= 2, "{}", p.stats());
}

#[test]
fn direct_edits_see_new_reads_of_exported_compiler_variables() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='settings'\nversion='0.1.0'\nedition='2021'\nautobins=false\n",
    );
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nRUST_LOG='warn'\nJATO_CASE={value='fixed',force=true}\n",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=JATO_GENERATED=script");
        }"#,
    );
    let src = p.root.join("src/lib.rs");
    let command = || {
        let mut cmd = p.command();
        cmd.env_remove("RUST_LOG")
            .env("JATO_CASE", "caller")
            .env("JATO_GENERATED", "caller");
        cmd
    };
    write(&src, "#[test] fn edit() {}");
    success(command().arg("check"));
    success(command().args(["test", "--lib"]));
    let diag = ["diag", "--no-fallback", "--json", "src/lib.rs"];
    let test = ["test", "--lib"];
    let direct = p.count("direct_test_direct");
    write(
        &src,
        r#"
        const _: () = assert!(env!("JATO_CASE").len()==5);
        const _: () = assert!(env!("JATO_GENERATED").len()==6);
        const _: () = assert!(env!("RUST_LOG").len()==4);
        #[test] fn edit() { assert_eq!(std::env::var("JATO_GENERATED").as_deref(),Ok("script")); }
    "#,
    );
    success(command().args(diag));
    success(command().args(test));
    assert!(p.count("direct_test_direct") > direct, "{}", p.stats());
    let rejected = output_retry_etxtbsy(command().env("RUST_LOG", "trace").args(diag));
    assert_eq!(rejected.status.code(), Some(1), "{rejected:?}");
    success(command().args(diag));
    // A missing exported value would make this error disappear.
    write(
        &src,
        r#"const _: () = assert!(option_env!("JATO_GENERATED").is_none());"#,
    );
    for (args, code) in [(&diag[..], 1), (&test[..], 101)] {
        let out = output_retry_etxtbsy(command().args(args));
        assert_eq!(out.status.code(), Some(code), "{out:?}");
    }
}

#[test]
fn direct_edits_use_current_caller_values_for_compiler_like_names() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='ambient'\nversion='0.1.0'\nedition='2021'\nautobins=false\n",
    );
    let src = p.root.join("src/lib.rs");
    let vars = [
        "DEP_CASE",
        "RUSTC_CASE",
        "CARGO_CFG_CASE",
        "JATO_CASE",
        "RUST_LOG",
        "CCDATA",
        "LD_JATO_CASE",
        "CARGO_TARGET_CASE",
        "CLIPPY_CASE",
        "RUSTUP_JATO_CASE",
        "CARGO_PKG_CASE",
        "CARGO_BIN_EXE_CASE",
    ];
    let command = |value: Option<&str>| {
        let mut cmd = p.command();
        cmd.env("JATO_CACHE_TESTS", "0");
        for key in vars {
            if let Some(v) = value {
                cmd.env(key, v);
            } else {
                cmd.env_remove(key);
            }
        }
        cmd
    };
    let diag = ["diag", "--no-fallback", "--json", "src/lib.rs"];
    let test = ["test", "--lib"];
    write(&src, "#[test] fn edit() {}");
    success(command(None).arg("check"));
    success(command(None).args(test));
    let direct = p.count("direct_test_direct");
    let mut source = String::from("#[test] fn edit() {}\n");
    source.push_str("const _: () = assert!(option_env!(\"CARGO_TARGET_DIR\").is_some());\n");
    for key in vars {
        source.push_str(&format!(
            "const _: () = assert!(env!(\"{key}\").len() == 4);\n"
        ));
    }
    write(&src, &source);
    success(command(Some("good")).args(diag));
    // Same effective target as the fixture, but Cargo no longer receives
    // its directory through the environment. The warm verdict must change.
    let absent = output_retry_etxtbsy(
        command(Some("good"))
            .env_remove("CARGO_TARGET_DIR")
            .args(diag),
    );
    assert_eq!(absent.status.code(), Some(1), "{absent:?}");
    success(command(Some("good")).args(test));
    assert!(p.count("direct_test_direct") > direct, "{}", p.stats());
    for value in [Some("bad"), None] {
        for (args, code) in [(&diag[..], 1), (&test[..], 101)] {
            let out = output_retry_etxtbsy(command(value).args(args));
            assert_eq!(out.status.code(), Some(code), "{out:?}");
        }
    }
    success(command(Some("good")).args(diag));
    success(command(Some("good")).args(test));
    // Missing the caller's value would hide this compilation failure.
    write(
        &src,
        r#"const _: () = assert!(option_env!("DEP_CASE").is_none());"#,
    );
    for (args, code) in [(&diag[..], 1), (&test[..], 101)] {
        let out = output_retry_etxtbsy(command(Some("bad")).args(args));
        assert_eq!(out.status.code(), Some(code), "{out:?}");
    }
    success(command(None).args(diag));
    success(command(None).args(test));
}

#[test]
fn cargo_home_exports_are_not_lost_on_a_direct_edit() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='settings'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.temp.path().join("cargo/config.toml"),
        "[env]\nJATO_EXTERNAL={value='home',force=true}\nEXTERNAL_SETTING='from-home'\n",
    );
    let src = p.root.join("src/main.rs");
    write(
        &src,
        "fn main() { assert_eq!(std::env::var(\"JATO_EXTERNAL\").as_deref(), Ok(\"home\")); }",
    );
    for _ in 0..2 {
        success(p.command().args(["run", "-q"]));
    }
    success(p.command().arg("check"));
    write(
        &src,
        r#"fn main() { const _: () = assert!(option_env!("EXTERNAL_SETTING").is_none()); }"#,
    );
    let result = output_retry_etxtbsy(p.command().args(["diag", "--json", "src/main.rs"]));
    assert_eq!(result.status.code(), Some(1), "{result:?}");
}

#[test]
fn first_build_with_a_caller_override_can_run_and_test_directly() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='sample'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nAPP_HERE='configured'\nAPP_ALWAYS={value='forced',force=true}\n",
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main(){
        println!("{} {}",std::env::var("APP_HERE").unwrap(),std::env::var("APP_ALWAYS").unwrap());
    }"#,
    );
    let test = p.root.join("tests/runner.rs");
    let body = r#"#[test] fn check(){
        assert_eq!(std::env::var("APP_HERE").unwrap(),std::env::var("EXPECT_HERE").unwrap());
        assert_eq!(std::env::var("APP_ALWAYS").unwrap(),"forced");
    }"#;
    write(&test, body);
    let command = |value: Option<&str>| {
        let mut c = p.command();
        c.env("APP_ALWAYS", "caller")
            .env("JATO_DIRECT_TEST", "1")
            .env("JATO_CACHE_TESTS", "0")
            .env("EXPECT_HERE", value.unwrap_or("configured"))
            .env_remove("APP_HERE");
        if let Some(value) = value {
            c.env("APP_HERE", value);
        }
        c
    };
    let runs = p.count("direct_exec");
    for value in ["one", "two"] {
        let out = success(command(Some(value)).args(["run", "-q"]));
        assert_eq!(out.stdout, format!("{value} forced\n").as_bytes());
    }
    assert_eq!(p.count("direct_exec"), runs + 2, "{}", p.stats());
    // The default was masked in both earlier runs.
    let out = success(command(None).args(["run", "-q"]));
    assert_eq!(out.stdout, b"configured forced\n");

    let args = ["test", "-q", "--test", "runner"];
    success(command(Some("one")).args(args));
    let direct = p.count("direct_test_direct");
    success(command(Some("two")).args(args));
    write(
        &test,
        &format!(
            r#"{body}
        const _: () = assert!(env!("APP_HERE").len() == 6);"#
        ),
    );
    success(command(Some("longer")).args(args));
    assert!(p.count("direct_test_direct") > direct, "{}", p.stats());
    write(&test, &format!("{body}\n// another edit"));
    success(command(None).args(args));
    success(command(Some("last")).args(args));
}

#[test]
fn diag_records_plans_when_the_caller_overrides_cargo_defaults() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\nautobins=false\n",
    );
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nAPP_LABEL='configured'\nTMP='not-the-callers-directory'\n",
    );
    let src = p.root.join("src/lib.rs");
    write(&src, "pub fn value() -> usize { 1 }");
    let command = || {
        let mut c = p.command();
        c.env("APP_LABEL", "first").env("TMP", p.temp.path());
        c
    };
    // The fallback sees both overrides, neither yet read by the source.
    success(command().args(["diag", "--json", "src/lib.rs"]));
    let direct = |c: &mut Command, expected| {
        let out = output_retry_etxtbsy(c.args(["diag", "--json", "--no-fallback", "src/lib.rs"]));
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
    };
    write(
        &src,
        r#"const _: () = assert!(env!("APP_LABEL").len() == 5);"#,
    );
    direct(&mut command(), 0);
    direct(command().env("APP_LABEL", "changed"), 1);
    direct(&mut command(), 0);
    // An absent override needs Cargo to resolve the masked default.
    direct(command().env_remove("APP_LABEL"), 2);
    direct(command().env_remove("TMP"), 2);

    // Now an observed read binds the dependency to its exact input.
    success(command().arg("check"));
    direct(&mut command(), 0);
    direct(command().env("APP_LABEL", "other"), 2);
    direct(command().env_remove("APP_LABEL"), 2);
}

#[test]
fn direct_checks_see_new_environment_reads_after_an_edit() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join(".cargo/config.toml"),
        "[env]\nCFG_LABEL='value'\nCFG_FIXED={value='fixed', force=true}\n",
    );
    write(
        p.root.join("build.rs"),
        r#"fn main(){
            println!("cargo:rerun-if-changed=build.rs");
            println!("cargo:rustc-env=FROM_GENERATOR=generated");
        }"#,
    );
    let main = p.root.join("src/main.rs");
    write(&main, "fn main() {}");
    let command = |visible| {
        let mut c = p.command();
        c.env_remove("CFG_LABEL")
            .env("CFG_FIXED", "caller")
            .env("FROM_GENERATOR", "caller")
            .env_remove("FROM_CALLER");
        if visible {
            c.env("FROM_CALLER", "from-caller");
        }
        c
    };
    success(command(true).arg("check"));
    write(
        &main,
        r#"fn main(){
            const _: () = assert!(option_env!("FROM_CALLER").is_some());
            const _: () = assert!(env!("FROM_CALLER").len() == 11);
            const _: () = assert!(env!("FROM_GENERATOR").len() == 9);
            const _: () = assert!(env!("CFG_LABEL").len() == 5);
            const _: () = assert!(env!("CFG_FIXED").len() == 5);
        }"#,
    );
    let args = ["diag", "--no-fallback", "--json", "src/main.rs"];
    let status = |c: &mut Command, expected| {
        let out = output_retry_etxtbsy(c.args(args));
        assert_eq!(out.status.code(), Some(expected), "{out:?}");
    };
    status(&mut command(true), 0);
    status(&mut command(false), 1);
    status(&mut command(true), 0);
    status(command(true).env("FROM_CALLER", "short"), 1);
    // The caller wins over an unforced default, even with a warm verdict.
    status(command(true).env("CFG_LABEL", "override"), 1);
    status(&mut command(true), 0);

    // A later Cargo check actually observes both configuration values.
    // A force=true value still wins over the caller on a direct check.
    success(command(true).arg("check"));
    status(command(true).env("CFG_FIXED", "new caller value"), 0);
    status(command(true).env("CFG_LABEL", "override"), 2);
}

#[test]
fn diag_checks_new_incremental_setting_reads_and_ignores_ice_lookalikes() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
    );
    let main = p.root.join("src/main.rs");
    write(&main, "fn main() {}");
    success(p.command().env("CARGO_INCREMENTAL", "1").arg("check"));
    write(
        &main,
        r#"fn main(){ const _: &str = env!("CARGO_INCREMENTAL"); }"#,
    );
    let args = ["diag", "--no-fallback", "--json", "src/main.rs"];
    success(p.command().env("CARGO_INCREMENTAL", "1").args(args));
    for setting in [None, Some("0")] {
        let mut cmd = p.command();
        if let Some(value) = setting {
            cmd.env("CARGO_INCREMENTAL", value);
        }
        let out = output_retry_etxtbsy(cmd.args(args));
        assert_eq!(out.status.code(), Some(2), "{out:?}");
    }
    write(
        &main,
        r#"fn main(){ compile_error!("internal compiler error: encountered incremental compilation error with evaluate_obligation(fake)"); }"#,
    );
    for mode in ["--no-fallback", "--check"] {
        let out = output_retry_etxtbsy(p.command().env("CARGO_INCREMENTAL", "1").args([
            "diag",
            mode,
            "--json",
            "src/main.rs",
        ]));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(1), "{v}");
        assert!(v.get("incremental_retries").is_none(), "{v}");
        assert!(
            v["diagnostics"]
                .to_string()
                .contains("evaluate_obligation(fake)"),
            "{v}"
        );
    }
}

#[test]
fn diag_names_the_direct_compiler_error_without_starting_cargo() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    p.run(&["check"]);
    write(
        p.root.join("src/main.rs"),
        "extern crate absent_dependency; fn main() {}",
    );
    let args = ["diag", "--no-fallback", "--errors-only", "src/main.rs"];
    let log = p.temp.path().join("diag.log");
    let out = p
        .command()
        .env("JATO_LOG", &log)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["compiler_check"], "incomplete");
    assert_eq!(report["diagnostics"], serde_json::json!([]));
    let error = &report["direct_compiler_error"];
    assert_eq!(error["target"], "app (bin)");
    assert_eq!(error["code"], "E0463");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("absent_dependency")
    );
    let trace = fs::read_to_string(log).unwrap();
    for phase in ["plans", "selection", "dependencies", "waves"] {
        assert!(
            trace.contains(&format!("[diag] phase={phase} elapsed_ms=")),
            "{trace}"
        );
    }
    assert!(trace.contains("permit_ms=") && trace.contains("compiler_ms="));
    let text = p.command().args(args).output().unwrap();
    assert_eq!(text.status.code(), Some(2));
    let detail = String::from_utf8_lossy(&text.stderr);
    assert!(
        detail.contains("app (bin)")
            && detail.contains("E0463")
            && detail.contains("absent_dependency"),
        "{detail}"
    );
    assert_eq!(p.count("diag_cargo"), 0);
}

#[test]
fn another_check_selection_rechecks_a_missing_generated_input() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        println!("cargo:rerun-if-changed=build.rs");
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        std::fs::write(out.join("number.rs"), "const X: u8 = 42;").unwrap();
    }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"include!(concat!(env!("OUT_DIR"), "/number.rs"));
        fn main() { assert_eq!(X, 42); }"#,
    );
    p.run(&["check"]);
    let number = ignore::WalkBuilder::new(p.root.join("target"))
        .standard_filters(false)
        .build()
        .flatten()
        .find(|e| e.file_name() == "number.rs")
        .unwrap()
        .into_path();
    let sibling = number.with_file_name("unrelated");
    write(&sibling, "untouched");
    fs::remove_file(&number).unwrap();
    let log = p.temp.path().join("another-check.log");
    let run = p
        .command()
        .env("JATO_LOG", &log)
        .args(["check", "--bins"])
        .output()
        .unwrap();
    let log = fs::read_to_string(log).unwrap();
    assert!(run.status.success(), "{run:?} {log}");
    assert!(
        log.contains("a recorded build script output is missing"),
        "{log}"
    );
    assert_eq!(fs::read_to_string(&number).unwrap(), "const X: u8 = 42;");
    assert_eq!(fs::read_to_string(&sibling).unwrap(), "untouched");
    fs::remove_file(&number).unwrap();
    let log = p.temp.path().join("test-after-check.log");
    let run = p
        .command()
        .env("JATO_LOG", &log)
        .args(["test", "--no-run"])
        .output()
        .unwrap();
    let log = fs::read_to_string(log).unwrap();
    assert!(run.status.success(), "{run:?} {log}");
    assert_eq!(fs::read_to_string(number).unwrap(), "const X: u8 = 42;");
    assert_eq!(fs::read_to_string(sibling).unwrap(), "untouched");
}

#[test]
fn direct_compilers_see_both_live_and_restored_out_dir_files() {
    if !observes() {
        return;
    }
    for test in [false, true] {
        let p = Project::whole();
        fs::remove_file(p.root.join("src/main.rs")).unwrap();
        write(
            p.root.join("Cargo.toml"),
            "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        );
        write(
            p.root.join("build.rs"),
            r#"fn main() {
                println!("cargo:rerun-if-changed=build.rs");
                let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
                std::fs::create_dir_all(out.join("sub")).unwrap();
                std::fs::write(out.join("sub/left.rs"), "const LEFT:u32=19;").unwrap();
                let generated = format!("{}/literal", std::env::var("CARGO_MANIFEST_DIR").unwrap());
                std::fs::write(out.join("sub/location.txt"), generated).unwrap();
                std::fs::write(out.join("sub/extra.rs"), "const EXTRA:u32=123;").unwrap();
                let size = out.as_os_str().len();
                std::fs::write(out.join("right.rs"), format!("const RIGHT:u32=23; const SIZE:usize={size};")).unwrap();
                println!("cargo:rustc-env=RIGHT_FILE={}", out.join("right.rs").display());
            }"#,
        );
        let edit = |n: u32| {
            write(
                p.root.join("src/lib.rs"),
                &format!(
                    r#"include!(concat!(env!("OUT_DIR"), "/sub/left.rs"));
                    include!(env!("RIGHT_FILE"));
                    // A literal generated path must stay live when Jato restores
                    // its sibling. The stored object contains a root marker.
                    const _: () = assert!(include_bytes!(concat!(env!("OUT_DIR"), "/sub/location.txt"))[0] == b'/');
                    pub fn value() -> u32 {{ LEFT + RIGHT + {n} }}
                    const _: () = assert!(env!("OUT_DIR").len() == SIZE);
                    const _: () = assert!(env!("RIGHT_FILE").len() == SIZE + "/right.rs".len());
                    const _: [(); 42 + {n}] = [(); (LEFT + RIGHT + {n}) as usize];"#
                ),
            );
        };
        edit(0);
        write(
            p.root.join("tests/bdd.rs"),
            "#[test] fn arithmetic() { assert!((42..=43).contains(&app::value())); }",
        );
        git(&p.root, &["init", "-q"]);
        success(
            p.command_with(Path::new(env!("CARGO")), &p.root)
                .args(["generate-lockfile", "--offline"]),
        );
        git(&p.root, &["add", "."]);
        git(&p.root, &["commit", "-qm", "two generated files"]);
        let selection = ["test", "-p", "app", "--test", "bdd", "arithmetic"];
        p.run(if test { &selection } else { &["check"] });
        let missing = ignore::WalkBuilder::new(p.root.join("target"))
            .standard_filters(false)
            .build()
            .flatten()
            .find(|e| e.file_name() == "right.rs")
            .unwrap()
            .into_path();
        let live = missing.with_file_name("sub").join("left.rs");
        let extra = live.with_file_name("extra.rs");
        let bytes = fs::read(&extra).unwrap();
        fs::remove_file(&extra).unwrap();
        fs::remove_file(&missing).unwrap();
        edit(1);
        let reason = "could not preserve the original OUT_DIR";
        let diag = ["diag", "--no-fallback", "--json", "src/lib.rs"];
        if test {
            let trace = p.temp.path().join("restore.log");
            let ran = success(p.command().env("JATO_LOG", &trace).args(selection));
            assert!(String::from_utf8_lossy(&ran.stdout).contains("arithmetic ... ok"));
            if p.count("direct_test_direct") == 0 {
                let log = fs::read_to_string(trace).unwrap();
                assert!(log.contains(reason), "{log}");
                assert!(log.contains("[cargo]"), "{log}");
                continue;
            }
            assert_eq!(p.count("direct_test_direct"), 1);
        } else {
            // Even without mount support we must never substitute a new
            // environment string and report a spurious compilation error.
            let refused = p
                .command()
                .env("JATO_MOUNT", "0")
                .args(diag)
                .output()
                .unwrap();
            assert_eq!(refused.status.code(), Some(2), "{refused:?}");
            let msg: Value = serde_json::from_slice(&refused.stdout).unwrap();
            assert_eq!(msg["fallback_reason"], reason, "{msg}");
            assert!(!missing.exists());
            let out = p.command().args(diag).output().unwrap();
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            if out.status.code() == Some(2) {
                assert_eq!(report["fallback_reason"], reason, "{report}");
            } else {
                assert!(out.status.success(), "{report}");
                assert_eq!(report["mode"], "rustc-direct");
                assert_eq!(report["compiler_check"], "passed");
            }
        }
        assert!(!missing.exists());
        assert_eq!(fs::read_to_string(live).unwrap(), "const LEFT:u32=19;");

        // Restore a sibling the old compilation never opened. The next
        // edit needs it. An incomplete private view gave a false error.
        fs::write(extra, bytes).unwrap();
        let src = p.root.join("src/lib.rs");
        let mut text = fs::read_to_string(&src).unwrap();
        text.push_str(
            r#"include!(concat!(env!("OUT_DIR"), "/sub/extra.rs"));
            const _: () = assert!(EXTRA == 123);"#,
        );
        write(src, &text);
        let hidden = "private OUT_DIR would hide an existing entry";
        if test {
            let trace = p.temp.path().join("sibling.log");
            let ran = success(p.command().env("JATO_LOG", &trace).args(selection));
            let log = fs::read_to_string(trace).unwrap();
            assert!(log.contains(hidden) && log.contains("[cargo]"), "{log}");
            assert!(String::from_utf8_lossy(&ran.stdout).contains("arithmetic ... ok"));
        } else {
            let out = p.command().args(diag).output().unwrap();
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report["fallback_reason"], hidden, "{report}");
            assert!(!missing.exists());
            let log = p.temp.path().join("normal-diag.log");
            let run = p
                .command()
                .env("JATO_LOG", &log)
                .args(["diag", "--json", "src/lib.rs"])
                .output()
                .unwrap();
            let log = fs::read_to_string(log).unwrap();
            assert!(run.status.success(), "{run:?} {log}");
            assert!(
                log.contains("a recorded build script output is missing"),
                "{log}"
            );
            assert!(missing.is_file());
        }
    }
}

#[test]
fn diag_upstream_feature_unified_transitive_edits_and_fallback_stats() {
    if !observes() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let ws = tmp.path().join("ws");

    write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core_lib\", \"crates/mid_lib\", \"crates/app_pkg\"]\n",
    );
    write(
        ws.join("crates/core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
    );
    write(
        ws.join("crates/core_lib/src/lib.rs"),
        "pub type Out = i32;\npub fn compute(x: i32) -> Out { x + 1 }\n",
    );
    write(
        ws.join("crates/mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    );
    write(
        ws.join("crates/mid_lib/src/lib.rs"),
        "pub type MidOut = core_lib::Out;\npub fn wrap(x: i32) -> MidOut { core_lib::compute(x) }\n",
    );
    write(
        ws.join("crates/app_pkg/Cargo.toml"),
        "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmid_lib = { path = \"../mid_lib\" }\n\n[dev-dependencies]\ncore_lib = { path = \"../core_lib\", features = [\"extra\"] }\n",
    );
    write(
        ws.join("crates/app_pkg/src/lib.rs"),
        "pub fn run() -> i32 { mid_lib::wrap(1) }\n",
    );
    write(
        ws.join("crates/app_pkg/tests/integration.rs"),
        "#[test]\nfn checks_core_and_mid() {\n    let a: i32 = core_lib::compute(1);\n    let b: i32 = mid_lib::wrap(a);\n    assert_eq!(b, 3);\n}\n",
    );

    let cmd = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_jato"));
        c.current_dir(&ws)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_KEEP_FOR", "0")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE");
        c
    };

    // 1. Warm all targets (records feature-unified `core_lib` + `mid_lib` stems
    //    for `tests/integration.rs` AND plain lib stems for `app_pkg`), then run
    //    plain `jato check -p core_lib` (which must NOT overwrite the test-feature
    //    `core_lib` CheckPlan).
    success(cmd().args(["check", "--workspace", "--all-targets"]));
    success(cmd().args(["check", "-p", "core_lib"]));

    // 2. Lane 16 exact bug: change `core_lib::compute` signature to 2 args and
    //    update `mid_lib` + `app_pkg/tests/integration.rs`, check `core_lib` with
    //    `jato diag`, then check `tests/integration.rs`. Must pass directly
    //    without false E0061 against stale `core_lib` metadata!
    write(
        ws.join("crates/core_lib/src/lib.rs"),
        "pub type Out = i32;\npub fn compute(x: i32, y: i32) -> Out { x + y }\n",
    );
    write(
        ws.join("crates/mid_lib/src/lib.rs"),
        "pub type MidOut = core_lib::Out;\npub fn wrap(x: i32) -> MidOut { core_lib::compute(x, 2) }\n",
    );
    write(
        ws.join("crates/app_pkg/tests/integration.rs"),
        "#[test]\nfn checks_core_and_mid() {\n    let a: i32 = core_lib::compute(1, 2);\n    let b: i32 = mid_lib::wrap(a);\n    assert_eq!(b, 5);\n}\n",
    );
    let out = cmd()
        .args(["diag", "crates/core_lib/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["mode"], "rustc-direct", "{val}");

    let out = cmd()
        .args(["diag", "crates/app_pkg/tests/integration.rs", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "integration test must see new core_lib signature: {out:?}"
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["mode"], "rustc-direct", "{val}");
    assert_eq!(val["errors"], 0, "{val}");

    // 3. Opposite soundness check (false-pass prevention on transitive A -> B -> C):
    //    change `core_lib::Out` from `i32` to `&'static str` so `core_lib` and
    //    `mid_lib` still compile cleanly, while `app_pkg/src/lib.rs` (which ONLY
    //    depends on `mid_lib`, NOT `core_lib` directly!) now has a type error!
    write(
        ws.join("crates/core_lib/src/lib.rs"),
        "pub type Out = &'static str;\npub fn compute(_x: i32, _y: i32) -> Out { \"ok\" }\n",
    );
    let out = cmd()
        .args(["diag", "crates/app_pkg/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "transitive upstream edit A -> B -> C must NEVER falsely pass: {out:?}"
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["mode"], "rustc-direct", "{val}");
    assert!(
        val["errors"].as_u64().unwrap_or(0) >= 1,
        "must report E0308 type mismatch in app_pkg/src/lib.rs: {val}"
    );

    // Also verify `tests/integration.rs` catches the error when its upstream
    // `app_pkg` fails (`other_files_failed: true`), AND catches the direct type
    // error inside `tests/integration.rs` itself once `app_pkg/src/lib.rs` is
    // updated to `mid_lib::MidOut` (never falsely passing against stale
    // `core_lib` or `mid_lib` metadata).
    let out = cmd()
        .args(["diag", "crates/app_pkg/tests/integration.rs", "--json"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "integration test must not falsely pass when upstream app_pkg fails: {out:?}"
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["mode"], "rustc-direct", "{val}");
    assert_eq!(val["compiler_check"], "failed", "{val}");
    assert_eq!(val["other_files_failed"], true, "{val}");

    write(
        ws.join("crates/app_pkg/src/lib.rs"),
        "pub fn run() -> mid_lib::MidOut { mid_lib::wrap(1) }\n",
    );
    let out = cmd()
        .args(["diag", "crates/app_pkg/tests/integration.rs", "--json"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "integration test must catch upstream type change directly: {out:?}"
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["mode"], "rustc-direct", "{val}");
    assert!(val["errors"].as_u64().unwrap_or(0) >= 1, "{val}");

    // Restore valid `core_lib::Out = i32` and `app_pkg/src/lib.rs` and verify
    // reverting cleans stale overlay `.rmeta`s so `app_pkg/src/lib.rs` passes
    // cleanly again.
    write(
        ws.join("crates/core_lib/src/lib.rs"),
        "pub type Out = i32;\npub fn compute(x: i32, y: i32) -> Out { x + y }\n",
    );
    write(
        ws.join("crates/app_pkg/src/lib.rs"),
        "pub fn run() -> i32 { mid_lib::wrap(1) }\n",
    );
    let out = cmd()
        .args(["diag", "crates/app_pkg/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["mode"], "rustc-direct", "{val}");
    assert_eq!(val["errors"], 0, "{val}");

    // 4. Lane 17 infinite fallback loop check + `jato stats` fallback telemetry:
    //    touch root `Cargo.toml` so ALL plans (both `test=False` and `test=True`)
    //    have stale guards. First `jato diag crates/app_pkg/src/lib.rs` falls
    //    back ONCE (running plain `jato check -p app_pkg`, leaving `test=True`
    //    stale). A second `jato diag crates/app_pkg/src/lib.rs` (no inline tests)
    //    must NOT drag in the stale `test=True` plan and must run `rustc-direct`!
    write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core_lib\", \"crates/mid_lib\", \"crates/app_pkg\"]\n# guard bump\n",
    );
    let out1 = cmd()
        .args(["diag", "crates/app_pkg/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out1.status.success(), "{out1:?}");
    let val1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(val1["mode"], "check", "{val1}");
    assert_eq!(val1["fallback_reason"], "structural guard file changed");
    assert_eq!(val1["guard_path"], "Cargo.toml", "{val1}");

    write(
        ws.join("crates/app_pkg/src/lib.rs"),
        "pub fn run() -> i32 { mid_lib::wrap(42) }\n",
    );
    let out2 = cmd()
        .args(["diag", "crates/app_pkg/src/lib.rs", "--json"])
        .output()
        .unwrap();
    assert!(out2.status.success(), "{out2:?}");
    let val2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(
        val2["mode"], "rustc-direct",
        "non-test file edit must not loop on stale test_harness CheckPlan: {val2}"
    );

    let stats_text = String::from_utf8(success(cmd().args(["stats"])).stdout).unwrap();
    assert!(
        stats_text.contains("fallbacks: guard=1"),
        "stats must show per-reason fallback counts:\n{stats_text}"
    );
    let stats_json: Value =
        serde_json::from_slice(&success(cmd().args(["stats", "--json"])).stdout).unwrap();
    assert_eq!(stats_json["counters"]["diag_fb_guard"], 1, "{stats_json}");
}

#[test]
fn build_script_remove_then_ar_records_whole_build_and_ignores_ambient_env() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let setup = |root: &Path, val: &str| {
        write(root.join("leaf/input.txt"), val);
        write(
            root.join("leaf/build.rs"),
            r#"use std::process::Command;
fn main() {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let flag = std::env::var("CUSTOM_SCRIPT_FLAG").unwrap_or_else(|_| "default".into());
    let text = std::fs::read_to_string("input.txt").unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=input.txt");
    println!("cargo:rerun-if-env-changed=CUSTOM_SCRIPT_FLAG");

    // Mimic `cc-rs` (`psm` / `aws-lc-sys`): remove any pre-existing archive in
    // OUT_DIR, then invoke `ar cqD` + `ar sD` (which `stat()`s the just-removed
    // archive path before creating it).
    let c_src = out.join("stub.c");
    let obj = out.join("stub.o");
    let archive = out.join("libstub.a");
    std::fs::write(&c_src, "int jato_stub_value(void) { return 7; }\n").unwrap();
    assert!(Command::new("cc")
        .args(["-c", c_src.to_str().unwrap(), "-o", obj.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    let _ = std::fs::remove_file(&archive);
    assert!(Command::new("ar")
        .args(["cqD", archive.to_str().unwrap(), obj.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    assert!(Command::new("ar")
        .args(["sD", archive.to_str().unwrap()])
        .status()
        .unwrap()
        .success());
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=stub");
    println!("cargo:rustc-env=LEAF_MSG={}:{}", text.trim(), flag);
}
"#,
        );
        write(
            root.join("leaf/src/lib.rs"),
            "unsafe extern \"C\" { fn jato_stub_value() -> i32; }\npub fn answer() -> String { format!(\"{}:{}\", env!(\"LEAF_MSG\"), unsafe { jato_stub_value() }) }\n",
        );
        write(
            root.join("src/main.rs"),
            "fn main() { println!(\"{}\", leaf::answer()); }\n",
        );
    };

    setup(&p.root, "v1");
    let out1 = String::from_utf8(p.run(&["run", "-q"]).stdout).unwrap();
    assert_eq!(out1.trim(), "v1:default:7");
    assert_eq!(p.count("script_stored"), 1, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // Change `input.txt` and run `jato test --no-run` (which runs supervised
    // even in an already-built target, just like ShiftUp's BDD test builds) in
    // the SAME reused target where `OUT_DIR/libstub.a` ALREADY exists on disk:
    // `remove_file` + `ar cqD` must NOT fail with `examined .../libstub.a
    // before writing it` for either the build script or the whole build!
    write(p.root.join("leaf/input.txt"), "v2");
    success(p.command().env("JATO_NEAR", "0").args(["test", "--no-run"]));
    assert_eq!(
        p.count("script_uncacheable"),
        0,
        "remove_file + ar cqD in reused target must remain script-cacheable:\n{}",
        p.stats()
    );
    assert_eq!(
        p.count("build_uncacheable"),
        0,
        "remove_file + ar cqD in reused target must remain whole-build-cacheable:\n{}",
        p.stats()
    );
    assert_eq!(p.count("script_stored"), 2, "{}", p.stats());
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());

    // The v2 script saw an existing archive. On an empty target its
    // removal returns NotFound, an observable difference even when this
    // particular script ignores the answer. Record the fresh case too.
    let fresh = p.temp.path().join("fresh");
    populate(&fresh);
    setup(&fresh, "v2");
    fs::copy(p.root.join("Cargo.lock"), fresh.join("Cargo.lock")).unwrap();
    let misses = p.count("script_miss");
    success(
        p.command_in(&fresh)
            .env("JATO_NEAR", "0")
            .args(["test", "--no-run"]),
    );
    assert_eq!(p.count("script_miss"), misses + 1, "{}", p.stats());
    assert_eq!(p.count("script_stored"), 3, "{}", p.stats());

    // In a second checkout with completely different agent/session/app env vars
    // and an extra unrelated PATH prefix, the cached build script MUST hit!
    let hits_before = p.count("script_hit");
    let second = p.temp.path().join("second");
    populate(&second);
    setup(&second, "v2");
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    let extra_bin = p.temp.path().join("unused-bin");
    fs::create_dir_all(&extra_bin).unwrap();
    let new_path = format!(
        "{}:{}",
        extra_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out3 = String::from_utf8(
        success(
            p.command_in(&second)
                .env("JATO_NEAR", "0")
                .env("PATH", &new_path)
                .env("CLAUDE_CODE_SESSION_ID", "session-b2")
                .env("CODEX_TOOL_CALL_ID", "call-99999")
                .env("REX_BLOCK", "block-b2")
                .env("DATABASE_URL", "postgres://localhost:5433/lane2")
                .env("SHIFTUP_WEB_PORT", "4002")
                .args(["run", "-q"]),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(out3.trim(), "v2:default:7");
    assert_eq!(
        p.count("script_hit"),
        hits_before + 1,
        "ambient agent/instance env vars and unused PATH entries must not bust build-script cache:\n{}",
        p.stats()
    );

    // Changing the `cargo:rerun-if-env-changed=CUSTOM_SCRIPT_FLAG` variable
    // MUST invalidate the cached build script and produce the new output!
    let misses_before = p.count("script_miss");
    let stored_before = p.count("script_stored");
    let third = p.temp.path().join("third");
    populate(&third);
    setup(&third, "v2");
    fs::copy(p.root.join("Cargo.lock"), third.join("Cargo.lock")).unwrap();
    let out4 = String::from_utf8(
        success(
            p.command_in(&third)
                .env("JATO_NEAR", "0")
                .env("CUSTOM_SCRIPT_FLAG", "custom-v3")
                .args(["run", "-q"]),
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(out4.trim(), "v2:custom-v3:7");
    assert_eq!(p.count("script_miss"), misses_before + 1, "{}", p.stats());
    assert_eq!(p.count("script_stored"), stored_before + 1, "{}", p.stats());
}

#[test]
fn direct_diagnostics_track_new_includes_inside_skipped_directories() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n[workspace]\nmembers=['leaf']\n",
    );
    let target = p.temp.path().join("external");
    let app = p.root.join("src/main.rs");
    let leaf = p.root.join("leaf/src/lib.rs");
    write(&leaf, "pub const N: usize = 1;\n");
    write(&app, "fn main() { let _: [u8; 1] = [0; leaf::N]; }\n");
    git(&p.root, &["init", "-q"]);
    let command = || {
        let mut cmd = p.command();
        cmd.env("CARGO_TARGET_DIR", &target)
            .env("JATO_DIAG_VERDICT_CACHE", "1");
        cmd
    };
    success(command().args(["check", "--workspace", "--all-targets"]));
    let check = |ok: bool| {
        let out = output_retry_etxtbsy(command().args([
            "diag",
            "--json",
            "--no-fallback",
            "src/main.rs",
        ]));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["mode"], "rustc-direct", "{v}");
        assert_eq!(out.status.code(), Some(i32::from(!ok)), "{v}");
        assert_eq!(
            v["compiler_check"],
            if ok { "passed" } else { "failed" },
            "{v}"
        );
    };
    // Add includes after recording the plan, then change just the included
    // bytes. The upstream metadata and leaf verdict must both expire.
    write(p.root.join("src/data/CACHEDIR.TAG"), "cache marker");
    let upstream = p.root.join("leaf/src/target/value");
    let local = p.root.join("src/data/value");
    let git_file = p.root.join(".git/value");
    for file in [&upstream, &local, &git_file] {
        write(file, "1");
    }
    write(
        &leaf,
        "pub const N: usize = include_bytes!(\"target/value\").len();\n",
    );
    write(
        &app,
        &format!(
            "fn main() {{ let _: [u8; 1] = [0; leaf::N]; let _: [u8; 1] = *include_bytes!(\"data/value\"); let _: [u8; 1] = *include_bytes!({git_file:?}); }}\n"
        ),
    );
    check(true);
    check(true);
    for file in [&upstream, &local, &git_file] {
        write(file, "22");
        check(false);
        write(file, "1");
        check(true);
    }
    // A file in an external target is not automatically protected by the
    // original plan's observed generated inputs.
    let external = target.join("value");
    write(&external, "1");
    write(
        &leaf,
        &format!("pub const N: usize = include_bytes!({external:?}).len();\n"),
    );
    check(true);
    write(&external, "22");
    check(false);
}

#[test]
fn direct_diagnostics_repair_unusable_shared_metadata_and_verdicts() {
    if !has_git() {
        return;
    }
    let temp = scratch();
    let p = Project {
        root: temp.path().join("tree"),
        temp,
        whole: false,
    };
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['shell','dep']\nresolver='2'\n",
    );
    for name in ["shell", "dep"] {
        let extra = if name == "shell" {
            "[dependencies]\ndep={path='../dep'}\n"
        } else {
            ""
        };
        write(
            p.root.join(name).join("Cargo.toml"),
            &format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{extra}"),
        );
    }
    write(
        p.root.join("dep/src/lib.rs"),
        "pub fn value() -> usize { 2 }\n",
    );
    write(
        p.root.join("shell/src/lib.rs"),
        "pub fn invoke() -> usize { dep::value() }\n",
    );
    git(&p.root, &["init", "-q"]);
    p.run(&["cargo", "generate-lockfile"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "fixture"]);
    p.run(&["check", "--workspace", "--all-targets"]);
    let check = |root: &Path| {
        write(
            root.join("dep/src/lib.rs"),
            "pub fn changed() -> usize { 3 }\n",
        );
        write(
            root.join("shell/src/lib.rs"),
            "pub fn invoke() -> usize { dep::changed() }\n",
        );
        let hits = || {
            let c = &p.stats()["counters"];
            (
                c["diag_rmeta_hit"].as_u64().unwrap_or(0),
                c["diag_verdict_hit"].as_u64().unwrap_or(0),
            )
        };
        let before = hits();
        // Both variables can reach env! on a new edit. Match their
        // absence across worktrees to exercise the shared cache.
        let out = success(
            p.command_in(root)
                .env_remove("PWD")
                .env_remove("CARGO_TARGET_DIR")
                .env("JATO_DIAG_VERDICT_CACHE", "1")
                .args(["diag", "--json", "--no-fallback", "shell/src/lib.rs"]),
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["mode"], "rustc-direct", "{result}");
        let after = hits();
        (after.0 - before.0, after.1 - before.1)
    };
    let sibling = |name: &str| {
        let path = p.temp.path().join(name);
        git(
            &p.root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                path.to_str().unwrap(),
                "HEAD",
            ],
        );
        check(&path)
    };
    assert_eq!(check(&p.root), (0, 0));
    assert_eq!(sibling("reuse"), (1, 1));
    let shared = p.temp.path().join("cache/diag/shared");
    for path in files_of(&shared) {
        if matches!(
            path.extension().and_then(OsStr::to_str),
            Some("rmeta" | "verdict")
        ) {
            let file = shared.join(path);
            let len = fs::metadata(&file).unwrap().len();
            fs::write(file, vec![0; len as usize]).unwrap();
        }
    }
    // The first sibling has to compile. The next must see the repair.
    assert_eq!(sibling("rebuild"), (0, 0));
    assert_eq!(sibling("repaired"), (1, 1));
}

#[test]
fn diag_reuses_upstream_rmeta_across_calls_and_worktrees_and_invalidates_new_modules() {
    let temp = tempfile::TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    let wt2 = temp.path().join("wt2");
    let cache = temp.path().join("cache");
    fs::create_dir_all(repo.join("core_lib/src")).unwrap();
    fs::create_dir_all(repo.join("mid_lib/src")).unwrap();
    fs::create_dir_all(repo.join("app_pkg/src")).unwrap();

    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core_lib\", \"mid_lib\", \"app_pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("core_lib/src/lib.rs"),
        "pub fn base(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("mid_lib/src/lib.rs"),
        "pub fn wrap(x: i32) -> i32 { core_lib::base(x) }\n",
    )
    .unwrap();
    fs::write(
        repo.join("app_pkg/Cargo.toml"),
        "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nmid_lib = { path = \"../mid_lib\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("app_pkg/src/lib.rs"),
        "pub fn run(x: i32) -> i32 { mid_lib::wrap(x) }\n",
    )
    .unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .env("GIT_AUTHOR_NAME", "jato")
            .env("GIT_AUTHOR_EMAIL", "jato@example.com")
            .env("GIT_COMMITTER_NAME", "jato")
            .env("GIT_COMMITTER_EMAIL", "jato@example.com")
            .args(args);
        success(&mut cmd);
    };
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );

    let jato_cmd = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(dir)
            .env("JATO_CACHE_DIR", &cache)
            .env_remove("CARGO_PRIMARY_PACKAGE")
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .args(args);
        cmd
    };
    let stats_text = || {
        let mut cmd = jato_cmd(&repo, &["stats"]);
        String::from_utf8(success(&mut cmd).stdout).unwrap()
    };
    let counter_val = |name: &str| {
        let mut cmd = jato_cmd(&repo, &["stats", "--json"]);
        let out = success(&mut cmd);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };
    let run_diag_json = |dir: &Path, rel: &str| -> (bool, serde_json::Value) {
        let out = jato_cmd(dir, &["diag", "--json", rel]).output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "diag --json parse failed ({e}): status={:?} stdout={} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.success(), v)
    };

    // 1. Warm repo with Cargo so CheckPlans + target/debug/incremental exist.
    success(&mut jato_cmd(
        &repo,
        &["check", "--workspace", "--all-targets"],
    ));
    assert_eq!(counter_val("diag_rmeta_hit"), 0);

    // 2. Edit core_lib and run `jato diag core_lib/src/lib.rs`: compiles
    //    core_lib (seeding overlay/inc/ from target/debug/incremental/) and
    //    publishes its portable `.rmeta` to overlay/cache/ and diag/shared/.
    let core_v2 = r#"pub fn base(x: i32) -> i32 { x + 1 }
pub fn added(x: i32) -> i32 { x * 2 }
pub const PRIMARY: usize = option_env!("CARGO_PRIMARY_PACKAGE").is_some() as usize;
"#;
    fs::write(repo.join("core_lib/src/lib.rs"), core_v2).unwrap();
    let (ok, v) = run_diag_json(&repo, "core_lib/src/lib.rs");
    assert!(ok, "core_lib diag should pass: {v}");
    assert_eq!(v["mode"], "rustc-direct");
    assert_eq!(v["compiler_check"], "passed");
    assert_eq!(counter_val("diag_rmeta_hit"), 0);

    // 3. The edit introduced a read of the primary marker. The metadata
    //    from checking core_lib alone would now make mid_lib fail. Once
    //    compiled as a dependency, it must hit on the next mid_lib edit.
    fs::write(
        repo.join("mid_lib/src/lib.rs"),
        "const _: [(); 0] = [(); core_lib::PRIMARY];\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&repo, "mid_lib/src/lib.rs");
    assert!(ok && v["mode"] == "rustc-direct", "{v}");
    assert_eq!(counter_val("diag_rmeta_hit"), 0);
    let mid_v2 = "pub fn wrap(x: i32) -> i32 { core_lib::added(x) }\n";
    fs::write(repo.join("mid_lib/src/lib.rs"), mid_v2).unwrap();
    let (ok, v) = run_diag_json(&repo, "mid_lib/src/lib.rs");
    assert!(ok, "mid_lib diag should pass: {v}");
    assert_eq!(v["mode"], "rustc-direct");
    assert_eq!(v["compiler_check"], "passed");
    assert_eq!(
        counter_val("diag_rmeta_hit"),
        1,
        "mid_lib diag should reuse core_lib rmeta:\n{}",
        stats_text()
    );

    // 4. Only core_lib is already cached as a dependency. The next app
    //    edit must reuse both upstream libraries.
    let (ok, v) = run_diag_json(&repo, "app_pkg/src/lib.rs");
    assert!(ok && v["mode"] == "rustc-direct", "{v}");
    assert_eq!(counter_val("diag_rmeta_hit"), 2);
    let app_v2 = "pub fn run(x: i32) -> i32 { mid_lib::wrap(x) + 10 }\n";
    fs::write(repo.join("app_pkg/src/lib.rs"), app_v2).unwrap();
    let (ok, v) = run_diag_json(&repo, "app_pkg/src/lib.rs");
    assert!(ok, "app_pkg diag should pass: {v}");
    assert_eq!(v["mode"], "rustc-direct");
    assert_eq!(v["compiler_check"], "passed");
    assert_eq!(
        counter_val("diag_rmeta_hit"),
        4,
        "app_pkg diag should reuse core_lib and mid_lib rmetas:\n{}",
        stats_text()
    );

    // 5. Apply the same edits in cold sibling worktree `wt2` (no target/ and
    //    no prior diag overlay) and diag app_pkg: MUST hit `<cache>/diag/shared/`
    //    for BOTH core_lib and mid_lib (+2 hits -> total 6)!
    fs::write(wt2.join("core_lib/src/lib.rs"), core_v2).unwrap();
    fs::write(wt2.join("mid_lib/src/lib.rs"), mid_v2).unwrap();
    fs::write(wt2.join("app_pkg/src/lib.rs"), app_v2).unwrap();
    let (ok, v) = run_diag_json(&wt2, "app_pkg/src/lib.rs");
    assert!(ok, "wt2 app_pkg diag should pass: {v}");
    assert_eq!(v["mode"], "rustc-direct");
    assert_eq!(v["compiler_check"], "passed");
    assert_eq!(
        counter_val("diag_rmeta_hit"),
        6,
        "cold sibling worktree should reuse portable shared rmetas for core_lib and mid_lib:\n{}",
        stats_text()
    );

    // 6. Add a brand-new module file `core_lib/src/extra.rs` (not in
    //    `plan.sources` yet!), warm cache via `core_lib` + `app_pkg`, then
    //    break ONLY `core_lib/src/extra.rs` without touching `core_lib/src/lib.rs`.
    //    `diag` MUST detect the changed `extra_sources` entry, invalidate the
    //    cached `.rmeta`, and report failure!
    fs::write(
        repo.join("core_lib/src/extra.rs"),
        "pub fn extra(x: i32) -> i32 { x + 7 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("core_lib/src/lib.rs"),
        "pub mod extra;\npub fn base(x: i32) -> i32 { x + 1 }\npub fn added(x: i32) -> i32 { extra::extra(x) }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&repo, "core_lib/src/lib.rs");
    assert!(ok, "core_lib with extra.rs should pass: {v}");
    assert_eq!(v["mode"], "rustc-direct");
    let (ok, v) = run_diag_json(&repo, "app_pkg/src/lib.rs");
    assert!(ok && v["mode"] == "rustc-direct", "{v}");
    let hits_before_extra = counter_val("diag_rmeta_hit");
    let (ok, v) = run_diag_json(&repo, "app_pkg/src/lib.rs");
    assert!(ok, "app_pkg with extra.rs should pass: {v}");
    assert_eq!(v["mode"], "rustc-direct");
    assert!(
        counter_val("diag_rmeta_hit") > hits_before_extra,
        "app_pkg should reuse core_lib rmeta when extra.rs is unchanged"
    );

    // Break ONLY extra.rs: must NOT reuse stale cached core_lib `.rmeta`!
    fs::write(
        repo.join("core_lib/src/extra.rs"),
        "pub fn extra(x: i32) -> i32 { \"not_an_i32\" }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&repo, "app_pkg/src/lib.rs");
    assert!(
        !ok && v["compiler_check"] == "failed",
        "editing newly added module extra.rs must invalidate cached core_lib rmeta: {v}"
    );
    assert_eq!(v["mode"], "rustc-direct");

    // Verify `jato stats` surfaces the new upstream rmeta hits metric.
    let s = stats_text();
    assert!(
        s.contains("upstream rmeta hits"),
        "jato stats should show upstream rmeta hits:\n{s}"
    );
}

#[test]
fn diag_relocated_plan_respects_live_upstream_divergent_worktrees_and_lockfile_refresh() {
    let temp = tempfile::TempDir::new().unwrap();
    let wt1 = temp.path().join("wt1");
    let wt2 = temp.path().join("wt2");
    let cache = temp.path().join("cache");
    for pkg in ["core_lib", "mid_lib", "app_pkg", "other_pkg"] {
        fs::create_dir_all(wt1.join(pkg).join("src")).unwrap();
    }
    fs::write(
        wt1.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core_lib\", \"mid_lib\", \"app_pkg\", \"other_pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        wt1.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        wt1.join("core_lib/src/lib.rs"),
        "pub fn base(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("mid_lib/src/lib.rs"),
        "pub fn wrap(x: i32) -> i32 { core_lib::base(x) }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("app_pkg/Cargo.toml"),
        "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nmid_lib = { path = \"../mid_lib\" }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("app_pkg/src/lib.rs"),
        "pub fn run(x: i32) -> i32 { mid_lib::wrap(x) }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("other_pkg/Cargo.toml"),
        "[package]\nname = \"other_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        wt1.join("other_pkg/src/lib.rs"),
        "pub fn other() -> i32 { 0 }\n",
    )
    .unwrap();

    let git = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .env("GIT_AUTHOR_NAME", "jato")
            .env("GIT_AUTHOR_EMAIL", "jato@example.com")
            .env("GIT_COMMITTER_NAME", "jato")
            .env("GIT_COMMITTER_EMAIL", "jato@example.com")
            .args(args);
        success(&mut cmd);
    };
    let jato_cmd = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(dir)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .args(args);
        cmd
    };
    let run_diag_json = |dir: &Path, rel: &str| -> (bool, serde_json::Value) {
        let out = jato_cmd(dir, &["diag", "--json", rel]).output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "diag --json parse failed ({e}): status={:?} stdout={} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.success(), v)
    };
    let counter_val = |name: &str| {
        let mut cmd = jato_cmd(&wt1, &["stats", "--json"]);
        let out = success(&mut cmd);
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };

    // Generate Cargo.lock before initial commit so both worktrees share it,
    // and initialize git BEFORE `jato check --workspace` so `SCOPE_REPO` records plans.
    let mut lock_cmd = Command::new("cargo");
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(
        &wt1,
        &[
            "add",
            "Cargo.toml",
            "Cargo.lock",
            "core_lib",
            "mid_lib",
            "app_pkg",
            "other_pkg",
        ],
    );
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );

    // 1. Exact builder-16 reproducer:
    //    - `wt1` checks the whole workspace (recording `mid_lib` and `app_pkg`
    //      into `SCOPE_REPO` with `target_deps` holding `wt1`'s `core_lib`
    //      digest WITHOUT `probe_b16`).
    //    - `wt2` adds `probe_b16()` to `core_lib` and checks ONLY `-p core_lib`
    //      so `wt2` has a fresh `SCOPE_WORKSPACE` `core_lib` plan + fresh
    //      `wt2/target/.../libcore_lib.rmeta`, while inheriting `wt1`'s
    //      relocated `SCOPE_REPO` plans for `mid_lib` and `app_pkg`.
    //    - `wt2` calls `probe_b16()` in `mid_lib` and runs `jato diag` on
    //      `mid_lib` and `app_pkg`: Step 4 MUST use `wt2`'s verified live
    //      `core_lib.rmeta` and NEVER materialize `wt1`'s stale `core_lib.rmeta`
    //      from the relocated plan's `target_deps`!
    success(&mut jato_cmd(&wt1, &["check", "--workspace"]));
    fs::write(
        wt2.join("core_lib/src/lib.rs"),
        "pub fn base(x: i32) -> i32 { x + 1 }\npub fn probe_b16() -> i32 { 42 }\n",
    )
    .unwrap();
    success(&mut jato_cmd(&wt2, &["check", "-p", "core_lib"]));
    fs::write(
        wt2.join("mid_lib/src/lib.rs"),
        "pub fn wrap(x: i32) -> i32 { core_lib::base(x) + core_lib::probe_b16() }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&wt2, "mid_lib/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct" && v["compiler_check"] == "passed",
        "relocated downstream plan must NOT shadow wt2's fresh live upstream core_lib: {v}"
    );
    let (ok, v) = run_diag_json(&wt2, "app_pkg/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct" && v["compiler_check"] == "passed",
        "transitive app_pkg diag must rebuild mid_lib cleanly against wt2's live core_lib: {v}"
    );

    // 2. Divergent upstream edits in wt1 vs wt2 (both orders) + A -> B -> A oscillation:
    //    wt1: `probe()` takes 0 args (caller passes)
    //    wt2: `probe(x: i32)` takes 1 arg (same caller fails with E0061)
    let caller = "pub fn wrap(_x: i32) -> i32 { core_lib::probe() }\n";
    let sig_a = "pub fn base(x: i32) -> i32 { x + 1 }\npub fn probe() -> i32 { 1 }\n";
    let sig_b = "pub fn base(x: i32) -> i32 { x + 1 }\npub fn probe(x: i32) -> i32 { x }\n";
    fs::write(wt1.join("core_lib/src/lib.rs"), sig_a).unwrap();
    fs::write(wt1.join("mid_lib/src/lib.rs"), caller).unwrap();
    fs::write(wt2.join("core_lib/src/lib.rs"), sig_b).unwrap();
    fs::write(wt2.join("mid_lib/src/lib.rs"), caller).unwrap();

    // Order 1: wt1 (pass) -> wt2 (fail E0061) -> wt1 (pass) -> wt2 (fail E0061)
    let (ok, v) = run_diag_json(&wt1, "mid_lib/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct",
        "wt1 sig_a should pass direct: {v}"
    );
    let (ok, v) = run_diag_json(&wt2, "mid_lib/src/lib.rs");
    assert!(
        !ok && v["mode"] == "rustc-direct",
        "wt2 sig_b should fail direct: {v}"
    );
    assert!(
        v.to_string().contains("E0061"),
        "expected E0061 in wt2: {v}"
    );
    let (ok, v) = run_diag_json(&wt1, "mid_lib/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct",
        "wt1 sig_a repeat should pass direct: {v}"
    );
    let (ok, v) = run_diag_json(&wt2, "mid_lib/src/lib.rs");
    assert!(
        !ok && v["mode"] == "rustc-direct",
        "wt2 sig_b repeat should fail direct: {v}"
    );

    // Single worktree A -> B -> A oscillation in wt1:
    fs::write(wt1.join("core_lib/src/lib.rs"), sig_b).unwrap();
    let (ok, v) = run_diag_json(&wt1, "mid_lib/src/lib.rs");
    assert!(
        !ok && v["mode"] == "rustc-direct",
        "wt1 A->B should fail direct: {v}"
    );
    assert!(
        v.to_string().contains("E0061"),
        "expected E0061 on A->B: {v}"
    );
    fs::write(wt1.join("core_lib/src/lib.rs"), sig_a).unwrap();
    let (ok, v) = run_diag_json(&wt1, "mid_lib/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct",
        "wt1 B->A should pass direct: {v}"
    );

    // 3. `Cargo.lock` change on unrelated package (`other_pkg` 0.1.0 -> 0.2.0):
    //    - First `jato diag` in wt1 falls back ONCE (`diag_fb_guard`), Cargo
    //      reports `core_lib` & `mid_lib` as `"fresh": true`, and
    //      `refresh_fresh_plans` updates their `Cargo.lock` guard.
    //    - Second `jato diag` after editing `app_pkg` in wt1 MUST run
    //      `rustc-direct` (zero second guard fallback!).
    //    - Meanwhile `wt2` (still on old `Cargo.lock`) ALSO stays `rustc-direct`
    //      thanks to multi-guard `SCOPE_REPO`!
    fs::write(wt1.join("core_lib/src/lib.rs"), sig_a).unwrap();
    fs::write(wt1.join("mid_lib/src/lib.rs"), caller).unwrap();
    success(&mut jato_cmd(&wt1, &["check", "--workspace"]));
    fs::write(wt2.join("core_lib/src/lib.rs"), sig_a).unwrap();
    fs::write(wt2.join("mid_lib/src/lib.rs"), caller).unwrap();
    success(&mut jato_cmd(&wt2, &["check", "--workspace"]));

    fs::write(
        wt1.join("other_pkg/Cargo.toml"),
        "[package]\nname = \"other_pkg\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // Update wt1's Cargo.lock (via cargo metadata) without rebuilding core_lib/mid_lib!
    let mut meta_cmd = Command::new("cargo");
    meta_cmd
        .current_dir(&wt1)
        .args(["metadata", "--format-version=1"]);
    success(&mut meta_cmd);

    let guard_fb_before = counter_val("diag_fb_guard");
    fs::write(
        wt1.join("app_pkg/src/lib.rs"),
        "pub fn run(x: i32) -> i32 { mid_lib::wrap(x) + 1 }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&wt1, "app_pkg/src/lib.rs");
    assert!(ok, "wt1 diag after Cargo.lock change should succeed: {v}");
    assert_eq!(
        v["mode"], "check",
        "first diag after Cargo.lock change must fallback once: {v}"
    );
    assert_eq!(counter_val("diag_fb_guard"), guard_fb_before + 1);

    // Second edit to app_pkg in wt1 MUST now take the direct path (clean
    // upstream `core_lib` & `mid_lib` had their `Cargo.lock` guard refreshed)!
    fs::write(
        wt1.join("app_pkg/src/lib.rs"),
        "pub fn run(x: i32) -> i32 { mid_lib::wrap(x) + 2 }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&wt1, "app_pkg/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct",
        "second diag after Cargo.lock fallback must be direct (not looping on guard): {v}"
    );
    assert_eq!(counter_val("diag_fb_guard"), guard_fb_before + 1);

    // wt2 (still on old Cargo.lock) must ALSO remain direct with zero guard fallback!
    fs::write(
        wt2.join("app_pkg/src/lib.rs"),
        "pub fn run(x: i32) -> i32 { mid_lib::wrap(x) + 3 }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&wt2, "app_pkg/src/lib.rs");
    assert!(
        ok && v["mode"] == "rustc-direct",
        "wt2 on previous Cargo.lock must remain direct via multi-guard SCOPE_REPO: {v}"
    );
    assert_eq!(counter_val("diag_fb_guard"), guard_fb_before + 1);
}

#[test]
fn diag_seeds_incremental_state_across_worktrees_and_verifies_with_nightly_ich() {
    let temp = tempfile::TempDir::new().unwrap();
    let wt1 = temp.path().join("wt1");
    let wt2 = temp.path().join("wt2");
    let cache = temp.path().join("cache");
    fs::create_dir_all(wt1.join("core_lib/src")).unwrap();
    fs::create_dir_all(wt1.join("mid_lib/src")).unwrap();

    fs::write(
        wt1.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core_lib\", \"mid_lib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        wt1.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        wt1.join("core_lib/src/lib.rs"),
        "pub mod keep;\npub mod edit;\npub fn api(x: i32) -> i32 { keep::k() + edit::e(x) }\n\
         #[cfg(test)]\nmod tests { #[test] fn t() { assert_eq!(super::api(1), 11); } }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("core_lib/src/keep.rs"),
        "pub fn k() -> i32 { 10 }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("core_lib/src/edit.rs"),
        "pub fn e(x: i32) -> i32 { x }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    )
    .unwrap();
    fs::write(
        wt1.join("mid_lib/src/lib.rs"),
        "pub fn caller(x: i32) -> i32 { core_lib::api(x) }\n\
         #[cfg(test)]\nmod tests { #[test] fn t() { assert_eq!(super::caller(2), 12); } }\n",
    )
    .unwrap();

    // When `JATO_TEST_NIGHTLY` is set, wrap the nightly `rustc` so every direct
    // `jato diag` invocation tees its stderr to `inc_log` while `-Zincremental-info
    // -Zincremental-verify-ich` verifies every reused incremental query and reports
    // if the compiler ever turns a seeded session down (`ignoring cache`).
    let nightly = std::env::var_os("JATO_TEST_NIGHTLY").map(PathBuf::from);
    let inc_log = temp.path().join("nightly-inc.log");
    let wrapped_rustc = nightly.as_ref().map(|real| {
        let p = temp.path().join("log-rustc");
        fs::write(
            &p,
            format!(
                "#!/bin/sh\n\
                 if [ -n \"$JATO_SESSION\" ] || [ -n \"$CARGO\" ]; then\n\
                   exec '{}' \"$@\"\n\
                 fi\n\
                 case \"$*\" in\n\
                   *probe.rs*) exec '{}' \"$@\" ;;\n\
                 esac\n\
                 tmp=\"$(mktemp)\"\n\
                 '{}' \"$@\" 2>\"$tmp\"\n\
                 rc=$?\n\
                 cat \"$tmp\" >> '{}'\n\
                 cat \"$tmp\" >&2\n\
                 rm -f \"$tmp\"\n\
                 exit $rc\n",
                real.display(),
                real.display(),
                real.display(),
                inc_log.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        p
    });
    let nightly_cargo = nightly.as_ref().map(|r| r.with_file_name("cargo"));

    let git = |dir: &Path, args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .env("GIT_AUTHOR_NAME", "jato")
            .env("GIT_AUTHOR_EMAIL", "jato@example.com")
            .env("GIT_COMMITTER_NAME", "jato")
            .env("GIT_COMMITTER_EMAIL", "jato@example.com")
            .args(args);
        success(&mut cmd);
    };
    let mut lock_cmd = Command::new(
        nightly_cargo
            .as_deref()
            .unwrap_or_else(|| Path::new("cargo")),
    );
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    if nightly.is_some() {
        lock_cmd.env_remove("RUSTUP_TOOLCHAIN");
    }
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(
        &wt1,
        &["add", "Cargo.toml", "Cargo.lock", "core_lib", "mid_lib"],
    );
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );

    let jato_cmd = |dir: &Path, whole: bool, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(dir)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_STATE_MIN_MS", "0")
            .env("JATO_KEEP_FOR", "0")
            .env("JATO_WHOLE_BUILDS", if whole { "1" } else { "0" })
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        if let (Some(cargo), Some(rustc)) = (&nightly_cargo, &wrapped_rustc) {
            cmd.env("CARGO", cargo)
                .env("RUSTC", rustc)
                .env("RUSTFLAGS", "-Zincremental-info -Zincremental-verify-ich")
                .env_remove("RUSTUP_TOOLCHAIN");
        }
        cmd
    };
    let run_diag_json = |dir: &Path, rel: &str| -> (bool, serde_json::Value) {
        let out = jato_cmd(dir, false, &["diag", "--json", rel])
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "diag --json parse failed ({e}): status={:?} stdout={} stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.success(), v)
    };
    let stats_json = || -> serde_json::Value {
        let out = success(&mut jato_cmd(&wt2, false, &["stats", "--json"]));
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let counter_val = |name: &str| stats_json()["counters"][name].as_u64().unwrap_or(0);

    // 1. Warm `wt1` with `--all-targets` (producing BOTH lib AND newer --test
    //    incremental dirs, plus whole-build record + CAS `saved state`).
    success(&mut jato_cmd(
        &wt1,
        true,
        &["check", "--workspace", "--all-targets"],
    ));
    assert!(
        counter_val("state_saved") >= 2,
        "expected saved state for workspace libs: {}",
        stats_json()
    );

    // 2. Same-worktree first `jato diag` after `--all-targets`: MUST seed the
    //    exact `lib` incremental dir (not the newer `--test` dir!), create the
    //    sibling `.lock` file, and pass nightly `-Zincremental-verify-ich` with
    //    ZERO `ignoring cache`!
    let _ = fs::remove_file(&inc_log);
    fs::write(
        wt1.join("core_lib/src/edit.rs"),
        "pub fn e(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&wt1, "core_lib/src/edit.rs");
    assert!(
        ok && v["mode"] == "rustc-direct",
        "wt1 first diag should pass direct: {v}"
    );
    assert!(
        counter_val("diag_inc_seeded") >= 1,
        "wt1 first diag must seed overlay/inc from target/debug/incremental: {}",
        stats_json()
    );
    if nightly.is_some() {
        let log = fs::read_to_string(&inc_log).unwrap_or_default();
        assert!(
            log.contains("[incremental]"),
            "expected nightly incremental info: {log}"
        );
        assert!(
            !log.contains("ignoring cache"),
            "same-worktree seeded incremental cache must be accepted by rustc:\n{log}"
        );
        assert!(
            !log.contains("lock file"),
            "seeded incremental session must have sibling .lock file:\n{log}"
        );
        assert!(
            !log.contains("could not find file for work product"),
            "seeded incremental session must omit work-products.bin so rustc reuses dep-graph:\n{log}"
        );
    }

    // 3. Whole-build restore `wt2` (`build_hit == 1`, so `wt2/target/debug/incremental/`
    //    is completely empty!), then REMOVE `wt1/target` so Priority 2a is gone and
    //    `wt2` MUST seed from Jato's BLAKE3-verified CAS `saved state` (Priority 2b)!
    //    Then edit upstream `core_lib` signature in `wt2` so `mid_lib` fails with E0061.
    success(&mut jato_cmd(
        &wt2,
        true,
        &["check", "--workspace", "--all-targets"],
    ));
    assert_eq!(
        counter_val("build_hit"),
        1,
        "wt2 should restore whole build"
    );
    fs::remove_dir_all(wt1.join("target")).unwrap();

    let seeds_before_wt2 = counter_val("diag_inc_seeded");
    let _ = fs::remove_file(&inc_log);
    fs::write(
        wt2.join("core_lib/src/lib.rs"),
        "pub mod keep;\npub mod edit;\npub fn api(x: i32, y: i32) -> i32 { keep::k() + edit::e(x) + y }\n\
         #[cfg(test)]\nmod tests { #[test] fn t() { assert_eq!(super::api(1, 0), 11); } }\n",
    )
    .unwrap();
    let (ok, v) = run_diag_json(&wt2, "mid_lib/src/lib.rs");
    assert!(
        !ok && v["mode"] == "rustc-direct" && v["compiler_check"] == "failed",
        "restored wt2 with edited upstream signature MUST fail direct with E0061: {v}"
    );
    assert!(
        v.to_string().contains("E0061"),
        "expected E0061 in wt2: {v}"
    );
    assert!(
        counter_val("diag_inc_seeded") >= seeds_before_wt2 + 2,
        "restored wt2 must seed both core_lib and mid_lib from CAS saved state: {}",
        stats_json()
    );
    if nightly.is_some() {
        let log = fs::read_to_string(&inc_log).unwrap_or_default();
        assert!(
            log.contains("[incremental]"),
            "expected nightly incremental info: {log}"
        );
        assert!(
            !log.contains("ignoring cache"),
            "cross-worktree CAS-seeded incremental cache must be accepted & verified by nightly rustc:\n{log}"
        );
        assert!(
            !log.contains("lock file"),
            "CAS-seeded incremental session must have sibling .lock file:\n{log}"
        );
        assert!(
            !log.contains("could not find file for work product"),
            "CAS-seeded incremental session must omit work-products.bin so rustc reuses dep-graph:\n{log}"
        );
    }

    // 4. Verify `jato stats` reports `inc seeds`.
    let stats_out =
        String::from_utf8(success(&mut jato_cmd(&wt2, false, &["stats"])).stdout).unwrap();
    assert!(
        stats_out.contains("inc seeds"),
        "jato stats should report inc seeds:\n{stats_out}"
    );
}

#[test]
fn diag_ignores_vendored_crate_plans_from_sibling_worktree() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let external = dir.path().join("external/ext_dep");
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");

    // External dependency living outside the workspace (mirrors a crates.io dep
    // like `sqlx-core` that has no CheckPlan in `wt1`).
    write(
        external.join("Cargo.toml"),
        "[package]\nname = \"ext_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        external.join("src/lib.rs"),
        "pub fn ext_val() -> i32 { 7 }\n",
    );

    write(
        wt1.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\n",
    );
    write(
        wt1.join("app/Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\next_dep = {{ path = \"{}\" }}\n",
            external.display()
        ),
    );
    write(
        wt1.join("app/src/lib.rs"),
        "pub fn run() -> i32 { ext_dep::ext_val() }\n",
    );

    let mut lock_cmd = Command::new(env!("CARGO"));
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(&wt1, &["add", "Cargo.toml", "Cargo.lock", "app"]);
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );

    let jato_cmd = |work: &Path, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(work)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. Warm `wt1` against the external `ext_dep` (no CheckPlan for `ext_dep`).
    success(&mut jato_cmd(&wt1, &["check", "--workspace"]));

    // 2. In sibling worktree `wt2` ONLY, vendor `vendor/ext_dep` inside the
    //    workspace and check it — recording `ext_dep` into shared `SCOPE_REPO`.
    write(
        wt2.join("vendor/ext_dep/Cargo.toml"),
        "[package]\nname = \"ext_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        wt2.join("vendor/ext_dep/src/lib.rs"),
        "pub fn ext_val() -> i32 { 7 }\n",
    );
    write(
        wt2.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\next_dep = { path = \"../vendor/ext_dep\" }\n",
    );
    success(&mut jato_cmd(&wt2, &["check", "--workspace"]));

    // 3. Back in `wt1` (where `vendor/ext_dep` does NOT exist!), edit `app` and
    //    run `jato diag`. `wt2`'s vendored `SCOPE_REPO` plan for `ext_dep` MUST
    //    NOT poison `wt1`'s `workspace_crates` or trigger an `upstream_plan`
    //    fallback loop.
    write(
        wt1.join("app/src/lib.rs"),
        "pub fn run() -> i32 { ext_dep::ext_val() + 1 }\n",
    );
    let out = jato_cmd(&wt1, &["diag", "--json", "app/src/lib.rs"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        out.status.success() && v["mode"] == "rustc-direct",
        "wt1 diag must stay rustc-direct despite sibling vendored ext_dep: {v}"
    );
    let stats: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&wt1, &["stats", "--json"])).stdout).unwrap();
    assert_eq!(
        stats["counters"]["diag_fb_upstream_plan"]
            .as_u64()
            .unwrap_or(0),
        0,
        "sibling vendored crate must not cause upstream_plan fallback: {stats}"
    );

    // 4. Even in `wt2` itself after removing `vendor/ext_dep` and switching back
    //    to the external dep, `wt2`'s old `SCOPE_WORKSPACE` plan for `ext_dep`
    //    must not poison `wt2` either.
    fs::remove_dir_all(wt2.join("vendor")).unwrap();
    write(
        wt2.join("app/Cargo.toml"),
        &format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\next_dep = {{ path = \"{}\" }}\n",
            external.display()
        ),
    );
    success(&mut jato_cmd(&wt2, &["check", "--workspace"]));
    write(
        wt2.join("app/src/lib.rs"),
        "pub fn run() -> i32 { ext_dep::ext_val() + 2 }\n",
    );
    let out2 = jato_cmd(&wt2, &["diag", "--json", "app/src/lib.rs"])
        .output()
        .unwrap();
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert!(
        out2.status.success() && v2["mode"] == "rustc-direct",
        "wt2 diag after removing vendor/ext_dep must stay rustc-direct: {v2}"
    );
}

#[test]
fn divergent_worktrees_compile_same_crate_in_parallel_without_false_coalescing() {
    if !observes() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let dir = scratch();
    let cache = dir.path().join("cache");
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");
    let real_rustc = String::from_utf8(
        Command::new("rustup")
            .args(["which", "rustc"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
            .unwrap_or_else(|| Command::new("which").arg("rustc").output().unwrap().stdout),
    )
    .unwrap()
    .trim()
    .to_owned();

    // Wrapper that enforces simultaneous entry into `rustc` for `--crate-name app`
    // across `wt1` and `wt2`. If `wt1` and `wt2` falsely serialize on `recipes.lock`,
    // the holder waits 12 s for the waiter that can never enter, and fails!
    let wrapper = dir.path().join("barrier-rustc.sh");
    write(
        &wrapper,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             is_app=0\n\
             prev=\"\"\n\
             for a in \"$@\"; do\n\
               if [ \"$prev\" = \"--crate-name\" ] && [ \"$a\" = \"app\" ]; then is_app=1; fi\n\
               prev=\"$a\"\n\
             done\n\
             if [ \"$is_app\" = \"1\" ] && [ -n \"${{JATO_TEST_BARRIER_DIR:-}}\" ] && [ -n \"${{JATO_TEST_PEER:-}}\" ]; then\n\
               touch \"$JATO_TEST_BARRIER_DIR/entered-$JATO_TEST_SELF\"\n\
               deadline=$(( $(date +%s) + 12 ))\n\
               while [ ! -f \"$JATO_TEST_BARRIER_DIR/entered-$JATO_TEST_PEER\" ]; do\n\
                 if [ \"$(date +%s)\" -ge \"$deadline\" ]; then\n\
                   echo \"FALSE_COALESCE_SERIALIZED: $JATO_TEST_SELF waited 12s for $JATO_TEST_PEER\" >&2\n\
                   exit 42\n\
                 fi\n\
                 sleep 0.05\n\
               done\n\
             fi\n\
             exec \"{real_rustc}\" \"$@\"\n"
        ),
    );
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    for wt in [&wt1, &wt2] {
        write(
            wt.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"leaf\", \"app\"]\n",
        );
        write(
            wt.join("leaf/Cargo.toml"),
            "[package]\nname = \"leaf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(wt.join("leaf/src/lib.rs"), "pub fn v() -> i32 { 10 }\n");
        write(
            wt.join("app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nleaf = { path = \"../leaf\" }\n",
        );
        // Identical crate root `app/src/lib.rs` in BOTH worktrees!
        write(
            wt.join("app/src/lib.rs"),
            "mod sub;\npub fn total() -> i32 { leaf::v() + sub::s() }\n",
        );
        write(wt.join("app/src/sub.rs"), "pub fn s() -> i32 { 1 }\n");
    }
    let mut lock_cmd = Command::new(env!("CARGO"));
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    fs::copy(wt1.join("Cargo.lock"), wt2.join("Cargo.lock")).unwrap();

    let run_jato = |work: &Path,
                    cargo_home: &Path,
                    barrier: Option<(&Path, &str, &str)>,
                    args: &[&str]|
     -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(work)
            .env("JATO_CACHE_DIR", &cache)
            .env("CARGO_HOME", cargo_home)
            .env("CARGO_NET_OFFLINE", "true")
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env("JATO_JOBS", "8")
            .env("RUSTC", &wrapper)
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .args(args);
        if let Some((bdir, me, peer)) = barrier {
            cmd.env("JATO_TEST_BARRIER_DIR", bdir)
                .env("JATO_TEST_SELF", me)
                .env("JATO_TEST_PEER", peer);
        } else {
            cmd.env_remove("JATO_TEST_BARRIER_DIR")
                .env_remove("JATO_TEST_SELF")
                .env_remove("JATO_TEST_PEER");
        }
        cmd
    };
    let ch1 = dir.path().join("cargo-home-1");
    let ch2 = dir.path().join("cargo-home-2");

    // Case A: identical `leaf` and identical `app/src/lib.rs`, DIFFERENT submodule `app/src/sub.rs`.
    write(wt1.join("app/src/sub.rs"), "pub fn s() -> i32 { 101 }\n");
    write(wt2.join("app/src/sub.rs"), "pub fn s() -> i32 { 202 }\n");
    // Pre-build `leaf` so both `app` checks start immediately on `app`.
    success(&mut run_jato(&wt1, &ch1, None, &["check", "-p", "leaf"]));
    success(&mut run_jato(&wt2, &ch2, None, &["check", "-p", "leaf"]));

    let barrier_a = dir.path().join("barrier-a");
    fs::create_dir_all(&barrier_a).unwrap();
    let c1 = run_jato(
        &wt1,
        &ch1,
        Some((&barrier_a, "wt1", "wt2")),
        &["check", "-p", "app"],
    )
    .spawn()
    .unwrap();
    let c2 = run_jato(
        &wt2,
        &ch2,
        Some((&barrier_a, "wt2", "wt1")),
        &["check", "-p", "app"],
    )
    .spawn()
    .unwrap();
    let o1 = c1.wait_with_output().unwrap();
    let o2 = c2.wait_with_output().unwrap();
    assert!(
        o1.status.success() && o2.status.success(),
        "Case A (different submodule) must compile in parallel without false coalescing!\nwt1={}\nwt2={}",
        String::from_utf8_lossy(&o1.stderr),
        String::from_utf8_lossy(&o2.stderr)
    );

    // Case B: IDENTICAL `app/src/lib.rs` AND `app/src/sub.rs`, DIFFERENT upstream `leaf` `--extern` `.rmeta`!
    write(wt1.join("app/src/sub.rs"), "pub fn s() -> i32 { 777 }\n");
    write(wt2.join("app/src/sub.rs"), "pub fn s() -> i32 { 777 }\n");
    write(wt1.join("leaf/src/lib.rs"), "pub fn v() -> i32 { 111 }\n");
    write(wt2.join("leaf/src/lib.rs"), "pub fn v() -> i32 { 222 }\n");
    success(&mut run_jato(&wt1, &ch1, None, &["check", "-p", "leaf"]));
    success(&mut run_jato(&wt2, &ch2, None, &["check", "-p", "leaf"]));

    let barrier_b = dir.path().join("barrier-b");
    fs::create_dir_all(&barrier_b).unwrap();
    let c1 = run_jato(
        &wt1,
        &ch1,
        Some((&barrier_b, "wt1", "wt2")),
        &["check", "-p", "app"],
    )
    .spawn()
    .unwrap();
    let c2 = run_jato(
        &wt2,
        &ch2,
        Some((&barrier_b, "wt2", "wt1")),
        &["check", "-p", "app"],
    )
    .spawn()
    .unwrap();
    let o1 = c1.wait_with_output().unwrap();
    let o2 = c2.wait_with_output().unwrap();
    assert!(
        o1.status.success() && o2.status.success(),
        "Case B (different upstream --extern) must compile in parallel without false coalescing!\nwt1={}\nwt2={}",
        String::from_utf8_lossy(&o1.stderr),
        String::from_utf8_lossy(&o2.stderr)
    );
}

#[test]
fn diag_relocated_plan_prefers_matching_stem_affinity_over_newer_sibling_feature_stem() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");
    let wt3 = dir.path().join("wt3");

    write(
        wt1.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"core_lib\", \"app\"]\n",
    );
    write(
        wt1.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [features]\nextra = []\n",
    );
    write(
        wt1.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 1 }\n\
         #[cfg(feature = \"extra\")]\npub fn extra_only() -> i32 { 99 }\n",
    );
    write(
        wt1.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [features]\nextra = [\"core_lib/extra\"]\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    );
    write(
        wt1.join("app/src/lib.rs"),
        "pub fn call() -> i32 { core_lib::base() }\n",
    );

    let mut lock_cmd = Command::new(env!("CARGO"));
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(
        &wt1,
        &["add", "Cargo.toml", "Cargo.lock", "core_lib", "app"],
    );
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt3", wt3.to_str().unwrap()],
    );

    let jato_cmd = |work: &Path, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(work)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. `wt1` checks `app` with default features (Stem A) into shared `SCOPE_REPO`.
    success(&mut jato_cmd(&wt1, &["check", "-p", "app"]));

    // 2. `wt2` adds a new public fn upstream and checks `core_lib` ONLY with
    //    default features (matching Stem A's `core_lib` stem on disk in `wt2/target`),
    //    then runs `jato diag` on `app` — pinning `wt2`'s overlay to Stem A.
    write(
        wt2.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 1 }\npub fn probe() -> i32 { 42 }\n\
         #[cfg(feature = \"extra\")]\npub fn extra_only() -> i32 { 99 }\n",
    );
    success(&mut jato_cmd(&wt2, &["check", "-p", "core_lib"]));
    write(
        wt2.join("app/src/lib.rs"),
        "pub fn call() -> i32 { core_lib::base() + core_lib::probe() }\n",
    );
    let out1 = jato_cmd(&wt2, &["diag", "--json", "app/src/lib.rs"])
        .output()
        .unwrap();
    let v1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert!(
        out1.status.success() && v1["mode"] == "rustc-direct",
        "wt2 initial diag must pass direct on Stem A: {v1}"
    );

    // 3. Wait 1s so `wt3` gets a strictly newer `recorded_at_secs`, then `wt3`
    //    checks `app --features extra` (a DIFFERENT feature-unification Stem B!)
    //    into shared `SCOPE_REPO`.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    success(&mut jato_cmd(
        &wt3,
        &["check", "-p", "app", "--features", "extra"],
    ));

    // 4. Back in `wt2`, change `probe()` signature so `app` fails with E0061
    //    AND keep a second check verifying `app` stays on Stem A (where
    //    `cfg(feature = "extra")` is OFF — if `wt2` were hijacked onto `wt3`'s
    //    newer Stem B, `cfg(feature = "extra")` would turn ON!).
    write(
        wt2.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 1 }\npub fn probe(x: i32) -> i32 { x }\n\
         #[cfg(feature = \"extra\")]\npub fn extra_only() -> i32 { 99 }\n",
    );
    write(
        wt2.join("app/src/lib.rs"),
        "#[cfg(feature = \"extra\")]\ncompile_error!(\"HIJACKED_TO_WT3_STEM_B\");\n\
         pub fn call() -> i32 { core_lib::base() + core_lib::probe() }\n",
    );
    let out2 = jato_cmd(&wt2, &["diag", "--json", "app/src/lib.rs"])
        .output()
        .unwrap();
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert!(
        !out2.status.success() && v2["mode"] == "rustc-direct" && v2["compiler_check"] == "failed",
        "wt2 diag must stay direct and report E0061 without switching to wt3 Stem B: {v2}"
    );
    let s2 = v2.to_string();
    assert!(
        s2.contains("E0061") && !s2.contains("HIJACKED_TO_WT3_STEM_B"),
        "wt2 must stay pinned to default-feature Stem A (not hijacked to wt3 Stem B): {v2}"
    );
}

#[test]
fn diag_never_seeds_link_dep_graph_into_metadata_and_reports_unchecked_crates() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let ws = dir.path().join("ws");

    // Mirror `pdf-inspector` (excluded vendored path crate with opt-level=2
    // and a generic `pages(impl IntoIterator<Item = u32>)`) -> `mid_pdf` -> `top_app`.
    write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"mid_pdf\", \"top_app\"]\n\
         exclude = [\"vendor/pdf_up\"]\n\
         [profile.dev.package.\"*\"]\nopt-level = 2\ndebug = false\n",
    );
    write(
        ws.join("vendor/pdf_up/Cargo.toml"),
        "[package]\nname = \"pdf_up\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        ws.join("vendor/pdf_up/src/lib.rs"),
        "pub struct PdfOptions { pub pages: Option<Vec<u32>> }\n\
         impl PdfOptions {\n\
             pub fn new() -> Self { Self { pages: None } }\n\
             pub fn pages(mut self, pages: impl IntoIterator<Item = u32>) -> Self {\n\
                 self.pages = Some(pages.into_iter().collect());\n\
                 self\n\
             }\n\
         }\n",
    );
    write(
        ws.join("mid_pdf/Cargo.toml"),
        "[package]\nname = \"mid_pdf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\npdf_up = { path = \"../vendor/pdf_up\" }\n",
    );
    write(
        ws.join("mid_pdf/src/lib.rs"),
        "pub fn extract(max: u32) -> usize {\n\
             let opts = pdf_up::PdfOptions::new().pages(1..=max);\n\
             opts.pages.map_or(0, |v| v.len())\n\
         }\n",
    );
    write(
        ws.join("top_app/Cargo.toml"),
        "[package]\nname = \"top_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nmid_pdf = { path = \"../mid_pdf\" }\n",
    );
    write(
        ws.join("top_app/src/lib.rs"),
        "pub fn run(n: u32) -> usize { mid_pdf::extract(n) }\n",
    );

    let jato_cmd = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(&ws)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. Run `jato build --workspace` (`--emit=dep-info,metadata,link`).
    //    `target/debug/incremental/mid_pdf-*` now holds a `--emit=link`
    //    `dep-graph.bin` referencing `optimized_mir(pdf_up::PdfOptions::pages)`.
    success(&mut jato_cmd(&["build", "--workspace"]));

    // 2. Touch `pdf_up` so `jato diag` rebuilds `pdf_up` with `--emit=metadata`
    //    (omitting optimized MIR), AND plant a real type error (`E0308`) in `top_app`.
    write(
        ws.join("vendor/pdf_up/src/lib.rs"),
        "// touched comment\n\
         pub struct PdfOptions { pub pages: Option<Vec<u32>> }\n\
         impl PdfOptions {\n\
             pub fn new() -> Self { Self { pages: None } }\n\
             pub fn pages(mut self, pages: impl IntoIterator<Item = u32>) -> Self {\n\
                 self.pages = Some(pages.into_iter().collect());\n\
                 self\n\
             }\n\
         }\n",
    );
    write(
        ws.join("top_app/src/lib.rs"),
        "pub fn run(n: u32) -> usize { let _: usize = \"planted_error\"; mid_pdf::extract(n) }\n",
    );

    // 3. `jato diag -p top_app --json` MUST NOT adopt `mid_pdf`'s `--emit=link`
    //    `dep-graph.bin`, MUST NOT fail with `missing optimized MIR`, and MUST
    //    reach `top_app` and report the planted `E0308` error!
    let out1 = jato_cmd(&["diag", "-p", "top_app", "--errors-only", "--json"])
        .output()
        .unwrap();
    let v1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert!(
        !out1.status.success() && v1["mode"] == "rustc-direct" && v1["compiler_check"] == "failed",
        "diag must run rustc-direct and fail on planted top_app error: {v1}"
    );
    let s1 = v1.to_string();
    assert!(
        !s1.contains("missing optimized MIR"),
        "diag must never seed a --emit=link dep-graph into --emit=metadata: {v1}"
    );
    assert!(
        s1.contains("E0308"),
        "planted E0308 in downstream top_app must be reported: {v1}"
    );
    assert!(
        v1.get("unchecked_packages").is_none(),
        "top_app was checked, so unchecked_packages must be absent: {v1}"
    );

    // 4. Plant a REAL compile error in upstream `mid_pdf` while keeping the
    //    planted error in `top_app`. When `jato diag -p top_app` halts on
    //    `mid_pdf`, it MUST explicitly report `top_app` as unchecked in BOTH
    //    `--json` (`unchecked_packages`) and text output (`not checked:`).
    write(
        ws.join("mid_pdf/src/lib.rs"),
        "pub fn extract(max: u32) -> usize { let _: u32 = \"upstream_err\"; max as usize }\n",
    );
    let out2 = jato_cmd(&["diag", "-p", "top_app", "--errors-only", "--json"])
        .output()
        .unwrap();
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert!(
        !out2.status.success() && v2["mode"] == "rustc-direct",
        "diag must run rustc-direct on upstream error: {v2}"
    );
    assert_eq!(
        v2["unchecked_packages"],
        serde_json::json!(["top_app"]),
        "halting on upstream mid_pdf must name top_app in unchecked_packages: {v2}"
    );
    let out2_txt = jato_cmd(&["diag", "-p", "top_app", "--errors-only"])
        .output()
        .unwrap();
    let txt2 = String::from_utf8_lossy(&out2_txt.stdout);
    assert!(
        txt2.contains("not checked: top_app"),
        "text diag output must explicitly state unchecked crates:\n{txt2}"
    );

    // 5. Verify `.jato-inc-v2` self-cleaning: fix `mid_pdf`, plant a poisoned
    //    pre-0.22.9 `overlay/inc/` (missing `.jato-inc-v2` marker) with a dummy
    //    file, and confirm `jato diag` wipes it, stamps `.jato-inc-v2`, and
    //    reports `top_app`'s planted `E0308` cleanly.
    write(
        ws.join("mid_pdf/src/lib.rs"),
        "pub fn extract(max: u32) -> usize {\n\
             let opts = pdf_up::PdfOptions::new().pages(1..=max);\n\
             opts.pages.map_or(0, |v| v.len())\n\
         }\n",
    );
    let mut cleaned_any = false;
    for entry in fs::read_dir(cache.join("diag")).unwrap().flatten() {
        let inc = entry.path().join("inc");
        if inc.is_dir() {
            let _ = fs::remove_file(inc.join(".jato-inc-v2"));
            write(inc.join("stale-pre-0229.marker"), "poison");
            let _ = fs::remove_dir_all(entry.path().join("cache"));
            cleaned_any = true;
        }
    }
    let _ = fs::remove_dir_all(cache.join("diag/shared"));
    assert!(cleaned_any, "expected diag overlay inc dir to exist");
    let out3 = jato_cmd(&["diag", "-p", "top_app", "--errors-only", "--json"])
        .output()
        .unwrap();
    let v3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert!(
        !out3.status.success()
            && v3["mode"] == "rustc-direct"
            && v3.to_string().contains("E0308")
            && !v3.to_string().contains("missing optimized MIR"),
        "diag must self-clean pre-0.22.9 overlay/inc and report E0308: {v3}"
    );
    for entry in fs::read_dir(cache.join("diag")).unwrap().flatten() {
        let inc = entry.path().join("inc");
        if inc.is_dir() {
            assert!(inc.join(".jato-inc-v2").is_file());
            assert!(!inc.join("stale-pre-0229.marker").exists());
        }
    }

    // 6. Defense-in-depth (`diag_fb_rustc_inc`): even if a `dep-graph.bin` inside
    //    `overlay/inc/mid_pdf-*` is forcibly replaced with the `--emit=link`
    //    `dep-graph.bin` (carrying the overlay's own 8-byte option mark), `jato diag`
    //    must catch `missing optimized MIR`, wipe `overlay/inc/mid_pdf-*`, fall
    //    back cleanly to Cargo (`diag_fb_rustc_inc == 1`), STILL report the
    //    planted `E0308` in `top_app`, and recover to `rustc-direct` on the next run!
    let mut poisoned_mid = false;
    let link_inc_root = ws.join("target/debug/incremental");
    let link_mid_dir = fs::read_dir(&link_inc_root)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("mid_pdf-"))
        })
        .expect("expected link-build mid_pdf incremental dir");
    let link_sess = fs::read_dir(&link_mid_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("s-") && !n.ends_with("-working"))
        })
        .expect("expected completed link session for mid_pdf");
    let link_dg = fs::read(link_sess.join("dep-graph.bin")).unwrap();
    let link_qc = fs::read(link_sess.join("query-cache.bin")).unwrap();
    let hlen = 7 + link_dg[6] as usize;
    for entry in fs::read_dir(cache.join("diag")).unwrap().flatten() {
        let ov_mid = entry
            .path()
            .join("inc")
            .join(link_mid_dir.file_name().unwrap());
        if !ov_mid.is_dir() {
            continue;
        }
        let ov_sess = fs::read_dir(&ov_mid)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("s-") && !n.ends_with("-working"))
            })
            .expect("expected overlay mid_pdf session");
        let ov_dg = fs::read(ov_sess.join("dep-graph.bin")).unwrap();
        let meta_mark = &ov_dg[hlen..hlen + 8];
        let mut forged = link_dg.clone();
        forged[hlen..hlen + 8].copy_from_slice(meta_mark);
        fs::write(ov_sess.join("dep-graph.bin"), &forged).unwrap();
        fs::write(ov_sess.join("query-cache.bin"), &link_qc).unwrap();
        let _ = fs::remove_file(ov_sess.join("work-products.bin"));
        let _ = fs::remove_file(ov_sess.join("metadata.rmeta"));
        let _ = fs::remove_dir_all(entry.path().join("cache"));
        poisoned_mid = true;
    }
    let _ = fs::remove_dir_all(cache.join("diag/shared"));
    assert!(poisoned_mid, "expected to poison overlay mid_pdf session");

    let out4 = jato_cmd(&["diag", "-p", "top_app", "--errors-only", "--json"])
        .output()
        .unwrap();
    let v4: serde_json::Value = serde_json::from_slice(&out4.stdout).unwrap();
    assert!(
        !out4.status.success()
            && v4["source"] == "cargo-check"
            && v4["fallback_reason"] == "direct rustc reported incremental/MIR cache mismatch"
            && v4.to_string().contains("E0308")
            && !v4.to_string().contains("missing optimized MIR"),
        "poisoned MIR error must trigger clean diag_fb_rustc_inc Cargo fallback and report E0308: {v4}"
    );
    let stats4: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&["stats", "--json"])).stdout).unwrap();
    assert_eq!(
        stats4["counters"]["diag_fb_rustc_inc"]
            .as_u64()
            .unwrap_or(0),
        1,
        "diag_fb_rustc_inc must be incremented: {stats4}"
    );
    let stats_text = String::from_utf8(success(&mut jato_cmd(&["stats"])).stdout).unwrap();
    assert!(
        stats_text.contains("rustc_inc=1"),
        "jato stats must display rustc_inc=1:\n{stats_text}"
    );
    // Next diag must run `rustc-direct` cleanly because `overlay/inc/mid_pdf-*` was wiped!
    let out5 = jato_cmd(&["diag", "-p", "top_app", "--errors-only", "--json"])
        .output()
        .unwrap();
    let v5: serde_json::Value = serde_json::from_slice(&out5.stdout).unwrap();
    assert!(
        !out5.status.success()
            && v5["mode"] == "rustc-direct"
            && v5.to_string().contains("E0308")
            && !v5.to_string().contains("missing optimized MIR"),
        "subsequent diag after rustc_inc wipe must recover to rustc-direct: {v5}"
    );
}

#[test]
fn diag_whole_build_restore_adopts_workspace_plans_immune_to_sibling_branch_edits() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");
    let wt3 = dir.path().join("wt3");

    write(
        wt1.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"core_lib\", \"mid_lib\", \"app_lib\"]\n",
    );
    write(
        wt1.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        wt1.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 1 }\n",
    );
    write(
        wt1.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    );
    write(
        wt1.join("mid_lib/src/lib.rs"),
        "pub fn mid() -> i32 { core_lib::base() + 10 }\n",
    );
    write(
        wt1.join("app_lib/Cargo.toml"),
        "[package]\nname = \"app_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nmid_lib = { path = \"../mid_lib\" }\n",
    );
    write(
        wt1.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 100 }\n",
    );

    let mut lock_cmd = Command::new(env!("CARGO"));
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(
        &wt1,
        &[
            "add",
            "Cargo.toml",
            "Cargo.lock",
            "core_lib",
            "mid_lib",
            "app_lib",
        ],
    );
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt3", wt3.to_str().unwrap()],
    );

    let jato_cmd = |work: &Path, whole: bool, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(work)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", if whole { "1" } else { "0" })
            .env("JATO_STATE_MIN_MS", "0")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. `wt1` checks `--workspace` and records the whole build + metadata-only CheckPlans.
    success(&mut jato_cmd(&wt1, true, &["check", "--workspace"]));

    // 2. Sibling branch `wt3` edits `core_lib` (same Cargo.lock!) and checks `--workspace`
    //    at a strictly newer timestamp — previously clobbering `SCOPE_REPO` for `core_lib`.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(
        wt3.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 999 }\n",
    );
    success(&mut jato_cmd(&wt3, false, &["check", "--workspace"]));

    // 3. `wt2` (same commit as `wt1`) gets a whole-build restore from `wt1`.
    success(&mut jato_cmd(&wt2, true, &["check", "--workspace"]));
    let stats_after_restore: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&wt2, false, &["stats", "--json"])).stdout)
            .unwrap();
    assert!(
        stats_after_restore["counters"]["build_hit"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "wt2 must hit whole-build restore: {stats_after_restore}"
    );

    // 4. `wt2` edits ONLY `app_lib` and runs `jato diag -p app_lib --json`.
    //    `wt2` must keep `wt1`'s adopted `core_lib` and `mid_lib` plans (NEVER
    //    rebuilding `core_lib` or `mid_lib` because of `wt3`'s edit!) and seed
    //    `app_lib` warm from `wt1`.
    write(
        wt2.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 200 }\n",
    );
    let out = jato_cmd(&wt2, false, &["diag", "-p", "app_lib", "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        out.status.success() && v["mode"] == "rustc-direct",
        "wt2 diag after whole-build restore must run rustc-direct: {v}"
    );
    assert_eq!(
        v["packages"],
        serde_json::json!(["app_lib"]),
        "wt2 must NOT rebuild untouched upstream core_lib/mid_lib due to sibling wt3 edit: {v}"
    );
    let stats_after_diag: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&wt2, false, &["stats", "--json"])).stdout)
            .unwrap();
    assert!(
        stats_after_diag["counters"]["diag_inc_seeded"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "wt2 must warm-seed app_lib incremental state from wt1 after whole-build restore: {stats_after_diag}"
    );
}

#[test]
fn diag_halted_upstream_reports_diagnostics_and_unchecked_on_direct_and_cargo_paths() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let ws = dir.path().join("ws");

    write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"core_lib\", \"mid_lib\", \"app_lib\"]\n",
    );
    write(
        ws.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        ws.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 1 }\n",
    );
    write(
        ws.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    );
    write(
        ws.join("mid_lib/src/lib.rs"),
        "pub fn mid() -> i32 { core_lib::base() + 10 }\n",
    );
    write(
        ws.join("app_lib/Cargo.toml"),
        "[package]\nname = \"app_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nmid_lib = { path = \"../mid_lib\" }\n",
    );
    write(
        ws.join("app_lib/build.rs"),
        "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
    );
    write(
        ws.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 100 }\n",
    );

    let jato_cmd = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(&ws)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. Fresh cache `jato stats --json` MUST include zero-valued known counters
    //    (e.g. `diag_fb_rustc_inc: 0`, `diag_fb_rustc_extern: 0`), while human
    //    `jato stats` omits zero-valued trailing raw counters.
    let fresh_json: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&["stats", "--json"])).stdout).unwrap();
    assert_eq!(
        fresh_json["counters"].get("diag_fb_rustc_inc"),
        Some(&serde_json::json!(0)),
        "jato stats --json must emit zero-valued diag_fb_rustc_inc: {fresh_json}"
    );
    assert_eq!(
        fresh_json["counters"].get("diag_fb_rustc_extern"),
        Some(&serde_json::json!(0)),
        "jato stats --json must emit zero-valued diag_fb_rustc_extern: {fresh_json}"
    );
    assert_eq!(
        fresh_json["counters"].get("coalesce_waits"),
        Some(&serde_json::json!(0)),
        "jato stats --json must emit zero-valued coalesce_waits: {fresh_json}"
    );
    let fresh_txt = String::from_utf8(success(&mut jato_cmd(&["stats"])).stdout).unwrap();
    assert!(
        !fresh_txt.contains("diag_fb_rustc_inc"),
        "human `jato stats` must stay concise and omit zero trailing counters:\n{fresh_txt}"
    );

    // 2. Warm CheckPlans cleanly, then plant errors in BOTH upstream `core_lib`
    //    and downstream `app_lib`.
    success(&mut jato_cmd(&["check", "--workspace"]));
    write(
        ws.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { \"upstream_type_err\" }\n",
    );
    write(
        ws.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { \"downstream_type_err\" }\n",
    );

    // 3. Direct path with explicit downstream file (`jato diag app_lib/src/lib.rs`):
    //    MUST surface the blocking upstream `E0308` in `core_lib/src/lib.rs` in
    //    both `--json` (`diagnostics`) and text output, alongside `unchecked_packages`
    //    and `unverified_files`.
    let out_direct = jato_cmd(&["diag", "--json", "app_lib/src/lib.rs"])
        .output()
        .unwrap();
    assert!(
        !out_direct.status.success(),
        "direct diag must fail on upstream error"
    );
    let v_direct: serde_json::Value = serde_json::from_slice(&out_direct.stdout).unwrap();
    assert_eq!(v_direct["mode"], "rustc-direct", "{v_direct}");
    assert_eq!(v_direct["compiler_check"], "failed", "{v_direct}");
    assert_eq!(
        v_direct["packages"],
        serde_json::json!(["core_lib"]),
        "{v_direct}"
    );
    assert_eq!(
        v_direct["unchecked_packages"],
        serde_json::json!(["app_lib", "mid_lib"]),
        "{v_direct}"
    );
    assert_eq!(
        v_direct["unverified_files"],
        serde_json::json!(["app_lib/src/lib.rs"]),
        "{v_direct}"
    );
    assert_eq!(v_direct["other_files_failed"], true, "{v_direct}");
    let diags_direct = v_direct["diagnostics"].as_array().unwrap();
    assert!(
        diags_direct
            .iter()
            .any(|d| d["code"] == "E0308" && d["file"] == "core_lib/src/lib.rs"),
        "halted direct diag with explicit downstream file must include blocking upstream E0308: {v_direct}"
    );
    let out_direct_txt = jato_cmd(&["diag", "app_lib/src/lib.rs"]).output().unwrap();
    let txt_direct = String::from_utf8_lossy(&out_direct_txt.stdout);
    assert!(
        txt_direct.contains("core_lib/src/lib.rs")
            && txt_direct.contains("E0308")
            && txt_direct.contains("not checked: app_lib, mid_lib"),
        "direct text output must print upstream E0308 and unchecked crates:\n{txt_direct}"
    );

    // 4. Cargo fallback path with `-p app_lib` (`jato diag --check -p app_lib`):
    //    even though `app_lib` has a `build.rs` (`custom-build` artifact), Cargo
    //    never checked `app_lib`'s lib target, so `unchecked_packages` MUST list
    //    `app_lib`, `packages` MUST list `core_lib`, and text MUST print `not checked:`.
    let out_cargo_pkg = jato_cmd(&["diag", "--check", "--json", "-p", "app_lib"])
        .output()
        .unwrap();
    assert!(
        !out_cargo_pkg.status.success(),
        "cargo diag -p app_lib must fail on upstream error"
    );
    let v_cargo_pkg: serde_json::Value = serde_json::from_slice(&out_cargo_pkg.stdout).unwrap();
    assert_eq!(v_cargo_pkg["source"], "cargo-check", "{v_cargo_pkg}");
    assert_eq!(
        v_cargo_pkg["packages"],
        serde_json::json!(["core_lib"]),
        "cargo fallback must report the failed upstream crate, not unchecked app_lib: {v_cargo_pkg}"
    );
    assert_eq!(
        v_cargo_pkg["unchecked_packages"],
        serde_json::json!(["app_lib"]),
        "cargo fallback must report app_lib as unchecked: {v_cargo_pkg}"
    );
    assert!(
        v_cargo_pkg["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E0308" && d["file"] == "core_lib/src/lib.rs"),
        "cargo fallback -p must include upstream E0308: {v_cargo_pkg}"
    );
    let out_cargo_pkg_txt = jato_cmd(&["diag", "--check", "-p", "app_lib"])
        .output()
        .unwrap();
    let txt_cargo_pkg = String::from_utf8_lossy(&out_cargo_pkg_txt.stdout);
    assert!(
        txt_cargo_pkg.contains("core_lib/src/lib.rs")
            && txt_cargo_pkg.contains("E0308")
            && txt_cargo_pkg.contains("not checked: app_lib"),
        "cargo fallback text output must print upstream E0308 and not checked:\n{txt_cargo_pkg}"
    );

    // 5. Cargo fallback path with explicit downstream file (`jato diag --check app_lib/src/lib.rs`):
    //    MUST report unchecked crates, unverified file, AND the blocking upstream E0308.
    let out_cargo_file = jato_cmd(&["diag", "--check", "--json", "app_lib/src/lib.rs"])
        .output()
        .unwrap();
    assert!(!out_cargo_file.status.success());
    let v_cargo_file: serde_json::Value = serde_json::from_slice(&out_cargo_file.stdout).unwrap();
    assert_eq!(v_cargo_file["source"], "cargo-check", "{v_cargo_file}");
    assert!(
        v_cargo_file["unchecked_packages"]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x == "app_lib")),
        "cargo fallback with file must list app_lib in unchecked_packages: {v_cargo_file}"
    );
    assert_eq!(
        v_cargo_file["unverified_files"],
        serde_json::json!(["app_lib/src/lib.rs"]),
        "{v_cargo_file}"
    );
    assert!(
        v_cargo_file["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "E0308" && d["file"] == "core_lib/src/lib.rs"),
        "cargo fallback with file must surface blocking upstream E0308: {v_cargo_file}"
    );
}

#[test]
fn diag_unit_hit_preserves_transitive_target_deps_and_captured_inc_mark() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let ext_leaf = dir.path().join("ext_leaf");
    let ext_mid = dir.path().join("ext_mid");
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");
    let wt3 = dir.path().join("wt3");

    // External (non-workspace) 2-level dependency chain: `app_top -> ext_mid -> ext_leaf`.
    // `app_top` calls `ext_mid::make()` returning `ext_leaf::Token`, forcing `rustc`
    // to load transitive `libext_leaf-*.rmeta` via `-L dependency=` even though
    // `ext_leaf` is NOT a direct `--extern` of `app_top`!
    write(
        ext_leaf.join("Cargo.toml"),
        "[package]\nname = \"ext_leaf\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        ext_leaf.join("src/lib.rs"),
        "#[derive(Debug, Clone, Copy)]\npub struct Token(pub u32);\n",
    );
    write(
        ext_mid.join("Cargo.toml"),
        &format!(
            "[package]\nname = \"ext_mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\next_leaf = {{ path = {:?} }}\n",
            ext_leaf.display()
        ),
    );
    write(
        ext_mid.join("src/lib.rs"),
        "pub fn make(v: u32) -> ext_leaf::Token { ext_leaf::Token(v) }\n",
    );

    write(
        wt1.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"app_top\"]\n",
    );
    write(
        wt1.join("app_top/Cargo.toml"),
        &format!(
            "[package]\nname = \"app_top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\next_mid = {{ path = {:?} }}\n",
            ext_mid.display()
        ),
    );
    write(
        wt1.join("app_top/src/lib.rs"),
        "pub fn run(v: u32) -> u32 { let t = ext_mid::make(v); t.0 }\n",
    );

    let mut lock_cmd = Command::new(env!("CARGO"));
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(&wt1, &["add", "Cargo.toml", "Cargo.lock", "app_top"]);
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt3", wt3.to_str().unwrap()],
    );

    let jato_cmd = |work: &Path, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(work)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            // Disable CAS `state_recipe` (Priority 2b) so cold `wt3` can ONLY
            // warm-seed via Priority 2a (`captured_target_dir` + `captured_inc_mark`
            // captured from `report.state` in `wt1` and preserved across `wt2`'s hit!).
            .env("JATO_STATE_MIN_MS", "999999999")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. `wt1` compiles fresh (cache miss -> records full `target_deps` including
    //    transitive `libext_leaf-*.rmeta`, AND `captured_inc_mark` via `report.state`).
    success(&mut jato_cmd(&wt1, &["check", "--workspace"]));

    // 2. `wt2` gets 100% Unit cache hits (`refresh_from_hit`, where `manifest.inputs`
    //    omits transitive `libext_leaf-*.rmeta` and `report` is `None`). Previously
    //    this truncated `SCOPE_REPO`'s `target_deps` and dropped `captured_inc_mark`!
    std::thread::sleep(std::time::Duration::from_millis(1100));
    success(&mut jato_cmd(&wt2, &["check", "--workspace"]));
    let stats_wt2: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&wt2, &["stats", "--json"])).stdout).unwrap();
    assert!(
        stats_wt2["counters"]["hit"].as_u64().unwrap_or(0) >= 3,
        "wt2 must hit unit cache for ext_leaf, ext_mid, and app_top: {stats_wt2}"
    );
    assert_eq!(
        stats_wt2["counters"]["state_saved"].as_u64().unwrap_or(0),
        0,
        "CAS saved state must remain disabled for this Priority 2a test: {stats_wt2}"
    );

    // 3. Completely COLD `wt3` (empty target/, never built!) edits `app_top` and
    //    runs `jato diag -p app_top --json`. It MUST:
    //    - materialize transitive `libext_leaf-*.rmeta` from CAS (0 `diag_fb_rustc_extern`),
    //    - run `rustc-direct` cleanly (no fallback), and
    //    - warm-seed `overlay/inc/` via Priority 2a (`diag_inc_seeded >= 1`) using
    //      the preserved `captured_inc_mark` + `wt1`'s `target/debug/incremental/`!
    write(
        wt3.join("app_top/src/lib.rs"),
        "pub fn run(v: u32) -> u32 { let t = ext_mid::make(v); t.0 + 1 }\n",
    );
    let out3 = jato_cmd(&wt3, &["diag", "-p", "app_top", "--json"])
        .output()
        .unwrap();
    let v3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert!(
        out3.status.success() && v3["mode"] == "rustc-direct",
        "cold wt3 diag must succeed rustc-direct using preserved transitive target_deps: {v3}"
    );
    let stats_wt3: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&wt3, &["stats", "--json"])).stdout).unwrap();
    assert_eq!(
        stats_wt3["counters"]["diag_fb_rustc_extern"],
        serde_json::json!(0),
        "cold wt3 must have zero diag_fb_rustc_extern fallbacks: {stats_wt3}"
    );
    assert!(
        stats_wt3["counters"]["diag_inc_seeded"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "cold wt3 must seed incremental state via preserved captured_inc_mark (Priority 2a): {stats_wt3}"
    );
}

#[test]
fn diag_near_build_adopts_workspace_plans_and_live_rmeta_beats_stale_workspace_plan() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");
    let wt3 = dir.path().join("wt3");

    write(
        wt1.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"base_lib\", \"mid_lib\", \"app_lib\"]\n",
    );
    write(
        wt1.join("base_lib/Cargo.toml"),
        "[package]\nname = \"base_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        wt1.join("base_lib/src/lib.rs"),
        "pub fn val() -> i32 { 1 }\n",
    );
    write(
        wt1.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nbase_lib = { path = \"../base_lib\" }\n",
    );
    write(
        wt1.join("mid_lib/src/lib.rs"),
        "pub fn mid() -> i32 { base_lib::val() + 10 }\n",
    );
    write(
        wt1.join("app_lib/Cargo.toml"),
        "[package]\nname = \"app_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nmid_lib = { path = \"../mid_lib\" }\n",
    );
    write(
        wt1.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 100 }\n",
    );

    let mut lock_cmd = Command::new(env!("CARGO"));
    lock_cmd.current_dir(&wt1).args(["generate-lockfile"]);
    success(&mut lock_cmd);
    git(&wt1, &["init", "-q"]);
    git(
        &wt1,
        &[
            "add",
            "Cargo.toml",
            "Cargo.lock",
            "base_lib",
            "mid_lib",
            "app_lib",
        ],
    );
    git(&wt1, &["commit", "-q", "-m", "init"]);
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt2", wt2.to_str().unwrap()],
    );
    git(
        &wt1,
        &["worktree", "add", "-q", "-b", "wt3", wt3.to_str().unwrap()],
    );

    let jato_cmd = |ws: &Path, whole: bool, args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(ws)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", if whole { "1" } else { "0" })
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. Warm BOTH persistent worktrees `wt1` and `wt2` on commit v1 so both
    //    have v1 `SCOPE_WORKSPACE` plans recorded for `base_lib`, `mid_lib`, `app_lib`.
    success(&mut jato_cmd(&wt1, true, &["check", "--workspace"]));
    success(&mut jato_cmd(&wt2, true, &["check", "--workspace"]));

    // 2. Simulate an upstream `.rs`-only merge on `main` (same `Cargo.lock`!):
    //    `wt1` edits `base_lib` to v2 and records a new whole build + `SCOPE_REPO` plans.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(
        wt1.join("base_lib/src/lib.rs"),
        "pub fn val() -> i32 { 2 }\npub fn extra() -> i32 { 3 }\n",
    );
    fs::remove_dir_all(wt1.join("target")).unwrap();
    success(&mut jato_cmd(&wt1, true, &["check", "--workspace"]));

    // 3. Persistent lane `wt2` merges the same `.rs`-only `base_lib` v2 change,
    //    keeps a local edit in `app_lib`, and gets a `build_near` restore into a
    //    fresh target (restoring `base_lib` v2 and `mid_lib` v2 without invoking
    //    `rustc` on them, only compiling `app_lib`).
    fs::remove_dir_all(wt2.join("target")).unwrap();
    write(
        wt2.join("base_lib/src/lib.rs"),
        "pub fn val() -> i32 { 2 }\npub fn extra() -> i32 { 3 }\n",
    );
    write(
        wt2.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 200 }\n",
    );
    success(&mut jato_cmd(&wt2, true, &["check", "--workspace"]));
    let stats_after_near: serde_json::Value =
        serde_json::from_slice(&success(&mut jato_cmd(&wt2, false, &["stats", "--json"])).stdout)
            .unwrap();
    assert!(
        stats_after_near["counters"]["build_near"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "wt2 must start from wt1's recorded whole build via build_near: {stats_after_near}"
    );

    // 4. Edit `app_lib` in `wt2` and run `jato diag`. Because `build_near`
    //    adopted the restored `base_lib`/`mid_lib` plans AND `load_workspace_plans`
    //    ranks `live_rmeta_matches` above `!relocated`, `jato diag` MUST NOT
    //    rebuild untouched `base_lib` or `mid_lib`!
    write(
        wt2.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 201 }\n",
    );
    let out2 = jato_cmd(&wt2, false, &["diag", "--json", "app_lib/src/lib.rs"])
        .output()
        .unwrap();
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert!(
        out2.status.success() && v2["mode"] == "rustc-direct",
        "wt2 diag after build_near must succeed rustc-direct: {v2}"
    );
    assert_eq!(
        v2["packages"],
        serde_json::json!(["app_lib"]),
        "wt2 diag must NOT rebuild untouched base_lib/mid_lib restored by build_near: {v2}"
    );
    assert_eq!(
        v2["targets_checked"],
        serde_json::json!(["app_lib (lib)"]),
        "{v2}"
    );

    // 5. Cold worktree `wt3` (empty target/, never built!) receives the same
    //    v2 `base_lib` + edited `app_lib`. Even though `SCOPE_REPO` holds BOTH
    //    v1 and v2 variants under the same `Cargo.lock`, `sources_match` +
    //    multi-variant clean CAS digest matching MUST materialize clean v2
    //    `base_lib`/`mid_lib` from CAS without rebuilding them!
    write(
        wt3.join("base_lib/src/lib.rs"),
        "pub fn val() -> i32 { 2 }\npub fn extra() -> i32 { 3 }\n",
    );
    write(
        wt3.join("app_lib/src/lib.rs"),
        "pub fn app() -> i32 { mid_lib::mid() + 300 }\n",
    );
    let out3 = jato_cmd(&wt3, false, &["diag", "--json", "app_lib/src/lib.rs"])
        .output()
        .unwrap();
    let v3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert!(
        out3.status.success() && v3["mode"] == "rustc-direct",
        "cold wt3 diag must succeed rustc-direct: {v3}"
    );
    assert_eq!(
        v3["packages"],
        serde_json::json!(["app_lib"]),
        "cold wt3 diag must materialize clean v2 upstream crates from CAS without rebuilding them: {v3}"
    );
}

#[test]
fn diag_rejects_partial_package_and_workspace_plans_before_reporting_success() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let ws = p.temp.path().join("workspace");
    write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers=['one','two']\nresolver='2'\n",
    );
    for pkg in ["one", "two"] {
        write(
            ws.join(pkg).join("Cargo.toml"),
            &format!("[package]\nname='{pkg}'\nversion='0.1.0'\nedition='2021'\n"),
        );
    }
    write(ws.join("one/src/lib.rs"), "pub fn value() -> u32 { 7 }\n");
    write(
        ws.join("one/src/main.rs"),
        "fn main() { let _: u32 = \"unchecked_bin\"; }\n",
    );
    write(
        ws.join("two/src/lib.rs"),
        "pub fn value() -> u32 { \"unchecked_member\" }\n",
    );
    success(p.command_in(&ws).args(["check", "-p", "one", "--lib"]));
    let refuse = |args: &[&str]| {
        let out = p
            .command_in(&ws)
            .args(["diag", "--json", "--no-fallback"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "missing plan for {args:?}: {out:?}"
        );
    };
    refuse(&["-p", "one"]);
    refuse(&["--workspace"]);
    let check = |args: &[&str]| {
        let out = p
            .command_in(&ws)
            .args(["diag", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["mode"], "check", "{report}");
        assert!(report.to_string().contains("E0308"), "{report}");
    };
    check(&["-p", "one"]);
    write(ws.join("one/src/main.rs"), "fn main() {}\n");
    success(p.command_in(&ws).args(["check", "-p", "one"]));
    success(
        p.command_in(&ws)
            .args(["diag", "--json", "--no-fallback", "-p", "one"]),
    );
    refuse(&["--workspace"]);
    check(&["--workspace"]);
    write(ws.join("two/src/lib.rs"), "pub fn value() -> u32 { 1 }\n");
    success(p.command_in(&ws).args(["check", "--workspace"]));
    success(
        p.command_in(&ws)
            .args(["diag", "--json", "--no-fallback", "--workspace"]),
    );
    write(
        ws.join("one/examples/broken.rs"),
        "fn main() { let _: u32 = \"unchecked_example\"; }\n",
    );
    refuse(&["-p", "one", "--all-targets"]);
    check(&["-p", "one", "--all-targets"]);
    success(
        p.command_in(&ws)
            .args(["diag", "--json", "--no-fallback", "-p", "one"]),
    );
}

#[test]
fn diag_package_scope_matches_cargo_check_and_reports_checked_unchecked_and_skipped_targets() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let ws = dir.path().join("ws");

    write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"core_lib\", \"app_pkg\"]\n",
    );
    write(
        ws.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        ws.join("core_lib/src/lib.rs"),
        "pub fn base() -> i32 { 1 }\n",
    );
    write(
        ws.join("app_pkg/Cargo.toml"),
        "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    );
    write(
        ws.join("app_pkg/src/lib.rs"),
        "pub fn lib_val() -> i32 { core_lib::base() + 1 }\n\
         #[cfg(test)]\nmod tests { #[test] fn ok() { assert_eq!(super::lib_val(), 2); } }\n",
    );
    write(
        ws.join("app_pkg/src/bin/cli.rs"),
        "fn main() { let _ = app_pkg::lib_val(); }\n",
    );
    write(
        ws.join("app_pkg/tests/integ.rs"),
        "#[test]\nfn integ_ok() { assert_eq!(app_pkg::lib_val(), 2); }\n",
    );

    let jato_cmd = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(&ws)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CI")
            .env_remove("RUST_TEST_THREADS")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_REMOTE")
            .env_remove("JATO_DISABLE")
            .args(args);
        cmd
    };

    // 1. Warm all targets (lib, bin:cli, lib tests, bin:cli tests, test:integ).
    success(&mut jato_cmd(&["check", "--workspace", "--all-targets"]));

    // 2. Plant a type error ONLY in `tests/integ.rs` while lib + bin stay clean.
    write(
        ws.join("app_pkg/tests/integ.rs"),
        "#[test]\nfn integ_broken() { let _: i32 = \"broken_test\"; }\n",
    );

    // 3. `jato diag -p app_pkg` WITHOUT `--all-targets` MUST match `jato check -p app_pkg`
    //    on BOTH direct and Cargo fallback paths: check lib + bin:cli only, pass,
    //    and report both `targets_checked` and `targets_skipped` in JSON and text.
    for (label, extra_args, expected_source) in [
        (
            "direct",
            &["diag", "-p", "app_pkg", "--json"][..],
            "rustc-direct",
        ),
        (
            "cargo-fallback",
            &["diag", "--check", "-p", "app_pkg", "--json"][..],
            "cargo-check",
        ),
    ] {
        let out = jato_cmd(extra_args).output().unwrap();
        assert!(
            out.status.success(),
            "{label}: -p app_pkg without --all-targets must ignore tests/integ.rs error: {out:?}"
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["source"], expected_source, "{label}: {v}");
        assert!(
            v.get("unchecked_packages").is_none(),
            "{label}: passing -p must not populate unchecked_packages: {v}"
        );
        let checked: Vec<&str> = v["targets_checked"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(
            checked.contains(&"app_pkg (lib)") && checked.contains(&"app_pkg (bin:cli)"),
            "{label}: targets_checked must include lib and bin:cli: {v}"
        );
        assert!(
            !checked.contains(&"app_pkg (test:integ)"),
            "{label}: targets_checked must NOT include test:integ without --all-targets: {v}"
        );
        let skipped: Vec<&str> = v["targets_skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|x| x.as_str())
            .collect();
        assert!(
            skipped.contains(&"app_pkg (test:integ)") && skipped.contains(&"app_pkg (lib tests)"),
            "{label}: targets_skipped must name excluded test targets: {v}"
        );
    }
    for (label, text_args) in [
        ("direct-text", &["diag", "-p", "app_pkg"][..]),
        ("cargo-text", &["diag", "--check", "-p", "app_pkg"][..]),
    ] {
        let out = jato_cmd(text_args).output().unwrap();
        assert!(out.status.success(), "{label}: {out:?}");
        let txt = String::from_utf8_lossy(&out.stdout);
        assert!(
            txt.contains("checked targets:")
                && txt.contains("app_pkg (lib)")
                && txt.contains("app_pkg (bin:cli)")
                && txt.contains("skipped (pass --all-targets to include):")
                && txt.contains("app_pkg (test:integ)")
                && !txt.contains("not checked"),
            "{label}: text output must show checked & skipped targets without saying 'not checked':\n{txt}"
        );
    }

    // 4. With `--all-targets`, BOTH direct and Cargo fallback MUST catch the
    //    error in `tests/integ.rs` and have no `targets_skipped`.
    for (label, args, expected_source) in [
        (
            "direct-all",
            &["diag", "-p", "app_pkg", "--all-targets", "--json"][..],
            "rustc-direct",
        ),
        (
            "cargo-all",
            &[
                "diag",
                "--check",
                "-p",
                "app_pkg",
                "--all-targets",
                "--json",
            ][..],
            "cargo-check",
        ),
    ] {
        let out = jato_cmd(args).output().unwrap();
        assert!(
            !out.status.success(),
            "{label}: --all-targets must fail on tests/integ.rs error"
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["source"], expected_source, "{label}: {v}");
        assert!(
            v.get("targets_skipped").is_none(),
            "{label}: --all-targets must have no skipped targets: {v}"
        );
        assert!(
            v["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "E0308" && d["file"] == "app_pkg/tests/integ.rs"),
            "{label}: expected E0308 in tests/integ.rs: {v}"
        );
    }

    // 5. Same-package halt overlap (Q2): break `app_pkg/src/lib.rs` so
    //    `app_pkg (lib)` fails before `app_pkg (bin:cli)` runs. BOTH direct and
    //    Cargo fallback MUST report `app_pkg` in BOTH `packages` and
    //    `unchecked_packages`, with `targets_checked` naming `app_pkg (lib)` and
    //    `targets_unchecked` naming `app_pkg (bin:cli)`.
    write(
        ws.join("app_pkg/src/lib.rs"),
        "pub fn lib_val() -> i32 { \"broken_lib\" }\n",
    );
    for (label, args, expected_source) in [
        (
            "direct-halt",
            &["diag", "-p", "app_pkg", "--json"][..],
            "rustc-direct",
        ),
        (
            "cargo-halt",
            &["diag", "--check", "-p", "app_pkg", "--json"][..],
            "cargo-check",
        ),
    ] {
        let out = jato_cmd(args).output().unwrap();
        assert!(!out.status.success(), "{label}: must fail on lib.rs error");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["source"], expected_source, "{label}: {v}");
        assert!(
            v["packages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == "app_pkg"),
            "{label}: packages must include failed app_pkg: {v}"
        );
        assert!(
            v["unchecked_packages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == "app_pkg"),
            "{label}: unchecked_packages must include app_pkg because bin:cli did not run: {v}"
        );
        assert!(
            v["targets_checked"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "app_pkg (lib)"),
            "{label}: targets_checked must name app_pkg (lib): {v}"
        );
        assert!(
            v["targets_unchecked"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "app_pkg (bin:cli)"),
            "{label}: targets_unchecked must name app_pkg (bin:cli): {v}"
        );
    }
    let txt_halt = String::from_utf8_lossy(
        &jato_cmd(&["diag", "-p", "app_pkg"])
            .output()
            .unwrap()
            .stdout,
    )
    .into_owned();
    assert!(
        txt_halt.contains("not checked: app_pkg")
            && txt_halt.contains("unchecked targets: app_pkg (bin:cli)"),
        "halted text output must print both not checked package and unchecked target:\n{txt_halt}"
    );
}

#[test]
fn jato_upgrade_mid_build_and_across_builds_preserves_whole_builds() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let bin_dir = p.temp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let jato_copy = bin_dir.join("jato");
    fs::copy(env!("CARGO_BIN_EXE_jato"), &jato_copy).unwrap();

    // Build script atomically replaces `jato_copy` while the build is in flight
    // (simulating installing a new Jato release while builds run).
    let swap_src = bin_dir.join("jato-next");
    fs::copy(env!("CARGO_BIN_EXE_jato"), &swap_src).unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(&swap_src).unwrap();
    std::io::Write::write_all(&mut f, b"\n# jato-swap-1\n").unwrap();
    drop(f);

    write(
        p.root.join("leaf/build.rs"),
        r#"
fn main() {
    if let Ok(dst) = std::env::var("SWAP_DST") {
        let src = std::env::var("SWAP_SRC").unwrap();
        let tmp = format!("{dst}.tmp");
        std::fs::copy(&src, &tmp).unwrap();
        std::fs::rename(&tmp, &dst).unwrap();
    }
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
    );
    let run_copy = |root: &Path, do_swap: bool| {
        let mut cmd = Command::new(&jato_copy);
        cmd.current_dir(root)
            .env("CARGO_HOME", p.temp.path().join("cargo"))
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("JATO_CACHE_DIR", p.temp.path().join("cache"))
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_WHOLE_BUILDS", "1")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("CARGO")
            .args(["check"]);
        if do_swap {
            cmd.env("SWAP_DST", &jato_copy).env("SWAP_SRC", &swap_src);
        }
        success(&mut cmd)
    };

    run_copy(&p.root, true);
    assert_eq!(
        p.count("build_stored"),
        1,
        "mid-build jato binary swap must NOT spoil recording: {}",
        p.stats()
    );

    // Swap `jato_copy` again before a second checkout builds -> must still get
    // a whole-build hit across patch releases.
    let tmp_swap = bin_dir.join("jato.tmp2");
    fs::copy(&jato_copy, &tmp_swap).unwrap();
    let mut f2 = fs::OpenOptions::new().append(true).open(&tmp_swap).unwrap();
    std::io::Write::write_all(&mut f2, b"# jato-swap-2\n").unwrap();
    drop(f2);
    fs::rename(&tmp_swap, &jato_copy).unwrap();

    let second = p.temp.path().join("second");
    populate(&second);
    fs::copy(p.root.join("leaf/build.rs"), second.join("leaf/build.rs")).unwrap();
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    run_copy(&second, false);
    assert_eq!(
        p.count("build_hit"),
        1,
        "swapping jato binary between builds must NOT invalidate whole builds: {}",
        p.stats()
    );
}

#[test]
fn an_empty_examples_directory_from_a_release_build_is_not_a_package_target() {
    if !observes() || !has_git() {
        return;
    }
    let p = Project::whole();
    write(p.root.join("build.rs"), "fn main() {}");
    write(
        p.root.join("tests/smoke.rs"),
        "#[test] fn works() { assert_eq!(leaf::value(), \"one:none\"); }",
    );
    // Leave target unignored. Cargo asks git for the package's files
    // and walks the existing release profile during the test build.
    p.run(&["cargo", "generate-lockfile"]);
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "-A"]);
    git(&p.root, &["commit", "-q", "-m", "first"]);
    let release = ["build", "--release", "--locked"];
    let test = ["test", "--no-run", "--locked", "--test", "smoke"];
    p.run(&release);
    p.run(&test);
    let hits = p.count("build_hit");
    fs::rename(p.root.join("target"), p.temp.path().join("prior")).unwrap();
    p.run(&release);
    assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
    p.run(&test);
    let why = p.run(&["why", "--target-dir", "target"]);
    assert_eq!(
        p.count("build_hit"),
        hits + 2,
        "{}",
        String::from_utf8_lossy(&why.stdout)
    );
}

#[test]
fn a_script_hit_requires_the_subdirectory_it_probed_inside_out_dir() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("build.rs"),
        r#"
fn main() {
    let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("flag");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", dir.display());
    println!("cargo:rustc-env=FOUND={}", dir.is_dir());
}
"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { print!("{}", env!("FOUND")); }"#,
    );
    // Ask Cargo where the script runs without populating either cache.
    let args = ["build", "--message-format=json"];
    let first = success(p.command().env("JATO_DISABLE", "1").args(args));
    let dir = first
        .stdout
        .split(|b| *b == b'\n')
        .filter_map(|s| serde_json::from_slice::<Value>(s).ok())
        .find_map(|event| event["out_dir"].as_str().map(PathBuf::from))
        .unwrap();
    let run = || {
        success(p.command().env("JATO_NEAR", "0").args(args));
        success(&mut Command::new(p.root.join("target/debug/app"))).stdout
    };
    p.clean();
    fs::create_dir_all(dir.join("flag")).unwrap();
    assert_eq!(run(), b"true");
    let hits = p.count("script_hit");
    p.clean();
    assert_eq!(run(), b"false");
    assert_eq!(p.count("script_hit"), hits, "{}", p.stats());
}

#[test]
fn a_build_script_can_depend_on_an_empty_directory_in_another_target_profile() {
    if !observes() {
        return;
    }
    for scripts in ["1", "0"] {
        let p = Project::whole();
        let probe = p.root.join("target/release/examples");
        fs::create_dir_all(&probe).unwrap();
        write(
            p.root.join("build.rs"),
            r#"
fn main() {
    let path = std::path::Path::new("target/release/examples");
    println!("cargo:rerun-if-changed={}", path.display());
    println!("cargo:rustc-env=FOUND={}", path.is_dir());
}
"#,
        );
        write(
            p.root.join("src/main.rs"),
            r#"fn main() { print!("{}", env!("FOUND")); }"#,
        );
        let run = || {
            success(p.command().env("JATO_CACHE_SCRIPTS", scripts).arg("build"));
            success(&mut Command::new(p.root.join("target/debug/app"))).stdout
        };
        assert_eq!(run(), b"true");
        let hits = p.count("build_hit");
        assert_eq!(run(), b"true");
        assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());

        // The debug build never made the directory. Its existence was an
        // input even though the script never listed its contents.
        fs::remove_dir(&probe).unwrap();
        assert_eq!(run(), b"false", "script cache {scripts}");
        assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
    }
}

#[test]
fn unchanged_script_hits_keep_the_verified_plan_binding_without_writes() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let rule = p.root.join("leaf/rule");
    write(
        p.root.join("leaf/build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=rule");
            println!("cargo:rustc-env=RULE={}", std::fs::read_to_string("rule").unwrap());
        }"#,
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"pub fn value() -> &'static str { env!("RULE") }"#,
    );
    let build = |value: &str, revision: u8| {
        // Make Cargo request the same OUT_DIR again with a distinct
        // application source so a whole-build hit cannot hide the script.
        if revision != 0 {
            p.clean();
        }
        write(
            p.root.join("src/main.rs"),
            &format!("fn main() {{ println!(\"{{}}\", leaf::value()); }} // {revision}"),
        );
        write(&rule, value);
        let out = success(
            p.command()
                .env("JATO_LOG", "debug")
                .env("JATO_NEAR", "0")
                .env("JATO_SEED", "0")
                .env("CARGO_INCREMENTAL", "0")
                .args(["build", "-q"]),
        );
        let binary = success(&mut Command::new(p.root.join("target/debug/app")));
        assert_eq!(String::from_utf8_lossy(&binary.stdout).trim(), value);
        String::from_utf8(out.stderr).unwrap()
    };
    build("first", 0);
    let hits = p.count("script_hit");
    let log = build("first", 1);
    assert_eq!(p.count("script_hit"), hits + 1, "{log}");
    assert!(!log.contains("[index-writer] operation=script_"), "{log}");
    let changed = build("second", 2);
    assert!(
        changed.contains("[index-writer] operation=script_invalidate "),
        "{changed}"
    );
    let restored = build("first", 3);
    assert!(
        restored.contains("[index-writer] operation=script_inputs "),
        "{restored}"
    );
    assert_eq!(p.count("script_hit"), hits + 2);
}

#[test]
fn persistent_target_matching_out_dir_probe_reuses_clean_script_and_whole_build() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("leaf/build.rs"),
        r#"
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let probe = out.join("flag_check.c");
    if !probe.exists() {
        std::fs::write(&probe, "int main(void) { return 0; }").unwrap();
    }
    println!("cargo:rustc-env=PROBE={}", std::fs::read_to_string(&probe).unwrap());
    println!("cargo:rerun-if-changed=build.rs");
}
"#,
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"pub fn value() -> &'static str { env!("PROBE") }"#,
    );
    let run = |root: &Path| {
        String::from_utf8(
            success(p.command_in(root).env("JATO_NEAR", "0").args(["run", "-q"])).stdout,
        )
        .unwrap()
    };
    let first = run(&p.root);
    assert_eq!(first.trim(), "int main(void) { return 0; }");
    let mut probe_rel: Option<PathBuf> = None;
    let mut stack = vec![p.root.join("target")];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.file_name() == Some(std::ffi::OsStr::new("flag_check.c")) {
                    probe_rel = Some(path.strip_prefix(&p.root).unwrap().to_path_buf());
                    break;
                }
            }
        }
    }
    let probe_rel = probe_rel.expect("flag_check.c must exist in target OUT_DIR");
    assert!(p.stats()["only_there"].is_null(), "{}", p.stats());

    // Checkout 2 already has the exact matching `flag_check.c` inside its
    // `OUT_DIR` (simulating a persistent lane after `aws-lc-sys` / `cc-rs`).
    // Must reuse the clean `scripts_cache` record, stay portable (`only_there`
    // null), and serve Checkout 3 as a whole-build hit!
    let second = p.temp.path().join("persistent");
    populate(&second);
    for name in ["leaf/build.rs", "leaf/src/lib.rs", "Cargo.lock"] {
        fs::copy(p.root.join(name), second.join(name)).unwrap();
    }
    write(
        second.join("src/main.rs"),
        "// checkout 2\nfn main() { println!(\"{}\", leaf::value()); }",
    );
    let probe2 = second.join(&probe_rel);
    write(&probe2, "int main(void) { return 0; }");
    let hits_before = p.count("script_hit");
    let out2 = run(&second);
    assert_eq!(out2.trim(), "int main(void) { return 0; }");
    assert_eq!(
        p.count("script_hit"),
        hits_before + 1,
        "matching pre-existing OUT_DIR file must hit clean script record: {}",
        p.stats()
    );
    assert!(
        p.stats()["only_there"].is_null(),
        "whole build with matching OUT_DIR probe must stay portable: {}",
        p.stats()
    );

    // Checkout 3 (empty target) at Checkout 2's sources gets a whole-build HIT!
    let third = p.temp.path().join("fresh");
    populate(&third);
    for name in [
        "leaf/build.rs",
        "leaf/src/lib.rs",
        "Cargo.lock",
        "src/main.rs",
    ] {
        fs::copy(second.join(name), third.join(name)).unwrap();
    }
    let bh_before = p.count("build_hit");
    let out3 = run(&third);
    assert_eq!(out3.trim(), "int main(void) { return 0; }");
    assert_eq!(
        p.count("build_hit"),
        bh_before + 1,
        "fresh checkout must hit portable build made in persistent target: {}",
        p.stats()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn diag_caches_verified_verdicts_and_invalidates_on_any_change() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let jato_cmd = |args: &[&str]| {
        let mut cmd = p.command();
        cmd.args(args);
        cmd
    };

    // Seed workspace CheckPlans via `jato check --all-targets`.
    success(p.command().args(["check", "--all-targets"]));

    // 1. First direct diag runs rustc and populates DiagVerdict.
    let out1 = success(&mut jato_cmd(&["diag", "--json", "src/main.rs"]));
    let v1: serde_json::Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(v1["source"], "rustc-direct", "{v1}");
    assert_eq!(v1["errors"], 0, "{v1}");

    // 2. Identical repeat MUST hit the cached verdict without re-running rustc!
    let vh_before = p.count("diag_verdict_hit");
    let out2 = success(&mut jato_cmd(&["diag", "--json", "src/main.rs"]));
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(v2["source"], "rustc-direct", "{v2}");
    assert_eq!(v2["errors"], 0, "{v2}");
    assert!(
        p.count("diag_verdict_hit") > vh_before,
        "unchanged repeat diag must hit cached verdict: {}",
        p.stats()
    );

    // 3. Different severity filter (`--errors-only`) on same unchanged crate
    //    also hits cached verdict cleanly.
    let vh_before2 = p.count("diag_verdict_hit");
    let out3 = success(&mut jato_cmd(&[
        "diag",
        "--errors-only",
        "--json",
        "src/main.rs",
    ]));
    let v3: serde_json::Value = serde_json::from_slice(&out3.stdout).unwrap();
    assert_eq!(v3["source"], "rustc-direct", "{v3}");
    assert!(
        p.count("diag_verdict_hit") > vh_before2,
        "different --errors-only filter must reuse raw stderr verdict: {}",
        p.stats()
    );

    // 4. Introduce an error in the leaf crate -> MUST NOT falsely pass!
    write(
        p.root.join("src/main.rs"),
        "fn main() { let _: u32 = leaf::value(); }",
    );
    let fail1 = jato_cmd(&["diag", "--json", "src/main.rs"])
        .output()
        .unwrap();
    assert!(!fail1.status.success(), "broken leaf MUST fail");
    let vf1: serde_json::Value = serde_json::from_slice(&fail1.stdout).unwrap();
    assert_eq!(vf1["source"], "rustc-direct", "{vf1}");
    assert!(vf1["errors"].as_u64().unwrap() >= 1, "{vf1}");

    // 5. Fix leaf, then break upstream signature -> downstream MUST fail (E0061)!
    write(
        p.root.join("src/main.rs"),
        "fn main() { println!(\"{}\", leaf::value()); }",
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        "pub fn value(_extra: u32) -> &'static str { \"two\" }",
    );
    let fail2 = jato_cmd(&["diag", "--json", "src/main.rs"])
        .output()
        .unwrap();
    assert!(
        !fail2.status.success(),
        "upstream signature break MUST invalidate downstream verdict"
    );
    let vf2: serde_json::Value = serde_json::from_slice(&fail2.stdout).unwrap();
    assert_eq!(vf2["source"], "rustc-direct", "{vf2}");
    assert!(vf2["errors"].as_u64().unwrap() >= 1, "{vf2}");

    // 6. Add a new `mod extra;` file and verify editing `extra.rs` invalidates
    //    the cached verdict via `.d` `dep_sources`!
    write(
        p.root.join("leaf/src/lib.rs"),
        "pub fn value() -> &'static str { \"one\" }",
    );
    write(
        p.root.join("src/extra.rs"),
        "pub fn helper() -> u32 { 1 }\n",
    );
    write(
        p.root.join("src/main.rs"),
        "mod extra;\nfn main() { println!(\"{}:{}\", leaf::value(), extra::helper()); }",
    );
    let ok_mod = success(&mut jato_cmd(&["diag", "--json", "src/main.rs"]));
    let vm: serde_json::Value = serde_json::from_slice(&ok_mod.stdout).unwrap();
    assert_eq!(vm["errors"], 0, "{vm}");
    // Now break `src/extra.rs` without touching `src/main.rs`!
    write(
        p.root.join("src/extra.rs"),
        "pub fn helper() -> u32 { \"nope\" }\n",
    );
    let fail_mod = jato_cmd(&["diag", "--json", "src/extra.rs"])
        .output()
        .unwrap();
    assert!(
        !fail_mod.status.success(),
        "editing a newly added module file MUST invalidate cached verdict"
    );
}

#[test]
fn test_binary_stem_backoff_and_rex_env_exclusion() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("tests/pure_rex.rs"),
        "#[test] fn pure_ok() { assert_eq!(2 + 2, 4); }\n",
    );
    write(
        p.root.join("tests/bdd_net.rs"),
        r#"#[test]
fn bdd_connect() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let _ = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    println!("bdd-v1");
}
"#,
    );

    // 1. Ephemeral Rex / Claude / GPG vars must NOT fragment test cache keys!
    success(
        p.command()
            .env("REX_BLOCK", "block-aaa")
            .env("CLAUDE_CODE_TMPDIR", "/tmp/claude-1")
            .env("GPG_TTY", "/dev/pts/1")
            .args(["test", "--test", "pure_rex"]),
    );
    let hits_before = p.count("test_hit");
    success(
        p.command()
            .env("REX_BLOCK", "block-bbb")
            .env("CLAUDE_CODE_TMPDIR", "/tmp/claude-2")
            .env("GPG_TTY", "/dev/pts/9")
            .args(["test", "--test", "pure_rex"]),
    );
    assert_eq!(
        p.count("test_hit"),
        hits_before + 1,
        "changing REX_BLOCK / CLAUDE_CODE_TMPDIR / GPG_TTY must still hit test cache: {}",
        p.stats()
    );

    // 2. Network-using test binary backs off across source edits & rebuilds
    //    (new binary digest + different args) and reports unobserved + reason in `jato why`.
    success(p.command().args(["test", "--test", "bdd_net"]));
    assert_eq!(p.count("test_network"), 1, "{}", p.stats());

    // The same binary and arguments used to hit a duplicate ten-minute
    // reason, even after structural backoff was explicitly disabled.
    success(
        p.command()
            .env("JATO_TEST_BACKOFF", "0")
            .args(["test", "--test", "bdd_net"]),
    );
    assert_eq!(p.count("test_network"), 2, "{}", p.stats());

    write(
        p.root.join("tests/bdd_net.rs"),
        r#"#[test]
fn bdd_connect() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let _ = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    println!("bdd-v2");
}
"#,
    );
    let unobs_before = p.count("test_unobserved");
    let out2 = success(
        p.command()
            .args(["test", "--test", "bdd_net", "--", "--nocapture"]),
    );
    assert!(String::from_utf8_lossy(&out2.stdout).contains("bdd-v2"));
    assert_eq!(
        p.count("test_network"),
        2,
        "rebuilt network test binary must skip observation via stem backoff: {}",
        p.stats()
    );
    assert_eq!(
        p.count("test_unobserved"),
        unobs_before + 1,
        "{}",
        p.stats()
    );
    let why = String::from_utf8(p.run(&["why"]).stdout).unwrap();
    assert!(
        why.lines().any(|line| line.contains("[test:bdd_net-")
            && line.contains("running unobserved")
            && line.contains("it used the network")),
        "jato why must report live running-unobserved reason before test exit:\n{why}"
    );
    assert!(
        why.lines().any(|line| line.contains("[test:bdd_net-")
            && line.contains("ran unobserved")
            && line.contains("it used the network")),
        "jato why must report unobserved run and reason:\n{why}"
    );
}

#[test]
fn diag_falls_back_when_upstream_workspace_crate_lacks_lib_check_plan() {
    if !observes() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(repo.join("core_lib/src")).unwrap();
    fs::create_dir_all(repo.join("mid_lib/src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core_lib\", \"mid_lib\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("core_lib/src/lib.rs"),
        "pub fn base(x: i32) -> i32 { x + 1 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("mid_lib/Cargo.toml"),
        "[package]\nname = \"mid_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("mid_lib/src/lib.rs"),
        "pub fn wrap(x: i32) -> i32 { core_lib::base(x) }\n",
    )
    .unwrap();

    // 1. Build `core_lib` with plain Cargo (outside Jato), simulating a crate
    //    whose `lib` CheckPlan was never recorded (e.g. unwatched under load).
    success(
        Command::new(env!("CARGO"))
            .current_dir(&repo)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .args(["check", "-p", "core_lib"]),
    );
    // 2. Check `mid_lib` through Jato so ONLY `mid_lib` gets a CheckPlan.
    let jato_cmd = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .args(args);
        cmd
    };
    success(&mut jato_cmd(&["check", "-p", "mid_lib"]));

    // 3. Add a new public function to `core_lib` and call it from `mid_lib`.
    //    `jato diag` MUST recognize `core_lib` as a workspace crate missing a
    //    `lib` CheckPlan and fall back to Cargo rather than compiling `mid_lib`
    //    against the stale `libcore_lib.rmeta` and reporting a false E0425.
    fs::write(
        repo.join("core_lib/src/lib.rs"),
        "pub fn base(x: i32) -> i32 { x + 1 }\npub fn added(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    fs::write(
        repo.join("mid_lib/src/lib.rs"),
        "pub fn wrap(x: i32) -> i32 { core_lib::added(x) }\n",
    )
    .unwrap();
    let skipped = jato_cmd(&["diag", "--no-fallback", "--json", "mid_lib/src/lib.rs"])
        .output()
        .unwrap();
    assert_eq!(skipped.status.code(), Some(2));
    let incomplete: serde_json::Value = serde_json::from_slice(&skipped.stdout).unwrap();
    assert_eq!(incomplete["compiler_check"], "incomplete");
    assert_eq!(
        incomplete["fallback_reason"],
        "missing upstream workspace CheckPlan"
    );
    assert_eq!(incomplete["upstream_crate"], "core_lib");
    let text = jato_cmd(&["diag", "--no-fallback", "mid_lib/src/lib.rs"])
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(2));
    let message = String::from_utf8_lossy(&text.stderr);
    assert!(
        message.contains("core_lib") && message.contains("without --no-fallback"),
        "{message}"
    );

    let out = success(&mut jato_cmd(&["diag", "--json", "mid_lib/src/lib.rs"]));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["compiler_check"], "passed", "{v}");
    assert_eq!(v["errors"], 0, "{v}");
    assert_eq!(v["source"], "cargo-check", "{v}");
    assert_eq!(
        v["fallback_reason"], "missing upstream workspace CheckPlan",
        "{v}"
    );
    let report = success(&mut jato_cmd(&["why"]));
    let report = String::from_utf8(report.stdout).unwrap();
    assert!(
        report.contains(
            "Cargo fallback: missing upstream workspace CheckPlan upstream_crate=core_lib"
        ),
        "{report}"
    );
    assert_eq!(v["upstream_crate"], "core_lib");
    // The fallback populated `core_lib (lib)`'s CheckPlan, so the next diag runs direct.
    let out2 = success(&mut jato_cmd(&[
        "diag",
        "--no-fallback",
        "--json",
        "mid_lib/src/lib.rs",
    ]));
    let v2: serde_json::Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(v2["compiler_check"], "passed", "{v2}");
    assert_eq!(v2["mode"], "rustc-direct", "{v2}");
}

#[test]
fn test_cache_allows_created_dir_cleanup_and_self_bound_unix_sockets() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("tests/hermetic_ipc.rs"),
        r#"
use std::fs;
use std::io::{Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;

#[test]
fn renamed_temp_dir_and_fifo_cleanup() {
    let base = std::env::temp_dir().join(format!(
        "jato-hermetic-dir-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let orig = base.join("orig");
    fs::create_dir_all(&orig).unwrap();
    fs::write(orig.join("child.txt"), "hello").unwrap();
    let moved = base.join("moved");
    fs::rename(&orig, &moved).unwrap();
    assert_eq!(fs::read_to_string(moved.join("child.txt")).unwrap(), "hello");
    // Also create a FIFO inside the test-created dir via mkfifo/mknodat.
    let fifo = base.join("pipe.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    let rc = unsafe { libc_mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0);
    fs::remove_file(&fifo).unwrap();
    fs::remove_dir_all(&base).unwrap();
}

extern "C" {
    #[link_name = "mkfifo"]
    fn libc_mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
}

#[test]
fn self_bound_fs_unix_socket() {
    // Cargo runs this test in the fixture's private package directory.
    // Keep the socket address short even under a long TMPDIR.
    let dir = PathBuf::from("self-socket");
    fs::create_dir(&dir).unwrap();
    let sock = dir.join("s.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let client_sock = sock.clone();
    let h = thread::spawn(move || {
        let mut s = UnixStream::connect(&client_sock).unwrap();
        s.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"pong");
    });
    let (mut conn, _) = listener.accept().unwrap();
    let mut buf = [0u8; 4];
    conn.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping");
    conn.write_all(b"pong").unwrap();
    h.join().unwrap();
    drop(listener);
    fs::remove_file(&sock).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn self_bound_abstract_unix_socket() {
    let name = format!("jato-self-abs-sock-{}", std::process::id());
    let addr = SocketAddr::from_abstract_name(&name).unwrap();
    let listener = UnixListener::bind_addr(&addr).unwrap();
    let h = thread::spawn(move || {
        let addr2 = SocketAddr::from_abstract_name(&name).unwrap();
        let mut s = UnixStream::connect_addr(&addr2).unwrap();
        s.write_all(b"hi").unwrap();
    });
    let (mut conn, _) = listener.accept().unwrap();
    let mut buf = [0u8; 2];
    conn.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hi");
    h.join().unwrap();
    drop(listener);
}

#[test]
fn external_unix_socket_must_not_cache() {
    let sock = PathBuf::from(std::env::var("JATO_TEST_EXT_SOCK").unwrap());
    let mut s = UnixStream::connect(&sock).unwrap();
    s.write_all(b"ext").unwrap();
}

#[test]
fn leaked_fs_unix_socket_must_not_cache() {
    let sock = PathBuf::from(std::env::var("JATO_TEST_LEAK_SOCK").unwrap());
    let listener = UnixListener::bind(&sock).unwrap();
    let client_sock = sock.clone();
    let h = thread::spawn(move || {
        let _ = UnixStream::connect(&client_sock).unwrap();
    });
    let _ = listener.accept().unwrap();
    h.join().unwrap();
    // Intentionally leave `sock` on disk!
}

#[test]
fn moving_preexisting_outside_file_into_temp_dir_must_not_cache() {
    let victim = PathBuf::from(std::env::var("JATO_TEST_VICTIM_FILE").unwrap());
    let dir = std::env::temp_dir().join(format!("jato-steal-dir-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let moved = dir.join("stolen.txt");
    fs::rename(&victim, &moved).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
"#,
    );

    // 1. Renamed temp dir + FIFO cleanup -> cached & reused.
    success(p.command().args([
        "test",
        "--test",
        "hermetic_ipc",
        "renamed_temp_dir_and_fifo_cleanup",
        "--",
        "--exact",
    ]));
    let hits = p.count("test_hit");
    success(p.command().args([
        "test",
        "--test",
        "hermetic_ipc",
        "renamed_temp_dir_and_fifo_cleanup",
        "--",
        "--exact",
    ]));
    assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());

    // 2. Self-bound filesystem Unix socket -> cached & reused.
    success(p.command().args([
        "test",
        "--test",
        "hermetic_ipc",
        "self_bound_fs_unix_socket",
        "--",
        "--exact",
    ]));
    let hits = p.count("test_hit");
    success(p.command().args([
        "test",
        "--test",
        "hermetic_ipc",
        "self_bound_fs_unix_socket",
        "--",
        "--exact",
    ]));
    assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());

    // 3. Self-bound abstract Unix socket -> cached & reused.
    success(p.command().args([
        "test",
        "--test",
        "hermetic_ipc",
        "self_bound_abstract_unix_socket",
        "--",
        "--exact",
    ]));
    let hits = p.count("test_hit");
    success(p.command().args([
        "test",
        "--test",
        "hermetic_ipc",
        "self_bound_abstract_unix_socket",
        "--",
        "--exact",
    ]));
    assert_eq!(p.count("test_hit"), hits + 1, "{}", p.stats());

    // 4. Negative soundness: external Unix socket MUST still be rejected (`test_socket`).
    // The parent cannot change cwd while other tests run. Bind via its
    // directory descriptor and let the child connect from the package.
    use std::os::fd::AsRawFd;
    let parent = fs::File::open(p.temp.path()).unwrap();
    let ext_listener = std::os::unix::net::UnixListener::bind(format!(
        "/proc/self/fd/{}/external.sock",
        parent.as_raw_fd()
    ))
    .unwrap();
    let srv = std::thread::spawn(move || {
        if let Ok((mut conn, _)) = ext_listener.accept() {
            let mut buf = [0u8; 3];
            let _ = std::io::Read::read_exact(&mut conn, &mut buf);
        }
    });
    let sock_before = p.count("test_socket");
    success(
        p.command()
            .env("JATO_TEST_EXT_SOCK", "../external.sock")
            .args([
                "test",
                "--test",
                "hermetic_ipc",
                "external_unix_socket_must_not_cache",
                "--",
                "--exact",
            ]),
    );
    srv.join().unwrap();
    assert_eq!(p.count("test_socket"), sock_before + 1, "{}", p.stats());

    // 5. Negative soundness: self-bound filesystem socket left on disk MUST be rejected (`test_side_effect`).
    let leak_sock = p.temp.path().join("leaked.sock");
    let se_before = p.count("test_side_effect");
    success(
        p.command()
            .env("JATO_TEST_LEAK_SOCK", "../leaked.sock")
            .args([
                "test",
                "--test",
                "hermetic_ipc",
                "leaked_fs_unix_socket_must_not_cache",
                "--",
                "--exact",
            ]),
    );
    assert!(leak_sock.exists());
    assert_eq!(p.count("test_side_effect"), se_before + 1, "{}", p.stats());

    // 6. Negative soundness: moving a pre-existing outside file into a created temp dir
    //    and removing it MUST still be rejected (`test_side_effect`).
    let victim = p.temp.path().join("victim.txt");
    fs::write(&victim, "precious").unwrap();
    let se_before = p.count("test_side_effect");
    // rename(2) needs one filesystem even when JATO_TEST_DIR and the
    // host TMPDIR are different mounts. Keep the victim outside TMPDIR.
    let child_tmp = tempfile::tempdir_in(p.temp.path()).unwrap();
    success(
        p.command()
            .env("TMPDIR", child_tmp.path())
            .env("JATO_TEST_VICTIM_FILE", &victim)
            .args([
                "test",
                "--test",
                "hermetic_ipc",
                "moving_preexisting_outside_file_into_temp_dir_must_not_cache",
                "--",
                "--exact",
            ]),
    );
    assert!(!victim.exists());
    assert_eq!(p.count("test_side_effect"), se_before + 1, "{}", p.stats());
}

#[test]
fn diag_clippy_no_deps_lints_the_primary_crate_after_an_edit() {
    if !observes()
        || !Path::new(env!("CARGO"))
            .with_file_name("clippy-driver")
            .exists()
    {
        return;
    }
    let p = Project::new();
    write(p.root.join("src/main.rs"), "fn main() {}");
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='lint_app'\nversion='0.1.0'\nedition='2021'\n",
    );
    let src = p.root.join("src/lib.rs");
    write(&src, "pub fn flag(b: bool) -> bool { b }");
    success(p.command().env_remove("CARGO_PRIMARY_PACKAGE").args([
        "clippy",
        "--no-deps",
        "--all-targets",
    ]));
    write(
        &src,
        "#![deny(clippy::bool_comparison)]\npub fn flag(b: bool) -> bool { b == true }",
    );
    for target in [&["-p", "lint_app"][..], &["src/lib.rs"][..]] {
        let out = output_retry_etxtbsy(
            p.command()
                .env_remove("CARGO_PRIMARY_PACKAGE")
                .args(["diag", "--clippy", "--no-deps", "--no-fallback", "--json"])
                .args(target),
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["mode"], "clippy-direct", "{report}");
        assert_eq!(out.status.code(), Some(1), "{report}");
        assert!(
            report.to_string().contains("clippy::bool_comparison"),
            "{report}"
        );
    }
}

#[test]
fn diag_clippy_does_not_lint_a_primary_crate_with_a_no_deps_dependency_plan() {
    if !observes()
        || !Path::new(env!("CARGO"))
            .with_file_name("clippy-driver")
            .exists()
    {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['app', 'dep']\nresolver='2'\n",
    );
    write(
        p.root.join("app/Cargo.toml"),
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ndep={path='../dep'}\n",
    );
    write(p.root.join("app/src/lib.rs"), "pub use dep::flag;");
    write(
        p.root.join("dep/Cargo.toml"),
        "[package]\nname='dep'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        p.root.join("dep/src/lib.rs"),
        "#![deny(clippy::bool_comparison)]\npub fn flag(b: bool) -> bool { b == true }",
    );
    success(p.command().env_remove("CARGO_PRIMARY_PACKAGE").args([
        "clippy",
        "-p",
        "app",
        "--no-deps",
    ]));
    let out = output_retry_etxtbsy(p.command().env_remove("CARGO_PRIMARY_PACKAGE").args([
        "diag",
        "--clippy",
        "--no-deps",
        "--no-fallback",
        "--json",
        "-p",
        "dep",
    ]));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2), "{report}");
    let out = output_retry_etxtbsy(p.command().env_remove("CARGO_PRIMARY_PACKAGE").args([
        "diag",
        "--clippy",
        "--no-deps",
        "--json",
        "-p",
        "dep",
    ]));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert!(
        report.to_string().contains("clippy::bool_comparison"),
        "{report}"
    );
}

#[test]
fn clippy_no_deps_can_repeat_a_build_but_must_lint_a_newly_selected_package() {
    if !observes()
        || !Path::new(env!("CARGO"))
            .with_file_name("clippy-driver")
            .exists()
    {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['leaf']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        "#![deny(clippy::bool_comparison)]\npub fn value() -> bool { std::env::var_os(\"FLAG\").is_some() == true }",
    );
    let clippy = |pkg| {
        let mut cmd = p.command();
        cmd.env_remove("CARGO_PRIMARY_PACKAGE")
            .args(["clippy", "--no-deps", "-p", pkg]);
        cmd
    };
    success(&mut clippy("app"));
    success(&mut clippy("app"));
    assert_eq!(p.count("build_hit"), 1, "{}", p.stats());
    let selected = output_retry_etxtbsy(&mut clippy("leaf"));
    let stderr = String::from_utf8_lossy(&selected.stderr);
    assert!(!selected.status.success(), "{stderr}");
    assert!(stderr.contains("bool_comparison"), "{stderr}");
}

#[test]
fn diag_clippy_uses_current_lint_levels_even_after_cached_allow() {
    if !observes()
        || !Path::new(env!("CARGO"))
            .with_file_name("clippy-driver")
            .exists()
    {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("src/main.rs"),
        "fn main() { if leaf::value().is_empty() == true { std::process::exit(1); } }",
    );
    success(p.command().args([
        "clippy",
        "-p",
        "app",
        "--no-deps",
        "--",
        "-A",
        "clippy::bool_comparison",
    ]));
    for (args, status, warnings) in [
        (&["--", "-A", "clippy::bool_comparison"][..], 0, 0),
        (&[][..], 0, 1),
        (&["--", "-D", "warnings"][..], 1, 0),
        (&["--", "-A", "clippy::bool_comparison"][..], 0, 0),
    ] {
        let out = output_retry_etxtbsy(
            p.command()
                .args([
                    "diag",
                    "--clippy",
                    "--no-deps",
                    "--no-fallback",
                    "--json",
                    "-p",
                    "app",
                ])
                .args(args),
        );
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["mode"], "clippy-direct", "{report}");
        assert_eq!(out.status.code(), Some(status), "{report}");
        assert_eq!(report["warnings"], warnings, "{report}");
        if status == 1 {
            assert!(
                report.to_string().contains("clippy::bool_comparison"),
                "{report}"
            );
        }
    }
}

#[test]
fn diag_clippy_forwards_no_deps_and_deny_warnings() {
    if !observes()
        || !Path::new(env!("CARGO"))
            .with_file_name("clippy-driver")
            .exists()
    {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"lint_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn check_flag(b: bool) -> i32 { if b == true { 1 } else { 0 } }\n",
    )
    .unwrap();

    let jato_cmd = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        cmd.current_dir(&repo)
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_BUSY", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_WHOLE_BUILDS", "0")
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_TARGET_DIR")
            .args(args);
        cmd
    };

    // 1. Warm with plain `jato clippy` (NO `-D warnings`): passes with a clippy warning.
    success(&mut jato_cmd(&["clippy", "-p", "lint_app"]));

    // 2. Plain `jato diag --clippy` runs direct and passes with >= 1 warning (populates verdict cache).
    let out_warn = success(&mut jato_cmd(&[
        "diag", "--clippy", "--json", "-p", "lint_app",
    ]));
    let vw: Value = serde_json::from_slice(&out_warn.stdout).unwrap();
    assert_eq!(vw["compiler_check"], "passed", "{vw}");
    assert_eq!(vw["mode"], "clippy-direct", "{vw}");
    assert!(vw["warnings"].as_u64().unwrap_or(0) >= 1, "{vw}");

    // 3. `jato diag --clippy --no-deps ... -- -D warnings` MUST NOT hit the non-`-D warnings`
    //    verdict cache, MUST run direct, and MUST fail by promoting the clippy warning to an error.
    let out_deny = output_retry_etxtbsy(&mut jato_cmd(&[
        "diag",
        "--clippy",
        "--no-deps",
        "--json",
        "-p",
        "lint_app",
        "--",
        "-D",
        "warnings",
    ]));
    assert!(
        !out_deny.status.success(),
        "expected `-D warnings` to fail: {}",
        String::from_utf8_lossy(&out_deny.stdout)
    );
    let vd: Value = serde_json::from_slice(&out_deny.stdout).unwrap();
    assert_eq!(vd["compiler_check"], "failed", "{vd}");
    assert_eq!(vd["mode"], "clippy-direct", "{vd}");
    assert!(vd["errors"].as_u64().unwrap_or(0) >= 1, "{vd}");

    // 4. Fix the warning -> passes direct and caches the `-D warnings` verdict.
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn check_flag(b: bool) -> i32 { if b { 1 } else { 0 } }\n",
    )
    .unwrap();
    let out_ok = success(&mut jato_cmd(&[
        "diag",
        "--clippy",
        "--no-deps",
        "--json",
        "-p",
        "lint_app",
        "--",
        "-D",
        "warnings",
    ]));
    let vok: Value = serde_json::from_slice(&out_ok.stdout).unwrap();
    assert_eq!(vok["compiler_check"], "passed", "{vok}");
    assert_eq!(vok["mode"], "clippy-direct", "{vok}");
    assert_eq!(vok["errors"], 0, "{vok}");
    assert_eq!(vok["warnings"], 0, "{vok}");

    // Repeat `-D warnings` run hits cached verdict (`diag_verdict_hit + 1`).
    let stats_before: Value =
        serde_json::from_slice(&success(&mut jato_cmd(&["stats", "--json"])).stdout).unwrap();
    let vhits_before = stats_before["counters"]["diag_verdict_hit"]
        .as_u64()
        .unwrap_or(0);
    let out_ok2 = success(&mut jato_cmd(&[
        "diag",
        "--clippy",
        "--no-deps",
        "--json",
        "-p",
        "lint_app",
        "--",
        "-D",
        "warnings",
    ]));
    let vok2: Value = serde_json::from_slice(&out_ok2.stdout).unwrap();
    assert_eq!(vok2["compiler_check"], "passed", "{vok2}");
    assert_eq!(vok2["mode"], "clippy-direct", "{vok2}");
    let stats_after: Value =
        serde_json::from_slice(&success(&mut jato_cmd(&["stats", "--json"])).stdout).unwrap();
    let vhits_after = stats_after["counters"]["diag_verdict_hit"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(vhits_after, vhits_before + 1, "{stats_after}");

    // 5. Cold Cargo fallback with `--no-deps -- -D warnings` also forwards flags cleanly.
    let cold_cache = tmp.path().join("cold-cache");
    fs::write(
        repo.join("src/lib.rs"),
        "pub fn check_flag(b: bool) -> i32 { if b == true { 1 } else { 0 } }\n",
    )
    .unwrap();
    let mut cold = jato_cmd(&[
        "diag",
        "--clippy",
        "--no-deps",
        "--json",
        "-p",
        "lint_app",
        "--",
        "-D",
        "warnings",
    ]);
    cold.env("JATO_CACHE_DIR", &cold_cache);
    let out_cold = output_retry_etxtbsy(&mut cold);
    assert!(
        !out_cold.status.success(),
        "expected Cargo fallback `-D warnings` to fail: {}",
        String::from_utf8_lossy(&out_cold.stdout)
    );
    let vcold: Value = serde_json::from_slice(&out_cold.stdout).unwrap();
    assert_eq!(vcold["compiler_check"], "failed", "{vcold}");
    assert_eq!(vcold["source"], "cargo-clippy", "{vcold}");
    assert!(vcold["errors"].as_u64().unwrap_or(0) >= 1, "{vcold}");
}

#[cfg(target_os = "linux")]
#[test]
fn whole_build_near_handles_binary_split_debug_dwos() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='bin_app'\nversion='0.1.0'\nedition='2021'\n\
         [profile.dev]\ndebug=1\nsplit-debuginfo='unpacked'\ncodegen-units=8\n",
    );
    write(
        p.root.join("src/main.rs"),
        "mod helper;\nfn main() { println!(\"{}\", helper::val()); }\n",
    );
    write(
        p.root.join("src/helper.rs"),
        "#[inline(never)]\npub fn val() -> u32 { 1 }\n",
    );

    // 1. Cold build: records whole build including plain binary `.rcgu.dwo` files
    //    (which have no `-<16-hex>` metadata hash under Cargo's `build-dir` layout).
    success(
        p.command()
            .env("CARGO_INCREMENTAL", "1")
            .args(["build", "--bin", "bin_app"]),
    );
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // 2. Copy checkout to a fresh worktree and edit `helper.rs` so `build_near`
    //    recompiles `bin_app` with new `.rcgu.dwo` session filenames.
    let second = p.temp.path().join("second");
    fs::create_dir_all(second.join("src")).unwrap();
    fs::copy(p.root.join("Cargo.toml"), second.join("Cargo.toml")).unwrap();
    fs::copy(p.root.join("Cargo.lock"), second.join("Cargo.lock")).unwrap();
    fs::copy(p.root.join("src/main.rs"), second.join("src/main.rs")).unwrap();
    write(
        second.join("src/helper.rs"),
        "#[inline(never)]\npub fn val() -> u32 { 2 }\n",
    );
    let mut cmd = p.command();
    cmd.current_dir(&second)
        .env("CARGO_TARGET_DIR", second.join("target"))
        .env("CARGO_INCREMENTAL", "1")
        .args(["build", "--bin", "bin_app"]);
    success(&mut cmd);
    assert_eq!(
        p.count("build_doubted"),
        0,
        "hashless binary .rcgu.dwo must be matched as replaced split-debug companions, not doubted: {}",
        p.stats()
    );
    assert_eq!(
        p.count("build_stored"),
        2,
        "build_near with hashless binary .rcgu.dwo must store the whole build cleanly: {}",
        p.stats()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn empty_target_seeds_from_fresher_cross_command_build_over_stale_near() {
    if !observes() {
        return;
    }
    let p = Project::whole();

    // 1. Build commit v1 with plain `jato check --workspace --all-targets`.
    success(p.command().args(["check", "--workspace", "--all-targets"]));
    assert_eq!(p.count("build_stored"), 1, "{}", p.stats());

    // 2. Advance the tree to commit v2 in a second checkout (editing both `leaf`
    //    and `app`) and check it with the landing command (`CARGO_TERM_COLOR=never`
    //    + `--locked --message-format=short`), which has a different whole-build
    //    recipe but the same `build_profile_tag`.
    let land = p.temp.path().join("land");
    populate(&land);
    fs::copy(p.root.join("Cargo.lock"), land.join("Cargo.lock")).unwrap();
    write(
        land.join("leaf/src/value.rs"),
        "pub fn value() -> String { format!(\"v2:{}\", include_str!(\"text file\")) }\n",
    );
    write(
        land.join("src/main.rs"),
        "fn main() { println!(\"v2:{}\", leaf::value()); }\n",
    );
    success(
        p.command()
            .current_dir(&land)
            .env("CARGO_TARGET_DIR", land.join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .args([
                "check",
                "--workspace",
                "--all-targets",
                "--locked",
                "--message-format=short",
            ]),
    );
    assert_eq!(p.count("build_stored"), 2, "{}", p.stats());

    // 3. A fresh third worktree on commit v2 runs plain `jato check --workspace --all-targets`.
    //    Instead of restoring the stale v1 same-recipe build and recompiling everything,
    //    Jato MUST seed from v2's landing check (`build_seeded + 1`) with 0 compiler misses!
    let fresh = p.temp.path().join("fresh");
    populate(&fresh);
    fs::copy(p.root.join("Cargo.lock"), fresh.join("Cargo.lock")).unwrap();
    write(
        fresh.join("leaf/src/value.rs"),
        "pub fn value() -> String { format!(\"v2:{}\", include_str!(\"text file\")) }\n",
    );
    write(
        fresh.join("src/main.rs"),
        "fn main() { println!(\"v2:{}\", leaf::value()); }\n",
    );
    let seeded_before = p.count("build_seeded");
    let miss_before = p.count("miss");
    success(
        p.command()
            .current_dir(&fresh)
            .env("CARGO_TARGET_DIR", fresh.join("target"))
            .args(["check", "--workspace", "--all-targets"]),
    );
    assert_eq!(
        p.count("build_seeded"),
        seeded_before + 1,
        "fresh empty target must prefer 0-stale cross-command landing build over stale same-recipe near build: {}",
        p.stats()
    );
    assert_eq!(
        p.count("miss"),
        miss_before,
        "seeded check on exact same commit as landing check must compile 0 crates: {}",
        p.stats()
    );
    assert_eq!(
        p.count("build_stored"),
        3,
        "seeded build must be stored cleanly for subsequent worktrees: {}",
        p.stats()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn direct_test_red_green_loop_reuses_unit_cache_and_falls_back_soundly() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let cargo_home = dir.path().join("cargo");
    let repo = dir.path().join("repo");
    let wt2 = dir.path().join("wt2");
    let jato = env!("CARGO_BIN_EXE_jato");

    write(
        repo.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core\", \"crates/mid\", \"crates/app\"]\n",
    );
    write(
        repo.join("crates/core/Cargo.toml"),
        "[package]\nname = \"core_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo.join("crates/core/src/lib.rs"),
        "pub fn answer() -> &'static str { \"fixed\" }\n",
    );
    write(
        repo.join("crates/mid/Cargo.toml"),
        "[package]\nname = \"mid_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_pkg = { path = \"../core\" }\n",
    );
    write(
        repo.join("crates/mid/src/lib.rs"),
        "pub fn summary() -> String { format!(\"mid:{}\", core_pkg::answer()) }\n",
    );
    write(
        repo.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n[dependencies]\nmid_pkg = { path = \"../mid\" }\n",
    );
    write(repo.join("crates/app/input.txt"), "seed-v1");
    write(
        repo.join("crates/app/build.rs"),
        concat!(
            "fn main() {\n",
            "    println!(\"cargo:rerun-if-changed=input.txt\");\n",
            "    let txt = std::fs::read_to_string(\"input.txt\").unwrap();\n",
            "    let out = std::path::PathBuf::from(std::env::var(\"OUT_DIR\").unwrap());\n",
            "    std::fs::write(out.join(\"seed.txt\"), txt.trim()).unwrap();\n",
            "}\n",
        ),
    );
    write(
        repo.join("crates/app/src/main.rs"),
        "fn main() { println!(\"bin-v1:{}\", mid_pkg::summary()); }\n",
    );
    write(
        repo.join("crates/app/tests/bdd.rs"),
        concat!(
            "#[test]\n",
            "fn scenario_one() {\n",
            "    let seed = include_str!(concat!(env!(\"OUT_DIR\"), \"/seed.txt\"));\n",
            "    assert_eq!(seed, \"seed-v1\");\n",
            "    let out = std::process::Command::new(env!(\"CARGO_BIN_EXE_app_pkg\"))\n",
            "        .output()\n",
            "        .unwrap();\n",
            "    let text = String::from_utf8(out.stdout).unwrap();\n",
            "    let want_feat = if cfg!(feature = \"extra\") { \"extra\" } else { \"base\" };\n",
            "    assert_eq!(text.trim(), \"bin-v1:mid:fixed\", \"feat={want_feat} got={text}\");\n",
            "}\n",
        ),
    );

    // Keep the same test, binary and build script. One test reads a
    // checked-in file and the other needs an absolute generated path.
    let bdd = fs::read_to_string(repo.join("crates/app/tests/bdd.rs")).unwrap();
    write(
        repo.join("crates/app/tests/portable.rs"),
        &bdd.replace(
            r#"include_str!(concat!(env!("OUT_DIR"), "/seed.txt"))"#,
            r#"include_str!("../input.txt")"#,
        ),
    );

    // Initialize git repo so sibling worktree tests repo-scoped BuildPlan & DirectTestBinding.
    let git = |cwd: &Path, args: &[&str]| {
        success(
            Command::new("git")
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "jato-test")
                .env("GIT_AUTHOR_EMAIL", "jato@test.invalid")
                .env("GIT_COMMITTER_NAME", "jato-test")
                .env("GIT_COMMITTER_EMAIL", "jato@test.invalid")
                .args(args),
        )
    };
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "initial"]);

    let cmd_in = |root: &Path| {
        let mut c = Command::new(jato);
        c.current_dir(root)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("JATO_CACHE_DIR", &cache)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO", env!("CARGO"))
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_LOAD_AWARE", "0")
            .env("JATO_STATE_MIN_MS", "0")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_DIRECT_TEST")
            .env_remove("JATO_DIRECT_EXEC")
            .env_remove("JATO_WHOLE_BUILDS")
            .env_remove("JATO_SESSION")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUST_TEST_THREADS");
        c
    };
    let count = |name: &str| -> u64 {
        let out = success(cmd_in(&repo).args(["stats", "--json"]));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };

    // 1. Cold baseline via Cargo populates BuildPlan + DirectTestBinding + Cargo.lock.
    let r1 =
        success(cmd_in(&repo).args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"]));
    assert!(String::from_utf8_lossy(&r1.stdout).contains("scenario_one ... ok"));
    assert_eq!(count("build_stored"), 1);
    assert_eq!(count("direct_test_direct"), 0);
    git(&repo, &["add", "Cargo.lock"]);
    git(&repo, &["commit", "-q", "-m", "lock"]);
    // Re-record once with Cargo.lock committed so repo-scoped plans share the exact lock hash.
    success(cmd_in(&repo).env("JATO_DIRECT_TEST", "0").args([
        "test",
        "-p",
        "app_pkg",
        "--test",
        "bdd",
        "scenario_one",
    ]));

    // 2. Unchanged repeat takes the instant clean fast path (0 crates compiled, 0 Cargo).
    let bh0 = count("build_hit");
    let th0 = count("test_hit");
    let r2 =
        success(cmd_in(&repo).args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"]));
    assert!(String::from_utf8_lossy(&r2.stdout).contains("scenario_one ... ok"));
    assert_eq!(count("direct_test_direct"), 1);
    assert_eq!(count("direct_test_clean"), 1);
    assert_eq!(
        count("build_hit"),
        bh0,
        "clean direct test must skip Cargo whole-build lookup"
    );
    assert_eq!(count("test_hit"), th0 + 1);

    // 3. Red half of TDD: disable fix in upstream `core_pkg` with a backdated mtime!
    write(
        repo.join("crates/core/src/lib.rs"),
        "pub fn answer() -> &'static str { \"broken\" }\n",
    );
    make_old(&repo.join("crates/core/src/lib.rs"));
    let bm0 = count("build_miss");
    let red = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!red.status.success(), "disabled fix must fail scenario");
    let red_out = String::from_utf8_lossy(&red.stdout);
    let red_err = String::from_utf8_lossy(&red.stderr);
    assert!(
        red_out.contains("bin-v1:mid:broken"),
        "stdout={red_out}\nstderr={red_err}"
    );
    assert_eq!(count("direct_test_direct"), 2);
    assert_eq!(count("direct_test_cargo"), 0);
    assert_eq!(
        count("build_miss"),
        bm0,
        "red edit must compile directly without Cargo"
    );

    // 4. Green half of TDD: restore fix -> instant clean fast path (0 rustc invocations)!
    write(
        repo.join("crates/core/src/lib.rs"),
        "pub fn answer() -> &'static str { \"fixed\" }\n",
    );
    let green =
        success(cmd_in(&repo).args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"]));
    assert!(String::from_utf8_lossy(&green.stdout).contains("scenario_one ... ok"));
    assert_eq!(count("direct_test_direct"), 3);
    assert_eq!(count("direct_test_clean"), 2);

    // 5. Switch back to disabled fix -> hits direct-test shared unit cache with 0 rustc compiles!
    write(
        repo.join("crates/core/src/lib.rs"),
        "pub fn answer() -> &'static str { \"broken\" }\n",
    );
    let uh0 = count("direct_test_unit_hit");
    let red2 = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!red2.status.success());
    assert!(String::from_utf8_lossy(&red2.stdout).contains("bin-v1:mid:broken"));
    assert!(
        count("direct_test_unit_hit") >= uh0 + 3,
        "re-applying edit must hit unit cache for core, mid, app bin, and bdd: uh0={uh0} now={}",
        count("direct_test_unit_hit")
    );

    // 6. Adding a new module file + editing it must invalidate the cached unit via `.d` depfile!
    write(
        repo.join("crates/core/src/extra.rs"),
        "pub fn tag() -> &'static str { const _: &str = env!(\"CARGO_INCREMENTAL\"); \"e1\" }\n",
    );
    write(
        repo.join("crates/core/src/lib.rs"),
        "mod extra;\npub fn answer() -> &'static str { extra::tag() }\n",
    );
    let mod1 = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!mod1.status.success());
    assert!(String::from_utf8_lossy(&mod1.stdout).contains("bin-v1:mid:e1"));
    write(
        repo.join("crates/core/src/extra.rs"),
        "pub fn tag() -> &'static str { \"e2\" }\n",
    );
    let mod2 = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!mod2.status.success());
    assert!(
        String::from_utf8_lossy(&mod2.stdout).contains("bin-v1:mid:e2"),
        "editing newly added module file must recompile: {}",
        String::from_utf8_lossy(&mod2.stdout)
    );
    let _ = fs::remove_file(repo.join("crates/core/src/extra.rs"));

    // 7. Real compile error fails directly and never executes the stale test binary.
    write(
        repo.join("crates/core/src/lib.rs"),
        "compile_error!(\"direct-test-compile-err\");\n",
    );
    let ce = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!ce.status.success());
    assert!(String::from_utf8_lossy(&ce.stderr).contains("direct-test-compile-err"));
    assert!(!String::from_utf8_lossy(&ce.stdout).contains("running 1 test"));
    assert_eq!(count("direct_test_cargo"), 0);

    // Restore core_pkg and edit `CARGO_BIN_EXE_app_pkg` binary directly!
    write(
        repo.join("crates/core/src/lib.rs"),
        "pub fn answer() -> &'static str { \"fixed\" }\n",
    );
    write(
        repo.join("crates/app/src/main.rs"),
        "fn main() { println!(\"bin-v2:{}\", mid_pkg::summary()); }\n",
    );
    let bin_edit = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!bin_edit.status.success());
    assert!(
        String::from_utf8_lossy(&bin_edit.stdout).contains("bin-v2:mid:fixed"),
        "editing CARGO_BIN_EXE target must rebuild and wire the updated binary: {}",
        String::from_utf8_lossy(&bin_edit.stdout)
    );
    write(
        repo.join("crates/app/src/main.rs"),
        "fn main() { println!(\"bin-v1:{}\", mid_pkg::summary()); }\n",
    );

    let portable = [
        "test",
        "-p",
        "app_pkg",
        "--test",
        "portable",
        "scenario_one",
    ];
    success(cmd_in(&repo).args(portable));

    // 8. Cold sibling git worktree inherits repo BuildPlan + DirectTestBinding directly!
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt2.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(
        wt2.join("crates/core/src/lib.rs"),
        "pub fn answer() -> &'static str { \"wt2-edit\" }\n",
    );
    let dt_before_wt2 = count("direct_test_direct");
    let cargo_before_wt2 = count("direct_test_cargo");
    let edited = cmd_in(&wt2).args(portable).output().unwrap();
    assert!(!edited.status.success());
    assert!(
        String::from_utf8_lossy(&edited.stdout).contains("bin-v1:mid:wt2-edit"),
        "{edited:?}"
    );
    assert_eq!(count("direct_test_direct"), dt_before_wt2 + 1);
    assert_eq!(count("direct_test_cargo"), cargo_before_wt2);
    assert!(!wt2.join("target/debug/build").exists());

    // A generated path has no mountpoint in this cold target. A private
    // directory substituted for OUT_DIR would change env!("OUT_DIR").
    let trace = dir.path().join("cold-out-dir.log");
    let wt2_out = cmd_in(&wt2)
        .env("JATO_LOG", &trace)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!wt2_out.status.success());
    assert!(
        String::from_utf8_lossy(&wt2_out.stdout).contains("bin-v1:mid:wt2-edit"),
        "cold sibling worktree output: {}",
        String::from_utf8_lossy(&wt2_out.stdout)
    );
    let log = fs::read_to_string(trace).unwrap();
    assert!(
        log.contains("could not preserve the original OUT_DIR"),
        "{log}"
    );
    assert_eq!(count("direct_test_direct"), dt_before_wt2 + 1);
    assert_eq!(count("direct_test_cargo"), cargo_before_wt2 + 1);

    // 9. Soundness fallback: editing `build.rs` rerun-if-changed file (`input.txt`)
    //    must invalidate guards and fall back to Cargo!
    write(repo.join("crates/app/input.txt"), "seed-v2");
    let bs_fail = cmd_in(&repo)
        .args(["test", "-p", "app_pkg", "--test", "bdd", "scenario_one"])
        .output()
        .unwrap();
    assert!(!bs_fail.status.success());
    assert!(
        String::from_utf8_lossy(&bs_fail.stdout).contains("seed-v2"),
        "build-script input edit must fall back to Cargo: {}",
        String::from_utf8_lossy(&bs_fail.stdout)
    );
    assert!(count("direct_test_cargo") >= 1);
    assert!(
        count("dt_fb_guard") >= 1,
        "build-script input edit must attribute fallback to dt_fb_guard"
    );

    // 10. Non-default feature flag (`--features extra`) falls back once to record a
    //     separate binding and never reuses the base binding!
    write(repo.join("crates/app/input.txt"), "seed-v1");
    let fb_before = count("direct_test_cargo");
    let no_bind_before = count("dt_fb_no_binding");
    let trace = dir.path().join("feature-fallback.log");
    let feat_run = success(cmd_in(&repo).env("JATO_LOG", &trace).args([
        "test",
        "-p",
        "app_pkg",
        "--test",
        "bdd",
        "--features",
        "extra",
        "scenario_one",
    ]));
    assert!(String::from_utf8_lossy(&feat_run.stdout).contains("scenario_one ... ok"));
    let log = fs::read_to_string(trace).unwrap();
    let (before, _) = log
        .split_once("fallback to Cargo (dt_fb_no_binding)")
        .unwrap_or_else(|| panic!("{log}"));
    assert!(!before.contains("operation=bookkeeping"), "{before}");
    assert!(count("direct_test_cargo") > fb_before);
    assert_eq!(
        count("dt_fb_no_binding"),
        no_bind_before + 1,
        "non-default feature first run must attribute fallback to dt_fb_no_binding"
    );
    // Repeat with `--features extra` now takes the direct fast path!
    let dt_before_feat = count("direct_test_direct");
    success(cmd_in(&repo).args([
        "test",
        "-p",
        "app_pkg",
        "--test",
        "bdd",
        "--features",
        "extra",
        "scenario_one",
    ]));
    assert_eq!(count("direct_test_direct"), dt_before_feat + 1);
}

#[cfg(target_os = "linux")]
#[test]
fn load_aware_permits_report_pressure_in_stats_json() {
    let p = Project::new();
    let on = success(
        p.command()
            .env("JATO_LOAD_AWARE", "1")
            .args(["stats", "--json"]),
    );
    let v_on: Value = serde_json::from_slice(&on.stdout).unwrap();
    assert!(
        v_on["permits"]["effective_limit"].is_u64(),
        "effective_limit must be reported when JATO_LOAD_AWARE=1: {v_on}"
    );
    assert!(v_on["permits"]["host_load1"].is_f64(), "{v_on}");
    assert!(v_on["permits"]["host_cpu_psi10"].is_f64(), "{v_on}");
    assert!(v_on["permits"]["host_io_psi10"].is_f64(), "{v_on}");
    assert!(v_on["permits"]["host_mem_psi10"].is_f64(), "{v_on}");

    let off = success(
        p.command()
            .env("JATO_LOAD_AWARE", "0")
            .args(["stats", "--json"]),
    );
    let v_off: Value = serde_json::from_slice(&off.stdout).unwrap();
    assert!(
        v_off["permits"]["effective_limit"].is_null(),
        "effective_limit must be omitted when JATO_LOAD_AWARE=0: {v_off}"
    );
    let def = success(
        p.command()
            .env_remove("JATO_LOAD_AWARE")
            .args(["stats", "--json"]),
    );
    let v_def: Value = serde_json::from_slice(&def.stdout).unwrap();
    assert!(
        v_def["permits"]["effective_limit"].is_null(),
        "effective_limit must be opt-in by default: {v_def}"
    );
    assert!(v_def["permits"]["host_load1"].is_f64(), "{v_def}");
    assert!(v_def["permits"]["host_cpu_psi10"].is_f64(), "{v_def}");
}

#[cfg(target_os = "linux")]
#[test]
fn direct_test_seeds_incremental_state_and_verifies_with_nightly_ich() {
    use std::os::unix::fs::PermissionsExt;
    if !observes() {
        return;
    }
    let Some(nightly) = std::env::var_os("JATO_TEST_NIGHTLY").map(PathBuf::from) else {
        return;
    };
    let dir = scratch();
    let wt1 = dir.path().join("wt1");
    let wt2 = dir.path().join("wt2");
    let cache = dir.path().join("cache");
    let cargo_home = dir.path().join("cargo-home");
    let inc_log = dir.path().join("direct-test-nightly.log");
    let nightly_cargo = nightly.with_file_name("cargo");
    let wrapped_rustc = dir.path().join("log-rustc");
    fs::write(
        &wrapped_rustc,
        format!(
            "#!/bin/sh\n\
             if [ -n \"$JATO_SESSION\" ] || [ -n \"$CARGO\" ]; then\n\
               exec '{}' \"$@\"\n\
             fi\n\
             case \"$*\" in\n\
               *probe.rs*) exec '{}' \"$@\" ;;\n\
             esac\n\
             tmp=$(mktemp)\n\
             '{}' \"$@\" 2>\"$tmp\"\n\
             st=$?\n\
             cat \"$tmp\" >> '{}'\n\
             cat \"$tmp\" >&2\n\
             rm -f \"$tmp\"\n\
             exit $st\n",
            nightly.display(),
            nightly.display(),
            nightly.display(),
            inc_log.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&wrapped_rustc).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapped_rustc, perms).unwrap();

    write(
        wt1.join("Cargo.toml"),
        "[workspace]\nmembers=['crates/core','crates/app']\nresolver='2'\n",
    );
    write(
        wt1.join("crates/core/Cargo.toml"),
        "[package]\nname='core_inc'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(
        wt1.join("crates/core/src/keep.rs"),
        "pub fn stable() -> u32 { 10 }\n",
    );
    write(
        wt1.join("crates/core/src/edit.rs"),
        "pub fn tweak() -> u32 { 1 }\n",
    );
    write(
        wt1.join("crates/core/src/lib.rs"),
        "pub mod keep;\npub mod edit;\npub fn total() -> u32 { keep::stable() + edit::tweak() }\n",
    );
    write(
        wt1.join("crates/app/Cargo.toml"),
        "[package]\nname='app_inc'\nversion='0.1.0'\nedition='2021'\n[dependencies]\ncore_inc={path='../core'}\n",
    );
    write(
        wt1.join("crates/app/tests/it.rs"),
        "#[test]\nfn check_total() { assert_eq!(core_inc::total(), 11); }\n",
    );
    let git = |cwd: &Path, args: &[&str]| {
        success(
            Command::new("git")
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "jato-test")
                .env("GIT_AUTHOR_EMAIL", "jato@test.invalid")
                .env("GIT_COMMITTER_NAME", "jato-test")
                .env("GIT_COMMITTER_EMAIL", "jato@test.invalid")
                .args(args),
        )
    };
    git(&wt1, &["init", "-q"]);
    git(&wt1, &["add", "."]);
    git(&wt1, &["commit", "-q", "-m", "init"]);

    let jato = env!("CARGO_BIN_EXE_jato");
    let cmd_in = |root: &Path| {
        let mut c = Command::new(jato);
        c.current_dir(root)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .env("JATO_CACHE_DIR", &cache)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO", &nightly_cargo)
            .env("RUSTC", &wrapped_rustc)
            .env_remove("RUSTUP_TOOLCHAIN")
            .env("CARGO_INCREMENTAL", "1")
            .env("RUSTFLAGS", "-Zincremental-info -Zincremental-verify-ich")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_LOAD_AWARE", "0")
            .env("JATO_STATE_MIN_MS", "0")
            .env("JATO_KEEP_FOR", "0")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_DIRECT_TEST")
            .env_remove("JATO_DIRECT_EXEC")
            .env_remove("JATO_WHOLE_BUILDS")
            .env_remove("JATO_SESSION")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUST_TEST_THREADS");
        c
    };

    let count = |name: &str| -> u64 {
        let out = success(cmd_in(&wt1).args(["stats", "--json"]));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };

    // Baseline Cargo build records BuildPlan + DirectTestBinding + CAS saved state.
    success(cmd_in(&wt1).args(["test", "-p", "app_inc", "--test", "it"]));
    git(&wt1, &["add", "Cargo.lock"]);
    git(&wt1, &["commit", "-q", "-m", "lock"]);
    success(
        cmd_in(&wt1)
            .env("JATO_DIRECT_TEST", "0")
            .args(["test", "-p", "app_inc", "--test", "it"]),
    );
    assert!(
        count("state_saved") >= 1,
        "expected CAS saved state for core_inc"
    );

    // 1. Same-worktree edit: direct_test seeds local incremental session and passes ICH verification.
    let _ = fs::remove_file(&inc_log);
    write(
        wt1.join("crates/core/src/edit.rs"),
        "pub fn tweak() -> u32 { 2 }\n",
    );
    let out1 = cmd_in(&wt1)
        .args(["test", "-p", "app_inc", "--test", "it"])
        .output()
        .unwrap();
    assert!(!out1.status.success(), "10 + 2 != 11");
    assert_eq!(count("direct_test_direct"), 1);
    let log1 = fs::read_to_string(&inc_log).unwrap_or_default();
    assert!(
        log1.contains("[incremental]"),
        "expected nightly incremental info in wt1:\n{log1}"
    );
    assert!(
        !log1.contains("ignoring cache")
            && !log1.contains("lock file")
            && !log1.contains("could not find file for work product"),
        "nightly rustc rejected seeded incremental state in wt1:\n{log1}"
    );

    // 2. Cold sibling worktree: direct_test seeds library CAS saved state and passes ICH verification.
    let _ = fs::remove_file(&inc_log);
    git(
        &wt1,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt2.to_str().unwrap(),
            "HEAD",
        ],
    );
    write(
        wt2.join("crates/core/src/edit.rs"),
        "pub fn tweak() -> u32 { 3 }\n",
    );
    let out2 = cmd_in(&wt2)
        .args(["test", "-p", "app_inc", "--test", "it"])
        .output()
        .unwrap();
    assert!(!out2.status.success(), "10 + 3 != 11");
    assert_eq!(count("direct_test_direct"), 2);
    let log2 = fs::read_to_string(&inc_log).unwrap_or_default();
    assert!(
        log2.contains("[incremental]"),
        "expected nightly incremental info in cold wt2:\n{log2}"
    );
    assert!(
        !log2.contains("ignoring cache")
            && !log2.contains("lock file")
            && !log2.contains("could not find file for work product"),
        "nightly rustc rejected CAS seeded incremental state in wt2:\n{log2}"
    );
}

#[test]
fn start_from_cached_keeps_fresher_target_build_over_stale_near_across_flag_variants() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("tests/bdd_like.rs"),
        r#"#[test] fn checks_leaf() { assert_eq!(leaf::value(), "one:none"); }"#,
    );
    // 1. Older commit ("v1"): populate older cached whole builds for BOTH plain
    //    `jato test --test bdd_like --no-run` and `--no-run --message-format=json`.
    p.run(&["test", "--test", "bdd_like", "--no-run"]);
    p.run(&[
        "test",
        "--test",
        "bdd_like",
        "--no-run",
        "--message-format=json",
    ]);

    // 2. Newer commit ("v2"): edit library + integration test, start from an empty target.
    edit_leaf(&p.root, "two");
    write(
        p.root.join("tests/bdd_like.rs"),
        r#"#[test] fn checks_leaf() { assert_eq!(leaf::value(), "two"); }"#,
    );
    p.clean();

    // Exact multi-command gate sequence in one target directory:
    //   a) `jato run -q` (builds leaf + app bin, writes R_server to .jato-builds)
    //   b) `jato test --test bdd_like --no-run --message-format=json` (builds bdd_like, writes R_json)
    //   c) `jato run -q` again (hits R_server and pushes it ABOVE R_json in .jato-builds)
    //   d) `jato test --test bdd_like` (R_plain, with JATO_DIRECT_TEST=0 so session::ready()
    //      exercises start_from_cached / rest_on directly)
    assert_eq!(p.run(&["run", "-q"]).stdout, b"two\n");
    let json_build = p.run(&[
        "test",
        "--test",
        "bdd_like",
        "--no-run",
        "--message-format=json",
    ]);
    assert!(
        String::from_utf8_lossy(&json_build.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(|v| v["reason"] == "compiler-artifact"
                && v["target"]["name"] == "bdd_like"
                && v["executable"].is_string()),
        "expected compiler-artifact executable in JSON build"
    );
    assert_eq!(p.run(&["run", "-q"]).stdout, b"two\n");

    let near_before = p.count("build_near");
    let doubted_before = p.count("build_doubted");
    let rechecked_before = p.count("test_build_rechecked");
    let stored_before = p.count("build_stored");
    let mut test_out = None;
    let (hits, misses) = p.during(|| {
        test_out = Some(success(
            p.command()
                .env("JATO_DIRECT_TEST", "0")
                .args(["test", "--test", "bdd_like"]),
        ));
    });
    let test_stdout = String::from_utf8_lossy(&test_out.unwrap().stdout).into_owned();
    assert!(
        test_stdout.contains("1 passed"),
        "expected passing test output:\n{test_stdout}"
    );
    assert_eq!(
        (hits, misses),
        (0, 0),
        "R_plain after R_json (even with R_server pushed on top) must not recompile anything; stats={}",
        p.stats()
    );
    assert_eq!(
        p.count("build_near"),
        near_before,
        "must rest on fresher on-disk R_json instead of clobbering with stale R_plain; stats={}",
        p.stats()
    );
    assert_eq!(p.count("build_doubted"), doubted_before, "{}", p.stats());
    assert_eq!(
        p.count("test_build_rechecked"),
        rechecked_before,
        "R_json dep-* markers must remain trusted (must pick R_json over R_server); stats={}",
        p.stats()
    );
    assert_eq!(
        p.count("build_stored"),
        stored_before + 1,
        "R_plain must still record cleanly resting on R_json; stats={}",
        p.stats()
    );

    // Cleaning target and re-running R_plain must now get an exact whole-build hit.
    p.clean();
    let hit_before = p.count("build_hit");
    let (hits2, misses2) = p.during(|| {
        let out = success(
            p.command()
                .env("JATO_DIRECT_TEST", "0")
                .args(["test", "--test", "bdd_like"]),
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    });
    assert_eq!((hits2, misses2), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), hit_before + 1, "{}", p.stats());

    // 3. Reverse order on a third commit ("v3"): plain `--no-run` first, then
    //    `--no-run --message-format=json` (which has an older stale R_json in cache).
    edit_leaf(&p.root, "three");
    write(
        p.root.join("tests/bdd_like.rs"),
        r#"#[test] fn checks_leaf() { assert_eq!(leaf::value(), "three"); }"#,
    );
    p.clean();
    p.run(&["test", "--test", "bdd_like", "--no-run"]);
    let near_before_rev = p.count("build_near");
    let doubted_before_rev = p.count("build_doubted");
    let mut rev_out = None;
    let (hits3, misses3) = p.during(|| {
        rev_out = Some(p.run(&[
            "test",
            "--test",
            "bdd_like",
            "--no-run",
            "--message-format=json",
        ]));
    });
    assert_eq!(
        (hits3, misses3),
        (0, 0),
        "R_json after fresh on-disk R_plain must not recompile anything; stats={}",
        p.stats()
    );
    assert_eq!(p.count("build_near"), near_before_rev, "{}", p.stats());
    assert_eq!(
        p.count("build_doubted"),
        doubted_before_rev,
        "{}",
        p.stats()
    );
    assert!(
        String::from_utf8_lossy(&rev_out.unwrap().stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(|v| v["reason"] == "compiler-artifact"
                && v["target"]["name"] == "bdd_like"
                && v["executable"].is_string()),
        "expected compiler-artifact executable in reverse JSON query"
    );
}

#[test]
fn verified_fresh_run_skips_target_lock_while_concurrent_build_runs_and_falls_back_on_edit() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // Add an independent workspace crate whose build script blocks on a gate
    // file so a real concurrent `jato check -p blocker` holds both
    // `locks/targets.lock` and Cargo's `.cargo-lock`.
    let root_toml = fs::read_to_string(p.root.join("Cargo.toml")).unwrap();
    write(
        p.root.join("Cargo.toml"),
        &format!("{root_toml}\n[workspace]\nmembers = [\".\", \"blocker\"]\n"),
    );
    write(
        p.root.join("blocker/Cargo.toml"),
        "[package]\nname = \"blocker\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(p.root.join("blocker/src/lib.rs"), "pub fn ping() {}\n");
    write(
        p.root.join("blocker/build.rs"),
        r#"fn main() {
    println!("cargo:rerun-if-env-changed=JATO_TEST_BLOCK_GATE");
    if let (Ok(started), Ok(gate)) = (
        std::env::var("JATO_TEST_BLOCK_STARTED"),
        std::env::var("JATO_TEST_BLOCK_GATE"),
    ) {
        let tmp = format!("{started}.tmp");
        std::fs::write(&tmp, "ready").unwrap();
        std::fs::rename(&tmp, &started).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !std::path::Path::new(&gate).exists() {
            assert!(std::time::Instant::now() < deadline, "gate never released");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
"#,
    );

    // 1. Build `app` once WITHOUT `-q` so `target/debug/app` is live on disk.
    p.run(&["build", "-p", "app"]);
    let app_bin = p.root.join("target/debug/app");
    assert!(
        app_bin.is_file(),
        "expected built binary at {}",
        app_bin.display()
    );

    // 2. Start a concurrent `jato check -p blocker` that holds both
    //    `locks/targets.lock` and Cargo's `.cargo-lock` until `gate` appears.
    let started = p.temp.path().join("blocker-started");
    let gate = p.temp.path().join("blocker-gate");
    let mut blocker = spawn_retry_etxtbsy(
        p.command()
            .env("JATO_TEST_BLOCK_STARTED", &started)
            .env("JATO_TEST_BLOCK_GATE", &gate)
            .args(["check", "-p", "blocker"]),
    );
    let wait_start = std::time::Instant::now();
    while !started.exists() {
        assert!(
            wait_start.elapsed() < std::time::Duration::from_secs(30),
            "concurrent blocker check never started"
        );
        assert!(
            blocker.try_wait().unwrap().is_none(),
            "concurrent blocker exited unexpectedly"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // 3. While `blocker` holds `targets.lock`, BOTH `jato run -q -p app`
    //    (matching the non-`-q` build via quiet-counterpart lookup) AND
    //    `jato run -p app` must execute immediately without waiting.
    let hit_before = p.count("build_hit");
    let direct_before = p.count("direct_exec");
    let (hits, misses) = p.during(|| {
        let out_q = p.run(&["run", "-q", "-p", "app"]);
        assert_eq!(out_q.stdout, b"one:none\n");
        let out_plain = p.run(&["run", "-p", "app"]);
        assert_eq!(out_plain.stdout, b"one:none\n");
    });
    assert_eq!((hits, misses), (0, 0), "{}", p.stats());
    assert_eq!(p.count("build_hit"), hit_before + 2, "{}", p.stats());
    assert_eq!(p.count("direct_exec"), direct_before + 2, "{}", p.stats());
    assert!(
        blocker.try_wait().unwrap().is_none(),
        "blocker must still hold targets.lock while both verified-fresh runs completed"
    );

    // 4. Soundness: once `leaf` is edited, `jato run -q -p app` must NOT run
    //    the stale binary; it must fall back to `targets.lock`, wait for
    //    `blocker` to finish, rebuild, and print the updated output.
    edit_leaf(&p.root, "two");
    let mut edited_run = spawn_retry_etxtbsy(
        p.command()
            .args(["run", "-q", "-p", "app"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped()),
    );
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        edited_run.try_wait().unwrap().is_none(),
        "edited `jato run` must fall back to targets.lock and wait instead of running stale binary"
    );
    assert!(
        blocker.try_wait().unwrap().is_none(),
        "blocker must still be active before gate release"
    );

    // Release the blocker and verify both commands finish cleanly.
    write(&gate, "go");
    let blocker_status = blocker.wait().unwrap();
    assert!(blocker_status.success(), "blocker failed: {blocker_status}");
    let edited_out = edited_run.wait_with_output().unwrap();
    assert!(
        edited_out.status.success(),
        "edited run failed: {}",
        String::from_utf8_lossy(&edited_out.stderr)
    );
    assert_eq!(edited_out.stdout, b"two\n");

    // 5. Soundness: deleting the binary on disk must fall back to the locked
    //    restore path, put the binary back, and execute it cleanly.
    fs::remove_file(&app_bin).unwrap();
    assert_eq!(p.run(&["run", "-q", "-p", "app"]).stdout, b"two\n");
    assert!(
        app_bin.is_file(),
        "deleted binary must be restored on fallback"
    );
}

#[test]
fn delegating_a_warm_build_does_not_queue_for_a_reason_counter() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let build = || {
        let mut cmd = p.command();
        cmd.env("JATO_RECORD_EDITS", "0").args(["build", "-q"]);
        cmd
    };
    success(&mut build());
    edit_leaf(&p.root, "disabled-edit");
    success(&mut build());
    assert_eq!(p.count("left_to_cargo_disabled"), 1, "{}", p.stats());

    // Cargo can now return without starting a compiler. The reason for
    // handing back the populated target should require no writer either.
    let log = p.temp.path().join("handoff.log");
    success(build().env("JATO_LOG", &log));
    let trace = fs::read_to_string(log).unwrap();
    assert!(!trace.contains("operation=bookkeeping"), "{trace}");
    assert!(finishes_while_writer_is_busy(&p, &mut build()));
    assert_eq!(p.count("left_to_cargo_disabled"), 3, "{}", p.stats());
}

#[test]
fn build_left_to_cargo_records_exact_reasons_in_stats() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // 1. Cold whole build populates target and records `.jato-builds-v16`.
    p.run(&["build"]);
    assert_eq!(p.count("build_left_to_cargo"), 0);

    // 2. Edit with `JATO_RECORD_EDITS=0` -> `left_to_cargo_disabled`.
    edit_leaf(&p.root, "disabled-edit");
    success(p.command().env("JATO_RECORD_EDITS", "0").args(["build"]));
    assert_eq!(p.count("build_left_to_cargo"), 1, "{}", p.stats());
    assert_eq!(p.count("left_to_cargo_disabled"), 1, "{}", p.stats());

    // 3. Subsequent normal edit in the same target -> the unwatched step 2
    //    mutated kept outputs on disk, so `continue_from_cached` classifies it
    //    precisely as `left_to_cargo_diverged`.
    edit_leaf(&p.root, "after-unwatched");
    p.run(&["build"]);
    assert_eq!(p.count("build_left_to_cargo"), 2, "{}", p.stats());
    assert_eq!(p.count("left_to_cargo_diverged"), 1, "{}", p.stats());

    // 4. Rapid edit inside `JATO_EDIT_WINDOW` -> `left_to_cargo_edit_window`.
    p.clean();
    success(p.command().env("JATO_EDIT_WINDOW", "600").args(["build"]));
    edit_leaf(&p.root, "edit-window-one");
    success(p.command().env("JATO_EDIT_WINDOW", "600").args(["build"]));
    edit_leaf(&p.root, "edit-window-two");
    success(p.command().env("JATO_EDIT_WINDOW", "600").args(["build"]));
    assert_eq!(p.count("left_to_cargo_edit_window"), 1, "{}", p.stats());

    // 5. Target populated by Cargo without Jato (no `.jato-builds-v16` entry)
    //    -> `left_to_cargo_no_prior`, and human `jato stats` surfaces the
    //    sorted `left_to_cargo:` breakdown.
    p.clean();
    success(p.command().env("JATO_DISABLE", "1").args(["build"]));
    edit_leaf(&p.root, "after-untracked-target");
    p.run(&["build"]);
    assert_eq!(p.count("left_to_cargo_no_prior"), 1, "{}", p.stats());
    assert_eq!(p.count("build_left_to_cargo"), 4, "{}", p.stats());

    let human = String::from_utf8_lossy(&p.run(&["stats"]).stdout).into_owned();
    assert!(
        human.contains("left_to_cargo:")
            && human.contains("disabled=1")
            && human.contains("diverged=1")
            && human.contains("edit_window=1")
            && human.contains("no_prior=1"),
        "expected left_to_cargo reason breakdown in `jato stats`:\n{human}"
    );
}

#[test]
fn populated_target_rests_on_other_recorded_command_instead_of_no_prior() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    // 1. Seed the cache with `check` from a separate clean checkout so
    //    `mostly_built_cached` knows `check`'s outputs.
    let other = p.temp.path().join("other");
    populate(&other);
    success(p.command_in(&other).args(["check"]));

    // 2. Populate `p`'s target with `build` (recorded in `.jato-builds-v16`),
    //    then run `check` in that same populated target. Even though `check`
    //    has never been recorded in `p`'s `.jato-builds-v16` and `mostly_built_cached`
    //    matches existing target artifacts, Jato must rest on `build` and record
    //    `check` instead of falling back to `left_to_cargo_no_prior`.
    p.run(&["build"]);
    let stored_before = p.count("build_stored");
    let no_prior_before = p.count("left_to_cargo_no_prior");
    p.run(&["check"]);
    assert_eq!(
        p.count("left_to_cargo_no_prior"),
        no_prior_before,
        "check in a target holding a recorded build must rest on it rather than hit no_prior: {}",
        p.stats()
    );
    assert!(
        p.count("build_stored") > stored_before || p.count("build_hit") > 0,
        "expected check to be recorded or hit cleanly: {}",
        p.stats()
    );
}

#[test]
fn direct_test_records_binding_from_test_runner_with_cargo_config_env() {
    if !observes() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git_ok = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&repo, &["init", "-b", "main"]);
    git_ok(&repo, &["config", "user.email", "test@example.com"]);
    git_ok(&repo, &["config", "user.name", "Test"]);

    write(
        repo.join(".cargo/config.toml"),
        "[env]\nAPP_CFG_ENV_TEST = { value = \"from-config\", force = false }\n",
    );
    write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"envpkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo.join("src/lib.rs"),
        "pub fn label() -> &'static str { \"v1\" }\n",
    );
    write(
        repo.join("tests/check_env.rs"),
        r#"#[test]
fn sees_config_env() {
    assert_eq!(std::env::var("APP_CFG_ENV_TEST").as_deref(), Ok("from-config"));
    assert_eq!(envpkg::label(), "v1");
}
"#,
    );
    assert!(
        Command::new("cargo")
            .current_dir(&repo)
            .env_remove("CARGO_TARGET_DIR")
            .args(["generate-lockfile", "--quiet"])
            .status()
            .unwrap()
            .success()
    );
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-m", "init"]);

    let wt2 = tmp.path().join("wt2");
    git_ok(&repo, &["worktree", "add", wt2.to_str().unwrap(), "HEAD"]);

    let jato_exe = env!("CARGO_BIN_EXE_jato");
    let run_test = |dir: &Path, whole_builds: &str| {
        let mut c = Command::new(jato_exe);
        c.current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_WHOLE_BUILDS", whole_builds)
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_DIRECT_TEST", "1")
            .env("JATO_DIRECT_EXEC", "1")
            .args(["test", "-p", "envpkg", "--test", "check_env"]);
        success(&mut c)
    };
    let count = |name: &str| -> u64 {
        let out = Command::new(jato_exe)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_CACHE_DIR", &cache)
            .args(["stats", "--json"])
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };

    // 1. Run with `JATO_WHOLE_BUILDS=0` so `session::ready()` NEVER produces a
    //    `ReadyExec` (simulating a populated target taking the `Ready(None)`
    //    fallback). `tests_cache::run` executes the binary via `jato __test`
    //    and must record the repo-wide `DirectTestBinding` including `[env]`.
    run_test(&repo, "0");

    // 2. Immediate repeat in `repo` must take the direct Cargo-free path with
    //    0 `dt_fb_no_binding` fallbacks and reproduce `JATO_CFG_ENV_TEST`.
    let dt0 = count("direct_test_direct");
    let nb0 = count("dt_fb_no_binding");
    run_test(&repo, "0");
    assert_eq!(count("direct_test_direct"), dt0 + 1);
    assert_eq!(count("dt_fb_no_binding"), nb0);

    // 3. Cold sibling worktree `wt2` with an edit must ALSO pick up the
    //    repo-wide binding directly with 0 `dt_fb_no_binding` fallbacks!
    write(
        wt2.join("src/lib.rs"),
        r#"pub fn label() -> &'static str {
            assert_eq!(env!("APP_CFG_ENV_TEST"), "from-config");
            option_env!("FROM_CALLER").unwrap_or("missing")
        }"#,
    );
    let mut c2 = Command::new(jato_exe);
    let wt2_out = c2
        .current_dir(&wt2)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("APP_CFG_ENV_TEST")
        .env("FROM_CALLER", "v2")
        .env("JATO_CACHE_DIR", &cache)
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .env("JATO_DIRECT_TEST", "1")
        .env("JATO_DIRECT_EXEC", "1")
        .args(["test", "-p", "envpkg", "--test", "check_env"])
        .output()
        .unwrap();
    assert!(
        !wt2_out.status.success(),
        "edited label v2 must fail assert"
    );
    assert!(
        String::from_utf8_lossy(&wt2_out.stdout).contains("\"v2\""),
        "expected v2 assertion failure (meaning JATO_CFG_ENV_TEST passed!): {}",
        String::from_utf8_lossy(&wt2_out.stdout)
    );
    assert_eq!(count("direct_test_direct"), dt0 + 2);
    assert_eq!(count("dt_fb_no_binding"), nb0);

    // Changing just the caller's environment must invalidate the edited
    // library and its dependents, even when the compiler plans are unchanged.
    success(c2.env("FROM_CALLER", "v1"));
    assert_eq!(count("direct_test_direct"), dt0 + 3);
}

#[test]
fn diag_default_soft_goal_reports_and_finishes_while_explicit_timeout_aborts() {
    let dir = scratch();
    let root = dir.path().join("slowdiag");
    let cache = dir.path().join("cache");
    let target = dir.path().join("target");
    write(
        root.join("Cargo.toml"),
        "[package]\nname = \"slowdiag\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        root.join("build.rs"),
        r#"
fn main() {
    println!("cargo:rerun-if-env-changed=DIAG_SLEEP_MS");
    if let Ok(raw) = std::env::var("DIAG_SLEEP_MS") {
        if let Ok(ms) = raw.parse::<u64>() {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
}
"#,
    );
    write(root.join("src/lib.rs"), "pub fn ok() -> u32 { 42 }\n");

    let jato_exe = env!("CARGO_BIN_EXE_jato");

    // 1. Default (no `--timeout`) with a 80 ms soft goal and a 300 ms build:
    //    must print the slow-goal notice ONCE to stderr, keep stdout valid JSON,
    //    finish cleanly (exit 0), set `slow_goal_exceeded: true`, and increment
    //    `diag_slow_goal` in `jato stats`.
    let out = Command::new(jato_exe)
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", &target)
        .env("JATO_CACHE_DIR", &cache)
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .env("JATO_TEST_DIAG_GOAL_MS", "80")
        .env("DIAG_SLEEP_MS", "300")
        .args(["diag", "--check", "--json"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "default soft goal must not abort active diag:\nstdout={stdout}\nstderr={stderr}"
    );
    let payload: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("stdout must stay valid JSON when slow goal logs to stderr ({e}): {stdout}")
    });
    assert_eq!(payload["compiler_check"], "passed");
    assert_eq!(payload["slow_goal_exceeded"], true);
    let notice_hits = stderr
        .matches("jato: diag still checking with rustc after")
        .count();
    assert_eq!(
        notice_hits, 1,
        "expected exactly one slow-goal notice on stderr, got {notice_hits}:\n{stderr}"
    );
    assert!(
        stderr.contains("letting it finish"),
        "expected soft-goal message on stderr:\n{stderr}"
    );

    let stats_json_out = Command::new(jato_exe)
        .env("JATO_CACHE_DIR", &cache)
        .args(["stats", "--json"])
        .output()
        .unwrap();
    let stats_json: Value = serde_json::from_slice(&stats_json_out.stdout).unwrap();
    assert_eq!(stats_json["counters"]["diag_slow_goal"].as_u64(), Some(1));

    let stats_txt_out = Command::new(jato_exe)
        .env("JATO_CACHE_DIR", &cache)
        .args(["stats"])
        .output()
        .unwrap();
    let stats_txt = String::from_utf8_lossy(&stats_txt_out.stdout);
    assert!(
        stats_txt.contains("1 past 600 s goal"),
        "expected `1 past 600 s goal` in `jato stats`:\n{stats_txt}"
    );

    // 2. Explicit `--timeout 1` remains a hard deadline that kills the compiler
    //    and reports timeout without emitting the soft-goal notice or incrementing
    //    `diag_slow_goal`.
    let started = std::time::Instant::now();
    let timed = Command::new(jato_exe)
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", &target)
        .env("JATO_CACHE_DIR", &cache)
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .env("JATO_TEST_DIAG_GOAL_MS", "80")
        .env("DIAG_SLEEP_MS", "15000")
        .args(["diag", "--check", "--timeout", "1"])
        .output()
        .unwrap();
    let timed_err = String::from_utf8_lossy(&timed.stderr);
    assert!(!timed.status.success(), "explicit --timeout must fail");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "explicit --timeout 1 took too long: {:?}",
        started.elapsed()
    );
    assert!(
        timed_err.contains("timed out after 1 s checking with rustc"),
        "expected explicit timeout error:\n{timed_err}"
    );
    assert!(
        !timed_err.contains("letting it finish"),
        "explicit --timeout must not emit soft-goal notice:\n{timed_err}"
    );

    let stats_after: Value = serde_json::from_slice(
        &Command::new(jato_exe)
            .env("JATO_CACHE_DIR", &cache)
            .args(["stats", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(stats_after["counters"]["diag_slow_goal"].as_u64(), Some(1));

    // 3. Direct `rustc` path (`try_direct_diag`, without `--check`) also
    //    honors the soft goal and finishes cleanly on an edited file.
    write(root.join("src/lib.rs"), "pub fn ok() -> u32 { 43 }\n");
    let direct_out = Command::new(jato_exe)
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", &target)
        .env("JATO_CACHE_DIR", &cache)
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .env("JATO_TEST_DIAG_GOAL_MS", "0")
        .env("DIAG_SLEEP_MS", "300")
        .args(["diag", "src/lib.rs", "--json"])
        .output()
        .unwrap();
    let direct_stderr = String::from_utf8_lossy(&direct_out.stderr);
    let direct_stdout = String::from_utf8_lossy(&direct_out.stdout);
    assert!(
        direct_out.status.success(),
        "direct diag soft goal must finish cleanly:\nstdout={direct_stdout}\nstderr={direct_stderr}"
    );
    let direct_payload: Value = serde_json::from_str(&direct_stdout).unwrap();
    assert_eq!(direct_payload["source"], "rustc-direct");
    assert_eq!(direct_payload["compiler_check"], "passed");
    assert_eq!(direct_payload["slow_goal_exceeded"], true);
    assert_eq!(
        direct_stderr
            .matches("jato: diag still checking with rustc after")
            .count(),
        1,
        "expected exactly one slow-goal notice on direct path:\n{direct_stderr}"
    );

    let stats_final: Value = serde_json::from_slice(
        &Command::new(jato_exe)
            .env("JATO_CACHE_DIR", &cache)
            .args(["stats", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(stats_final["counters"]["diag_slow_goal"].as_u64(), Some(2));
}

#[test]
fn direct_test_never_materializes_foreign_rmeta_or_pinned_crate_across_worktrees() {
    let dir = scratch();
    let repo = dir.path().join("wt_b9");
    let cache = dir.path().join("cache");

    // 3-crate workspace modeled directly after the production b19/b2/b9 incident:
    // - `up`: pinned workspace lib embedding `env!("CARGO_MANIFEST_DIR")` and a
    //   `Claim::Claimed` enum variant.
    // - `helper`: non-pinned workspace lib with an `#[inline(always)]` function
    //   whose body diverges across worktrees while keeping the same API.
    // - `mid`: workspace lib depending on `up` and `helper`.
    // - `app`: integration test `--test suite` asserting exact API, inlined body,
    //   and current checkout path.
    write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"up\", \"helper\", \"mid\", \"app\"]\nresolver = \"2\"\n",
    );
    write(
        repo.join(".cargo/config.toml"),
        "[env]\nSHIFTUP_LIKE_ENV = \"on\"\n",
    );
    write(
        repo.join("up/Cargo.toml"),
        "[package]\nname = \"up\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo.join("up/src/lib.rs"),
        r#"
pub enum Claim {
    Claimed,
}

pub fn make_claim() -> Claim {
    Claim::Claimed
}

pub fn checkout_dir() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}
"#,
    );
    write(
        repo.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        repo.join("helper/src/lib.rs"),
        r#"
#[inline(always)]
pub fn inlined_tag() -> &'static str {
    "base"
}
"#,
    );
    write(
        repo.join("mid/Cargo.toml"),
        "[package]\nname = \"mid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nup = { path = \"../up\" }\nhelper = { path = \"../helper\" }\n",
    );
    write(
        repo.join("mid/src/lib.rs"),
        r#"
pub fn check_claim() -> &'static str {
    match up::make_claim() {
        up::Claim::Claimed => "claimed-unit",
    }
}

pub fn mid_helper_tag() -> &'static str {
    helper::inlined_tag()
}

pub fn mid_marker() -> &'static str {
    "init"
}
"#,
    );
    write(
        repo.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nup = { path = \"../up\" }\nmid = { path = \"../mid\" }\n",
    );
    write(repo.join("app/src/lib.rs"), "");
    write(
        repo.join("app/tests/suite.rs"),
        r#"
#[test]
fn verifies_own_tree_and_api() {
    assert_eq!(std::env::var("SHIFTUP_LIKE_ENV").as_deref(), Ok("on"));
    assert_eq!(mid::check_claim(), "claimed-unit");
    assert_eq!(mid::mid_helper_tag(), "base");
    let expected_suffix = std::env::var("EXPECT_WORKTREE_SUFFIX").unwrap();
    let got = up::checkout_dir();
    assert!(
        got.ends_with(&expected_suffix),
        "pinned crate embedded foreign checkout: got={got}, expected suffix={expected_suffix}"
    );
}
"#,
    );

    let git_ok = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git_ok(&repo, &["init", "-q"]);
    git_ok(&repo, &["config", "user.email", "test@example.com"]);
    git_ok(&repo, &["config", "user.name", "Test"]);
    assert!(
        Command::new("cargo")
            .current_dir(&repo)
            .env_remove("CARGO_TARGET_DIR")
            .args(["generate-lockfile", "--quiet"])
            .status()
            .unwrap()
            .success()
    );
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-q", "-m", "init"]);

    let wt_b2 = dir.path().join("wt_b2");
    let wt_b19 = dir.path().join("wt_b19");
    let wt_b20 = dir.path().join("wt_b20");
    git_ok(
        &repo,
        &["worktree", "add", "-q", wt_b2.to_str().unwrap(), "HEAD"],
    );
    git_ok(
        &repo,
        &["worktree", "add", "-q", wt_b19.to_str().unwrap(), "HEAD"],
    );
    git_ok(
        &repo,
        &["worktree", "add", "-q", wt_b20.to_str().unwrap(), "HEAD"],
    );

    let jato_exe = env!("CARGO_BIN_EXE_jato");
    let run_jato = |work: &Path, suffix: &str, direct_test: &str, args: &[&str]| {
        Command::new(jato_exe)
            .current_dir(work)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_WHOLE_BUILDS", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_DIRECT_TEST", direct_test)
            .env("JATO_DIRECT_EXEC", "1")
            .env("EXPECT_WORKTREE_SUFFIX", suffix)
            .args(args)
            .output()
            .unwrap()
    };

    // 1. `wt_b9` runs on base sources -> records `BuildPlan` for `up` (pinned to
    //    `wt_b9`), `helper` (`"base"`), `mid`, and `suite` + `DirectTestBinding`
    //    into repo-wide `SCOPE_BUILD_REPO`.
    let out_b9 = run_jato(
        &repo,
        "wt_b9/up",
        "1",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b9.status.success(),
        "wt_b9 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_b9.stdout),
        String::from_utf8_lossy(&out_b9.stderr)
    );

    // Ensure `wt_b2`'s `BuildPlan` has a strictly newer `recorded_at_secs` so
    // `load_workspace_build_plans` ranks `wt_b2`'s `mid` plan ahead of `wt_b9`'s.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // 2. `wt_b2` changes `up::Claim::Claimed` to a tuple variant (breaking API)
    //    AND changes `helper::inlined_tag()` body to `"from_b2"` (API-compatible
    //    silent body divergence!), updates `mid` & `suite` to match, and runs
    //    Cargo (`JATO_DIRECT_TEST=0`, like a Cargo build/fallback) -> records
    //    newer `wt_b2` `BuildPlan` for `mid` whose `target_deps` points at
    //    `wt_b2`'s `libup.rmeta` and `libhelper.rmeta`!
    write(
        wt_b2.join("up/src/lib.rs"),
        r#"
pub enum Claim {
    Claimed(u32),
}

pub fn make_claim() -> Claim {
    Claim::Claimed(7)
}

pub fn checkout_dir() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}
"#,
    );
    write(
        wt_b2.join("helper/src/lib.rs"),
        r#"
#[inline(always)]
pub fn inlined_tag() -> &'static str {
    "from_b2"
}
"#,
    );
    write(
        wt_b2.join("mid/src/lib.rs"),
        r#"
pub fn check_claim() -> &'static str {
    match up::make_claim() {
        up::Claim::Claimed(_) => "claimed-tuple",
    }
}

pub fn mid_helper_tag() -> &'static str {
    helper::inlined_tag()
}

pub fn mid_marker() -> &'static str {
    "b2"
}
"#,
    );
    write(
        wt_b2.join("app/tests/suite.rs"),
        r#"
#[test]
fn verifies_own_tree_and_api() {
    assert_eq!(std::env::var("SHIFTUP_LIKE_ENV").as_deref(), Ok("on"));
    assert_eq!(mid::check_claim(), "claimed-tuple");
    assert_eq!(mid::mid_helper_tag(), "from_b2");
    let expected_suffix = std::env::var("EXPECT_WORKTREE_SUFFIX").unwrap();
    let got = up::checkout_dir();
    assert!(got.ends_with(&expected_suffix), "got={got}");
}
"#,
    );
    let out_b2 = run_jato(
        &wt_b2,
        "wt_b2/up",
        "0",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b2.status.success(),
        "wt_b2 failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_b2.stdout),
        String::from_utf8_lossy(&out_b2.stderr)
    );

    // 3. `wt_b19` keeps base `up` (unit `Claim::Claimed`) and base `helper`
    //    (`"base"`), edits ONLY `mid` (making `mid` dirty so `wt_b2`'s newer
    //    relocated `mid` plan is selected!), runs `jato check --workspace` (so
    //    `target/` exists without `libup.rlib` or `libhelper.rlib`), and then
    //    runs `jato test -p app --test suite`.
    //    On 0.22.21 this fails with `E0532` (seeing `wt_b2`'s tuple `Claim::Claimed`)
    //    AND materializes `wt_b9`'s pinned `libup.rlib` and `wt_b2`'s `libhelper.rmeta`!
    write(
        wt_b19.join("mid/src/lib.rs"),
        r#"
pub fn check_claim() -> &'static str {
    match up::make_claim() {
        up::Claim::Claimed => "claimed-unit",
    }
}

pub fn mid_helper_tag() -> &'static str {
    helper::inlined_tag()
}

pub fn mid_marker() -> &'static str {
    "b19-edit"
}
"#,
    );
    write(
        wt_b19.join("app/tests/suite.rs"),
        r#"
// b19 edit so `suite` is also dirty and loads the newest relocated BuildPlan
#[test]
fn verifies_own_tree_and_api() {
    assert_eq!(std::env::var("SHIFTUP_LIKE_ENV").as_deref(), Ok("on"));
    assert_eq!(mid::check_claim(), "claimed-unit");
    assert_eq!(mid::mid_helper_tag(), "base");
    let expected_suffix = std::env::var("EXPECT_WORKTREE_SUFFIX").unwrap();
    let got = up::checkout_dir();
    assert!(
        got.ends_with(&expected_suffix),
        "pinned crate embedded foreign checkout: got={got}, expected suffix={expected_suffix}"
    );
}
"#,
    );
    let chk_b19 = run_jato(&wt_b19, "wt_b19/up", "1", &["check", "--workspace"]);
    assert!(
        chk_b19.status.success(),
        "wt_b19 check failed:\n{}",
        String::from_utf8_lossy(&chk_b19.stderr)
    );
    let count = |name: &str| -> u64 {
        let out = Command::new(jato_exe)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_CACHE_DIR", &cache)
            .args(["stats", "--json"])
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };

    let dt_before_b19 = count("direct_test_direct");
    let out_b19 = run_jato(
        &wt_b19,
        "wt_b19/up",
        "1",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b19.status.success(),
        "wt_b19 direct_test must never see wt_b2's .rmeta or wt_b9's pinned .rlib:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_b19.stdout),
        String::from_utf8_lossy(&out_b19.stderr)
    );
    assert_eq!(
        count("direct_test_direct"),
        dt_before_b19 + 1,
        "wt_b19 should succeed on direct_test (rebuilding pinned `up` + dirty `mid`/`app`/`suite`, materializing clean non-pinned `helper`)"
    );

    // 4. `wt_b20` makes the EXACT same edit to `mid` as `wt_b19` (same
    //    fingerprint!) and runs `jato test -p app --test suite`. It must NEVER
    //    reuse `wt_b19`'s pinned `up` artifact via `<cache>/direct-test/shared/`,
    //    so `up::checkout_dir()` must end with `wt_b20/up`!
    write(
        wt_b20.join("mid/src/lib.rs"),
        r#"
pub fn check_claim() -> &'static str {
    match up::make_claim() {
        up::Claim::Claimed => "claimed-unit",
    }
}

pub fn mid_helper_tag() -> &'static str {
    helper::inlined_tag()
}

pub fn mid_marker() -> &'static str {
    "b19-edit"
}
"#,
    );
    let out_b20 = run_jato(
        &wt_b20,
        "wt_b20/up",
        "1",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b20.status.success(),
        "wt_b20 must never reuse wt_b19's pinned `up` via shared unit cache:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_b20.stdout),
        String::from_utf8_lossy(&out_b20.stderr)
    );
    assert_eq!(
        count("direct_test_direct"),
        dt_before_b19 + 2,
        "wt_b20 should also succeed directly without reusing wt_b19's pinned `up`"
    );

    // 5. Silent API-compatible body-change & `stale_down` `.rmeta` test:
    //    `wt_b19` builds a clean target via Cargo (`helper = "base"`, `mid`
    //    unedited vs `wt_b19`), then `wt_b2` edits ONLY `helper` body to
    //    `"from_b2_api_compat"` while keeping `up` & `mid` identical to
    //    `wt_b19` and runs Cargo (so `wt_b2`'s newer `mid` BuildPlan has
    //    matching sources for `wt_b19` but recorded `wt_b2`'s `libhelper.rmeta`!).
    //    Back in `wt_b19` (where `helper` is still `"base"`), edit ONLY
    //    `app/tests/suite.rs` and run `jato test -p app --test suite`:
    //    `stale_down` must detect the `.rmeta` mismatch on clean `mid` (even
    //    though `mid` only read `libhelper.rmeta`, not `.rlib`), rebuild `mid`,
    //    and pass `mid::mid_helper_tag() == "base"`!
    let out_b19_cargo = run_jato(
        &wt_b19,
        "wt_b19/up",
        "0",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b19_cargo.status.success(),
        "wt_b19 Cargo baseline failed:\n{}",
        String::from_utf8_lossy(&out_b19_cargo.stderr)
    );
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(
        wt_b2.join("up/src/lib.rs"),
        &fs::read_to_string(wt_b19.join("up/src/lib.rs")).unwrap(),
    );
    write(
        wt_b2.join("mid/src/lib.rs"),
        &fs::read_to_string(wt_b19.join("mid/src/lib.rs")).unwrap(),
    );
    write(
        wt_b2.join("helper/src/lib.rs"),
        "#[inline(always)]\npub fn inlined_tag() -> &'static str { \"from_b2_api_compat\" }\n",
    );
    write(
        wt_b2.join("app/tests/suite.rs"),
        r#"
#[test]
fn verifies_own_tree_and_api() {
    assert_eq!(mid::mid_helper_tag(), "from_b2_api_compat");
}
"#,
    );
    let out_b2_compat = run_jato(
        &wt_b2,
        "wt_b2/up",
        "0",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b2_compat.status.success(),
        "wt_b2 api-compat baseline failed:\n{}",
        String::from_utf8_lossy(&out_b2_compat.stderr)
    );

    // Edit ONLY `suite.rs` in `wt_b19` and remove `libmid-*.rlib` so `wt_b19`
    // has to choose between `wt_b2`'s newer `mid` BuildPlan (matching `mid`
    // sources, built against `from_b2_api_compat` `.rmeta`) vs rebuilding `mid`
    // against `wt_b19`'s `"base"` `helper.rmeta`!
    write(
        wt_b19.join("app/tests/suite.rs"),
        r#"
// trigger suite rebuild while keeping mid sources untouched
#[test]
fn verifies_own_tree_and_api() {
    assert_eq!(std::env::var("SHIFTUP_LIKE_ENV").as_deref(), Ok("on"));
    assert_eq!(mid::check_claim(), "claimed-unit");
    assert_eq!(mid::mid_helper_tag(), "base");
    let expected_suffix = std::env::var("EXPECT_WORKTREE_SUFFIX").unwrap();
    let got = up::checkout_dir();
    assert!(got.ends_with(&expected_suffix), "got={got}");
}
"#,
    );
    let mut removed_mid = false;
    let mut stack = vec![wt_b19.join("target")];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with("libmid-") && (n.ends_with(".rlib") || n.ends_with(".rmeta"))
                })
            {
                let _ = fs::remove_file(p);
                removed_mid = true;
            }
        }
    }
    assert!(
        removed_mid,
        "expected to remove wt_b19's live libmid artifacts"
    );

    let out_b19_stale = run_jato(
        &wt_b19,
        "wt_b19/up",
        "1",
        &["test", "-p", "app", "--test", "suite"],
    );
    assert!(
        out_b19_stale.status.success(),
        "stale_down must catch .rmeta mismatch on clean intermediate `mid`:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_b19_stale.stdout),
        String::from_utf8_lossy(&out_b19_stale.stderr)
    );

    // 6. Verify `unverified_ws_dep_fallback` is always exposed in `jato stats --json`.
    let stats_json: Value = serde_json::from_slice(
        &Command::new(jato_exe)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_CACHE_DIR", &cache)
            .args(["stats", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(
        stats_json["counters"]["unverified_ws_dep_fallback"].as_u64(),
        Some(0),
        "unverified_ws_dep_fallback must be seeded at 0 in stats --json"
    );
}

#[test]
fn direct_test_handles_pinned_vendored_excluded_crate_without_rlib_rmeta_mismatch() {
    let tmp = scratch();
    let cache = tmp.path().join("cache");
    let wt_b30 = tmp.path().join("wt_b30");
    let wt_b2 = tmp.path().join("wt_b2");
    let wt_b18 = tmp.path().join("wt_b18");
    let jato_exe = env!("CARGO_BIN_EXE_jato");

    let git_ok = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed:\n{}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // Reproduce `b18`: `vendor/pdf_like` is in `[workspace] exclude` (vendored
    // path crate like `crates/shiftup-pdf/vendor/pdf-inspector`) and embeds
    // `CARGO_MANIFEST_DIR` (pinned!). `pdf_wrap` depends on `pdf_like`, `app`
    // depends on `pdf_wrap`, and integration test `bdd` links `app`.
    write(
        wt_b30.join("Cargo.toml"),
        r#"[workspace]
members = ["pdf_wrap", "app"]
exclude = ["pdf_wrap/vendor/pdf_like"]
resolver = "2"
"#,
    );
    write(
        wt_b30.join("pdf_wrap/vendor/pdf_like/Cargo.toml"),
        r#"[package]
name = "pdf-like"
version = "0.1.0"
edition = "2021"
"#,
    );
    write(
        wt_b30.join("pdf_wrap/vendor/pdf_like/src/lib.rs"),
        r#"
pub fn manifest_dir() -> &'static str {
    env!("CARGO_MANIFEST_DIR")
}

pub fn version_tag() -> &'static str {
    "v1"
}
"#,
    );
    write(
        wt_b30.join("pdf_wrap/Cargo.toml"),
        r#"[package]
name = "pdf-wrap"
version = "0.1.0"
edition = "2021"

[dependencies]
pdf-like = { path = "vendor/pdf_like" }
"#,
    );
    write(
        wt_b30.join("pdf_wrap/src/lib.rs"),
        r#"
pub fn describe() -> (&'static str, &'static str) {
    (pdf_like::manifest_dir(), pdf_like::version_tag())
}
"#,
    );
    write(
        wt_b30.join("app/Cargo.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
pdf-wrap = { path = "../pdf_wrap" }
"#,
    );
    write(
        wt_b30.join("app/src/lib.rs"),
        r#"
pub fn app_info() -> (&'static str, &'static str, &'static str) {
    let (dir, tag) = pdf_wrap::describe();
    (dir, tag, "base")
}
"#,
    );
    write(
        wt_b30.join("app/tests/bdd.rs"),
        r#"
#[test]
fn links_and_uses_own_vendored_crate() {
    let (dir, tag, app_tag) = app::app_info();
    let expected = std::env::var("EXPECT_SUFFIX").unwrap();
    assert!(
        dir.ends_with(&expected),
        "vendored pinned crate came from wrong worktree: got={dir}, expected suffix={expected}"
    );
    assert_eq!(tag, "v1");
    assert!(!app_tag.is_empty());
}
"#,
    );

    git_ok(&wt_b30, &["init", "-q"]);
    git_ok(&wt_b30, &["config", "user.email", "test@example.com"]);
    git_ok(&wt_b30, &["config", "user.name", "Test"]);
    git_ok(&wt_b30, &["add", "."]);
    git_ok(&wt_b30, &["commit", "-q", "-m", "init"]);
    git_ok(
        &wt_b30,
        &["worktree", "add", "-q", "-b", "b2", wt_b2.to_str().unwrap()],
    );
    git_ok(
        &wt_b30,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "b18",
            wt_b18.to_str().unwrap(),
        ],
    );

    let run_jato = |dir: &Path, suffix: &str, direct: &str, args: &[&str]| {
        Command::new(jato_exe)
            .current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .env("JATO_CACHE_DIR", &cache)
            .env("JATO_WHOLE_BUILDS", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_DIRECT_TEST", direct)
            .env("EXPECT_SUFFIX", suffix)
            .args(args)
            .output()
            .unwrap()
    };

    // 1. `wt_b30` builds via Cargo, recording pinned `pdf_like` + `pdf_wrap` + `app` + `bdd`.
    let out_b30 = run_jato(
        &wt_b30,
        "wt_b30/pdf_wrap/vendor/pdf_like",
        "0",
        &["test", "-p", "app", "--test", "bdd"],
    );
    assert!(
        out_b30.status.success(),
        "wt_b30 failed:\n{}",
        String::from_utf8_lossy(&out_b30.stderr)
    );

    // 2. `wt_b2` builds with its own checkout path (different pinned `pdf_like`
    //    SVH -> different `pdf_wrap` `.rmeta`/`.rlib` SVH!) and newer timestamp.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let out_b2 = run_jato(
        &wt_b2,
        "wt_b2/pdf_wrap/vendor/pdf_like",
        "0",
        &["test", "-p", "app", "--test", "bdd"],
    );
    assert!(
        out_b2.status.success(),
        "wt_b2 failed:\n{}",
        String::from_utf8_lossy(&out_b2.stderr)
    );

    // 3. `wt_b18` edits ONLY `app/src/lib.rs` (never touching `pdf_like` or
    //    `pdf_wrap`!) and runs `jato test -p app --test bdd` with direct_test on.
    //    In 0.22.21, `wt_b18` mixed `wt_b30`'s `.rlib` with `wt_b2`'s `.rmeta`
    //    and aborted linking with `crate pdf_wrap/pdf_like required to be
    //    available in rlib format`. In 0.22.22, pinned `pdf_like` and its
    //    dependent `pdf_wrap` are rebuilt cleanly for `wt_b18`, so `direct_test`
    //    succeeds and runs `wt_b18`'s own `pdf_like`!
    write(
        wt_b18.join("app/src/lib.rs"),
        r#"
pub fn app_info() -> (&'static str, &'static str, &'static str) {
    let (dir, tag) = pdf_wrap::describe();
    (dir, tag, "b18-edit")
}
"#,
    );
    let out_b18 = run_jato(
        &wt_b18,
        "wt_b18/pdf_wrap/vendor/pdf_like",
        "1",
        &["test", "-p", "app", "--test", "bdd"],
    );
    assert!(
        out_b18.status.success(),
        "wt_b18 must never hit rlib/rmeta SVH mismatch on pinned vendored excluded crate:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_b18.stdout),
        String::from_utf8_lossy(&out_b18.stderr)
    );
}

#[test]
fn whole_build_restore_rewrites_replayed_executable_and_json_paths_to_active_target_dir() {
    let tmp = scratch();
    let cache = tmp.path().join("cache");
    let cache_rev = tmp.path().join("cache_rev");
    let ws = tmp.path().join("ws");
    let ext_target = tmp.path().join("ext-target");
    let ext_target_rev = tmp.path().join("ext-target-rev");
    let ext_json = tmp.path().join("ext-json");
    let jato_exe = env!("CARGO_BIN_EXE_jato");

    write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    );
    write(
        ws.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(ws.join("app/src/lib.rs"), "pub fn answer() -> u32 { 42 }\n");
    write(
        ws.join("app/tests/bdd.rs"),
        "#[test]\nfn runs_from_restored_target() { assert_eq!(app::answer(), 42); }\n",
    );

    let run = |cache_dir: &Path, cwd: &Path, target_dir: Option<&Path>, args: &[&str]| {
        let mut cmd = Command::new(jato_exe);
        cmd.current_dir(cwd)
            .env("JATO_CACHE_DIR", cache_dir)
            .env("JATO_WHOLE_BUILDS", "1")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env_remove("CARGO_TARGET_DIR")
            .args(args);
        if let Some(td) = target_dir {
            cmd.env("CARGO_TARGET_DIR", td);
        }
        cmd.output().unwrap()
    };

    let build_hits = |cache_dir: &Path| -> u64 {
        let out = Command::new(jato_exe)
            .env("JATO_CACHE_DIR", cache_dir)
            .args(["stats", "--json"])
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"]["build_hit"].as_u64().unwrap_or(0)
    };

    let parse_exec_line = |stderr: &[u8]| -> String {
        let s = String::from_utf8_lossy(stderr);
        for line in s.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Executable ")
                && let Some(body) = rest.strip_suffix(')')
                && let Some((_, path)) = body.rsplit_once(" (")
            {
                return path.to_owned();
            }
        }
        panic!("missing Executable line in stderr:\n{s}");
    };

    // 1. Record `jato test -p app --test bdd --no-run` in default `ws/target`.
    let r1 = run(
        &cache,
        &ws,
        None,
        &["test", "-p", "app", "--test", "bdd", "--no-run"],
    );
    assert!(
        r1.status.success(),
        "initial default-target build failed:\n{}",
        String::from_utf8_lossy(&r1.stderr)
    );
    let p1 = parse_exec_line(&r1.stderr);
    assert!(
        p1.starts_with("target/"),
        "expected relative target/ path on default build, got {p1}"
    );

    // 2. Restore into an empty external `CARGO_TARGET_DIR` (lane 30's exact case).
    let hits_before = build_hits(&cache);
    let r2 = run(
        &cache,
        &ws,
        Some(&ext_target),
        &["test", "-p", "app", "--test", "bdd", "--no-run"],
    );
    assert!(
        r2.status.success(),
        "ext-target restore failed:\n{}",
        String::from_utf8_lossy(&r2.stderr)
    );
    assert_eq!(
        build_hits(&cache),
        hits_before + 1,
        "expected whole-build hit into ext-target"
    );
    let p2 = parse_exec_line(&r2.stderr);
    let ext_prefix = format!("{}/", ext_target.display());
    assert!(
        p2.starts_with(&ext_prefix),
        "replayed Executable path must point inside active CARGO_TARGET_DIR ({ext_prefix}), got: {p2}"
    );
    let exe_run = Command::new(&p2).output().unwrap();
    assert!(
        exe_run.status.success(),
        "restored binary at {p2} failed to run:\n{}",
        String::from_utf8_lossy(&exe_run.stderr)
    );

    // 3. Restore into an empty in-tree custom `CARGO_TARGET_DIR=alt-target`.
    let alt_target = ws.join("alt-target");
    let r3 = run(
        &cache,
        &ws,
        Some(&alt_target),
        &["test", "-p", "app", "--test", "bdd", "--no-run"],
    );
    assert!(r3.status.success());
    assert_eq!(build_hits(&cache), hits_before + 2);
    let p3 = parse_exec_line(&r3.stderr);
    assert!(
        p3.starts_with("alt-target/"),
        "expected in-tree relative alt-target/ path, got: {p3}"
    );
    assert!(
        ws.join(&p3).is_file(),
        "expected restored binary at {}",
        ws.join(&p3).display()
    );

    // 4. Reverse direction: record under external `CARGO_TARGET_DIR` in a clean
    //    cache, then restore into default `ws/target` from `cwd = ws`.
    let r4_rec = run(
        &cache_rev,
        &ws,
        Some(&ext_target_rev),
        &["test", "-p", "app", "--test", "bdd", "--no-run"],
    );
    assert!(r4_rec.status.success());
    let _ = fs::remove_dir_all(ws.join("target"));
    let r4_res = run(
        &cache_rev,
        &ws,
        None,
        &["test", "-p", "app", "--test", "bdd", "--no-run"],
    );
    assert!(r4_res.status.success());
    assert_eq!(build_hits(&cache_rev), 1);
    let p4 = parse_exec_line(&r4_res.stderr);
    assert!(
        p4.starts_with("target/"),
        "reverse restore into default target should print target/..., got: {p4}"
    );
    assert!(ws.join(&p4).is_file());

    // 5. `--message-format=json`: record in default `ws/target`, restore into
    //    empty `ext_json`, and verify JSON `executable`, `filenames`, `fresh`,
    //    and stderr `Executable` ALL point inside `ext_json`.
    let _ = fs::remove_dir_all(ws.join("target"));
    let r5_rec = run(
        &cache,
        &ws,
        None,
        &[
            "test",
            "-p",
            "app",
            "--test",
            "bdd",
            "--no-run",
            "--message-format=json",
        ],
    );
    assert!(
        r5_rec.status.success(),
        "json record failed:\n{}",
        String::from_utf8_lossy(&r5_rec.stderr)
    );
    let hits_before_json = build_hits(&cache);
    let r5_res = run(
        &cache,
        &ws,
        Some(&ext_json),
        &[
            "test",
            "-p",
            "app",
            "--test",
            "bdd",
            "--no-run",
            "--message-format=json",
        ],
    );
    assert!(
        r5_res.status.success(),
        "json restore failed:\n{}",
        String::from_utf8_lossy(&r5_res.stderr)
    );
    assert_eq!(
        build_hits(&cache),
        hits_before_json + 1,
        "expected whole-build hit on --message-format=json into ext_json"
    );
    let json_prefix = format!("{}/", ext_json.display());
    let mut bdd_exe = None;
    for line in String::from_utf8_lossy(&r5_res.stdout).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(trimmed).unwrap();
        if v["reason"] == "compiler-artifact" {
            assert_eq!(
                v["fresh"],
                Value::Bool(true),
                "expected fresh=true: {trimmed}"
            );
            if let Some(files) = v["filenames"].as_array() {
                for f in files {
                    let s = f.as_str().unwrap();
                    assert!(
                        s.starts_with(&json_prefix),
                        "JSON filenames entry outside active CARGO_TARGET_DIR ({json_prefix}): {s}"
                    );
                }
            }
            if let Some(exe) = v["executable"].as_str() {
                assert!(
                    exe.starts_with(&json_prefix),
                    "JSON executable outside active CARGO_TARGET_DIR ({json_prefix}): {exe}"
                );
                assert!(Path::new(exe).is_file(), "JSON executable missing: {exe}");
                bdd_exe = Some(exe.to_owned());
            }
        }
    }
    let bdd_exe =
        bdd_exe.expect("expected compiler-artifact with executable in replayed JSON stdout");
    let json_run = Command::new(&bdd_exe).output().unwrap();
    assert!(
        json_run.status.success(),
        "restored JSON executable at {bdd_exe} failed to run:\n{}",
        String::from_utf8_lossy(&json_run.stderr)
    );
}

/// The compiler expands a macro over a directory and a file. The build
/// script reads a different file and only exports its value to rustc.
fn migration_project() -> Project {
    let p = Project::whole();
    add_macros(&p.root);
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['leaf','macros']\nresolver='2'\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(
        p.root.join("leaf/Cargo.toml"),
        "[package]\nname='leaf'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nmacros={path='../macros'}\n",
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"pub const NAMES: &str = macros::names!();
pub const HIDDEN: &str = macros::hidden!();
pub const RULE: &str = env!("EXPORTED_RULE");"#,
    );
    write(
        p.root.join("leaf/build.rs"),
        r#"fn main() {
        println!("cargo:rerun-if-changed=assets");
        for item in std::fs::read_dir("assets").unwrap() { std::fs::read(item.unwrap().path()).unwrap(); }
        println!("cargo:rerun-if-changed=rule");
        println!("cargo:rustc-env=EXPORTED_RULE={}", std::fs::read_to_string("rule").unwrap());
    }"#,
    );
    write(p.root.join("leaf/assets/base"), "");
    write(p.root.join("leaf/hidden.txt"), "first");
    write(p.root.join("leaf/rule"), "base");
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{}:{}:{}", leaf::NAMES, leaf::HIDDEN, leaf::RULE); }"#,
    );
    write(
        p.root.join("tests/migrations.rs"),
        r#"#[test] fn matches_checkout() {
        let mut names: Vec<_> = std::fs::read_dir("leaf/assets").unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(leaf::NAMES, names.join(","));
        assert_eq!(leaf::HIDDEN, std::fs::read_to_string("leaf/hidden.txt").unwrap());
        assert_eq!(leaf::RULE, std::fs::read_to_string("leaf/rule").unwrap());
    }"#,
    );
    write(p.root.join(".gitignore"), "/target\n");
    p.run(&["cargo", "generate-lockfile"]);
    git(&p.root, &["init", "-q"]);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "base"]);
    p
}

#[test]
fn concurrent_worktrees_retain_proc_macro_directory_listings_across_builds() {
    if !observes() || !has_git() {
        return;
    }
    for mode in ["0", "1"] {
        let p = migration_project();
        let test = ["test", "-p", "app", "--test", "migrations"];
        assert_eq!(
            success(p.command().env("JATO_ACCELERATE", mode).args(["run", "-q"])).stdout,
            b"base:first:base\n"
        );
        success(p.command().env("JATO_ACCELERATE", mode).args(test));
        let worktrees = ["one", "two"].map(|name| {
            let path = p.temp.path().join(name);
            git(
                &p.root,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    path.to_str().unwrap(),
                    "HEAD",
                ],
            );
            write(path.join("leaf/assets").join(name), "");
            path
        });
        std::thread::scope(|scope| {
            for path in &worktrees {
                let p = &p;
                scope.spawn(move || {
                    success(p.command_in(path).env("JATO_ACCELERATE", mode).args(test));
                    let expected = format!(
                        "base,{}:first:base\n",
                        path.file_name().unwrap().to_str().unwrap()
                    );
                    assert_eq!(
                        success(
                            p.command_in(path)
                                .env("JATO_ACCELERATE", mode)
                                .args(["run", "-q"])
                        )
                        .stdout,
                        expected.as_bytes()
                    );
                });
            }
        });
    }
}

#[test]
fn a_rebuilt_script_and_macro_can_record_a_new_directory_listing() {
    if !observes() || !has_git() {
        return;
    }
    let p = migration_project();
    let check = ["check", "--workspace", "--all-targets"];
    p.run(&check);
    let next = p.temp.path().join("changed-listing");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            next.to_str().unwrap(),
            "HEAD",
        ],
    );
    let assets = next.join("leaf/assets");
    write(assets.join("added"), "");
    for (remove, expected) in [
        (false, "added,base:first:base\n"),
        (true, "added:first:base\n"),
    ] {
        if remove {
            fs::remove_file(assets.join("base")).unwrap();
        }
        let stored = p.count("build_stored");
        success(p.command_in(&next).args(check));
        assert_eq!(p.count("build_stored"), stored + 1, "{}", p.stats());
        let hits = p.count("build_hit");
        success(p.command_in(&next).args(check));
        assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
        let program = success(p.command_in(&next).args(["run", "-q", "-p", "app"]));
        assert_eq!(program.stdout, expected.as_bytes());
    }
}

#[test]
fn a_retained_script_still_owns_a_listing_another_script_stops_reading() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(p.root.join("shared/one"), "");
    write(p.root.join("choice"), "read");
    write(
        p.root.join("leaf/build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=../shared");
            println!("cargo:rustc-env=ENTRIES={}", std::fs::read_dir("../shared").unwrap().count());
        }"#,
    );
    write(
        p.root.join("leaf/src/lib.rs"),
        r#"pub const N: &str = env!("ENTRIES");"#,
    );
    write(
        p.root.join("build.rs"),
        r#"fn main() {
            println!("cargo:rerun-if-changed=choice");
            let value = if std::fs::read_to_string("choice").unwrap() == "read" {
                println!("cargo:rerun-if-changed=shared");
                std::fs::read_dir("shared").unwrap().count()
            } else { 0 };
            println!("cargo:rustc-env=OWN={value}");
        }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() { println!("{} {}", leaf::N, env!("OWN")); }"#,
    );
    let run = || p.run(&["run", "-q"]).stdout;
    assert_eq!(run(), b"1 1\n");
    write(p.root.join("choice"), "skip");
    assert_eq!(run(), b"1 0\n");
    let hits = p.count("build_hit");
    assert_eq!(run(), b"1 0\n");
    assert_eq!(p.count("build_hit"), hits + 1);
    write(p.root.join("shared/two"), "");
    assert_eq!(run(), b"2 0\n");
}

#[test]
fn direct_plans_check_script_env_inputs_and_files_read_by_macros() {
    if !observes() || !has_git() {
        return;
    }
    let p = migration_project();
    let test = ["test", "-p", "app", "--test", "migrations"];
    p.run(&test);
    for (file, value) in [
        ("leaf/rule", "changed"),
        ("leaf/hidden.txt", "second"),
        ("leaf/assets/new", ""),
    ] {
        write(p.root.join(file), value);
        p.run(&test);
    }
    p.run(&["check", "--workspace"]);
    write(p.root.join("leaf/rule"), "x");
    write(
        p.root.join("src/main.rs"),
        "const _: [(); 1] = [(); leaf::RULE.len()]; fn main() {}",
    );
    let result = p.run(&["diag", "src/main.rs", "--json"]);
    let result: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result["compiler_check"], "passed", "{result}");
}

#[test]
fn an_older_incremental_session_matches_a_divergent_checkout() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let nightly = std::env::var_os("JATO_TEST_NIGHTLY");
    let slow = p.temp.path().join("slow/rustc");
    if nightly.is_some() {
        write(
            &slow,
            "#!/bin/sh\nsleep 0.2\nexec \"$JATO_TEST_REAL_NIGHTLY\" \"$@\"\n",
        );
        fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    let build = |name: &str, branch: i32, edit: i32, enabled: bool| {
        let root = p.temp.path().join(name);
        populate(&root);
        write(
            root.join("leaf/src/lib.rs"),
            "mod a; mod b; mod c; pub fn value() -> String { format!(\"{}:{}:{}\", a::n(), b::n(), c::n()) }",
        );
        for (file, n) in [("a", branch), ("b", branch), ("c", edit)] {
            write(
                root.join(format!("leaf/src/{file}.rs")),
                &format!("pub fn n() -> i32 {{ {n} }}"),
            );
        }
        let mut cmd = p.command_in(&root);
        cmd.env("JATO_ACCELERATE", if enabled { "1" } else { "0" })
            .env("JATO_STATE_MIN_MS", "0")
            .env("JATO_KEEP_FOR", "600")
            .env("JATO_LOG", "debug");
        if let Some(rustc) = nightly.as_deref() {
            cmd.env("CARGO", Path::new(rustc).with_file_name("cargo"))
                .env("RUSTC", &slow)
                .env("JATO_TEST_REAL_NIGHTLY", rustc)
                .env_remove("RUSTUP_TOOLCHAIN")
                .env("RUSTFLAGS", "-Zincremental-info -Zincremental-verify-ich");
        }
        let out = success(cmd.arg("build"));
        let actual = success(&mut Command::new(root.join("target/debug/app")));
        assert_eq!(
            String::from_utf8(actual.stdout).unwrap().trim(),
            format!("{branch}:{branch}:{edit}")
        );
        String::from_utf8(out.stderr).unwrap()
    };
    build("a", 11, 1, true);
    build("b", 22, 2, true);
    let earlier = p.count("state_older_given");
    let log = build("a-edited", 11, 3, true);
    assert!(
        p.count("state_older_given") > earlier,
        "{}\n{log}",
        p.stats()
    );
    assert!(
        log.lines()
            .any(|line| line.contains("[leaf]") && line.contains("older incremental session")),
        "{log}"
    );
    assert!(!log.contains("ignoring cache"), "{log}");
    if nightly.is_some() {
        let (kept, compiled) = object_files(
            &p.temp.path().join("a-edited/target/debug/incremental"),
            "leaf-",
        );
        assert!(
            kept > 0 && compiled > 0,
            "older session kept {kept} objects and compiled {compiled}"
        );
    }
    // Drop a private CAS object for the preferred branch and its live origin.
    // The next eligible intact session must be tried in a clean staging dir.
    let inc = p.temp.path().join("b/target/debug/incremental");
    let leaf = fs::read_dir(inc)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("leaf-"))
        .unwrap();
    let session = fs::read_dir(leaf.path())
        .unwrap()
        .flatten()
        .find(|e| e.file_type().unwrap().is_dir())
        .unwrap()
        .path();
    let digest = blake3::hash(&fs::read(session.join("query-cache.bin")).unwrap()).to_hex();
    let object = p
        .temp
        .path()
        .join("cache/objects")
        .join(&digest[..2])
        .join(format!("{}.zst", &digest[2..]));
    fs::remove_file(object).unwrap();
    fs::remove_dir_all(session).unwrap();
    let fallback = build("b-edited", 22, 5, true);
    assert!(
        fallback.lines().any(
            |line| line.contains("[leaf]") && line.contains("given the compiler's saved state")
        ),
        "{fallback}"
    );
    let variants = p.count("state_variant_saved");
    build("off", 11, 4, false);
    assert_eq!(p.count("state_variant_saved"), variants);
    assert!(p.count("state_saved") > variants);
}

#[test]
fn cross_command_seed_covers_the_larger_requested_library() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let workspace = |dir: &str, value: u32| {
        let root = p.temp.path().join(dir);
        write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['big','little']\nresolver='2'\n",
        );
        for krate in ["big", "little"] {
            write(
                root.join(krate).join("Cargo.toml"),
                &format!("[package]\nname='{krate}'\nversion='1.0.0'\nedition='2021'\n"),
            );
        }
        write(
            root.join("big/src/lib.rs"),
            &format!("pub static TABLE: [u8; 65536] = [{value}; 65536];"),
        );
        write(root.join("little/src/lib.rs"), "pub const ONE: u8 = 1;");
        root
    };
    let build = |root: &Path, args: &[&str]| {
        success(p.command_in(root).env("JATO_ACCELERATE", "1").args(args))
    };
    let both = ["build", "-p", "big", "-p", "little"];
    let first = workspace("before", 7);
    build(&first, &both);
    let big = workspace("one", 8);
    let last = workspace("both", 8);
    for root in [&big, &last] {
        fs::copy(first.join("Cargo.lock"), root.join("Cargo.lock")).unwrap();
    }
    build(&big, &["build", "-p", "big"]);
    let seeds = p.count("build_seeded");
    let made = build(&last, &[&both[..], &["--message-format=json"][..]].concat());
    assert_eq!(p.count("build_seeded"), seeds + 1, "{}", p.stats());

    // Each library where Cargo says it is, its `.rlib` and its `.rmeta`:
    // Cargo's nightly 1.102 leaves a library in its unit's own directory,
    // no longer copied to `target/debug` as earlier Cargo does, and with its
    // own rustc keeps the library's metadata in the `.rmeta` alone.
    let made = String::from_utf8(made.stdout).unwrap();
    let externs = |name: &str| {
        let files: Vec<String> = made
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == name)
            .flat_map(|v| v["filenames"].as_array().cloned().unwrap_or_default())
            .filter_map(|file| file.as_str().map(str::to_owned))
            .filter(|file| file.ends_with(".rlib") || file.ends_with(".rmeta"))
            .collect();
        assert!(
            files.iter().any(|file| file.ends_with(".rlib")),
            "no library of {name} in Cargo's messages:\n{made}"
        );
        let name = name.to_owned();
        files
            .into_iter()
            .flat_map(move |file| ["--extern".to_owned(), format!("{name}={file}")])
    };
    write(
        last.join("verify.rs"),
        "fn main(){assert_eq!(big::TABLE[0]+little::ONE,9);}",
    );
    let rustc = Path::new(env!("CARGO")).with_file_name("rustc");
    let args = ["verify.rs", "--edition=2021"]
        .map(str::to_owned)
        .into_iter()
        .chain(externs("big"))
        .chain(externs("little"))
        .chain(["-o", "verify"].map(str::to_owned));
    success(Command::new(rustc).current_dir(&last).args(args));
    success(&mut Command::new(last.join("verify")));
}

#[test]
fn protoc_descriptor_hit_observes_imports() {
    if !observes()
        || !Command::new("protoc")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let p = Project::new();
    write(
        p.root.join("schema/message.proto"),
        "syntax = \"proto3\"; import \"dep.proto\"; message Module { Dep x = 1; }",
    );
    let dep = p.root.join("schema/dep.proto");
    let schema = |name: &str| format!("syntax = \"proto3\"; message Dep {{ string {name} = 1; }}");
    write(&dep, &schema("first_marker"));
    write(
        p.root.join("build.rs"),
        r#"fn main() {
        println!("cargo:rerun-if-changed=trigger");
        println!("cargo:rerun-if-changed=schema");
        let file = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("model.pb");
        let _ = std::fs::remove_file(&file);
        let out = std::process::Command::new("protoc").args(["-I", "schema", "--include_imports",
            "--descriptor_set_out"]).arg(file).arg("schema/message.proto").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }"#,
    );
    write(
        p.root.join("src/main.rs"),
        r#"fn main() {
        let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/model.pb"));
        println!("{}", if bytes.windows(13).any(|b| b == b"second_marker") { "second" } else { "first" });
    }"#,
    );
    let build = |trigger: &str| {
        write(p.root.join("trigger"), trigger);
        success(
            p.command()
                .env("JATO_ACCELERATE", "1")
                .env("JATO_CACHE_SCRIPTS", "0")
                .arg("build"),
        );
        success(&mut Command::new(p.root.join("target/debug/app"))).stdout
    };
    assert_eq!(build("1"), b"first\n");
    let hits = p.count("tool_hit");
    assert_eq!(build("2"), b"first\n");
    assert_eq!(p.count("tool_hit"), hits + 1, "{}", p.stats());
    write(&dep, &schema("second_marker"));
    assert_eq!(build("3"), b"second\n");
    assert_eq!(p.count("tool_hit"), hits + 1);
}

#[test]
fn a_versioned_native_compiler_selected_by_the_build_script_is_cached() {
    if !observes() {
        return;
    }
    let p = Project::new();
    compile_c(&p.root);
    let script = p.root.join("build.rs");
    write(
        &script,
        &fs::read_to_string(&script).unwrap().replace(
            "Command::new(\"cc\")",
            "Command::new(std::env::var_os(\"CC\").unwrap())",
        ),
    );
    let tools = p.temp.path().join("native-tools");
    fs::create_dir(&tools).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let cc = std::env::split_paths(&path)
        .map(|dir| dir.join("cc"))
        .find(|p| {
            p.is_file()
                && !p.canonicalize().is_ok_and(|real| {
                    real.file_name()
                        .is_some_and(|n| n == "ccache" || n == "sccache")
                })
        })
        .unwrap();
    let name = "fixture-linux-gnu-gcc-14";
    std::os::unix::fs::symlink(cc, tools.join(name)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(tools).chain(std::env::split_paths(&path))).unwrap();
    let build = |target: &str| {
        success(
            p.command()
                .env("JATO_ACCELERATE", "1")
                .env("CC", name)
                .env("PATH", &path)
                .env("JATO_CACHE_SCRIPTS", "0")
                .env("CARGO_TARGET_DIR", p.temp.path().join(target))
                .arg("build"),
        );
    };
    build("first-target");
    let hits = p.count("tool_hit");
    build("second-target");
    assert!(p.count("tool_hit") > hits, "{}", p.stats());
    assert_eq!(
        success(&mut Command::new(
            p.temp.path().join("second-target/debug/app")
        ))
        .stdout,
        b"42\n"
    );
}

#[test]
fn a_newer_closer_saved_state_can_supply_a_warm_compiler() {
    if !observes() {
        return;
    }
    let p = Project::new();
    let sibling = p.temp.path().join("donor");
    populate(&sibling);
    let trace = p.temp.path().join("session-trace");
    let nightly = std::env::var_os("JATO_TEST_NIGHTLY");
    let slow = p.temp.path().join("slow/rustc");
    if nightly.is_some() {
        write(
            &slow,
            "#!/bin/sh\nsleep 0.25\nexec \"$JATO_TEST_REAL_NIGHTLY\" \"$@\"\n",
        );
        fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    let sources = |root: &Path, branch: i32, edit: i32| {
        write(
            root.join("leaf/src/lib.rs"),
            "mod a; mod b; mod c; pub fn value() -> String {format!(\"{} {} {}\", a::n(),b::n(),c::n())}",
        );
        for (file, n) in [("a", branch), ("b", branch + 1), ("c", edit)] {
            write(
                root.join(format!("leaf/src/{file}.rs")),
                &format!("#[inline(never)] pub fn n() -> i32 {{ {n} }}"),
            );
        }
    };
    let build = |root: &Path| {
        let mut cmd = p.command_in(root);
        cmd.env("JATO_ACCELERATE", "1")
            .env("JATO_KEEP_FOR", "600")
            .env("JATO_LOG", &trace);
        if let Some(rustc) = nightly.as_deref() {
            cmd.env("CARGO", Path::new(rustc).with_file_name("cargo"))
                .env("RUSTC", &slow)
                .env("JATO_TEST_REAL_NIGHTLY", rustc)
                .env_remove("RUSTUP_TOOLCHAIN")
                .env("RUSTFLAGS", "-Zincremental-verify-ich -Zincremental-info");
        }
        let result = success(cmd.arg("build"));
        assert!(
            !String::from_utf8_lossy(&result.stderr).contains("ignoring cache"),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        success(&mut Command::new(root.join("target/debug/app"))).stdout
    };
    // Inspect only the newest finished session for this exact crate. Objects
    // merely present in the donor session do not establish that rustc reused them.
    let objects = |root: &Path| -> (PathBuf, Vec<(blake3::Hash, std::time::SystemTime)>) {
        let inc = root.join("target/debug/incremental");
        let crate_dir = fs::read_dir(inc)
            .unwrap()
            .flatten()
            .find(|e| e.file_name().to_string_lossy().starts_with("leaf-"))
            .unwrap()
            .path();
        let session = fs::read_dir(crate_dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_type().unwrap().is_dir()
                    && e.file_name().to_string_lossy().starts_with("s-")
                    && !e.file_name().to_string_lossy().ends_with("-working")
            })
            .map(|e| e.path())
            .max()
            .unwrap();
        let files = fs::read_dir(&session)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension() == Some(OsStr::new("o")))
            .map(|e| {
                (
                    blake3::hash(&fs::read(e.path()).unwrap()),
                    e.metadata().unwrap().modified().unwrap(),
                )
            })
            .collect();
        (session, files)
    };
    sources(&p.root, 10, 0);
    assert_eq!(build(&p.root), b"10 11 0\n");
    let (original, local) = objects(&p.root);
    fs::copy(p.root.join("Cargo.lock"), sibling.join("Cargo.lock")).unwrap();
    sources(&sibling, 20, 0);
    assert_eq!(build(&sibling), b"20 21 0\n");
    let (foreign, donor) = objects(&sibling);
    let given = p.count("state_warm_given");
    sources(&p.root, 20, 1);
    assert_eq!(build(&p.root), b"20 21 1\n");
    assert!(
        p.count("state_warm_given") > given,
        "{}",
        fs::read_to_string(&trace).unwrap()
    );
    if nightly.is_some() {
        use std::time::{Duration, UNIX_EPOCH};
        let log = fs::read_to_string(&trace).unwrap();
        let event = log
            .lines()
            .find(|line| line.contains("[leaf] offered a newer, closer session"))
            .unwrap();
        let (sec, ms) = event
            .split_whitespace()
            .next()
            .unwrap()
            .split_once('.')
            .unwrap();
        // The log is written after all donor files are staged and before the
        // paused compiler begins. Allow for its millisecond time resolution.
        let handed = UNIX_EPOCH
            + Duration::from_secs(sec.parse().unwrap())
            + Duration::from_millis(ms.parse::<u64>().unwrap() + 1);
        let (finished, merged) = objects(&p.root);
        assert_ne!(finished, original);
        assert_ne!(finished.file_name(), foreign.file_name());
        assert!(
            merged.iter().any(|(digest, when)| *when <= handed
                && donor.iter().any(|(d, _)| d == digest)
                && !local.iter().any(|(d, _)| d == digest)),
            "rustc did not retain a donor-only object\n{log}"
        );
        assert!(
            merged.iter().any(|(_, when)| *when > handed),
            "the edited module was not generated"
        );
    }
    let warm = p.count("state_warm_given");
    sources(&p.root, 20, 2);
    assert_eq!(build(&p.root), b"20 21 2\n");
    assert_eq!(
        p.count("state_warm_given"),
        warm,
        "closely related native state takes priority on ties"
    );
    sources(&p.root, 10, 3);
    assert_eq!(build(&p.root), b"10 11 3\n");
    assert_eq!(
        p.count("state_warm_given"),
        warm,
        "an earlier donor must never displace the newest native session"
    );
}

#[test]
fn warm_session_uses_current_macro_listings_and_build_script_values() {
    if !observes() || !has_git() {
        return;
    }
    let p = migration_project();
    let lib = p.root.join("leaf/src/lib.rs");
    let mut original = fs::read_to_string(&lib).unwrap();
    original.push_str(
        "\nmod part_one; mod part_two; pub const PAIR:(u8,u8)=(part_one::N,part_two::N);\n",
    );
    write(lib, &original);
    let sources = |root: &Path, value| {
        for name in ["part_one", "part_two"] {
            write(
                root.join(format!("leaf/src/{name}.rs")),
                &format!("pub const N:u8={value};"),
            );
        }
    };
    sources(&p.root, 10);
    git(&p.root, &["add", "."]);
    git(&p.root, &["commit", "-qm", "two editable modules"]);
    let donor = p.temp.path().join("donor");
    git(
        &p.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            donor.to_str().unwrap(),
            "HEAD",
        ],
    );
    let trace = p.temp.path().join("macro-trace");
    let build = |root: &Path| {
        success(
            p.command_in(root)
                .env("JATO_ACCELERATE", "1")
                .env("JATO_WHOLE_BUILDS", "0")
                .env("JATO_LOG", &trace)
                .arg("build"),
        );
        success(&mut Command::new(root.join("target/debug/app"))).stdout
    };
    assert_eq!(build(&p.root), b"base:first:base\n");
    let change = |root: &Path, marker: &str| {
        sources(root, 20);
        write(root.join("leaf/assets").join(marker), "");
        write(root.join("leaf/hidden.txt"), marker);
        write(root.join("leaf/rule"), marker);
    };
    change(&donor, "donor");
    assert_eq!(build(&donor), b"base,donor:donor:donor\n");
    change(&p.root, "local");
    assert_eq!(build(&p.root), b"base,local:local:local\n");
    let evidence = fs::read_to_string(trace).unwrap();
    assert!(
        evidence.contains("[leaf] offered a newer, closer session"),
        "{evidence}"
    );
}

#[test]
fn replaying_an_unrelated_test_preserves_the_rebuilt_executable() {
    verify_unrelated_replay(false);
}

#[test]
fn an_unrelated_test_cannot_replay_an_old_build_script_directive() {
    verify_unrelated_replay(true);
}

fn verify_unrelated_replay(script: bool) {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[workspace]\nmembers=['leaf','probe']\n[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={path='leaf'}\n",
    );
    write(
        p.root.join("src/lib.rs"),
        "pub fn answer()->String { leaf::value() }",
    );
    write(
        p.root.join("src/main.rs"),
        "fn main(){ println!(\"{}\", app::answer()); }",
    );
    write(
        p.root.join("probe/Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n",
    );
    write(p.root.join("probe/tests/one.rs"), "#[test] fn one() {}\n");
    if script {
        write(
            p.root.join("leaf/build.rs"),
            r#"fn main(){
            println!("cargo:rerun-if-changed=src/text file");
            println!("cargo:rustc-env=PROBE={}:none", std::fs::read_to_string("src/text file").unwrap());
        }"#,
        );
        write(
            p.root.join("leaf/src/value.rs"),
            r#"pub fn value() -> String { env!("PROBE").to_owned() }"#,
        );
    }
    let build = ["build", "-q", "-p", "app", "--bin", "app"];
    let test = ["test", "-q", "-p", "probe", "--test", "one", "--no-run"];
    let exe = p.root.join("target/debug/app");
    let value = || success(&mut Command::new(&exe)).stdout;
    success(p.command().args(build));
    success(p.command().args(test));
    assert_eq!(value(), b"one:none\n");
    write(p.root.join("leaf/src/text file"), "two");
    success(p.command().args(test));
    success(p.command().args(build));
    assert_eq!(value(), b"two:none\n");
    success(p.command().args(test));
    assert_eq!(value(), b"two:none\n");
    let before = p.count("build_hit");
    success(p.command().args(test));
    assert_eq!(p.count("build_hit"), before + 1, "{}", p.stats());
    assert_eq!(value(), b"two:none\n");
    fs::remove_dir_all(p.root.join("target")).unwrap();
    success(p.command().args(test));
    if exe.exists() {
        assert_eq!(
            value(),
            b"two:none\n",
            "the unrelated test replayed an old executable"
        );
    }
    success(p.command().args(build));
    assert_eq!(value(), b"two:none\n");
}

/// Cargo can keep relative dep-info from another checkout when all
/// files of the returning checkout are older than the shared artifact.
#[test]
fn shared_target_rechecks_the_other_worktrees_dependencies() {
    if !observes() {
        return;
    }
    for (changed_api, escaped, whole) in [
        (false, false, true),
        (true, false, true),
        (false, true, true),
        (true, false, false),
    ] {
        let p = if whole {
            Project::whole()
        } else {
            Project::new()
        };
        let target = p
            .temp
            .path()
            .join(if escaped { "shared target" } else { "shared" });
        let peer = p
            .temp
            .path()
            .join(if escaped { "old checkout" } else { "old" });
        let src = p.root.join("src/main.rs");
        let leaf = p.root.join("leaf/src/lib.rs");
        let main = |name: &str| {
            format!(
                r#"fn main() {{ println!("{{}} {{}}", env!("CARGO_MANIFEST_DIR"), leaf::{name}()); }}"#
            )
        };
        write(&src, &main("value"));
        write(&leaf, "pub fn value() -> i32 { 1 }");
        git(&p.root, &["init", "-q"]);
        git(&p.root, &["add", "."]);
        git(&p.root, &["commit", "-qm", "older"]);
        let name = if changed_api { "new_api" } else { "value" };
        write(&leaf, &format!("pub fn {name}() -> i32 {{ 2 }}"));
        write(&src, &main(name));
        git(&p.root, &["add", "."]);
        git(&p.root, &["commit", "-qm", "newer"]);
        let build = |work: &Path, args: &[&str], expected: i32| {
            success(
                p.command_in(work)
                    .env("CARGO_TARGET_DIR", &target)
                    .args(args),
            );
            let out = success(&mut Command::new(target.join("debug/app")));
            assert_eq!(
                String::from_utf8(out.stdout).unwrap(),
                format!("{} {expected}\n", work.display())
            );
        };
        build(&p.root, &["build", "-p", "leaf", "-p", "app"], 2);
        git(
            &p.root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                peer.to_str().unwrap(),
                "HEAD^",
            ],
        );
        if changed_api && whole {
            // The dependency can have been replaced even though its
            // consumer failed and no new whole build was recorded.
            write(
                peer.join("src/main.rs"),
                r#"fn main() { leaf::value(); compile_error!("expected failure"); }"#,
            );
            let failed = p
                .command_in(&peer)
                .env("CARGO_TARGET_DIR", &target)
                .args(["build", "-q"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&failed.stderr);
            assert!(
                !failed.status.success() && stderr.contains("expected failure"),
                "{stderr}"
            );
            assert!(!stderr.contains("E0425"), "{stderr}");
        } else {
            build(&peer, &["build", "-q"], 1);
        }
        // Force a new consumer without touching the library. A stale
        // library either compiles in the wrong constant or causes E0425.
        make_old(&leaf);
        write(&src, &format!("{}\n// edited\n", main(name)));
        build(&p.root, &["build", "-p", "app"], 2);
        let report = success(p.command().args(["why", "--target-dir"]).arg(&target));
        let why = String::from_utf8(report.stdout).unwrap();
        assert!(why.contains("checking Cargo freshness"), "{why}");
        assert_eq!(why.matches("Cargo ran cargo_ms=").count(), 1, "{why}");
        let hits = p.count("build_hit");
        build(&p.root, &["build", "-p", "app"], 2);
        // Whole builds cannot mark a root needing Makefile escaping.
        if !whole {
            assert_eq!(p.count("build_stored"), 0, "{}", p.stats());
        } else if !escaped {
            assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
        }
    }
}

#[test]
fn a_new_external_run_keeps_compiler_errors_without_whole_builds() {
    if !observes() {
        return;
    }
    let p = Project::new();
    write(p.root.join("src/main.rs"), "fn main() { missing_fn(); }");
    let output = p
        .command()
        .env("CARGO_TARGET_DIR", p.temp.path().join("external"))
        .arg("run")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("E0425"),
        "{stderr}"
    );
}

#[test]
fn a_whole_hit_only_replaces_the_target_history_when_it_changes() {
    use std::os::unix::fs::MetadataExt;
    if !observes() {
        return;
    }
    let p = Project::whole();
    let build = || success(p.command().args(["build", "-q"]));
    build();
    let history = fs::read_dir(p.root.join("target"))
        .unwrap()
        .flatten()
        .find(|item| {
            item.file_name()
                .as_encoded_bytes()
                .starts_with(b".jato-builds-")
        })
        .unwrap()
        .path();
    let before = fs::File::open(&history).unwrap();
    let first = fs::read_to_string(&history).unwrap();
    let hits = p.count("build_hit");
    build();
    assert_eq!(p.count("build_hit"), hits + 1);
    // Keep the old inode live so it cannot be recycled by a rename.
    assert_eq!(
        fs::metadata(&history).unwrap().ino(),
        before.metadata().unwrap().ino()
    );
    let input = p.root.join("leaf/src/text file");
    let saved = fs::read(&input).unwrap();
    fs::write(&input, "new text").unwrap();
    build();
    let updated = fs::read_to_string(&history).unwrap();
    assert!(updated.starts_with(&first));
    assert_ne!(updated, first);
    fs::write(&input, saved).unwrap();
    let hits = p.count("build_hit");
    build();
    assert_eq!(p.count("build_hit"), hits + 1);
    assert_eq!(
        fs::read_to_string(&history).unwrap(),
        format!("{}{first}", &updated[first.len()..])
    );
}

#[test]
fn a_target_from_before_compiler_dependency_tracking_revalidates_fresh_units() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    success(p.command().env("JATO_DISABLE", "1").arg("build"));
    mark_legacy_target(&p);
    let file = p.root.join("leaf/src/text file");
    write(&file, "current");
    make_old(&file);
    success(p.command().args(["build", "-q"]));
    assert_eq!(
        success(&mut Command::new(p.root.join("target/debug/app"))).stdout,
        b"current:none\n"
    );
    let hits = p.count("build_hit");
    success(p.command().args(["build", "-q"]));
    assert_eq!(p.count("build_hit"), hits + 1, "{}", p.stats());
}

#[test]
fn a_narrower_build_keeps_both_previously_published_helpers() {
    verify_unselected_helpers(false);
}

#[test]
fn an_ignored_test_can_launch_helpers_built_by_an_earlier_selection() {
    verify_unselected_helpers(true);
}

#[test]
fn an_exact_replay_preserves_another_selections_feature_variant() {
    if !observes() {
        return;
    }
    let p = workspace_with_published_helpers();
    let wide = ["build", "-p", "daemon", "-p", "app"];
    let narrow = ["build", "-p", "other", "-p", "app"];
    p.run(&wide);
    p.run(&narrow);
    p.run(&["build", "-p", "daemon", "--features", "alternate"]);
    p.run(&narrow);
    check_published_helpers(&p, "alternate");
    p.run(&wide);
    check_published_helpers(&p, "one:none");
}

#[test]
fn retrying_a_narrower_build_preserves_already_published_helpers() {
    if !observes() {
        return;
    }
    let p = workspace_with_published_helpers();
    write(
        p.root.join("build.rs"),
        r#"fn main(){
        let out=std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        for i in 0..48 {
            let sub=out.join(format!("dir{}",i%4));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join(format!("{i}")),i.to_string()).unwrap();
        }
        println!("cargo:rerun-if-changed=build.rs");
    }"#,
    );
    let wide = ["build", "-p", "daemon", "-p", "app"];
    let narrow = ["build", "-p", "other", "-p", "app"];
    p.run(&wide);
    p.run(&narrow);
    p.run(&wide);
    write(
        p.root.join("other/src/main.rs"),
        "fn main() { println!(\"edited {}\", leaf::value()); }",
    );
    let before = p.count("build_doubted");
    success(p.command().env("JATO_TEST_DOUBT", "retry").args(narrow));
    assert_eq!(p.count("build_doubted"), before + 1);
    let why =
        String::from_utf8(success(p.command().args(["why", "--target-dir", "target"])).stdout)
            .unwrap();
    let count = |key: &str| {
        why.split_whitespace()
            .find_map(|f| f.strip_prefix(key)?.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("missing {key} in {why}"))
    };
    assert!(count("undo_files=") >= 48, "{why}");
    assert!((1..=4).contains(&count("undo_workers=")), "{why}");
    check_published_helpers(&p, "one:none");
    assert_eq!(
        success(&mut Command::new(p.root.join("target/debug/other"))).stdout,
        b"edited one:none\n"
    );
}

fn workspace_with_published_helpers() -> Project {
    let p = Project::whole();
    let cargo_toml = p.root.join("Cargo.toml");
    let mut workspace = fs::read_to_string(&cargo_toml).unwrap();
    workspace.push_str("\n[workspace]\nmembers=['leaf','daemon','other']\n");
    write(&cargo_toml, &workspace);
    for (package, features) in [("daemon", "[features]\nalternate=[]\n"), ("other", "")] {
        write(
            p.root.join(package).join("Cargo.toml"),
            &format!(
                "[package]\nname='{package}'\nversion='0.1.0'\nedition='2021'\n[dependencies]\nleaf={{path='../leaf'}}\n{features}"
            ),
        );
    }
    for bin in ["daemon", "helper"] {
        write(
            p.root.join(format!("daemon/src/bin/{bin}.rs")),
            &format!(
                r#"fn main() {{
    let value = if cfg!(feature = "alternate") {{ "alternate".to_owned() }} else {{ leaf::value() }};
    println!("{bin} {{value}}");
}}"#
            ),
        );
    }
    write(
        p.root.join("other/src/main.rs"),
        "fn main(){println!(\"{}\",leaf::value());}",
    );
    write(
        p.root.join("tests/published.rs"),
        r#"
#[test]
#[ignore]
fn uses_published_helpers() {
    let exe = std::env::current_exe().unwrap();
    let profile = exe.ancestors().find(|p| p.file_name().is_some_and(|n| n == "debug")).unwrap();
    let expected = std::env::var("HELPER_VALUE").unwrap();
    for name in ["daemon", "helper"] {
        let out = std::process::Command::new(profile.join(name)).output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), format!("{name} {expected}"));
    }
}
"#,
    );
    p
}

fn check_published_helpers(p: &Project, expected: &str) {
    for bin in ["daemon", "helper"] {
        let exe = p.root.join("target/debug").join(bin);
        assert_eq!(
            success(&mut Command::new(exe)).stdout,
            format!("{bin} {expected}\n").as_bytes()
        );
    }
}

fn verify_unselected_helpers(test_first: bool) {
    if !observes() {
        return;
    }
    let p = workspace_with_published_helpers();
    let wide = ["build", "-p", "daemon", "-p", "app"];
    let narrow = ["build", "-p", "other", "-p", "app"];
    let test = |expected| {
        success(
            p.command()
                .env("HELPER_VALUE", expected)
                .env("JATO_CACHE_TESTS", "0")
                .args(["test", "-p", "app", "--", "--ignored"]),
        );
    };
    let profile = p.root.join("target/debug");
    p.run(&wide);
    p.run(&narrow);
    test("one:none");
    p.run(&wide);
    let fixture = p.root.join("leaf/src/text file");
    write(&fixture, "two");
    make_old(&fixture);
    if test_first {
        test("one:none");
    }
    p.run(&narrow);
    check_published_helpers(&p, "one:none");
    assert_eq!(
        success(&mut Command::new(profile.join("app"))).stdout,
        b"two:none\n"
    );
    test("one:none");

    // Bytes left for a live test are not a result to publish elsewhere.
    let fresh = p.temp.path().join("empty-target");
    success(p.command().env("CARGO_TARGET_DIR", &fresh).args(narrow));
    for bin in ["daemon", "helper"] {
        assert!(!fresh.join("debug").join(bin).exists());
    }
    p.run(&wide);
    check_published_helpers(&p, "two:none");
    test("two:none");
    p.run(&narrow);
    check_published_helpers(&p, "two:none");
}

#[cfg(target_os = "linux")]
#[test]
fn direct_test_pipelines_transitive_libraries_and_renders_json_diagnostics() {
    if !observes() {
        return;
    }
    let dir = scratch();
    let cache = dir.path().join("cache");
    let cargo_home = dir.path().join("cargo");
    let repo = dir.path().join("repo");
    let log_path = dir.path().join("jato.log");
    let jato = env!("CARGO_BIN_EXE_jato");

    write(
        repo.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core\", \"crates/mid\", \"crates/top\", \"crates/app\"]\n",
    );
    write(
        repo.join("crates/core/Cargo.toml"),
        "[package]\nname = \"core_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    let make_core = |tag: &str| -> String {
        let mut s = format!("pub fn tag() -> &'static str {{ \"{tag}\" }}\n");
        for i in 0..80 {
            s.push_str(&format!(
                "#[inline(never)] pub fn work_{i}(x: u64) -> u64 {{ x.wrapping_mul({}).wrapping_add({i}) }}\n",
                i * 31 + 7
            ));
        }
        s.push_str("pub fn checksum(x: u64) -> u64 { let mut v = x; ");
        for i in 0..80 {
            s.push_str(&format!("v = work_{i}(v); "));
        }
        s.push_str("v }\n");
        s
    };
    write(repo.join("crates/core/src/lib.rs"), &make_core("v1"));
    write(
        repo.join("crates/mid/Cargo.toml"),
        "[package]\nname = \"mid_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_pkg = { path = \"../core\" }\n",
    );
    write(
        repo.join("crates/mid/src/lib.rs"),
        "pub fn mid_label() -> String { format!(\"{}:{}\", core_pkg::tag(), core_pkg::checksum(3) & 0xff) }\n",
    );
    write(
        repo.join("crates/top/Cargo.toml"),
        "[package]\nname = \"top_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmid_pkg = { path = \"../mid\" }\n",
    );
    write(
        repo.join("crates/top/src/lib.rs"),
        "pub fn top_label() -> String { format!(\"top:{}\", mid_pkg::mid_label()) }\n",
    );
    write(
        repo.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ntop_pkg = { path = \"../top\" }\n",
    );
    write(
        repo.join("crates/app/tests/pipe.rs"),
        concat!(
            "#[test]\n",
            "fn transitive_chain() {\n",
            "    let label = top_pkg::top_label();\n",
            "    println!(\"LABEL={label}\");\n",
            "    assert!(label.starts_with(\"top:v\"), \"unexpected label: {label}\");\n",
            "}\n",
        ),
    );

    let cmd = || {
        let mut c = Command::new(jato);
        c.current_dir(&repo)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_TARGET_DIR", repo.join("target"))
            .env("JATO_CACHE_DIR", &cache)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO", env!("CARGO"))
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_BUSY", "0")
            .env("JATO_LOAD_AWARE", "0")
            .env("JATO_STATE_MIN_MS", "0")
            .env("JATO_LOG", &log_path)
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_DIRECT_TEST")
            .env_remove("JATO_WHOLE_BUILDS")
            .env_remove("JATO_SESSION")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .env_remove("RUST_TEST_THREADS");
        c
    };
    let count = |name: &str| -> u64 {
        let out = success(cmd().args(["stats", "--json"]));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["counters"][name].as_u64().unwrap_or(0)
    };

    // 1. Cold Cargo run records the 4-crate BuildPlan chain (`core -> mid -> top -> app/pipe`).
    let r1 = success(cmd().args([
        "test",
        "-p",
        "app_pkg",
        "--test",
        "pipe",
        "--",
        "--nocapture",
    ]));
    assert!(String::from_utf8_lossy(&r1.stdout).contains("LABEL=top:v1:"));

    // 2. Edit `core_pkg` -> dirty chain (`core`, `mid`, `top`, `app/pipe`) runs directly
    //    via the pipelined DAG scheduler and links the final test binary cleanly.
    let _ = fs::remove_file(&log_path);
    write(repo.join("crates/core/src/lib.rs"), &make_core("v2"));
    let d0 = count("direct_test_direct");
    let r2 = success(cmd().args([
        "test",
        "-p",
        "app_pkg",
        "--test",
        "pipe",
        "--",
        "--nocapture",
    ]));
    assert!(String::from_utf8_lossy(&r2.stdout).contains("LABEL=top:v2:"));
    assert_eq!(count("direct_test_direct"), d0 + 1);

    // 3. Introduce a compile error in `core_pkg` (which runs with `--error-format=json
    //    --json=artifacts` because `mid_pkg` is a pipelined dependent): verify human-readable
    //    diagnostics are rendered (never raw JSON) and the stale test binary is NOT executed.
    write(
        repo.join("crates/core/src/lib.rs"),
        "pub fn tag() -> &'static str { 12345 }\npub fn checksum(x: u64) -> u64 { x }\n",
    );
    let err_out = cmd()
        .args(["test", "-p", "app_pkg", "--test", "pipe"])
        .output()
        .unwrap();
    assert!(
        !err_out.status.success(),
        "compile error in pipelined upstream crate must fail"
    );
    let err_stderr = String::from_utf8_lossy(&err_out.stderr);
    let err_stdout = String::from_utf8_lossy(&err_out.stdout);
    assert!(
        err_stderr.contains("E0308"),
        "expected rendered E0308 diagnostic on stderr, got:\n{err_stderr}"
    );
    assert!(
        !err_stderr.contains("\"$message_type\""),
        "raw rustc JSON must not leak to user stderr:\n{err_stderr}"
    );
    assert!(
        !err_stdout.contains("transitive_chain ... ok"),
        "stale test binary must not execute on upstream compile error"
    );

    // 4. Switch `core_pkg` back to `v2`: the units produced during the pipelined run in step 2
    //    were persisted to the direct-test unit cache, so step 4 hits the unit cache cleanly.
    write(repo.join("crates/core/src/lib.rs"), &make_core("v2"));
    let uh0 = count("direct_test_unit_hit");
    let r4 = success(cmd().args([
        "test",
        "-p",
        "app_pkg",
        "--test",
        "pipe",
        "--",
        "--nocapture",
    ]));
    assert!(String::from_utf8_lossy(&r4.stdout).contains("LABEL=top:v2:"));
    assert!(
        count("direct_test_unit_hit") >= uh0 + 4,
        "returning to pipelined state v2 should reuse all 4 cached direct-test units"
    );
}

#[test]
fn direct_test_rechecks_external_and_redirected_includes_added_by_edits() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    write(
        p.root.join("Cargo.toml"),
        "[package]\nname='probe'\nversion='0.1.0'\nedition='2021'\n",
    );
    let source = p.root.join("src/lib.rs");
    write(&source, "#[test] fn probe() {}");
    let run = || {
        let mut cmd = p.command();
        cmd.env("JATO_CACHE_TESTS", "0")
            .env("CARGO_INCREMENTAL", "1")
            .args(["test", "-p", "probe", "--lib"]);
        output_retry_etxtbsy(&mut cmd)
    };
    assert!(run().status.success());
    let link = p.root.join("src/alias");
    let external = p.temp.path().join("outside");
    write(p.root.join("src/yes"), "A");
    write(p.root.join("src/no"), "B");
    std::os::unix::fs::symlink("yes", &link).unwrap();
    write(&external, "A");
    let mut results = Vec::new();
    for path in ["alias", "../../outside"] {
        write(
            &source,
            &format!(r#"#[test] fn probe() {{ assert_eq!(include_str!("{path}"),"A"); }}"#),
        );
        let good = run();
        assert!(good.status.success(), "{good:?}");
        if path == "alias" {
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink("no", &link).unwrap();
        } else {
            write(&external, "B");
        }
        let stale = run();
        results.push(stale.status.code());
        if !stale.status.success() {
            assert!(
                String::from_utf8_lossy(&stale.stdout).contains("probe ... FAILED"),
                "{stale:?}"
            );
        }
    }
    assert_eq!(results, [Some(101), Some(101)]);
    assert_eq!(p.count("test_hit"), 0);
    assert_eq!(p.count("direct_test_direct"), 4, "{}", p.stats());
}

#[test]
fn diag_rechecks_a_redirected_include_added_by_an_edit() {
    if !observes() {
        return;
    }
    let p = Project::whole();
    let main = p.root.join("src/main.rs");
    write(&main, "fn main() {}");
    success(p.command().args(["check", "-q"]));
    let link = p.root.join("src/path");
    write(p.root.join("src/one"), "a");
    write(p.root.join("src/two"), "bb");
    std::os::unix::fs::symlink("one", &link).unwrap();
    write(
        &main,
        r#"const _:()=assert!(include_bytes!("path").len()==1); fn main() {}"#,
    );
    let args = ["diag", "--no-fallback", "src/main.rs"];
    success(p.command().args(args));
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("two", &link).unwrap();
    let changed = output_retry_etxtbsy(p.command().args(args));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&changed.stdout),
        String::from_utf8_lossy(&changed.stderr)
    );
    assert_eq!(changed.status.code(), Some(1), "{text}");
    assert!(text.contains("E0080"), "{text}");
}
