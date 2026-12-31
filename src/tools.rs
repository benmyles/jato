//! Compilers other than rustc that a build starts: the C and C++ compilers
//! and the assemblers its build scripts run.
//!
//! Cargo gives Jato no say in what a build script starts. For the builds
//! Jato runs it therefore puts a directory at the head of PATH in which
//! the usual names of those programs lead back to Jato, which finds the
//! program itself further along PATH and asks the build's supervisor for
//! its result, as it does for rustc.
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs};

/// The names Jato answers to.
pub const NAMES: &[&str] = &[
    "cc", "c++", "gcc", "g++", "clang", "clang++", "nasm", "yasm",
];

/// Names the directory of stand-ins to everything a build starts, so that
/// Jato can leave it out when it looks for the programs themselves.
pub const DIRECTORY: &str = "JATO_STAND_INS";

/// Have `cmd`, a Cargo command, find Jato under compilers' names.
pub fn offer(cmd: &mut std::process::Command, cache: &Path) {
    let path = env::var_os("PATH").unwrap_or_default();
    if !wanted() {
        return;
    }
    let Some(stand_ins) = directory(cache, &path) else {
        return;
    };
    let dirs = std::iter::once(stand_ins.clone()).chain(env::split_paths(&path));
    if let Ok(with) = env::join_paths(dirs) {
        cmd.env("PATH", with).env(DIRECTORY, stand_ins);
    }
}

/// Whether the builds Jato runs are given the directory.
pub fn wanted() -> bool {
    cfg!(target_os = "linux") && env::var_os("JATO_TOOLS").is_none_or(|v| v != "0")
}

/// The name this process was started under, if it is one of `NAMES`.
pub fn invoked_as(program: &OsStr) -> Option<&str> {
    let name = Path::new(program).file_name()?.to_str()?;
    (NAMES.contains(&name) || matches!(name, "as" | "protoc") || c_family(name)).then_some(name)
}

/// Whether a program of this name is a C or C++ compiler of the two
/// families that take the same options: `cc`, `g++-14`, `clang`,
/// `x86_64-linux-gnu-gcc`.
pub fn c_family(name: &str) -> bool {
    let unversioned = name
        .rsplit_once('-')
        .filter(|(_, version)| {
            !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        })
        .map_or(name, |(rest, _)| rest);
    let plain = unversioned.rsplit('-').next().unwrap_or(unversioned);
    matches!(plain, "cc" | "c++" | "gcc" | "g++" | "clang" | "clang++")
}

fn clean_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => (),
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(comp.as_os_str());
            }
        }
    }
    out
}

/// The single object output named by `-o` for a C/C++ compile (`-c`), never
/// for archivers, preprocessors, or commands using `@response` files.
pub fn c_single_output(program: &Path, args: &[OsString], cwd: &Path) -> Option<PathBuf> {
    let name = program.file_name()?.to_str()?;
    if !c_family(name) {
        return None;
    }
    let mut compile_only = false;
    let mut output: Option<&[u8]> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_bytes();
        if arg == b"--" {
            break;
        }
        if arg.starts_with(b"@") {
            return None;
        }
        if matches!(arg, b"-E" | b"-M" | b"-MM" | b"-fsyntax-only") {
            return None;
        }
        if matches!(
            arg,
            b"-I"
                | b"-isystem"
                | b"-iquote"
                | b"-idirafter"
                | b"-include"
                | b"-imacros"
                | b"-isysroot"
                | b"-L"
                | b"-D"
                | b"-U"
                | b"-x"
                | b"-MT"
                | b"-MQ"
                | b"-MF"
                | b"-Xclang"
                | b"-Xpreprocessor"
                | b"-Xassembler"
                | b"-Xlinker"
                | b"-param"
                | b"--param"
                | b"-dumpbase"
                | b"-dumpdir"
                | b"-aux-info"
                | b"-B"
                | b"-target"
                | b"-arch"
                | b"-mllvm"
                | b"-u"
                | b"-e"
                | b"-T"
                | b"-z"
                | b"-l"
                | b"-F"
                | b"-framework"
                | b"-iprefix"
                | b"-iwithprefix"
                | b"-iwithprefixbefore"
                | b"-imultilib"
                | b"-G"
                | b"-specs"
        ) {
            i += 2;
            continue;
        }
        if arg == b"-c" {
            compile_only = true;
        } else if arg == b"-o" {
            let val = args.get(i + 1)?.as_bytes();
            if output.replace(val).is_some() {
                return None;
            }
            i += 1;
        } else if let Some(val) = arg.strip_prefix(b"-o").filter(|v| !v.is_empty())
            && output.replace(val).is_some()
        {
            return None;
        }
        i += 1;
    }
    if !compile_only {
        return None;
    }
    let raw = output?;
    if raw.is_empty() || raw == b"-" || raw == b"/dev/null" {
        return None;
    }
    let raw_path = Path::new(OsStr::from_bytes(raw));
    let full = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        let base = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        base.join(raw_path)
    };
    Some(clean_lexical(&full))
}

