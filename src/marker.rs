//! Whether anything a compilation read could have asked if its package is
//! primary.
//!
//! Cargo sets `CARGO_PRIMARY_PACKAGE` for the packages a command asks for
//! and leaves it out of what it goes by to tell whether a unit is fresh. The
//! compiler lists the variables a source asks for. A procedural macro, or a
//! program it starts, can read this one without a word from the compiler,
//! but it has to name it, and the name stands in something the compilation
//! examined then: in the macro, in a source or an included file that gives it
//! to the macro, in the description of a library whose `macro_rules!` does, or
//! as the name of a file or in a link. Where nothing holds the name, the
//! compiler made what it makes either way.
//!
//! Two things are not seen: code that takes all variables there are, and a
//! name that is put together or unpacked while the macro runs. A variable
//! that a macro reads in such a way is for `JATO_KEY_ENV`, like any other.
use crate::cas::Store;
use crate::manifest::{Input, Manifest, Output, State, own_names};
use crate::observe::{ListedEntry, Stamp, listing_digest};
use crate::roots::{self, Roots};
use crate::scan::Digest;
use crate::stamps::marker_key;
use memchr::memmem;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};

/// What the name is known by in a source, a script or the description of a
/// library. A macro that goes through the variables may well take off
/// `CARGO_` first.
const NAME: &[u8] = b"PRIMARY_PACKAGE";

/// In a program an optimizing compiler can have cut the constant it
/// compares with into pieces of eight or sixteen bytes, the last one over
/// the end of the one before: the middle of the whole name, or the start and
/// the end of what follows `CARGO_`.
const PIECES: [&[u8]; 3] = [b"IMARY_PA", b"PRIMARY_", b"_PACKAGE"];

/// `movk` for the second, third and fourth two bytes of a register, without
/// the bytes and the register. On ARM such a piece is put together that way.
const MOVK: [u32; 3] = [0xf2a0_0000, 0xf2c0_0000, 0xf2e0_0000];

const BLOCK: usize = 512 * 1024;

/// Read from the end of one block again with the next, more than any name
/// looked for is long. Instructions start at multiples of four.
const OVERLAP: usize = 32;

/// A longer file isn't looked through, and what its compiler was told stays
/// a condition.
const LARGEST: u64 = 2 << 30;

/// What `stamps` keeps for a file's contents.
const CLEAN: u8 = 1;
const HOLDS_IT: u8 = 2;

/// Whether nothing this compilation examined holds the marker's name: no file
/// it read, no name in a directory it listed, no link it followed. All of it
/// is looked at where it is here, and counts only as the compilation found it.
/// What was found is kept for every file and listing that has the same.
pub(crate) fn unnamed(manifest: &Manifest, roots: &Roots, store: &mut Store) -> bool {
    let name = memmem::Finder::new(NAME);
    let in_name = |text: &OsStr| name.find(text.as_bytes()).is_some();
    let mut files = Vec::with_capacity(manifest.inputs.len());
    for input in &manifest.inputs {
        let link = input.link.as_deref().unwrap_or_default();
        if in_name(input.path.as_os_str()) || in_name(OsStr::from_bytes(link)) {
            return false;
        }
        let digest = match &input.state {
            State::File(digest, ..) | State::Program(digest, ..) | State::Update(digest, ..) => {
                digest
            }
            State::Dir(Some(names), _) => names,
            // Read, and nothing says any more what was in it.
            State::Replaced => return false,
            _ => continue,
        };
        let Some(path) = roots.join(input.root, &input.path) else {
            return false;
        };
        files.push((input, path, digest));
    }
    none_holds_it(files, manifest, roots, store)
}

/// Whether a program that is no part of a toolchain ran in this compilation:
/// a linker most often.
pub(crate) fn others_ran(manifest: &Manifest, roots: &Roots) -> bool {
    others(manifest, roots).is_none_or(|others| !others.is_empty())
}

