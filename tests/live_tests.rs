//! A test pass is reusable only when the caller opted in and its inputs match.
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

#[derive(Clone, Copy, Debug)]
enum Launch {
    Direct,
    Serial,
    Parallel,
}

struct Project {
    dir: tempfile::TempDir,
    launch: Launch,
}

impl Project {
    fn new(launch: Launch, source: &str) -> Self {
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
        Self { dir, launch }
    }

    fn command(&self) -> Command {
        let base = self.dir.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jato"));
        let direct = if matches!(self.launch, Launch::Direct) {
            "1"
        } else {
            "0"
        };
        cmd.current_dir(base.join("project"))
            .env("PWD", base.join("project"))
            .env("CARGO", env!("CARGO"))
            .env("CARGO_HOME", base.join("cargo"))
            .env("CARGO_TARGET_DIR", base.join("target"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("JATO_CACHE_DIR", base.join("cache"))
            .env("JATO_DIRECT_EXEC", direct)
            .env("JATO_DIRECT_TEST", direct)
            .env("JATO_WHOLE_BUILDS", direct)
            .env(
                "JATO_PARALLEL_TESTS",
                if matches!(self.launch, Launch::Parallel) {
                    "2"
                } else {
                    "1"
                },
            )
            .env("JATO_BUSY", "0")
            .env("JATO_LOAD_AWARE", "0")
            .env("JATO_EDIT_WINDOW", "0")
            .env("JATO_STAMPS_MB", "4")
            .env_remove("JATO_MANAGED")
            .env_remove("JATO_LOG")
            .env_remove("JATO_CACHE_TESTS")
            .env_remove("JATO_TEST_EVENT_LIMIT")
            .env_remove("JATO_DISABLE")
            .env_remove("JATO_SESSION")
            .env_remove("JATO_TEST_SESSION")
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

    fn assert_cache(&self, stored: u64, hits: u64) {
        let out = self.command().args(["stats", "--json"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let stats: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let count = |name: &str| stats["counters"][name].as_u64().unwrap_or(0);
        assert_eq!(count("test_stored"), stored, "{:?} {stats}", self.launch);
        assert_eq!(count("test_hit"), hits, "{:?} {stats}", self.launch);
        assert_eq!(
            count("direct_exec") > 0,
            matches!(self.launch, Launch::Direct),
            "{:?} {stats}",
            self.launch
        );
    }
}

#[test]
fn only_the_caller_can_opt_in_even_with_a_warm_pass() {
    for launch in [Launch::Direct, Launch::Serial, Launch::Parallel] {
        let p = Project::new(
            launch,
            r#"#[test] fn needs_lock() {
            assert_eq!(std::env::var("JATO_CACHE_TESTS").as_deref(), Ok("1"));
            let file = std::fs::File::open("gate").unwrap();
            file.try_lock().expect("gate is held");
        }"#,
        );
        let root = p.dir.path().join("project");
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            "[env]\nJATO_CACHE_TESTS={value='1',force=true}\n",
        )
        .unwrap();
        let gate = fs::File::create(root.join("gate")).unwrap();

        let first = p.run(&[]);
        assert!(first.status.success(), "{launch:?} {first:?}");
        p.assert_cache(0, 0);
        for _ in 0..2 {
            let opted = p.run(&[("JATO_CACHE_TESTS", "1")]);
            assert!(opted.status.success(), "{launch:?} {opted:?}");
        }
        p.assert_cache(1, 1);

        // Lock state can change without any change to the observed bytes.
        // Every test receives "1" from Cargo, even when its caller opted out.
        gate.lock().unwrap();
        for value in [None, Some("0"), Some("true"), Some(""), Some("1 ")] {
            let settings = value.map(|v| ("JATO_CACHE_TESTS", v));
            let out = p.run(settings.as_slice());
            assert_eq!(out.status.code(), Some(101), "{launch:?} {value:?} {out:?}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("gate is held"),
                "{launch:?} {value:?} {out:?}"
            );
        }
        p.assert_cache(1, 1);
    }
}

#[test]
fn a_session_value_alone_can_turn_a_cached_pass_into_a_failure() {
    for launch in [Launch::Direct, Launch::Serial, Launch::Parallel] {
        let p = Project::new(
            launch,
            r#"#[test] fn session() {
            assert!(std::env::var_os("JATO_NOTES_TO").is_none());
            assert!(std::env::var_os("JATO_TEST_SESSION").is_none());
            assert_eq!(std::env::var("LD_PRELOAD").as_deref(), Ok(""));
            assert_eq!(std::env::var("REX_VERDICT").as_deref(), Ok("green"));
        }"#,
        );
        let run = |verdict, preload| {
            p.run(&[
                ("JATO_CACHE_TESTS", "1"),
                ("REX_VERDICT", verdict),
                ("LD_PRELOAD", preload),
            ])
        };
        for _ in 0..2 {
            let out = run("green", "");
            assert!(out.status.success(), "{launch:?} {out:?}");
        }
        p.assert_cache(1, 1);
        for (verdict, preload, changed) in [("red", "", "red"), ("green", "::", "::")] {
            let red = run(verdict, preload);
            assert_eq!(red.status.code(), Some(101), "{launch:?} {red:?}");
            assert!(
                String::from_utf8_lossy(&red.stdout).contains(changed),
                "{launch:?} {red:?}"
            );
        }
        p.assert_cache(1, 1);
        let green = run("green", "");
        assert!(green.status.success(), "{launch:?} {green:?}");
        p.assert_cache(1, 2);
    }
}

#[test]
fn opting_in_does_not_drop_a_change_of_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new(
        Launch::Parallel,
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
        let out = p.run(&[("JATO_CACHE_TESTS", "1")]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }
    p.assert_cache(0, 0);
}

#[test]
fn parallel_tests_print_both_streams_in_order_even_when_too_large_to_cache() {
    let p = Project::new(Launch::Parallel, "");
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
    for (cache, stored, hits) in [(false, 0, 0), (true, 1, 0), (true, 1, 1)] {
        let mut cmd = p.command();
        if cache {
            cmd.env("JATO_CACHE_TESTS", "1");
        }
        let out = cmd
            .args(["test", "-q", "--test", "big", "--test", "tail"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", out.status);
        for (stream, byte, len) in [
            (out.stdout, b'x', (4 << 20) + 12345),
            (out.stderr, b'y', (4 << 20) + 54321),
        ] {
            assert_eq!(stream.len(), len + 5);
            assert!(stream[..len].iter().all(|&b| b == byte));
            assert_eq!(&stream[len..], b"last\n");
        }
        p.assert_cache(stored, hits);
    }
}