/// Only protoc's built-in binary descriptor writer. Plugin execution, source
/// generators, response files, streaming encode/decode and interactive modes
/// retain normal execution. Inputs are discovered by observing the command,
/// including imported schemas and failed lookups along its import path.
pub fn descriptor_command(args: &[OsString], cwd: &Path, out_dir: &Path) -> bool {
    let mut args = args.iter();
    let mut output = false;
    let mut source = false;
    while let Some(arg) = args.next() {
        let arg = arg.as_bytes();
        let path = if arg == b"--descriptor_set_out" || arg == b"-o" {
            args.next().map(|v| v.as_bytes())
        } else if let Some(path) = arg.strip_prefix(b"--descriptor_set_out=") {
            Some(path)
        } else if arg == b"-I" || arg == b"--proto_path" {
            if args.next().is_none() {
                return false;
            }
            continue;
        } else if matches!(
            arg,
            b"--include_imports"
                | b"--include_source_info"
                | b"--retain_options"
                | b"--experimental_allow_proto3_optional"
        ) || arg.starts_with(b"--proto_path=")
            || arg.starts_with(b"-I")
        {
            continue;
        } else if !arg.starts_with(b"-") && !arg.starts_with(b"@") && arg.ends_with(b".proto") {
            source = true;
            continue;
        } else {
            return false;
        };
        let Some(path) = path.filter(|v| !v.is_empty() && *v != b"-") else {
            return false;
        };
        let dest = cwd.join(OsStr::from_bytes(path));
        if output
            || dest.file_name().is_none()
            || std::fs::symlink_metadata(&dest)
                .is_ok_and(|m| !m.is_file() || std::os::unix::fs::MetadataExt::nlink(&m) != 1)
            || !dest
                .parent()
                .and_then(|p| p.canonicalize().ok())
                .zip(out_dir.canonicalize().ok())
                .is_some_and(|(parent, out)| parent.starts_with(out))
        {
            return false;
        }
        output = true;
    }
    output && source
}

/// `path` without the directory `dir`.
pub fn without(path: &OsStr, dir: &OsStr) -> OsString {
    let kept = env::split_paths(path).filter(|entry| entry.as_os_str() != dir);
    env::join_paths(kept).unwrap_or_else(|_| path.to_owned())
}

/// The entries of `path` that follow `dir`, if `dir` appears in `path`.
/// Used when a stand-in is invoked directly by a wrapper placed ahead of it
/// on `PATH`, so looking up the real compiler does not loop back to the wrapper.
pub fn after(path: &OsStr, dir: &OsStr) -> Option<OsString> {
    let mut dirs = env::split_paths(path);
    dirs.find(|entry| entry.as_os_str() == dir)?;
    let rest: Vec<_> = dirs.filter(|entry| entry.as_os_str() != dir).collect();
    env::join_paths(rest).ok()
}

/// Where `path` finds the program `name`: a file that may be run and is
/// not this program under another name.
pub fn find(name: &str, path: &OsStr) -> Option<PathBuf> {
    env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                && fs::canonicalize(candidate).is_ok_and(|p| !crate::roots::is_own_jato_path(&p))
        })
}