/// Whether none of those programs holds the marker's name. A script does if
/// it goes by the variable.
pub(crate) fn others_unnamed(manifest: &Manifest, roots: &Roots, store: &mut Store) -> bool {
    others(manifest, roots).is_some_and(|others| none_holds_it(others, manifest, roots, store))
}

fn others<'a>(
    manifest: &'a Manifest,
    roots: &Roots,
) -> Option<Vec<(&'a Input, PathBuf, &'a Digest)>> {
    let mut found = Vec::new();
    for input in &manifest.inputs {
        let State::Program(digest, ..) = &input.state else {
            continue;
        };
        let path = roots.join(input.root, &input.path)?;
        if !crate::command::is_toolchains_own(&path) {
            found.push((input, path, digest));
        }
    }
    Some(found)
}

fn none_holds_it(
    files: Vec<(&Input, PathBuf, &Digest)>,
    manifest: &Manifest,
    roots: &Roots,
    store: &mut Store,
) -> bool {
    let toolchains = toolchains(files.iter().map(|(_, path, _)| path.as_path()));
    let stamps = store.stamps().clone();
    let known = |digest: &Digest| stamps.get(&marker_key(digest)).map(|said| said[0]);
    let mut unknown = Vec::new();
    for (input, path, digest) in files {
        if toolchains.iter().any(|dir| part_of(&path, dir)) {
            continue;
        }
        match known(digest) {
            Some(CLEAN) => (),
            Some(_) => return false,
            None => unknown.push((input, path, digest)),
        }
    }
    let mut unnamed = true;
    let mut files = unknown.iter();
    crate::parallel::in_order(
        unknown.len(),
        threads(&unknown),
        unknown.len(),
        |at| {
            let (input, path, digest) = &unknown[at];
            // Another compilation may have come by since.
            match known(digest) {
                Some(said) => Ok((As::Known, said != CLEAN)),
                None if matches!(input.state, State::Dir(..)) => {
                    let (names, named) = look_at_names(input, path, manifest, roots)?;
                    Ok((As::Listed(names), named))
                }
                None => look(path).map(|(stamp, named)| (As::Read(stamp), named)),
            }
        },
        |looked: io::Result<(As, bool)>| {
            let Some((input, path, digest)) = files.next() else {
                return;
            };
            let Ok((found, named)) = looked else {
                unnamed = false;
                return;
            };
            let the_same = match found {
                As::Known => {
                    unnamed &= !named;
                    return;
                }
                As::Listed(names) => names == **digest,
                As::Read(stamp) => input
                    .contents(path, stamp, roots, store)
                    .is_ok_and(|now| now == **digest),
            };
            if the_same {
                let mut said = [0; 32];
                said[0] = if named { HOLDS_IT } else { CLEAN };
                stamps.put(&marker_key(digest), said);
            }
            unnamed &= the_same && !named;
        },
    );
    unnamed
}

/// How a file or a directory was found when it was looked at.
enum As {
    Known,
    Listed(Digest),
    Read(Stamp),
}

/// The names in a directory as a lookup compares them, and whether one of
/// them holds the marker's.
fn look_at_names(
    input: &Input,
    path: &Path,
    manifest: &Manifest,
    roots: &Roots,
) -> io::Result<(Digest, bool)> {
    let outputs = (manifest.outputs.iter()).map(|out| (out.root, out.path.as_path()));
    let own = own_names((input.root, &input.path), path, outputs, roots);
    let marker = memmem::Finder::new(NAME);
    let (mut names, mut named) = (Vec::new(), false);
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if own.binary_search(&name).is_err() {
            named |= marker.find(name.as_bytes()).is_some();
            names.push(ListedEntry::read(&entry, name)?);
        }
    }
    Ok((listing_digest(names), named))
}

