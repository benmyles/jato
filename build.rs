//! Builds the small library that watched programs load, so that it can be
//! kept inside the `jato` executable. It is its own compilation because it
//! has to do without the standard library.
use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

fn main() {
    println!(
        "cargo:rustc-env=JATO_BUILD_TARGET={}",
        env::var("TARGET").unwrap()
    );
    for input in [
        "build.rs",
        "src/fast/shim.rs",
        "src/fast/abi.rs",
        "src/fast/script_shim.rs",
        "src/fast/managed_script.c",
        "third_party/libmdbx/mdbx.c",
        "third_party/libmdbx/mdbx.h",
        "third_party/libmdbx/jato_mdbx.c",
    ] {
        println!("cargo:rerun-if-changed={input}");
    }
    cc::Build::new()
        .include("third_party/libmdbx")
        .file("third_party/libmdbx/mdbx.c")
        .file("third_party/libmdbx/jato_mdbx.c")
        .define("MDBX_BUILD_SHARED_LIBRARY", "0")
        .define("MDBX_DISABLE_VALIDATION", "0")
        .define("MDBX_BUILD_FLAGS", "\"-O2\"")
        .define("NDEBUG", None)
        // One index is shared by processes in different PID namespaces: the
        // mutexes in its lock file must not go by thread ids (jato_mdbx.c).
        .define("JATO_MDBX_LOCKS_ACROSS_PID_NAMESPACES", "1")
        // Reopen an idle index without flushing the temporary IPC header on Btrfs.
        .define("JATO_MDBX_TRANSIENT_LCK", "1")
        .define("JATO_MDBX_LOCKS_OUTLIVE_AN_UNSTEADY_CLOSE", "1")
        // The last to close leaves the data file unlocked before anybody is let in.
        .define("JATO_MDBX_DATA_LOCK_GOES_FIRST", "1")
        // Nobody's mounts are gone through to learn that a filesystem is local.
        .define("JATO_MDBX_KNOWS_LOCAL_FILESYSTEMS", "1")
        // What is read of the index counts as used when memory is reclaimed.
        .define("JATO_MDBX_PAGES_COUNT_AS_USED", "1")
        .opt_level(2)
        .warnings(false)
        .compile("jato_mdbx");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    let out = out_dir.join("libjato_fast.so");
    let script_out = out_dir.join("libjato_script.so");
    let target = env::var("TARGET").unwrap_or_default();
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    // The read-note library is built for Linux x86_64 and aarch64.
    let is_linux = target.contains("linux");
    let wanted = (target.starts_with("x86_64") || target.starts_with("aarch64")) && is_linux;
    // A link input for build-script binaries only. A C object has no
    // dependency on the rustc version that compiled Jato itself.
    if wanted && target.ends_with("-gnu") {
        let objects = cc::Build::new()
            .cargo_metadata(false)
            .pic(true)
            .debug(false)
            .opt_level(2)
            .file("src/fast/managed_script.c")
            .compile_intermediates();
        fs::copy(&objects[0], out_dir.join("managed-script.o")).expect("build script object");
    }
    let built = wanted
        && Command::new(&rustc)
            .args([
                "--edition=2024",
                "--crate-type=cdylib",
                "--crate-name=jato_fast",
            ])
            .args([
                "-C",
                "panic=abort",
                "-C",
                "opt-level=2",
                "-C",
                "codegen-units=1",
            ])
            .args([
                "-C",
                "debuginfo=0",
                "-C",
                "strip=symbols",
                "--cap-lints=allow",
            ])
            .arg("--target")
            .arg(&target)
            .arg("-o")
            .arg(&out)
            .arg("src/fast/shim.rs")
            .status()
            .is_ok_and(|status| status.success());
    if !built {
        if wanted {
            println!(
                "cargo:warning=the library for watched programs could not be built; every file call will be reported by the kernel"
            );
        }
        fs::write(&out, b"").expect("writing into OUT_DIR");
    }
    let script_built = wanted
        && Command::new(&rustc)
            .args([
                "--edition=2024",
                "--crate-type=cdylib",
                "--crate-name=jato_script",
            ])
            .args([
                "-C",
                "panic=abort",
                "-C",
                "opt-level=2",
                "-C",
                "codegen-units=1",
            ])
            .args([
                "-C",
                "debuginfo=0",
                "-C",
                "strip=symbols",
                "--cap-lints=allow",
            ])
            .arg("--target")
            .arg(&target)
            .arg("-o")
            .arg(&script_out)
            .arg("src/fast/script_shim.rs")
            .status()
            .is_ok_and(|status| status.success());
    if !script_built {
        if wanted {
            println!(
                "cargo:warning=the build-script interception library could not be built; build scripts will run uncached"
            );
        }
        fs::write(&script_out, b"").expect("writing into OUT_DIR");
    }
}