fn stand_ins_dir(all: &Path, own: &Path, names: &[&str]) -> PathBuf {
    let mut hash = blake3::Hasher::new_derive_key("jato stand-ins v1");
    hash.update(own.as_os_str().as_bytes());
    for name in names {
        hash.update(&[0]);
        hash.update(name.as_bytes());
    }
    all.join(&hash.finalize().to_hex().as_str()[..16])
}

/// A tool name beside the leased executable must be a hard link to
/// that image. A symlink would lose the name again on canonicalization.
pub(crate) fn image_alias(path: &Path, image: &Path) -> bool {
    path.parent() == image.parent()
        && invoked_as(path.as_os_str()).is_some()
        && fs::symlink_metadata(path).is_ok_and(|alias| {
            alias.is_file()
                && fs::symlink_metadata(image)
                    .is_ok_and(|own| (alias.dev(), alias.ino()) == (own.dev(), own.ino()))
        })
}

/// A previous leased wrapper used a different PATH prefix. Accept it
/// only if both private directories represent exactly the same tools.
#[cfg(target_os = "linux")]
pub(crate) fn earlier_directory(dir: &Path, current: &Path, previous: &Path) -> Option<PathBuf> {
    let all = dir.parent()?;
    let names = |path: &Path, image: &Path| {
        if !fs::symlink_metadata(path).ok()?.is_dir() {
            return None;
        }
        let mut result = Vec::new();
        for entry in fs::read_dir(path).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let to = fs::read_link(entry.path()).ok()?;
            // Earlier stand-ins pointed directly to the leased executable.
            if result.len() >= 128
                || (to != image && (to != image.with_file_name(&name) || !image_alias(&to, image)))
            {
                return None;
            }
            result.push(name);
        }
        result.sort_unstable();
        Some(result)
    };
    let found = names(dir, current)?;
    let mut ordered: Vec<_> = found.iter().map(String::as_str).collect();
    if !crate::accelerated() {
        ordered.sort_by_key(|name| NAMES.iter().position(|n| n == name));
    }
    if stand_ins_dir(all, current, &ordered) != dir {
        return None;
    }
    let old = stand_ins_dir(all, previous, &ordered);
    (names(&old, previous)? == found).then_some(old)
}