/// Start threads only for what takes a while: a target directory's
/// descriptions of libraries are some gigabytes the first time.
fn threads(files: &[(&Input, PathBuf, &Digest)]) -> usize {
    if files.len() < 2 {
        return 1;
    }
    let bytes: u64 = files
        .iter()
        .filter_map(|(_, path, _)| path.metadata().ok())
        .map(|meta| meta.len())
        .sum();
    if bytes < 32 << 20 {
        return 1;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

/// The directories of the toolchains that compiled, each told by the library
/// that is the compiler. A compiler that is started by its own name, without
/// rustup in front of it, has the loader look for that library from where the
/// program is, as `bin/../lib`, and names its other files without the detour.
fn toolchains<'a>(files: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for path in files {
        let compiler = path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("librustc_driver-") && name.ends_with(".so"));
        if compiler
            && let Some(lib) = path.parent()
            && lib.file_name() == Some(OsStr::new("lib"))
            && let Some(dir) = lib.parent()
        {
            let bin = (dir.components().next_back() == Some(Component::ParentDir))
                .then(|| dir.parent())
                .flatten()
                .filter(|bin| bin.file_name() == Some(OsStr::new("bin")));
            for dir in [Some(dir), bin.and_then(Path::parent)] {
                if let Some(dir) = dir
                    && !found.iter().any(|known| known == dir)
                {
                    found.push(dir.to_owned());
                }
            }
        }
    }
    found
}

/// Whether a file is one of a toolchain's own that holds the name for
/// another reason than going by the variable: rustc for its help texts,
/// Cargo to set it, Clippy's driver for `--no-deps`, which whoever asks here
/// has ruled out. Other programs there, such as Miri's driver, go by it.
fn part_of(path: &Path, toolchain: &Path) -> bool {
    path.strip_prefix(toolchain).is_ok_and(|rest| {
        rest.starts_with("lib")
            || ["bin/rustc", "bin/clippy-driver", "bin/cargo"]
                .iter()
                .any(|own| rest == Path::new(own))
    })
}

fn look(path: &Path) -> io::Result<(Stamp, bool)> {
    let file = File::open(path)?;
    let before = file.metadata()?;
    if !before.is_file() || before.len() > LARGEST {
        return Err(io::Error::other("not a file to look through"));
    }
    let named = names_it(&file, before.len())?;
    let after = Stamp::of(&file.metadata()?);
    if !Stamp::of(&before).same_contents(&after) {
        return Err(io::Error::other("file changed while it was read"));
    }
    Ok((after, named))
}

fn names_it(file: &File, len: u64) -> io::Result<bool> {
    let mut head = [0; 20];
    let read = read_up_to(file, &mut head, 0)?;
    let head = &head[..read];
    if head.starts_with(b"\x7fELF") {
        let machine = head.get(18..20);
        let arm = machine == Some(&libc::EM_AARCH64.to_le_bytes());
        // How another machine puts a constant together nobody looked at.
        if !arm && machine != Some(&libc::EM_X86_64.to_le_bytes()) {
            return Ok(true);
        }
        return in_program(file, len, arm);
    }
    // Of a Rust library's archive the compiler reads the description. The
    // code beside it is the linker's.
    let part = if head.starts_with(b"!<arch>\n") {
        description(file, len)?
    } else {
        None
    };
    let (from, to) = part.unwrap_or((0, len));
    let name = memmem::Finder::new(NAME);
    let mut found = false;
    blocks(file, from, to, |block| {
        found = name.find(block).is_some();
        found
    })?;
    Ok(found)
}

fn in_program(file: &File, len: u64, arm: bool) -> io::Result<bool> {
    let pieces = PIECES.map(memmem::Finder::new);
    let mut whole = [false; 3];
    let mut put_together = [[false; 3]; 3];
    // A Rust library that is linked like one of C, and is no macro, can
    // hold a `macro_rules!` in its description, which is packed there.
    let library = memmem::Finder::new(b"rust_metadata_");
    let of_macros = memmem::Finder::new(b"rustc_proc_macro_decls_");
    let (mut is_library, mut is_of_macros) = (false, false);
    let named = |whole: &[bool; 3], put_together: &[[bool; 3]; 3]| {
        let has = |piece: usize| whole[piece] || put_together[piece].iter().all(|part| *part);
        has(0) || (has(1) && has(2))
    };
    blocks(file, 0, len, |block| {
        for (piece, found) in pieces.iter().zip(&mut whole) {
            *found = *found || piece.find(block).is_some();
        }
        if arm {
            put_together_on_arm(block, &mut put_together);
        }
        is_library = is_library || library.find(block).is_some();
        is_of_macros = is_of_macros || of_macros.find(block).is_some();
        named(&whole, &put_together)
    })?;
    Ok(named(&whole, &put_together) || (is_library && !is_of_macros))
}

