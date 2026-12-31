//! The interface seen by a person or a builder invoking Jato.
use std::fs;
use std::path::Path;
use std::process::Command;

fn project() -> tempfile::TempDir {
    let base = std::env::var_os("JATO_TEST_DIR").map_or_else(std::env::temp_dir, Into::into);
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::tempdir_in(base).unwrap();
    fs::create_dir_all(temp.path().join("work/src")).unwrap();
    temp
}

fn jato(base: &Path) -> Command {
    jato_with(base, Path::new(env!("CARGO_BIN_EXE_jato")))
}

fn jato_with(base: &Path, executable: &Path) -> Command {
    let mut command = Command::new(executable);
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("CARGO_")
            || k.starts_with("RUSTC")
            || k.starts_with("JATO_") && !matches!(&*k, "JATO_STORAGE" | "JATO_NOTES")
        {
            command.env_remove(key);
        }
    }
    command
        .current_dir(base.join("work"))
        .env("CARGO", env!("CARGO"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_HOME", base.join("home"))
        .env("TMPDIR", base)
        .env("JATO_LOG", "debug")
        .env("JATO_BUSY", "0")
        .env("JATO_CACHE_DIR", base.join("cache"))
        .env("JATO_STAMPS_MB", "4");
    command
}

#[cfg(target_os = "linux")]
#[test]
fn cache_paths_with_preload_separators_do_not_reach_the_loader() {
    let temp = project();
    let base = temp.path();
    let work = base.join("work");
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='preload_paths'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        work.join("build.rs"),
        "fn main() { println!(\"cargo:rustc-env=FROM_SCRIPT=works\"); }\n",
    )
    .unwrap();
    fs::write(
        work.join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"FROM_SCRIPT\")); }\n",
    )
    .unwrap();
    for (cache, target) in [
        ("cache space", "target-space"),
        ("cache:colon", "target-colon"),
    ] {
        for _ in 0..2 {
            let out = jato(base)
                .env_remove("JATO_LOG")
                .env("JATO_CACHE_DIR", base.join(cache))
                .env("CARGO_TARGET_DIR", base.join(target))
                .args(["cargo", "build", "-q"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(out.stdout.is_empty(), "{out:?}");
            assert!(out.stderr.is_empty(), "{out:?}");
            let program = Command::new(base.join(target).join("debug/preload_paths"))
                .output()
                .unwrap();
            assert!(program.status.success(), "{program:?}");
            assert_eq!(program.stdout, b"works\n");
        }
    }
}

#[cfg(target_os = "linux")]
fn cargo_proxy(base: &Path, script: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::write(
        base.join("work/Cargo.toml"),
        "[package]\nname='cold'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    let proxy = base.join("cargo");
    fs::write(&proxy, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(&proxy, fs::Permissions::from_mode(0o755)).unwrap();
    proxy
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_visible_command_can_ask_rustup_to_install() {
    let temp = project();
    let base = temp.path();
    let config = base.join("work/.cargo");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "include=['layout.toml']\n").unwrap();
    fs::write(config.join("layout.toml"), "[build]\ntarget-dir='out'\n").unwrap();
    let proxy = cargo_proxy(
        base,
        r#"
echo "$1 ${RUSTUP_AUTO_INSTALL-unset}" >> "$CALLS"
case "$1" in
  -V) echo 'cargo 1.100.0' ;;
  metadata) exit 1 ;;
  build) echo 'installer error' >&2; exit 19 ;;
esac"#,
    );
    for setting in ["unset", "1", "0"] {
        let log = base.join(setting);
        let mut cmd = jato(base);
        cmd.env_remove("RUSTUP_AUTO_INSTALL");
        if setting != "unset" {
            cmd.env("RUSTUP_AUTO_INSTALL", setting);
        }
        let out = cmd
            .env("CARGO", &proxy)
            .env("CALLS", &log)
            .args(["cargo", "build"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(19), "{out:?}");
        assert_eq!(out.stderr, b"installer error\n");
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            format!("-V 0\nmetadata 0\nbuild {setting}\n")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn debug_selects_cargos_profile_without_injecting_a_dev_profile() {
    let temp = project();
    let base = temp.path();
    let proxy = cargo_proxy(
        base,
        r#"
case "$1" in
  -V) echo 'cargo 1.100.0' ;;
  metadata) exit 1 ;;
  build) printf '%s\n' "$@"; exit 19 ;;
esac"#,
    );
    let output = jato(base)
        .env("CARGO", proxy)
        .args(["dev", "build", "--debug"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(19), "{output:?}");
    let args = String::from_utf8(output.stdout).unwrap();
    let args: Vec<_> = args.lines().collect();
    assert_eq!(args.first(), Some(&"build"));
    assert_eq!(args.last(), Some(&"--debug"));
    assert!(
        args[1..args.len() - 1]
            .iter()
            .all(|arg| arg.starts_with("--config=build.build-dir=")),
        "{args:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn rustup_installations_are_neither_recorded_nor_restored() {
    let temp = project();
    let base = temp.path();
    let home = base.join("rustup-home");
    let file = home.join("toolchains/pinned/component");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let proxy = cargo_proxy(
        base,
        r#"
part="$RUSTUP_HOME/toolchains/pinned/component"
if ! test -f "$part"; then
  echo installed > "$part"
fi
cat "$part""#,
    );
    let run = |exe: &Path| {
        let out = jato_with(base, exe)
            .env("CARGO", &proxy)
            .env("RUSTUP_HOME", &home)
            .args(["cargo", "build"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"installed\n");
        String::from_utf8(out.stderr).unwrap()
    };
    if let Some(old) = std::env::var_os("JATO_TEST_RUSTUP_EARLIER") {
        let first = run(Path::new(&old));
        assert!(first.contains("[cargo] stored:"), "{first}");
        fs::remove_file(&file).unwrap();
    }
    let current = Path::new(env!("CARGO_BIN_EXE_jato"));
    for _ in 0..2 {
        let install = run(current);
        assert!(
            install.contains("changed a rustup installation") && !install.contains("[cargo] hit:"),
            "{install}"
        );
        fs::remove_file(&file).unwrap();
    }
    fs::write(&file, b"installed\n").unwrap();
    let build = run(current);
    assert!(build.contains("[cargo] stored:"), "{build}");
    let repeat = run(current);
    assert!(repeat.contains("[cargo] hit:"), "{repeat}");
}

#[test]
fn agent_kit_is_self_contained_and_preserves_personal_files() {
    let temp = project();
    let result = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/install_skill.py"))
        .args(["--jato", env!("CARGO_BIN_EXE_jato")])
        .env("TMPDIR", temp.path())
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn old_and_misspelled_commands_explain_migration_without_side_effects() {
    let temp = project();
    let base = temp.path();
    for args in [
        "build",
        "test",
        "run",
        "check",
        "diag --json",
        "diag --crate-name example",
        "clippy-driver rustc -vV",
        "__dev_test /usr/bin/true",
        "__dev_test_env /usr/bin/true",
        "/usr/bin/true",
        "./program",
        "hover foo",
        "watch",
        "stats",
        "attic --help",
        "gc 0",
        "rust-analyzer",
        "managed build",
        "dev clean",
        "dev diag",
        "cargo clean",
        "cargo metadata",
        "dev chek",
        "cargo",
    ] {
        let output = jato(base).args(args.split_whitespace()).output().unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args} {err}");
        for word in [
            "API has changed",
            "skill",
            "documentation",
            "tooling",
            "workflows",
            "scripts",
            "jato dev",
            "jato cargo",
        ] {
            assert!(err.contains(word), "{args} {err}");
        }
        assert!(!base.join("cache").exists());
        assert!(!base.join("home").exists());
    }
    let bad = jato(base)
        .env("RUSTC_WRAPPER", env!("CARGO_BIN_EXE_jato"))
        .args(["build", "--release"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("API has changed"));
    let target = env!("JATO_BUILD_TARGET")
        .replace(['-', '.'], "_")
        .to_ascii_uppercase();
    let bad = jato(base)
        .env("JATO_MANAGED", "1")
        .env(format!("CARGO_TARGET_{target}_RUNNER"), "jato __dev_test")
        .args(["__dev_test", "/usr/bin/true"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2), "{bad:?}");
    assert!(!base.join("cache").exists());
    for args in ["", "--help", "dev --help", "cargo -h"] {
        let output = jato(base).args(args.split_whitespace()).output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        for mode in ["jato dev", "jato cargo"] {
            assert!(help.contains(mode));
        }
        assert!(help.contains("JATO_CACHE_TESTS=0"));
        assert!(help.contains("JATO_OBSERVE=compilers"));
        assert!(help.contains("ignore inherited shell variables"));
        assert!(help.contains("JATO_KEY_ENV=NAME,OTHER"));
        assert!(help.contains("JATO_MAX_SIZE"));
        assert!(help.contains("25%") && help.contains("10 GiB minimum"));
        assert!(help.contains("JATO_KEY_ENV=PATH,LANG,LC_ALL"));
        assert!(help.contains("JATO_KEY_ENV=PATH if the PATH text itself matters"));
        assert!(help.contains("dev test --no-run, --export-executables DIR"));
        assert!(help.contains("--test-env NAME=VALUE"));
        for old in [
            "jato managed",
            "jato diag",
            "rust-analyzer",
            "jato watch",
            "jato stats",
        ] {
            assert!(!help.contains(old));
        }
    }
}

#[test]
fn harness_export_requires_an_actual_compile_only_test() {
    let temp = project();
    let base = temp.path();
    for args in [
        "dev test --export-executables saved",
        "dev test --export-executables saved -- --no-run",
        "dev test --no-run --export-executables saved --message-format=json",
        "dev test --no-run --export-executables",
        "dev test --no-run --export-executables=one --export-executables two",
        "dev bench --no-run --export-executables saved",
        "cargo test --no-run --export-executables saved",
    ] {
        let out = jato(base).args(args.split_whitespace()).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("--export-executables"));
        assert!(!base.join("work/saved").exists());
        assert!(!base.join("cache").exists());
        assert!(!base.join("home").exists());
    }
}

#[test]
fn test_env_rejects_invalid_or_conflicting_options_before_building() {
    let temp = project();
    let base = temp.path();
    for args in [
        "dev test --test-env",
        "dev test --test-env --",
        "dev test --test-env NAME",
        "dev test --test-env =private-value",
        "dev test --test-env=1BAD=private-value",
        "dev test --no-run --test-env X=private-value",
        "dev test --target x86_64-unknown-linux-gnu --test-env X=private-value",
        "dev test --config build.jobs=1 --test-env X=private-value",
        "dev build --test-env X=private-value",
        "cargo test --test-env X=private-value",
    ] {
        let out = jato(base).args(args.split_whitespace()).output().unwrap();
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        let message = String::from_utf8_lossy(&out.stderr);
        assert!(
            message.contains("--test-env") && !message.contains("private-value"),
            "{message}"
        );
    }
    assert!(!base.join("cache").exists());
    assert!(!base.join("home").exists());
}

#[test]
fn run_keeps_positional_arguments_out_of_the_cargo_options() {
    let temp = project();
    let base = temp.path();
    let work = base.join("work");
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='args'\nversion='1.0.0'\nedition='2021'\n[profile.dev]\nopt-level=1\n",
    )
    .unwrap();
    fs::write(
        work.join("build.rs"),
        r#"fn main() {
        println!("cargo:rustc-env=LEVEL={}", std::env::var("OPT_LEVEL").unwrap());
    }"#,
    )
    .unwrap();
    fs::write(
        work.join("src/main.rs"),
        r#"fn main() {
        println!("{} {:?}", env!("LEVEL"), std::env::args().skip(1).collect::<Vec<_>>());
    }"#,
    )
    .unwrap();
    for (mode, level) in [("dev", "0"), ("cargo", "1")] {
        let output = jato(base)
            .args([
                mode,
                "run",
                "-p",
                "args",
                "hello",
                "--cargo-profile",
                "--help",
                "--release",
                "--debug",
                "--test-env",
                "APP=one",
                "--export-executables",
                "kept",
                "--target-dir",
                "other",
                "--",
                "last",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            format!(
                r#"{level} ["hello", "--cargo-profile", "--help", "--release", "--debug", "--test-env", "APP=one", "--export-executables", "kept", "--target-dir", "other", "--", "last"]"#
            )
        );
        assert!(!work.join("other").exists());
    }
}

#[test]
fn run_keeps_short_options_with_their_values_and_a_lone_dash_with_the_program() {
    let temp = project();
    let base = temp.path();
    let work = base.join("work");
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='short_args'\nversion='1.0.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        work.join("src/main.rs"),
        r#"fn main() {
            println!("{:?}", std::env::args().skip(1).collect::<Vec<_>>());
            println!("{}", std::env::current_exe().unwrap().display());
        }"#,
    )
    .unwrap();
    let run = |mode: &str, options: &[&str]| {
        let output = jato(base)
            .current_dir(base)
            .args([mode, "run"])
            .args(options)
            .args([
                "-qp",
                "short_args",
                "-",
                "--cargo-profile",
                "--release",
                "--help",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{mode} {options:?}: {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let (args, path) = text.trim().split_once('\n').unwrap();
        assert_eq!(args, r#"["-", "--cargo-profile", "--release", "--help"]"#);
        let profile = if mode == "dev" { "jato-dev" } else { "debug" };
        assert!(
            Path::new(path).ends_with(format!("{profile}/short_args")),
            "{path}"
        );
        path.to_owned()
    };
    // Cargo 1.89 only has the long spelling.
    let help = Command::new(env!("CARGO"))
        .args(["run", "--help"])
        .output()
        .unwrap();
    let short = String::from_utf8_lossy(&help.stdout).contains("-m, --manifest-path");
    for mode in ["dev", "cargo"] {
        let expected = run(mode, &["--manifest-path", "work/Cargo.toml"]);
        if short {
            assert_eq!(run(mode, &["-m", "work/Cargo.toml"]), expected);
            assert_eq!(run(mode, &["-mwork/Cargo.toml"]), expected);
        }
    }
}

#[test]
fn a_cached_test_executable_still_runs_every_selected_test() {
    let temp = project();
    let base = temp.path();
    let root = base.join("work");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='example_tests'\nversion='1.0.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
#[test] fn always_passes() {}
#[test] fn reads_a_fixture_at_runtime() {
    assert_eq!(std::fs::read_to_string("fixture").unwrap(), "green");
}
"#,
    )
    .unwrap();
    let test = |args: &[&str], expected| {
        let result = jato(base)
            .args(["dev", "test", "--lib", "--offline"])
            .args(args)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(expected), "{log}");
        (String::from_utf8(result.stdout).unwrap(), log.into_owned())
    };
    let fixture = root.join("fixture");
    fs::write(&fixture, "green").unwrap();
    test(&["--no-run"], 0);
    let (said, _) = test(&["always_passes"], 0);
    assert!(said.contains("1 filtered out"), "{said}");
    let (said, _) = test(&[], 0);
    assert!(said.contains("2 passed"), "{said}");
    fs::write(&fixture, "red").unwrap();
    let (said, log) = test(&[], 101);
    assert!(
        said.contains("reads_a_fixture_at_runtime") && said.contains("1 failed"),
        "{said}"
    );
    assert!(log.contains("[example_tests] hit"), "{log}");
}

#[test]
fn cargo_through_rustup_can_probe_a_configured_workspace_driver() {
    let temp = project();
    let base = temp.path();
    let work = base.join("work");
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='linted'\nversion='1.0.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::create_dir(work.join(".cargo")).unwrap();
    fs::write(
        work.join(".cargo/config.toml"),
        "[build]\nrustc-workspace-wrapper='clippy-driver'\n",
    )
    .unwrap();
    fs::write(
        work.join("src/lib.rs"),
        "#![warn(clippy::needless_return)]\npub fn value() -> i32 { return 1; }",
    )
    .unwrap();
    for (mode, action) in [("dev", "check"), ("cargo", "build")] {
        // At the prompt a user starts Cargo through PATH. Exporting the
        // test harness's absolute CARGO would hide rustup's proxy.
        let out = jato(base)
            .env_remove("CARGO")
            .args([mode, action])
            .output()
            .unwrap();
        assert!(out.status.success(), "{mode} {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("clippy::needless_return"),
            "{mode} {out:?}"
        );
    }
}

#[test]
fn clippy_receives_the_dev_profile_and_user_flags() {
    let temp = project();
    let base = temp.path();
    let work = base.join("work");
    fs::write(
        work.join("Cargo.toml"),
        "[package]\nname='linted'\nversion='1.0.0'\nedition='2021'\n[profile.dev]\nopt-level=1\n",
    )
    .unwrap();
    fs::write(work.join("src/lib.rs"), "pub fn success() -> bool { true }").unwrap();
    for (mode, level) in [("dev", "0"), ("cargo", "1")] {
        let out = jato(base)
            .args([
                mode,
                "clippy",
                "--all-targets",
                "--message-format=json",
                "--",
                "-D",
                "warnings",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let artifact = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "linted")
            .expect("Cargo reported the linted crate");
        assert_eq!(artifact["profile"]["opt_level"], level);
    }
    fs::write(work.join("src/lib.rs"), "fn unused() {}").unwrap();
    let failed = jato(base)
        .args(["dev", "clippy", "--", "-D", "warnings"])
        .output()
        .unwrap();
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("unused"),
        "{failed:?}"
    );
}