/// A directory in which each of `NAMES` that `path` finds leads to this
/// program, made inside the cache if it is not there yet. None if none of
/// them is found or the directory cannot be made.
///
/// A name `path` does not find is left out: a build script that asks
/// whether a compiler is installed must get the answer it would have had.
pub fn directory(cache: &Path, path: &OsStr) -> Option<PathBuf> {
    let own = crate::install_lock::executable().ok()?;
    let mut names: Vec<String> = NAMES.iter().map(|&name| name.to_owned()).collect();
    if crate::accelerated() {
        names.extend(["as".to_owned(), "protoc".to_owned()]);
        // Honor toolchain selections that actually use PATH. An absolute
        // compiler path belongs to its caller and is left alone.
        for (key, value) in env::vars_os() {
            let key = key.as_bytes();
            if (matches!(
                key,
                b"CC" | b"CXX" | b"HOST_CC" | b"TARGET_CC" | b"HOST_CXX" | b"TARGET_CXX"
            ) || key.starts_with(b"CC_")
                || key.starts_with(b"CXX_"))
                && let Some(name) = value.to_str().filter(|s| {
                    !s.is_empty()
                        && !s.contains('/')
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
                        && c_family(s)
                })
            {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        names.dedup();
    }
    // Relative entries are interpreted in the child's working directory,
    // which may differ from this launcher's. Do not hide a compiler that
    // the child could find there.
    let prefix =
        env::join_paths(env::split_paths(path).take_while(|dir| dir.is_absolute())).ok()?;
    let found: Vec<_> = names
        .iter()
        .map(String::as_str)
        .filter(|name| find(name, &prefix).is_some())
        .collect();
    if found.is_empty() {
        return None;
    }
    let all = cache.join("stand-ins");
    let dir = stand_ins_dir(&all, &own, &found);
    // Some build scripts resolve the compiler before running it. Keep the
    // tool's basename even then, for as long as this installation is leased.
    let image = crate::install_lock::image();
    #[cfg(target_os = "linux")]
    let deferred = image.is_none() && crate::install_lock::script_image().is_some();
    #[cfg(not(target_os = "linux"))]
    let deferred = false;
    let mut tools = Vec::new();
    for name in &found {
        let target = if let Some(image) = image {
            link_image(image, name)?
        } else if deferred {
            // The runner is being observed. The supervisor will make
            // these links before it lets the script use this directory.
            own.with_file_name(name)
        } else {
            own.clone()
        };
        tools.push((name, target));
    }
    let complete = |dir: &Path| {
        tools
            .iter()
            .all(|(name, target)| fs::read_link(dir.join(name)).is_ok_and(|to| to == *target))
    };
    if complete(&dir) {
        return Some(dir);
    }
    // Made under another name and moved into place whole, so that a build
    // started meanwhile never finds half of it.
    let making = all.join(format!("making-{}", std::process::id()));
    let _ = fs::remove_dir_all(&making);
    fs::create_dir_all(&making).ok()?;
    for (name, target) in &tools {
        std::os::unix::fs::symlink(target, making.join(name)).ok()?;
    }
    if fs::rename(&making, &dir).is_err() {
        let _ = fs::remove_dir_all(&making);
    }
    complete(&dir).then_some(dir)
}

fn link_image(image: &Path, name: &str) -> Option<PathBuf> {
    let alias = image.with_file_name(name);
    if !image_alias(&alias, image)
        && let Err(e) = fs::hard_link(image, &alias)
        && (e.kind() != std::io::ErrorKind::AlreadyExists || !image_alias(&alias, image))
    {
        return None;
    }
    Some(alias)
}

/// Only the script runner knows the compiler names Cargo supplied. Its
/// private PATH directory identifies the links to finish under our lease.
#[cfg(target_os = "linux")]
pub(crate) fn script_aliases(cache: &Path, dir: &Path, image: &Path) -> Option<Vec<PathBuf>> {
    if dir.parent()? != cache.join("stand-ins") || !fs::symlink_metadata(dir).ok()?.is_dir() {
        return None;
    }
    let mut aliases = Vec::new();
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = invoked_as(&name)?;
        if aliases.len() >= 128 || fs::read_link(entry.path()).ok()? != image.with_file_name(name) {
            return None;
        }
        aliases.push(link_image(image, name)?);
    }
    Some(aliases)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_link_to_the_leased_image_can_stand_in_for_a_compiler() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("jato");
        fs::write(&image, b"program").unwrap();
        let cc = link_image(&image, "cc").unwrap();
        assert_eq!(link_image(&image, "cc").as_ref(), Some(&cc));
        assert_eq!(
            fs::metadata(&cc).unwrap().ino(),
            fs::metadata(&image).unwrap().ino()
        );
        fs::remove_file(&cc).unwrap();
        fs::write(&cc, b"another program").unwrap();
        assert!(link_image(&image, "cc").is_none());
        assert_eq!(fs::read(&cc).unwrap(), b"another program");
        fs::remove_file(&cc).unwrap();
        std::os::unix::fs::symlink(&image, &cc).unwrap();
        assert!(link_image(&image, "cc").is_none());
    }

    #[test]
    fn only_builtin_descriptor_sets_inside_out_dir_are_eligible() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let accepts = |args: &[&str]| {
            descriptor_command(
                &args.iter().map(OsString::from).collect::<Vec<_>>(),
                dir.path(),
                &out,
            )
        };
        assert!(accepts(&[
            "--proto_path=src",
            "--descriptor_set_out=out/api.pb",
            "a.proto"
        ]));
        for args in [
            vec!["-o", "out/api.pb", "--rust_out=out", "a.proto"],
            vec!["-o", "out/api.pb", "@flags.proto"],
            vec!["-o", "api.pb", "a.proto"],
            vec!["-o", "out/api.pb", "-o", "out/second.pb", "a.proto"],
        ] {
            assert!(!accepts(&args), "{args:?}");
        }
    }

    #[test]
    fn c_compilers_are_known_by_their_names() {
        for name in [
            "cc",
            "c++",
            "gcc",
            "g++-14",
            "clang",
            "clang++-23",
            "x86_64-linux-gnu-gcc",
            "aarch64-linux-gnu-g++-13.2",
        ] {
            assert!(c_family(name), "{name}");
        }
        for name in [
            "nasm",
            "yasm",
            "rustc",
            "ld",
            "gcc-ar",
            "cc1",
            "clang-format",
        ] {
            assert!(!c_family(name), "{name}");
        }
        assert_eq!(invoked_as(OsStr::new("/a/stand-ins/c++")), Some("c++"));
        assert_eq!(invoked_as(OsStr::new("jato")), None);
    }

    #[test]
    fn the_directory_of_stand_ins_is_left_out_of_a_search() {
        let path = OsStr::new("/a/stand-ins:/usr/bin:/a/stand-ins:/bin");
        assert_eq!(without(path, OsStr::new("/a/stand-ins")), "/usr/bin:/bin");
        assert_eq!(
            after(
                OsStr::new("/shim:/a/stand-ins:/usr/bin:/bin"),
                OsStr::new("/a/stand-ins")
            ),
            Some(OsString::from("/usr/bin:/bin"))
        );
        assert_eq!(after(path, OsStr::new("/missing")), None);
    }

    #[test]
    fn c_single_output_parses_compile_only_object_and_rejects_ambiguous_modes() {
        let cwd = Path::new("/work/pkg");
        let parse = |prog: &str, args: &[&str]| {
            c_single_output(
                Path::new(prog),
                &args.iter().map(OsString::from).collect::<Vec<_>>(),
                cwd,
            )
        };
        assert_eq!(
            parse("/usr/bin/cc", &["-O2", "-c", "src/a.c", "-o", "out/a.o"]),
            Some(PathBuf::from("/work/pkg/out/a.o"))
        );
        assert_eq!(
            parse(
                "/usr/bin/clang++-18",
                &[
                    "-MD",
                    "-MT",
                    "out/a.o",
                    "-MF",
                    "out/a.d",
                    "-c",
                    "-o/target/debug/out/sub/../a.o",
                    "src/a.cpp",
                ]
            ),
            Some(PathBuf::from("/target/debug/out/a.o"))
        );
        assert_eq!(
            parse(
                "/usr/bin/x86_64-linux-gnu-gcc",
                &[
                    "-Xclang",
                    "-o",
                    "-D",
                    "-c",
                    "-o",
                    "out/flag_check",
                    "-c",
                    "out/flag_check.c",
                ]
            ),
            Some(PathBuf::from("/work/pkg/out/flag_check"))
        );
        for (prog, args) in [
            ("/usr/bin/ar", vec!["cqD", "out/liba.a", "out/a.o"]),
            ("/usr/bin/gcc-ar", vec!["-c", "-o", "out/liba.a"]),
            ("/usr/bin/nasm", vec!["-c", "-o", "out/a.o", "a.asm"]),
            ("/usr/bin/rustc", vec!["-c", "-o", "out/a.o", "a.rs"]),
            ("/usr/bin/cc", vec!["a.c", "-o", "out/a.out"]),
            ("/usr/bin/cc", vec!["-c", "a.c"]),
            ("/usr/bin/cc", vec!["-c", "-o", "-", "a.c"]),
            ("/usr/bin/cc", vec!["-c", "-o", "/dev/null", "a.c"]),
            ("/usr/bin/cc", vec!["-c", "-o", "a.o", "-o", "b.o", "a.c"]),
            ("/usr/bin/cc", vec!["-c", "-o", "a.o", "@rsp.txt", "a.c"]),
            ("/usr/bin/cc", vec!["-E", "-c", "-o", "a.i", "a.c"]),
            ("/usr/bin/cc", vec!["-M", "-c", "-o", "a.d", "a.c"]),
            ("/usr/bin/cc", vec!["-c", "-o"]),
            ("/usr/bin/cc", vec!["-c", "--", "-o", "a.o", "a.c"]),
        ] {
            assert_eq!(parse(prog, &args), None, "{prog} {args:?}");
        }
    }
}