fn put_together_on_arm(block: &[u8], found: &mut [[bool; 3]; 3]) {
    for word in block.as_chunks::<4>().0 {
        let word = u32::from_le_bytes(*word);
        let Some(at) = MOVK.iter().position(|movk| word & 0xffe0_0000 == *movk) else {
            continue;
        };
        let bytes = ((word >> 5) as u16).to_le_bytes();
        for (piece, found) in PIECES.iter().zip(&mut *found) {
            found[at] |= piece[at * 2 + 2..at * 2 + 4] == bytes;
        }
    }
}

/// Give `each` the bytes from `from` to `to`, some at a time, until it says
/// that it has seen enough.
fn blocks(file: &File, from: u64, to: u64, mut each: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
    thread_local! {
        static BUFFER: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    BUFFER.with(|buffer| {
        let buffer = &mut *buffer.borrow_mut();
        buffer.resize(BLOCK, 0);
        let mut at = from;
        loop {
            let want = (to - at).min(BLOCK as u64) as usize;
            let block = &mut buffer[..want];
            if read_up_to(file, block, at)? < want {
                return Err(io::Error::other("file changed while it was read"));
            }
            if each(block) || at + want as u64 >= to {
                return Ok(());
            }
            at += (want - OVERLAP) as u64;
        }
    })
}

fn read_up_to(file: &File, buffer: &mut [u8], at: u64) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], at + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Where the archive of a Rust library holds the library's description.
fn description(file: &File, len: u64) -> io::Result<Option<(u64, u64)>> {
    let mut at = 8;
    let mut header = [0; 60];
    while at + 60 <= len {
        if read_up_to(file, &mut header, at)? < 60 || &header[58..] != b"`\n" {
            return Ok(None);
        }
        let size = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|size| size.trim().parse::<u64>().ok());
        let Some(end) = size.and_then(|size| (at + 60).checked_add(size)) else {
            return Ok(None);
        };
        if end > len {
            return Ok(None);
        }
        if header[..16].trim_ascii_end() == b"lib.rmeta/" {
            return Ok(Some((at + 60, end)));
        }
        at = end + end % 2;
    }
    Ok(None)
}

/// Whether an argument or a variable of a command holds the name: a macro
/// can be told there what to ask for.
pub(crate) fn mentioned<'a>(mut texts: impl Iterator<Item = &'a OsStr>) -> bool {
    let name = memmem::Finder::new(NAME);
    texts.any(|text| name.find(text.as_bytes()).is_some())
}

/// Whether the marker is among the variables a source asked for, by the list
/// the compiler wrote.
pub(crate) fn listed(dep_info: &[u8]) -> bool {
    dep_info
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"# env-dep:"))
        .filter_map(|line| line.strip_prefix(crate::manifest::PRIMARY_PACKAGE))
        .any(|rest| matches!(rest.first(), None | Some(b'=' | b'\r')))
}

