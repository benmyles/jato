//! An optional dev result for one quiet, freshly created ELF object.
//! The script, the driver invocation and the ordinary exact lookup stay
//! unchanged. Only a completed observation can qualify for this key.
use super::{Digest, Encoding, Job, Manifest, Ran, Report, State, declares_env_name, roots};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const FLAGS: &str = "CARGO_ENCODED_RUSTFLAGS";

#[derive(Clone, Copy, PartialEq)]
enum Driver {
    Gcc,
    Nasm,
}

pub(super) struct Object {
    pub key: Digest,
    driver: Driver,
    // Relative to the original, unchanged physical target.
    output: PathBuf,
    generated_include: bool,
}

fn same_program(path: &Path, installed: &str) -> bool {
    fs::canonicalize(installed).is_ok_and(|p| path == p)
}

// Only installed compiler binaries get the output-probe exception. A custom
// driver may inspect its destination and use its existence to choose output.
pub(super) fn installed_c_compiler(program: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    if !program.is_absolute() {
        return false;
    }
    let Ok(mut file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(program)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file()
        || ![
            "/usr/bin/gcc",
            "/usr/bin/g++",
            "/usr/bin/clang",
            "/usr/bin/clang++",
        ]
        .iter()
        .any(|installed| {
            fs::metadata(installed)
                .is_ok_and(|other| (meta.dev(), meta.ino()) == (other.dev(), other.ino()))
        })
    {
        return false;
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic).is_ok() && magic == *b"\x7fELF"
}

// A script, a project-local driver or a program merely named "cc" has
// no contract about the meaning of -o, OUT_DIR or Rust's codegen flags.
fn driver(program: &Path) -> Option<Driver> {
    if !program.is_absolute() {
        return None;
    }
    let path = fs::canonicalize(program).ok()?;
    let kind = match program.file_name()?.to_str()? {
        "cc" | "gcc" if same_program(&path, "/usr/bin/gcc") => Driver::Gcc,
        "nasm"
            if same_program(&path, "/usr/bin/nasm")
                || same_program(&path, "/home/linuxbrew/.linuxbrew/bin/nasm") =>
        {
            Driver::Nasm
        }
        _ => return None,
    };
    let mut magic = [0; 4];
    fs::File::open(path).ok()?.read_exact(&mut magic).ok()?;
    (magic == *b"\x7fELF").then_some(kind)
}

fn gcc_arg(arg: &[u8]) -> bool {
    matches!(
        arg,
        b"-fPIC"
            | b"-fpic"
            | b"-fPIE"
            | b"-fpie"
            | b"-fno-plt"
            | b"-ffunction-sections"
            | b"-fdata-sections"
            | b"-fno-strict-aliasing"
            | b"-fomit-frame-pointer"
            | b"-fno-omit-frame-pointer"
            | b"-fno-exceptions"
            | b"-fno-asynchronous-unwind-tables"
            | b"-fvisibility=hidden"
            | b"-fwrapv"
            | b"-fno-builtin"
            | b"-fno-common"
            | b"-fno-stack-protector"
            | b"-m32"
            | b"-m64"
            | b"-pthread"
            | b"-pedantic"
            | b"-w"
            | b"-g"
            | b"-g0"
            | b"-gdwarf-4"
            | b"-gdwarf-5"
            | b"-Wall"
            | b"-Wextra"
            | b"-Werror"
            | b"-Wpedantic"
            | b"-Wa,--noexecstack"
            | b"-O"
            | b"-O0"
            | b"-O1"
            | b"-O2"
            | b"-O3"
            | b"-Os"
            | b"-Og"
    ) || [
        b"-D".as_slice(),
        b"-U",
        b"-I",
        b"-std=",
        b"-Wno-",
        b"-march=",
        b"-mtune=",
        b"-ffile-prefix-map=",
        b"-fdebug-prefix-map=",
    ]
    .iter()
    .any(|s| arg.starts_with(s) && arg.len() > s.len())
}

fn ordinary(path: &Path) -> bool {
    path.components().all(|c| matches!(c, Component::Normal(_)))
}

// Both Cargo layouts end with a per-unit directory and "out". Only
// that unit identifier may move, within the same package and profile.
fn unit(out: &Path) -> Option<(&Path, &OsStr)> {
    if !ordinary(out) || out.file_name()? != "out" {
        return None;
    }
    let slot = out.parent()?;
    let id = slot.file_name()?.as_bytes();
    let suffix = id.rsplit(|b| *b == b'-').next()?;
    let parent = slot.parent()?;
    if suffix.len() != 16
        || !suffix.iter().all(u8::is_ascii_hexdigit)
        || !(parent.ends_with("build") || parent.parent()?.ends_with("build"))
    {
        return None;
    }
    Some((parent, OsStr::from_bytes(&id[..id.len() - suffix.len()])))
}

// Cargo with an explicit target adds the host profile and its deps to the
// loader search path. These names remain at the same target-relative paths
// when the build script's output slot moves, and must still be revalidated.
fn host_loader_probe(out: &Path, input: &crate::manifest::Input) -> bool {
    if input.root != roots::TARGET || input.link.is_some() {
        return false;
    }
    // Both callers have already checked the unit layout.
    let mut output = out.components();
    if !matches!(output.next(), Some(Component::Normal(target)) if target != "jato-dev")
        || output.next() != Some(Component::Normal(OsStr::new("jato-dev")))
        || output.next() != Some(Component::Normal(OsStr::new("build")))
    {
        return false;
    }
    let Ok(rest) = input.path.strip_prefix("jato-dev") else {
        return false;
    };
    let mut parts = rest.components().peekable();
    if parts.peek() == Some(&Component::Normal(OsStr::new("deps"))) {
        parts.next();
    }
    if parts.peek() == Some(&Component::Normal(OsStr::new("glibc-hwcaps"))) {
        parts.next();
        if !matches!(parts.next(), Some(Component::Normal(level))
            if matches!(level.to_str(), Some("x86-64-v2" | "x86-64-v3" | "x86-64-v4")))
        {
            return false;
        }
    }
    match (parts.next(), parts.next()) {
        (None, None) => matches!(input.state, State::Dir(None, _) | State::Absent),
        (Some(Component::Normal(name)), None) => {
            matches!(input.state, State::Absent) && shared_library(Path::new(name))
        }
        _ => false,
    }
}

impl Object {
    fn new(job: &Job) -> Option<Self> {
        let prefix = job.native_prefix.as_ref()?.get()?;
        let request = &job.request;
        let env = &request.env;
        if ["OUT_DIR", FLAGS]
            .iter()
            .any(|name| declares_env_name(env, name.as_bytes()))
            || [
                "LD_PRELOAD",
                "LD_AUDIT",
                "GCC_EXEC_PREFIX",
                "COMPILER_PATH",
                "GCC_COMPARE_DEBUG",
                "NASMENV",
            ]
            .iter()
            .any(|name| env.contains_key(OsStr::new(name)))
        {
            return None;
        }
        let target = job.roots.path(roots::TARGET)?;
        let dir = Path::new(env.get(OsStr::new("OUT_DIR"))?);
        let out = dir.strip_prefix(target).ok()?;
        let (parent, package) = unit(out)?;
        if request.cwd.starts_with(target)
            || fs::canonicalize(dir).ok()?.as_os_str() != dir.as_os_str()
        {
            return None;
        }
        let driver = driver(Path::new(&request.program))?;
        let mut args = request.args.clone();
        let mut output = None;
        let mut source = false;
        let mut compile = false;
        let mut elf = false;
        let mut generated_include = false;
        let mut items = args.iter_mut();
        while let Some(arg) = items.next() {
            let bytes = arg.as_bytes();
            match bytes {
                b"-o" if output.is_none() => {
                    let file = items.next()?;
                    let path = Path::new(file);
                    if path.parent()? != dir
                        || path.extension()? != "o"
                        || path.as_os_str() != dir.join(path.file_name()?).as_os_str()
                    {
                        return None;
                    }
                    let name = path.file_name()?.to_owned();
                    output = Some(out.join(&name));
                    *file = name;
                }
                b"-c" if driver == Driver::Gcc && !compile => compile = true,
                b"-I" | b"-D" | b"-U" | b"-isystem" if driver == Driver::Gcc => {
                    let v = items.next()?.as_bytes();
                    if v.starts_with(b"-") || v.starts_with(b"@") {
                        return None;
                    }
                }
                b"-felf64" | b"-felf32" if driver == Driver::Nasm => elf = true,
                b"-g" | b"-Fdwarf" if driver == Driver::Nasm => (),
                _ if driver == Driver::Nasm && bytes.starts_with(b"-I") && bytes.len() > 2 => {
                    let include = Path::new(OsStr::from_bytes(&bytes[2..]));
                    if include == dir {
                        if bytes[2..].strip_suffix(b"/") != Some(dir.as_os_str().as_bytes()) {
                            return None;
                        }
                        *arg = OsString::from_vec(b"-I\0generated".to_vec());
                        generated_include = true;
                    } else if fs::canonicalize(request.cwd.join(include))
                        .ok()?
                        .starts_with(target)
                    {
                        return None;
                    }
                }
                _ if driver == Driver::Gcc && gcc_arg(bytes) => (),
                _ if !bytes.starts_with(b"-") && !bytes.starts_with(b"@") && !source => {
                    let ext = Path::new(arg).extension()?;
                    if !(driver == Driver::Gcc && ext == "c"
                        || driver == Driver::Nasm && ext == "asm")
                    {
                        return None;
                    }
                    source = true;
                }
                _ => return None,
            }
        }
        let output = output?;
        let slot = out.parent()?.file_name()?.as_bytes();
        if args
            .iter()
            .any(|a| memchr::memmem::find(a.as_bytes(), slot).is_some())
        {
            return None;
        }
        if !source || !(compile || elf) {
            return None;
        }
        // The actual command still runs verbatim on a miss. Separate
        // this key from both the literal and the ordinary dev recipes.
        let mut hash = prefix.clone();
        hash.update(&u64::MAX.to_le_bytes());
        super::field(&mut hash, super::NATIVE_OBJECT);
        super::field(
            &mut hash,
            crate::managed::environment::Policy::Project.epoch(env),
        );
        super::field(&mut hash, parent.as_os_str().as_bytes());
        super::field(&mut hash, package.as_bytes());
        hash.update(&(args.len() as u64).to_le_bytes());
        for arg in args {
            super::field(&mut hash, arg.as_bytes());
        }
        for (name, value) in crate::managed::environment::inputs(env) {
            if name != "OUT_DIR" && name != FLAGS {
                super::field(&mut hash, name.as_bytes());
                super::field(&mut hash, value.as_bytes());
            }
        }
        Some(Self {
            key: *hash.finalize().as_bytes(),
            driver,
            output,
            generated_include,
        })
    }

    pub(super) fn for_lookup(job: &Job) -> Option<Self> {
        let plan = Self::new(job)?;
        let path = job.roots.join(roots::TARGET, &plan.output)?;
        matches!(fs::symlink_metadata(path),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            .then_some(plan)
    }

    pub(super) fn place(&self, manifest: &mut Manifest) -> bool {
        let Some(old) = self.compatible(manifest) else {
            return false;
        };
        let Some(here) = self.output.parent() else {
            return false;
        };
        if old != here {
            for input in &mut manifest.inputs {
                if input.root == roots::TARGET {
                    if input.path == old {
                        input.path = here.to_owned();
                    } else if Some(input.path.as_path()) == old.parent() {
                        input.path = here.parent().unwrap().to_owned();
                    } else if let Ok(suffix) = input.path.strip_prefix(&old) {
                        input.path = here.join(suffix);
                    }
                }
            }
            manifest.outputs[0].path.clone_from(&self.output);
            manifest.verified_key = None;
            manifest.normalize();
        }
        true
    }

    fn compatible(&self, manifest: &Manifest) -> Option<PathBuf> {
        let [file] = manifest.outputs.as_slice() else {
            return None;
        };
        let old = file.path.parent()?;
        let here = self.output.parent()?;
        if file.root != roots::TARGET
            || file.encoding != Encoding::Raw
            || file.path.file_name() != self.output.file_name()
            || unit(old)? != unit(here)?
            || !manifest.removed.is_empty()
            || !manifest.saved.is_empty()
        {
            return None;
        }
        let old_slot = old.parent()?;
        for input in &manifest.inputs {
            if input.root != roots::TARGET {
                continue;
            }
            if input.link.is_some() {
                return None;
            }
            if host_loader_probe(old, input) {
                continue;
            }
            if input.path == old_slot {
                if !matches!(input.state, State::Dir(None, _)) {
                    return None;
                }
            } else if let Ok(rel) = input.path.strip_prefix(old) {
                if !ordinary(rel)
                    || !(matches!(input.state, State::Dir(None, _))
                        || rel == file.path.file_name()?
                            && matches!(input.state, State::Absent | State::RequiresAbsence)
                        || self.generated_include
                            && matches!(input.state, State::File(..) | State::Absent))
                {
                    return None;
                }
            } else if !old_slot.starts_with(&input.path)
                || !matches!(input.state, State::Dir(None, _))
            {
                return None;
            }
        }
        Some(old.to_owned())
    }
}

fn runtime(path: &Path) -> bool {
    [
        "/usr/lib",
        "/usr/lib64",
        "/lib",
        "/lib64",
        "/home/linuxbrew/.linuxbrew",
    ]
    .iter()
    .any(|root| path.starts_with(root))
}

fn shared_library(path: &Path) -> bool {
    path != Path::new("/etc/ld.so.cache")
        && path.file_name().is_some_and(|name| {
            name.as_bytes().ends_with(b".so")
                || memchr::memmem::find(name.as_bytes(), b".so.").is_some()
        })
}

// A custom assembler, frontend or library loaded from the project's
// search path can use every byte of its environment.
fn stock_children(job: &Job, report: &Report, driver: Driver) -> bool {
    let mut frontend = false;
    let mut assembler = false;
    for (path, a) in &report.paths {
        if a.read
            && (path.ends_with("specs")
                || path.starts_with("/proc")
                || path.starts_with("/sys")
                || shared_library(path) && !fs::canonicalize(path).is_ok_and(|p| runtime(&p)))
        {
            return false;
        }
        if !a.executed
            || a.kind != crate::observe::Kind::File
            || path == Path::new(&job.request.program)
        {
            continue;
        }
        let Ok(p) = fs::canonicalize(path) else {
            return false;
        };
        let name = p.file_name().and_then(OsStr::to_str).unwrap_or("");
        if (name.starts_with("ld-linux") || name == "ld.so") && runtime(&p) {
            continue;
        }
        if driver == Driver::Gcc {
            if name == "cc1" && (p.starts_with("/usr/libexec/gcc") || p.starts_with("/usr/lib/gcc"))
            {
                frontend = true;
                continue;
            }
            if same_program(&p, "/usr/bin/as") {
                assembler = true;
                continue;
            }
        }
        return false;
    }
    driver == Driver::Nasm || frontend && assembler
}

fn bytes(path: &Path, expected: &Digest, remaining: &mut usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > *remaining as u64 {
        return None;
    }
    let mut data = Vec::new();
    file.take(meta.len() + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 != meta.len() || blake3::hash(&data).as_bytes() != expected {
        return None;
    }
    *remaining -= data.len();
    Some(data)
}

// Generated includes are restricted to plain integer/identifier
// definitions. They cannot emit instructions or evaluate a filename.
fn definitions(source: &str) -> bool {
    source.lines().all(|line| {
        let mut words = line.split_ascii_whitespace();
        let Some(first) = words.next() else {
            return true;
        };
        let literal = |v: &str| v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        first == "%define"
            && words.next().is_some_and(literal)
            && words.next().is_none_or(literal)
            && words.next().is_none()
    })
}

fn plain_asm(source: &[u8]) -> bool {
    // NASM can expand an environment value directly (%!NAME), test it
    // with %ifenv, or turn computed strings back into tokens. A searched
    // filename can also be converted to data. Keep those commands exact.
    if source.contains(&0)
        || source.contains(&b'\\')
        || source
            .iter()
            .enumerate()
            .any(|(i, b)| *b == b'!' && source.get(i + 1) != Some(&b'='))
    {
        return false;
    }
    let lower = source.to_ascii_lowercase();
    if lower.split(|b| *b == b'\n').any(|line| {
        memchr::memmem::find(line, b"%use").is_some() && line.trim_ascii() != b"%use smartalign"
    }) {
        return false;
    }
    ![
        "env",
        "out_dir",
        "cargo_encoded_rustflags",
        "pathsearch",
        "__file__",
        "__?file?__",
        "deftok",
        "strcat",
        "%tok",
        "%line",
        "incbin",
    ]
    .iter()
    .any(|s| memchr::memmem::find(&lower, s.as_bytes()).is_some())
}

// Require literal relative include names. An absolute or computed
// include could name the *old* directory independently of -I.
fn includes(source: &[u8], allowed: &mut BTreeSet<PathBuf>) -> Option<()> {
    for line in source.split(|b| *b == b'\n') {
        if !line
            .windows(7)
            .any(|word| word.eq_ignore_ascii_case(b"include"))
        {
            continue;
        }
        let path = line
            .trim_ascii()
            .strip_prefix(b"%include")?
            .trim_ascii_start()
            .strip_prefix(b"\"")?
            .strip_suffix(b"\"")?;
        if path.is_empty()
            || !path
                .iter()
                .all(|c| c.is_ascii_alphanumeric() || b"_./-".contains(c))
        {
            return None;
        }
        let path = Path::new(OsStr::from_bytes(path));
        if !ordinary(path) {
            return None;
        }
        allowed.insert(path.to_owned());
    }
    Some(())
}

fn assembly_inputs(job: &Job, manifest: &Manifest, out: &Path) -> Option<()> {
    let mut remaining = 4 << 20;
    let mut source = false;
    let mut allowed = BTreeSet::new();
    let slot = out.parent()?.file_name()?.as_bytes();
    for i in &manifest.inputs {
        let State::File(digest, _, _) = &i.state else {
            continue;
        };
        let path = job.roots.join(i.root, &i.path)?;
        if i.root == roots::ABSOLUTE {
            if path == Path::new("/etc/localtime") || path == Path::new("/etc/ld.so.cache") {
                continue;
            }
            if path.starts_with("/lib64")
                || path.starts_with("/lib")
                || path.starts_with("/usr/lib")
                || path.starts_with("/usr/lib64")
            {
                let mut header = [0; 4];
                use std::os::unix::fs::OpenOptionsExt;
                if fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&path)
                    .and_then(|mut f| f.read_exact(&mut header))
                    .is_ok()
                    && &header == b"\x7fELF"
                {
                    continue;
                }
            }
        }
        let data = bytes(&path, digest, &mut remaining)?;
        if !plain_asm(&data) || memchr::memmem::find(&data, slot).is_some() {
            return None;
        }
        if i.root == roots::TARGET {
            if !definitions(std::str::from_utf8(&data).ok()?) {
                return None;
            }
        } else {
            includes(&data, &mut allowed)?;
            source = true;
        }
    }
    for i in &manifest.inputs {
        if i.root == roots::TARGET
            && !host_loader_probe(out, i)
            && matches!(i.state, State::File(..) | State::Absent)
            && !allowed.contains(i.path.strip_prefix(out).ok()?)
        {
            return None;
        }
    }
    source.then_some(())
}

pub(super) fn record_key(
    job: &Job,
    manifest: &Manifest,
    report: &Report,
    ran: &Ran,
) -> Option<Digest> {
    if !ran.success || !ran.stdout.as_ref()?.is_empty() || !ran.stderr.as_ref()?.is_empty() {
        return None;
    }
    let plan = Object::new(job)?;
    let [file] = manifest.outputs.as_slice() else {
        return None;
    };
    if file.root != roots::TARGET
        || file.path != plan.output
        || file.encoding != Encoding::Raw
        || !stock_children(job, report, plan.driver)
    {
        return None;
    }
    let path = job.roots.join(roots::TARGET, &file.path)?;
    let access = report.paths.get(&path)?;
    if !access.created
        || access.kind != crate::observe::Kind::Absent
        || access.link.is_some()
        || access.read
        || access.updated
        || access.executed
        || access.removed
        || access.exclusive_create
        || access.appeared
        || access.tried_removal
        || access.origin.is_some()
        || fs::symlink_metadata(&path).ok()?.nlink() != 1
    {
        return None;
    }
    if plan.driver == Driver::Nasm {
        assembly_inputs(job, manifest, file.path.parent()?)?;
    }
    let mut remaining = 16 << 20;
    let data = bytes(&path, &file.digest, &mut remaining)?;
    // Quiet ELF relocatable objects only. Keep any object that retained
    // its Cargo unit path (including in debug sections) tied to that path.
    if !data.starts_with(b"\x7fELF")
        || data.get(16..18)? != [1, 0]
        || memchr::memmem::find(&data, file.path.parent()?.parent()?.file_name()?.as_bytes())
            .is_some()
    {
        return None;
    }
    plan.compatible(manifest)?;
    Some(plan.key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_loader_probes_allow_only_fixed_unlisted_directories_and_missing_libraries() {
        use crate::manifest::Input;
        let probe = |path: &str, state| Input {
            root: roots::TARGET,
            path: path.into(),
            link: None,
            state,
        };
        for out in [
            "x86_64-unknown-linux-gnu/jato-dev/build/app-1234567890abcdef/out",
            "x86_64-unknown-linux-gnu/jato-dev/build/app/1234567890abcdef/out",
        ] {
            let out = Path::new(out);
            for path in [
                "jato-dev",
                "jato-dev/deps",
                "jato-dev/glibc-hwcaps/x86-64-v3",
            ] {
                assert!(host_loader_probe(
                    out,
                    &probe(path, State::directory(None, 0o755))
                ));
                assert!(!host_loader_probe(
                    out,
                    &probe(path, State::directory(Some([0; 32]), 0o755))
                ));
            }
            for path in [
                "jato-dev/libc.so.6",
                "jato-dev/deps/libc.so.6",
                "jato-dev/deps/glibc-hwcaps/x86-64-v3/libc.so.6",
            ] {
                assert!(
                    host_loader_probe(out, &probe(path, State::Absent)),
                    "{path}"
                );
                assert!(!host_loader_probe(
                    out,
                    &probe(path, State::File([0; 32], 0o644, 1))
                ));
            }
            for path in [
                "jato-dev/deps/other",
                "jato-dev/deps/libc.so.6/other",
                "jato-dev/build/app-1234567890abcdef/out/libc.so.6",
                "jato-dev/deps/glibc-hwcaps/other/libc.so.6",
            ] {
                assert!(
                    !host_loader_probe(out, &probe(path, State::Absent)),
                    "{path}"
                );
            }
            let mut linked = probe("jato-dev/deps/libc.so.6", State::Absent);
            linked.link = Some(b"other".to_vec());
            assert!(!host_loader_probe(out, &linked));
        }
        assert!(!host_loader_probe(
            Path::new("jato-dev/build/app-1234567890abcdef/out"),
            &probe("jato-dev/deps/libc.so.6", State::Absent)
        ));
    }

    #[test]
    fn only_the_unit_identifier_and_an_ordinary_destination_can_move() {
        let a = Path::new("dev/build/example/abc123abc123abcd/out");
        let b = Path::new("dev/build/example/0000000000001234/out");
        assert_eq!(unit(a).unwrap(), unit(b).unwrap());
        for wrong in [
            "dev/build/example/manual/out",
            "dev/build/example/0000000000001234/../out",
            "dev/build/example/abc123abc123abcd/anything",
            "/dev/build/example/abc123abc123abcd/out",
        ] {
            assert!(unit(Path::new(wrong)).is_none(), "{wrong}");
        }
        assert_ne!(
            unit(Path::new("dev/build/a-abc123abc123abcd/out")).unwrap(),
            unit(Path::new("dev/build/b-abc123abc123abcd/out")).unwrap()
        );
    }

    #[test]
    fn native_features_that_can_consume_omitted_inputs_keep_exact_keys() {
        assert!(driver(Path::new("cc")).is_none());
        assert!(!shared_library(Path::new("/etc/ld.so.cache")));
        for lib in ["/project/lib.so.2", "/usr/lib-local/replace.so"] {
            assert!(shared_library(Path::new(lib)));
            assert!(!runtime(Path::new(lib)));
        }
        for flag in [
            "-fplugin=user.so",
            "-specs=project.specs",
            "-MD",
            "-save-temps",
            "-gsplit-dwarf",
            "-fprofile-generate",
            "--coverage",
            "-flto",
            "@args",
            "-E",
        ] {
            assert!(!gcc_arg(flag.as_bytes()), "{flag}");
        }
        for asm in [
            "%defstr value %!NAME",
            "%ifenv foo",
            "%pathsearch name 'x'",
            "db __?FILE?__",
            "%deftok token name",
            "incbin 'input'",
            "%use dynamic",
        ] {
            assert!(!plain_asm(asm.as_bytes()), "{asm}");
        }
        assert!(plain_asm(b"%if x != 0\ndb 17\n%endif"));
        assert!(definitions("%define MY_VALUE 42\n%define prefix example"));
        assert!(!definitions("%define MY_VALUE 42\ndb 17"));
        for s in [
            r#"%include "/old/out/input""#,
            r#"%include "../input""#,
            "%include SOME_NAME",
        ] {
            assert!(
                includes(s.as_bytes(), &mut BTreeSet::new()).is_none(),
                "{s}"
            );
        }
    }
}
