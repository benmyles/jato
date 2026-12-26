//! Exercise the same process transition as a wrapper that just joined all
//! its workers. Libtest itself keeps another thread alive inside a test.
#[cfg(target_os = "linux")]
#[allow(dead_code, unused_imports)]
#[path = "../src/mount.rs"]
mod mount;

#[cfg(target_os = "linux")]
fn main() {
    use std::{env, fs, path::Path, process::Command};
    const PROBE: &str = "JATO_TEST_MOUNT_AFTER_JOIN";
    if let Some(directory) = env::var_os(PROBE) {
        let directory = Path::new(&directory);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| std::hint::black_box(1 + 1));
            }
        });
        let target = directory.join("mnt/target");
        mount::enter_for_exec(&directory.join("target"), &target).unwrap();
        assert_eq!(fs::read(target.join("sentinel")).unwrap(), b"ok");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    if mount::available(dir.path()).is_none() {
        return;
    }
    let real = dir.path().join("target");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("sentinel"), b"ok").unwrap();
    let exe = env::current_exe().unwrap();
    for iteration in 0..40 {
        let status = Command::new(&exe).env(PROBE, dir.path()).status().unwrap();
        assert!(
            status.success(),
            "mount after join on iteration {iteration}: {status}"
        );
    }
    println!("mount after joining worker threads passed in 40 fresh processes");

    // The parent's spelling belongs to the configured target itself. This
    // safe compilation must still mount it. An unmounted compiler cannot
    // see the sentinel through the private alias.
    let cache = dir.path().join("cache");
    let alias = mount::available(&cache).unwrap().join("sentinel");
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname='mounted'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        workspace.join("src/lib.rs"),
        r#"const _: &[u8; 2] = include_bytes!(env!("MOUNT_SENTINEL"));"#,
    )
    .unwrap();
    // A harmless same-directory relative symlink inside target must still
    // permit compiling through the target bind mount.
    fs::create_dir_all(real.join("debug/deps")).unwrap();
    fs::write(real.join("debug/deps/libharmless.so.1"), b"ok").unwrap();
    std::os::unix::fs::symlink("libharmless.so.1", real.join("debug/deps/libharmless.so")).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_jato"))
        .current_dir(&workspace)
        .env("CARGO_HOME", dir.path().join("cargo"))
        .env("CARGO_TARGET_DIR", workspace.join("../target"))
        .env("JATO_CACHE_DIR", &cache)
        .env("JATO_WHOLE_BUILDS", "0")
        .env("JATO_BUSY", "0")
        .env("MOUNT_SENTINEL", &alias)
        .env_remove("RUSTC_WRAPPER")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .args(["cargo", "build", "--offline"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!alias.exists());
    println!("safe Cargo unit compiled through the target bind mount");

    let output = Command::new(env!("CARGO_BIN_EXE_jato"))
        .current_dir(&workspace)
        .env("CARGO_TARGET_DIR", "../target")
        .env("RUSTC_WRAPPER", env!("CARGO_BIN_EXE_jato"))
        .env("JATO_CACHE_DIR", &cache)
        .env("JATO_EDIT_WINDOW", "0")
        .env("JATO_BUSY", "0")
        .env("MOUNT_SENTINEL", &alias)
        .arg(Path::new(env!("CARGO")).with_file_name("rustc"))
        .args([
            "--crate-name=standalone",
            "--crate-type=lib",
            "--emit=metadata",
            "src/lib.rs",
            "--out-dir=../target/debug",
            "-Cincremental=../target/inc",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(real.join("debug/libstandalone.rmeta").is_file());
    assert!(!alias.exists());
    println!("safe standalone relative out-dir compiled through the target bind mount");
}

#[cfg(not(target_os = "linux"))]
fn main() {}
