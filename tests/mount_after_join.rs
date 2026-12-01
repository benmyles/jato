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
}

#[cfg(not(target_os = "linux"))]
fn main() {}