/// The list among the outputs of a compilation, where there is one.
pub(crate) fn dep_info(manifest: &Manifest) -> Option<&Output> {
    let mut lists = manifest
        .outputs
        .iter()
        .filter(|out| out.root == roots::TARGET && out.path.extension() == Some(OsStr::new("d")));
    lists.next().filter(|_| lists.next().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holds(bytes: &[u8]) -> bool {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("read");
        std::fs::write(&path, bytes).unwrap();
        look(&path).unwrap().1
    }

    fn member(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut member = format!("{name:<16}{:<32}{:<10}`\n", "0", contents.len()).into_bytes();
        member.extend(contents);
        if contents.len() % 2 == 1 {
            member.push(b'\n');
        }
        member
    }

    #[test]
    fn the_name_is_found_in_what_a_compiler_reads() {
        assert!(!holds(b""));
        assert!(!holds(b"env!(\"CARGO_PKG_NAME\")"));
        assert!(holds(b"env!(\"CARGO_PRIMARY_PACKAGE\")"));
        assert!(holds(
            b"strip_prefix(\"CARGO_\") == Some(\"PRIMARY_PACKAGE\")"
        ));
        // Wherever it stands to the blocks the file is read in.
        for at in BLOCK - 40..BLOCK + 10 {
            let mut long = vec![b' '; BLOCK + 100];
            long[at..at + NAME.len()].copy_from_slice(NAME);
            assert!(holds(&long), "{at}");
            assert!(!holds(&long[..at + NAME.len() - 1]), "{at}");
        }
    }

    /// A name can be handed to a macro in more ways than in a file it reads.
    #[test]
    fn the_name_is_found_in_what_a_compiler_is_shown() {
        use crate::manifest::PRIMARY_PACKAGE;
        let temp = tempfile::tempdir().unwrap();
        let marker = OsStr::from_bytes(PRIMARY_PACKAGE);
        let mut store = Store::open_at(temp.path().join("cache")).unwrap();
        let work = temp.path().join("work");
        let roots = Roots {
            work: Some(roots::Root::at(work.clone())),
            target: None,
        };
        std::fs::create_dir_all(work.join("names")).unwrap();
        std::fs::write(work.join("names/other"), b"quiet").unwrap();
        let input = |path: &str, link: Option<&[u8]>, state: State| Input {
            root: roots::WORK,
            path: path.into(),
            link: link.map(<[u8]>::to_vec),
            state,
        };
        let listing = |names: &[&str]| {
            let names = names.iter().map(|name| ListedEntry {
                name: (*name).into(),
                kind: libc::DT_REG,
            });
            State::directory(Some(listing_digest(names.collect())), 0o755)
        };
        let mut unnamed = |inputs: Vec<Input>| {
            let manifest = Manifest {
                inputs,
                ..Manifest::default()
            };
            super::unnamed(&manifest, &roots, &mut store)
        };
        assert!(unnamed(vec![
            input("names", None, listing(&["other"])),
            input("gone", None, State::Absent),
        ]));
        // What was asked about, and where a link leads.
        let name = format!("names/{}", marker.display());
        assert!(!unnamed(vec![input(&name, None, State::Absent)]));
        assert!(!unnamed(vec![input(
            "link",
            Some(PRIMARY_PACKAGE),
            State::Absent
        )]));
        // A directory that was listed, now and when its names are known.
        std::fs::write(work.join(&name), b"").unwrap();
        for _ in 0..2 {
            assert!(!unnamed(vec![input(
                "names",
                None,
                listing(&["other", "CARGO_PRIMARY_PACKAGE"])
            )]));
        }
        // One that has other names than the compiler was shown says nothing,
        // unless they were looked at when they were these.
        assert!(!unnamed(vec![input("names", None, listing(&["third"]))]));
        assert!(unnamed(vec![input("names", None, listing(&["other"]))]));
        // One nobody listed is a name like any other.
        assert!(unnamed(vec![input(
            "names",
            None,
            State::directory(None, 0o755)
        )]));
    }

    /// rustup says where the libraries are, and the loader finds the
    /// compiler's there. Without it the loader goes by the program's place.
    #[test]
    fn a_toolchain_is_known_by_either_way_to_its_compiler() {
        let library = "librustc_driver-0123456789abcdef.so";
        for way in ["lib", "bin/../lib"] {
            let dirs = toolchains(
                [Path::new("/tools/one").join(way).join(library)]
                    .iter()
                    .map(PathBuf::as_path),
            );
            let of_it = |path: &str| {
                let path = Path::new("/tools/one").join(path);
                dirs.iter().any(|dir| part_of(&path, dir))
            };
            for path in [
                &format!("{way}/{library}"),
                "bin/rustc",
                "lib/rustlib/x86_64-unknown-linux-gnu/lib/libstd-0123456789abcdef.so",
            ] {
                assert!(of_it(path), "{way}: {path}");
            }
            assert!(!of_it("bin/miri"), "{way}");
            assert!(!of_it("../two/lib/other.so"), "{way}");
        }
        // Neither a library in another place nor another detour says so.
        for path in ["/tools/one/lib64", "/tools/one/other/../lib"] {
            let dirs = toolchains([Path::new(path).join(library)].iter().map(PathBuf::as_path));
            assert!(
                !dirs.iter().any(|dir| dir == Path::new("/tools/one")),
                "{path}"
            );
        }
    }

    /// An argument or a variable can hold it as well.
    #[test]
    fn the_name_is_found_in_what_a_command_says() {
        let said = |texts: &[&str]| mentioned(texts.iter().map(OsStr::new));
        assert!(!said(&[]));
        assert!(!said(&["--cfg", "feature=\"primary\"", "PRIMARY"]));
        assert!(said(&["--cfg", "ask=\"CARGO_PRIMARY_PACKAGE\""]));
        assert!(said(&["a", "PRIMARY_PACKAGE"]));
    }

    #[test]
    fn of_a_library_the_description_counts() {
        let archive = |members: &[Vec<u8>]| [b"!<arch>\n".to_vec(), members.concat()].concat();
        let (code, other) = (
            member("a.o/", b"CARGO_PRIMARY_PACKAGE"),
            member("b.o/", b"x"),
        );
        let quiet = member("lib.rmeta/", b"rust, and no more");
        let named = member("lib.rmeta/", b"rust, and CARGO_PRIMARY_PACKAGE");
        assert!(!holds(&archive(&[
            other.clone(),
            quiet.clone(),
            code.clone()
        ])));
        assert!(!holds(&archive(&[code.clone(), quiet.clone()])));
        assert!(holds(&archive(&[other.clone(), named])));
        // One of C, and one that breaks off before its description.
        assert!(holds(&archive(&[other.clone(), code.clone()])));
        let whole = archive(&[code, quiet]);
        assert!(holds(&whole[..whole.len() - 4]));
    }

    #[test]
    fn a_program_can_hold_the_name_in_pieces() {
        let program = |machine: u16, rest: &[u8]| {
            let mut elf = b"\x7fELF".to_vec();
            elf.resize(18, 0);
            elf.extend(machine.to_le_bytes());
            elf.extend(rest);
            elf
        };
        let x86 = |rest: &[u8]| holds(&program(62, rest));
        assert!(!x86(b"CARGO_PKG_NAME"));
        // Nobody looked at how another machine does it.
        assert!(holds(&program(243, b"CARGO_PKG_NAME")));
        assert!(holds(b"\x7fELF"));
        assert!(x86(b"CARGO_PRIMARY_PACKAGE"));
        assert!(x86(b"CARGO_PR....IMARY_PA...._PACKAGE"));
        assert!(x86(b"_PACKAGE....PRIMARY_"));
        assert!(!x86(b"PRIMARY_KEY"));
        assert!(!x86(b"THE_PACKAGE"));
        // The description of a library linked like one of C is packed.
        assert!(x86(b"rust_metadata_0123"));
        assert!(!x86(b"rust_metadata_0123 rustc_proc_macro_decls_0123"));
        // Two bytes at a time, in instructions, each into its place.
        let movk = |place: u32, bytes: &[u8; 2], register: u32| {
            (0xf280_0000 | place << 21 | u32::from(u16::from_le_bytes(*bytes)) << 5 | register)
                .to_le_bytes()
        };
        let put = |piece: &[u8], register: u32| {
            [
                (0xd280_0000 | u32::from(u16::from_le_bytes([piece[0], piece[1]])) << 5 | register)
                    .to_le_bytes(),
                movk(1, &[piece[2], piece[3]], register),
                movk(2, &[piece[4], piece[5]], register),
                movk(3, &[piece[6], piece[7]], register),
            ]
            .concat()
        };
        for register in [0, 8, 28] {
            let whole = [put(b"CARGO_PR", 9), put(b"IMARY_PA", register)].concat();
            assert!(holds(&program(183, &whole)));
            assert!(!x86(&whole));
            let rest = [put(b"PRIMARY_", register), put(b"_PACKAGE", 3)].concat();
            assert!(holds(&program(183, &rest)));
            assert!(!holds(&program(183, &put(b"PRIMARY_", register))));
            assert!(!holds(&program(183, &put(b"PRIMARY ", register))));
        }
    }

    #[test]
    fn a_toolchain_is_told_by_its_compiler() {
        let read = [
            "/kept/stable/lib/librustc_driver-0123.so",
            "/kept/stable/bin/cargo-miri",
            "/elsewhere/librustc_driver-0123.so",
        ];
        let found = toolchains(read.iter().map(Path::new));
        assert_eq!(found, [Path::new("/kept/stable")]);
        for (path, own) in [
            ("/kept/stable/lib/librustc_driver-0123.so", true),
            ("/kept/stable/lib/rustlib/x/lib/libstd-0.rlib", true),
            ("/kept/stable/bin/rustc", true),
            ("/kept/stable/bin/clippy-driver", true),
            ("/kept/stable/bin/cargo", true),
            ("/kept/stable/bin/miri", false),
            ("/kept/stable/bin/cargo/x", false),
            ("/kept/nightly/bin/rustc", false),
        ] {
            assert_eq!(part_of(Path::new(path), &found[0]), own, "{path}");
        }
    }

    #[test]
    fn a_source_is_known_to_have_asked_by_the_compilers_list() {
        assert!(listed(b"a: b\n\n# env-dep:CARGO_PRIMARY_PACKAGE\n"));
        assert!(listed(
            b"# env-dep:OUT_DIR=/x\n# env-dep:CARGO_PRIMARY_PACKAGE=1"
        ));
        assert!(!listed(
            b"a: CARGO_PRIMARY_PACKAGE\n# env-dep:CARGO_PRIMARY_PACKAGES=1\n"
        ));
        assert!(!listed(b""));
    }

    /// What was found counts for the contents that were looked through. A
    /// file that is another by now says nothing of the one that was read.
    #[test]
    fn only_what_the_compiler_read_is_looked_through() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::at(temp.path().join("cache")).unwrap();
        let roots = Roots::default();
        let (read, macros) = (temp.path().join("read"), temp.path().join("macros"));
        let input = |path: &Path| Input {
            root: roots::ABSOLUTE,
            path: path.to_owned(),
            link: None,
            state: State::File(
                *blake3::hash(&std::fs::read(path).unwrap()).as_bytes(),
                0o644,
                1,
            ),
        };
        std::fs::write(&read, "one").unwrap();
        std::fs::write(&macros, "two").unwrap();
        let mut manifest = Manifest {
            inputs: vec![input(&read), input(&macros)],
            ..Default::default()
        };
        assert!(unnamed(&manifest, &roots, &mut store));
        // It is another file now, and what is known of the first still holds.
        std::fs::write(&read, "CARGO_PRIMARY_PACKAGE").unwrap();
        assert!(unnamed(&manifest, &roots, &mut store));
        manifest.inputs[0] = input(&read);
        for _ in 0..2 {
            assert!(!unnamed(&manifest, &roots, &mut store));
        }
        std::fs::write(&read, "three").unwrap();
        manifest.inputs[0] = input(&read);
        std::fs::write(&read, "four").unwrap();
        assert!(!unnamed(&manifest, &roots, &mut store));
        std::fs::remove_file(&read).unwrap();
        assert!(!unnamed(&manifest, &roots, &mut store));
        manifest.inputs[0].state = State::Replaced;
        assert!(!unnamed(&manifest, &roots, &mut store));
        manifest.inputs.remove(0);
        assert!(unnamed(&manifest, &roots, &mut store));
    }
}
