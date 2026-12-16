//! Read a file once to learn its digest and whether it names a directory
//! that would make it wrong to use anywhere else.
use crate::observe::Stamp;
use memchr::memmem::Finder;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub type Digest = [u8; 32];

const BLOCK: usize = 512 * 1024;

thread_local! {
    static DIGEST_BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A byte that can continue a file name. A directory's path followed by one
/// of these is the path of something else: `/a/src` does not occur in
/// `/a/src-old/x`.
fn continues_name(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+' | b'@' | b'~')
}

/// In text, whether `needle`, a directory path, occurs in `haystack` as that
/// directory or as the start of a path beneath it.
pub fn names_path(haystack: &[u8], needle: &[u8]) -> bool {
    let finder = Finder::new(needle);
    let mut from = 0;
    while let Some(at) = finder.find(&haystack[from..]) {
        let end = from + at + needle.len();
        if haystack.get(end).is_none_or(|b| !continues_name(*b)) {
            return true;
        }
        from += at + 1;
    }
    false
}

/// The digest and length of an open file, and for each needle whether the
/// file names that path. Memory use does not depend on the file's size.
pub fn digest_open(file: &mut File, needles: &[&[u8]]) -> io::Result<(Digest, u64, Vec<bool>)> {
    DIGEST_BUF.with(|cell| {
        let mut guard = cell.borrow_mut();
        digest_open_with(file, needles, &mut guard)
    })
}

pub fn digest_open_with(
    file: &mut File,
    needles: &[&[u8]],
    buffer: &mut Vec<u8>,
) -> io::Result<(Digest, u64, Vec<bool>)> {
    digest_and_copy(file, needles, buffer, |_| Ok(()))
}

/// Hash and scan the same bytes we send to storage. The overlap needed to
/// recognize paths across blocks never goes into the sink or the digest.
pub(crate) fn digest_and_copy(
    file: &mut File,
    needles: &[&[u8]],
    buffer: &mut Vec<u8>,
    mut copy: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<(Digest, u64, Vec<bool>)> {
    // Match literal bytes in opaque outputs. The next byte can
    // belong to an adjacent, length-delimited string.
    let paths = Paths::new(needles);
    let keep = paths.overlap;
    let mut found = vec![false; needles.len()];
    let want = keep + BLOCK;
    if buffer.len() < want {
        buffer.resize(want, 0);
    }
    let buf = &mut buffer[..want];
    let mut hasher = blake3::Hasher::new();
    let mut carried = 0;
    let mut length = 0u64;
    loop {
        let mut filled = carried;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e),
            }
        }
        let end = filled < buf.len();
        if filled > carried {
            copy(&buf[carried..filled])?;
            hasher.update(&buf[carried..filled]);
        }
        length += (filled - carried) as u64;
        let data = &buf[..filled];
        paths.scan(data, &mut found);
        if end {
            break;
        }
        carried = keep.min(filled);
        buf.copy_within(filled - carried..filled, 0);
    }
    Ok((*hasher.finalize().as_bytes(), length, found))
}

/// A path can start in one read and end in another. Keep at most one
/// path length minus one byte at either end of each reader's range.
/// Use the very bytes that went into the hash, even across a split.
struct Paths<'a> {
    finders: Vec<Finder<'a>>,
    overlap: usize,
}

impl<'a> Paths<'a> {
    fn new(needles: &[&'a [u8]]) -> Self {
        Self {
            finders: needles.iter().copied().map(Finder::new).collect(),
            overlap: needles
                .iter()
                .map(|p| p.len())
                .max()
                .unwrap_or(0)
                .saturating_sub(1),
        }
    }
    fn scan(&self, data: &[u8], found: &mut [bool]) {
        for (finder, hit) in self.finders.iter().zip(found) {
            if !*hit {
                *hit = finder.find(data).is_some();
            }
        }
    }
}

struct Range {
    hash: Digest,
    found: Vec<bool>,
    first: Vec<u8>,
    last: Vec<u8>,
}

impl Range {
    fn join(mut self, right: Self, paths: &Paths<'_>, hash: Digest) -> Self {
        self.hash = hash;
        if self.found.is_empty() {
            return self;
        }
        for (left, hit) in self.found.iter_mut().zip(right.found) {
            *left |= hit;
        }
        let mut middle = self.last;
        middle.extend_from_slice(&right.first);
        paths.scan(&middle, &mut self.found);
        let keep = paths.overlap;
        if self.first.len() < keep {
            self.first = middle[..keep.min(middle.len())].to_vec();
        }
        self.last = if right.last.len() < keep {
            middle[middle.len().saturating_sub(keep)..].to_vec()
        } else {
            right.last
        };
        self
    }
}

/// Use BLAKE3's own tree boundaries for large, plain input files. Only
/// the root merge produces the file digest. Every leaf starts on a
/// chunk boundary and sees the original file offset, including the
/// possibly short final chunk. All workers share the open descriptor.
fn digest_range(
    file: &File,
    start: u64,
    len: u64,
    workers: usize,
    root: bool,
    paths: &Paths<'_>,
) -> io::Result<Range> {
    use blake3::hazmat::{self, HasherExt, Mode};
    use std::os::unix::fs::FileExt;
    if workers > 1 && len > blake3::CHUNK_LEN as u64 {
        let left = hazmat::left_subtree_len(len);
        let half = workers / 2;
        // A file just over a power of two has a short final subtree.
        // Hash that tail here so all readers can share the long subtree.
        let (a, b) = if len - left < left / workers as u64 {
            let tail = digest_range(file, start + left, len - left, 1, false, paths)?;
            (
                digest_range(file, start, left, workers, false, paths)?,
                tail,
            )
        } else {
            std::thread::scope(|s| -> io::Result<_> {
                let child = std::thread::Builder::new().spawn_scoped(s, || {
                    digest_range(file, start, left, workers - half, false, paths)
                });
                let b = digest_range(file, start + left, len - left, half, false, paths);
                let a = match child {
                    Ok(thread) => thread
                        .join()
                        .map_err(|_| io::Error::other("hash worker panicked"))??,
                    Err(_) => digest_range(file, start, left, 1, false, paths)?,
                };
                Ok((a, b?))
            })?
        };
        let hash = if root {
            *hazmat::merge_subtrees_root(&a.hash, &b.hash, Mode::Hash).as_bytes()
        } else {
            hazmat::merge_subtrees_non_root(&a.hash, &b.hash, Mode::Hash)
        };
        return Ok(a.join(b, paths, hash));
    }
    let mut hasher = blake3::Hasher::new();
    hasher.set_input_offset(start);
    let mut buf = vec![0; BLOCK + paths.overlap];
    let mut pos = 0;
    let mut carried = 0;
    let mut first = Vec::new();
    let mut found = vec![false; paths.finders.len()];
    while pos < len {
        let take = (len - pos).min(BLOCK as u64) as usize;
        let filled = carried + take;
        let fresh = &mut buf[carried..filled];
        file.read_exact_at(fresh, start + pos)?;
        hasher.update(fresh);
        if !found.is_empty() {
            if pos == 0 {
                first.extend_from_slice(&fresh[..paths.overlap.min(take)]);
            }
            paths.scan(&buf[..filled], &mut found);
            carried = paths.overlap.min(filled);
            buf.copy_within(filled - carried..filled, 0);
        }
        pos += take as u64;
    }
    let hash = if root {
        *hasher.finalize().as_bytes()
    } else {
        hasher.finalize_non_root()
    };
    Ok(Range {
        hash,
        found,
        first,
        last: buf[..carried].to_vec(),
    })
}

const PARALLEL_INPUT: u64 = 32 << 20;

fn large_input(
    file: &File,
    len: u64,
    needles: &[&[u8]],
) -> Option<io::Result<(Digest, u64, Vec<bool>)>> {
    use std::os::unix::fs::FileExt;
    // Parallel manifest checks already have workers. Let only one file
    // at a time enlist extra workers and join them before returning.
    static ACTIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ACTIVE.try_lock().ok()?;
    let workers = std::thread::available_parallelism().ok()?.get().min(4);
    if workers == 1 {
        return None;
    }
    let paths = Paths::new(needles);
    if paths.overlap > BLOCK {
        return None;
    }
    Some(
        digest_range(file, 0, len, workers, true, &paths).and_then(|range| {
            if file.read_at(&mut [0], len)? != 0 {
                return Err(io::Error::other("file changed while it was read"));
            }
            Ok((range.hash, len, range.found))
        }),
    )
}

/// Scan a whole file just opened or cloned. Unlike digest_open_with,
/// callers never rely on the final seek position.
pub fn digest_whole(
    file: &mut File,
    len: u64,
    needles: &[&[u8]],
    buf: &mut Vec<u8>,
) -> io::Result<(Digest, u64, Vec<bool>)> {
    if len >= PARALLEL_INPUT
        && let Some(result) = large_input(file, len, needles)
    {
        return result;
    }
    digest_open_with(file, needles, buf)
}

/// The digest of a regular file, with the stamp that identifies the state
/// that was read.
pub fn digest_file(path: &Path, needles: &[&[u8]]) -> io::Result<(Digest, Stamp, Vec<bool>)> {
    let mut file = File::open(path)?;
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let (digest, length, found) = DIGEST_BUF
        .with(|cell| digest_whole(&mut file, before.len(), needles, &mut cell.borrow_mut()))?;
    let stamp = Stamp::of(&file.metadata()?);
    if !Stamp::of(&before).same_contents(&stamp) || length != stamp.size {
        return Err(io::Error::other("file changed while it was read"));
    }
    Ok((digest, stamp, found))
}

/// The program the kernel loads to run this file, which no system call of
/// the command names: a script's interpreter or an executable's loader.
#[derive(Debug, PartialEq)]
pub enum Interpreter {
    Script(PathBuf),
    Loader(PathBuf),
}

pub fn interpreter(path: &Path) -> anyhow::Result<Option<Interpreter>> {
    use object::{Endianness, elf};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    anyhow::ensure!(file.metadata()?.is_file(), "expected an executable file");
    let mut buf = [0; 4096];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) => return Err(e.into()),
        }
    }
    let head = &buf[..filled];
    if let Some(line) = head.strip_prefix(b"#!") {
        let line = line
            .split(|b| matches!(b, b'\n' | 0))
            .next()
            .unwrap_or_default();
        let name = line
            .split(|b| matches!(b, b' ' | b'\t'))
            .find(|part| !part.is_empty());
        return Ok(name.map(|name| Interpreter::Script(std::ffi::OsStr::from_bytes(name).into())));
    }
    if !head.starts_with(&elf::ELFMAG) {
        return Ok(None);
    }
    match head.get(4) {
        Some(&elf::ELFCLASS32) => elf_interpreter::<elf::FileHeader32<Endianness>>(head, file),
        Some(&elf::ELFCLASS64) => elf_interpreter::<elf::FileHeader64<Endianness>>(head, file),
        _ => anyhow::bail!("unknown ELF class"),
    }
}

/// Linux reads the program headers and PT_INTERP by file offset. Most fit
/// in the initial block, but either may be several MiB into an executable.
fn elf_interpreter<Elf: object::read::elf::FileHeader>(
    head: &[u8],
    file: File,
) -> anyhow::Result<Option<Interpreter>> {
    use object::read::{ReadCache, elf::ProgramHeader};
    use std::os::unix::ffi::OsStrExt;
    let header = Elf::parse(head)?;
    let endian = header.endian()?;
    let size = usize::from(header.e_phnum(endian)) * size_of::<Elf::ProgramHeader>();
    anyhow::ensure!(
        (1..=65536).contains(&size) && header.e_phoff(endian).into() != 0,
        "invalid ELF program header table"
    );
    let rest = ReadCache::new(file);
    let headers = header
        .program_headers(endian, head)
        .or_else(|_| header.program_headers(endian, &rest))?;
    for segment in headers {
        if segment.p_type(endian) == object::elf::PT_INTERP {
            anyhow::ensure!(
                (2..=libc::PATH_MAX as u64).contains(&segment.p_filesz(endian).into()),
                "invalid ELF interpreter length"
            );
            let bytes = segment
                .data(endian, head)
                .or_else(|_| segment.data(endian, &rest))
                .map_err(|_| anyhow::anyhow!("truncated ELF interpreter"))?;
            anyhow::ensure!(
                bytes.last() == Some(&0) && bytes[0] != 0,
                "invalid ELF interpreter name"
            );
            let name = std::ffi::CStr::from_bytes_until_nul(bytes)?;
            return Ok(Some(Interpreter::Loader(
                std::ffi::OsStr::from_bytes(name.to_bytes()).into(),
            )));
        }
    }
    Ok(None)
}

/// If `name` is an incremental rustc CGU object inside an `.rlib`
/// (`<crate>-<hash>.<cgu>.<session>.rcgu.o`), return its session-independent
/// form (`<crate>-<hash>.<cgu>.rcgu.o`). Non-incremental names (`-cgu.0.rcgu.o`)
/// are already deterministic and return `None`.
fn normalized_rcgu_name(name: &[u8]) -> Option<Vec<u8>> {
    let stem = name.strip_suffix(b".rcgu.o")?;
    let dot = stem.iter().rposition(|&b| b == b'.')?;
    let prefix = &stem[..dot];
    let suffix = &stem[dot + 1..];
    if suffix.is_empty()
        || !suffix.iter().all(u8::is_ascii_alphanumeric)
        || prefix.ends_with(b"-cgu")
    {
        return None;
    }
    let mut out = Vec::with_capacity(prefix.len() + 7);
    out.extend_from_slice(prefix);
    out.extend_from_slice(b".rcgu.o");
    Some(out)
}

/// Normalize the `.rmeta-link` ELF object inside a rustc `.rlib` by
/// extracting its `.note.gnu.property` and `.rmeta-link` sections and
/// replacing only the exact `.rcgu.o` member names from this archive
/// (and their immediate length prefix) with their session-independent forms.
/// Returns `None` if the ELF contains any unexpected sections or symbols.
fn normalized_rmeta_link(bytes: &[u8], renames: &[(Vec<u8>, Vec<u8>)]) -> Option<Vec<u8>> {
    if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
        return None;
    }
    let word = |at: usize, len: usize| -> Option<usize> {
        let slice = bytes.get(at..at + len)?;
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(slice);
        usize::try_from(u64::from_le_bytes(buf)).ok()
    };
    let shoff = word(40, 8)?;
    let shentsize = word(58, 2)?;
    let shnum = word(60, 2)?;
    let shstrndx = word(62, 2)?;
    if shentsize < 64 || shnum == 0 || shstrndx >= shnum {
        return None;
    }
    let shstr_hdr = shoff.checked_add(shstrndx.checked_mul(shentsize)?)?;
    let shstr_off = word(shstr_hdr + 24, 8)?;
    let shstr_len = word(shstr_hdr + 32, 8)?;
    let shstr = bytes.get(shstr_off..shstr_off.checked_add(shstr_len)?)?;

    let mut link_sec: Option<&[u8]> = None;
    let mut note_sec: Option<&[u8]> = None;
    for i in 0..shnum {
        let hdr = shoff.checked_add(i.checked_mul(shentsize)?)?;
        let name_off = word(hdr, 4)?;
        let rest = shstr.get(name_off..)?;
        let name = &rest[..memchr::memchr(0, rest).unwrap_or(rest.len())];
        let sec_off = word(hdr + 24, 8)?;
        let sec_len = word(hdr + 32, 8)?;
        match name {
            b"" | b".strtab" | b".shstrtab" => (),
            b".symtab" => {
                // Only the null symbol entry (24 bytes) is expected.
                if sec_len > 24 {
                    return None;
                }
            }
            b".note.gnu.property" => {
                note_sec = Some(bytes.get(sec_off..sec_off.checked_add(sec_len)?)?);
            }
            b".rmeta-link" => {
                link_sec = Some(bytes.get(sec_off..sec_off.checked_add(sec_len)?)?);
            }
            _ => return None,
        }
    }
    let mut link = link_sec?.to_vec();
    for (old, new) in renames {
        let finder = Finder::new(old);
        let mut out = Vec::with_capacity(link.len());
        let mut cursor = 0;
        let mut replaced = false;
        while let Some(rel) = finder.find(&link[cursor..]) {
            let start = cursor + rel;
            let end = start + old.len();
            // If immediately preceded by the 1-byte length prefix (< 128),
            // normalize the length byte too so differing session-ID lengths
            // (e.g. 6 vs 7 chars) hash identically.
            if old.len() < 128
                && new.len() < 128
                && start > cursor
                && link[start - 1] == old.len() as u8
            {
                out.extend_from_slice(&link[cursor..start - 1]);
                out.push(new.len() as u8);
            } else {
                out.extend_from_slice(&link[cursor..start]);
            }
            out.extend_from_slice(new);
            cursor = end;
            replaced = true;
        }
        if replaced {
            out.extend_from_slice(&link[cursor..]);
            link = out;
        }
    }
    let mut normalized = Vec::with_capacity(link.len() + note_sec.map_or(0, <[u8]>::len) + 16);
    if let Some(note) = note_sec {
        normalized.extend_from_slice(&(note.len() as u64).to_le_bytes());
        normalized.extend_from_slice(note);
    } else {
        normalized.extend_from_slice(&0u64.to_le_bytes());
    }
    normalized.extend_from_slice(&(link.len() as u64).to_le_bytes());
    normalized.extend_from_slice(&link);
    Some(normalized)
}

/// Content digest of a rustc `.rlib` archive that ignores only the random
/// per-compilation session suffix in incremental `.rcgu.o` member names
/// (and their exact references inside `lib.rmeta-link`), while hashing
/// every byte of the symbol table, `lib.rmeta`, every `.rcgu.o` payload,
/// and every native member verbatim.
///
/// Returns `Ok(None)` if the file is not an incremental `.rlib` archive,
/// so the caller falls back to the raw file digest.
pub fn digest_rlib(path: &Path) -> io::Result<Option<(Digest, Stamp)>> {
    const MAX_AUX: u64 = 4 << 20;
    let mut file = File::open(path)?;
    let before = file.metadata()?;
    if !before.is_file() || before.len() < 8 {
        return Ok(None);
    }
    let file_len = before.len();
    let mut magic = [0u8; 8];
    file.read_exact(&mut magic)?;
    if &magic != b"!<arch>\n" {
        return Ok(None);
    }

    struct Member {
        name: Vec<u8>,
        offset: u64,
        size: u64,
    }
    let mut raw_members: Vec<(Vec<u8>, u64, u64)> = Vec::new();
    let mut strtab: Vec<u8> = Vec::new();
    let mut pos = 8u64;
    let mut hdr = [0u8; 60];
    while pos + 60 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut hdr)?;
        if &hdr[58..60] != b"`\n" {
            return Ok(None);
        }
        let size_str = std::str::from_utf8(&hdr[48..58])
            .ok()
            .map(str::trim)
            .and_then(|s| s.parse::<u64>().ok());
        let Some(size) = size_str else {
            return Ok(None);
        };
        let data_offset = pos + 60;
        let next = match data_offset
            .checked_add(size)
            .and_then(|n| n.checked_add(size & 1))
        {
            Some(n) if n <= file_len => n,
            _ => return Ok(None),
        };
        let raw_name = hdr[..16].trim_ascii_end();
        if raw_name == b"//" {
            if size > MAX_AUX {
                return Ok(None);
            }
            strtab.resize(size as usize, 0);
            file.read_exact(&mut strtab)?;
        } else {
            raw_members.push((raw_name.to_vec(), data_offset, size));
        }
        pos = next;
    }
    if pos != file_len {
        return Ok(None);
    }

    let mut members: Vec<Member> = Vec::with_capacity(raw_members.len());
    let mut renames: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (raw_name, offset, size) in raw_members {
        let name = if raw_name == b"/" {
            b"/".to_vec()
        } else if let Some(off_bytes) = raw_name.strip_prefix(b"/")
            && !off_bytes.is_empty()
            && off_bytes.iter().all(u8::is_ascii_digit)
        {
            let Ok(off) = std::str::from_utf8(off_bytes)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or(())
            else {
                return Ok(None);
            };
            let Some(rest) = strtab.get(off..) else {
                return Ok(None);
            };
            let end = Finder::new(b"/\n")
                .find(rest)
                .or_else(|| memchr::memchr(b'\n', rest))
                .unwrap_or(rest.len());
            rest[..end].to_vec()
        } else {
            raw_name.strip_suffix(b"/").unwrap_or(&raw_name).to_vec()
        };
        if let Some(norm) = normalized_rcgu_name(&name) {
            renames.push((name.clone(), norm));
        }
        members.push(Member { name, offset, size });
    }
    if renames.is_empty() {
        return Ok(None);
    }

    let mut hasher = blake3::Hasher::new_derive_key("jato rlib v1");
    DIGEST_BUF.with(|cell| -> io::Result<()> {
        let mut buf = cell.borrow_mut();
        if buf.len() < 256 * 1024 {
            buf.resize(256 * 1024, 0);
        }
        let slice = &mut buf[..256 * 1024];
        for member in &members {
            let label: &[u8] = renames
                .iter()
                .find(|(old, _)| old == &member.name)
                .map_or(&member.name, |(_, new)| new);
            hasher.update(&(label.len() as u64).to_le_bytes());
            hasher.update(label);
            file.seek(SeekFrom::Start(member.offset))?;
            if member.name == b"lib.rmeta-link" && member.size <= MAX_AUX {
                let mut raw = vec![0u8; member.size as usize];
                file.read_exact(&mut raw)?;
                if let Some(norm) = normalized_rmeta_link(&raw, &renames) {
                    hasher.update(&[1]);
                    hasher.update(&(norm.len() as u64).to_le_bytes());
                    hasher.update(&norm);
                    continue;
                }
                hasher.update(&[0]);
                hasher.update(&(raw.len() as u64).to_le_bytes());
                hasher.update(&raw);
                continue;
            }
            hasher.update(&[0]);
            hasher.update(&member.size.to_le_bytes());
            let mut left = member.size;
            while left > 0 {
                let want = (left as usize).min(slice.len());
                let n = file.read(&mut slice[..want])?;
                if n == 0 {
                    return Err(io::Error::other("rlib truncated while hashing"));
                }
                hasher.update(&slice[..n]);
                left -= n as u64;
            }
        }
        Ok(())
    })?;
    let stamp = Stamp::of(&file.metadata()?);
    if !Stamp::of(&before).same_contents(&stamp) || file_len != stamp.size {
        return Err(io::Error::other("file changed while it was read"));
    }
    Ok(Some((*hasher.finalize().as_bytes(), stamp)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_path_is_found_only_as_that_directory() {
        assert!(names_path(b"x /a/src/lib.rs", b"/a/src"));
        assert!(names_path(b"/a/src", b"/a/src"));
        assert!(names_path(b"\"/a/src\"", b"/a/src"));
        assert!(!names_path(b"/a/src-old/lib.rs", b"/a/src"));
        assert!(!names_path(b"/a/src2", b"/a/src"));
        assert!(names_path(b"/a/src2 /a/src/x", b"/a/src"));
    }

    #[test]
    fn parallel_file_reads_produce_the_serial_digest_for_every_tree_shape() {
        let mut file = tempfile::tempfile().unwrap();
        let bytes: Vec<_> = (0..(4 * BLOCK + 13))
            .map(|i| ((i * 17) ^ (i >> 11) ^ (i >> 16)) as u8)
            .collect();
        file.write_all(&bytes).unwrap();
        for length in [
            0,
            1,
            1023,
            1024,
            1025,
            2048,
            2049,
            3072,
            8191,
            16384,
            BLOCK - 1,
            BLOCK,
            BLOCK + 1,
            2 * BLOCK + 21,
            3 * BLOCK,
            4 * BLOCK,
            bytes.len(),
        ] {
            let expected = *blake3::hash(&bytes[..length]).as_bytes();
            for workers in 2..=4 {
                assert_eq!(
                    digest_range(&file, 0, length as u64, workers, true, &Paths::new(&[]))
                        .unwrap()
                        .hash,
                    expected,
                    "bytes={length} workers={workers}"
                );
            }
        }
        assert_eq!(file.stream_position().unwrap(), bytes.len() as u64);
        assert!(digest_range(&file, 0, bytes.len() as u64 + 1, 4, true, &Paths::new(&[])).is_err());
    }

    #[test]
    fn a_short_final_subtree_keeps_its_path_and_offset() {
        let mut file = tempfile::tempfile().unwrap();
        let edge = 4 * BLOCK;
        let name = b"/checkout/target";
        let mut data = vec![b'#'; edge + BLOCK];
        let end = edge + 2;
        data[end - name.len()..end].copy_from_slice(name);
        file.write_all(&data).unwrap();
        let paths = Paths::new(&[name, b"/checkout/target#"]);
        for length in [edge + 1, end, end + 1, edge + BLOCK - 1, edge + BLOCK] {
            let expected = *blake3::hash(&data[..length]).as_bytes();
            for workers in 2..=4 {
                let read = digest_range(&file, 0, length as u64, workers, true, &paths).unwrap();
                assert_eq!(read.hash, expected, "length={length} readers={workers}");
                assert_eq!(read.found, [length >= end, length > end]);
            }
        }
        // A short read in the final subtree cannot verify the file.
        file.set_len((end - 1) as u64).unwrap();
        assert!(digest_range(&file, 0, end as u64, 4, true, &paths).is_err());
    }

    #[test]
    fn paths_cross_serial_blocks_and_parallel_subtrees_in_the_same_file() {
        let mut bytes = vec![0; 8 * BLOCK + 2051];
        let names: [&[u8]; 7] = [
            b"/first dir",
            b"/second-dir",
            b"/middle",
            b"/last-chunk",
            b"q",
            b"/missing",
            b"/",
        ];
        for (i, at) in [BLOCK, 4 * BLOCK, 8 * BLOCK, 8 * BLOCK + 2048]
            .into_iter()
            .enumerate()
        {
            let start = at - (names[i].len() - 2);
            bytes[start..start + names[i].len()].copy_from_slice(names[i]);
        }
        let end = bytes.len();
        bytes[end - 1] = b'q';
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        file.rewind().unwrap();
        let (expected, _, found) = digest_open(&mut file, &names).unwrap();
        assert_eq!(found, [true, true, true, true, true, false, true]);
        let paths = Paths::new(&names);
        for workers in 2..=4 {
            let read = digest_range(&file, 0, end as u64, workers, true, &paths).unwrap();
            assert_eq!(read.hash, expected);
            assert_eq!(read.found, found, "{workers} readers");
        }
    }

    #[test]
    fn large_input_still_verifies_the_tail_and_scans_for_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library");
        let mut file = File::create(&path).unwrap();
        file.seek(SeekFrom::Start(PARALLEL_INPUT - 3)).unwrap();
        file.write_all(b"/root/child").unwrap();
        drop(file);
        let (digest, stamp, found) = digest_file(&path, &[]).unwrap();
        assert!(found.is_empty());
        assert_eq!(stamp.size, PARALLEL_INPUT + 8);
        let mut serial_file = File::open(&path).unwrap();
        let (serial, _, found) = digest_open(&mut serial_file, &[b"/root", b"/missing"]).unwrap();
        let (parallel, _, hits) = digest_file(&path, &[b"/root", b"/missing"]).unwrap();
        assert_eq!(parallel, serial);
        assert_eq!(hits, found);
        assert_eq!(digest, serial);
        assert_eq!(found, [true, false]);
        let mut file = File::options().write(true).open(&path).unwrap();
        file.seek(SeekFrom::End(-1)).unwrap();
        file.write_all(b"s").unwrap();
        assert_ne!(digest, digest_file(&path, &[]).unwrap().0);
    }

    #[test]
    fn a_path_across_two_blocks_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let needle = b"/some/checkout";
        for (lead, tail) in [
            (BLOCK - 5, &b"/x"[..]),
            (BLOCK - 5, &b"-other"[..]),
            (BLOCK + 1, &b"called"[..]),
            (BLOCK + 1, &b"/lib"[..]),
            (BLOCK + 1, &b""[..]),
            (BLOCK - needle.len(), &b""[..]),
            (BLOCK - needle.len(), &b"s"[..]),
            (3 * BLOCK + 17, &b"\0"[..]),
            (0, &b"/x"[..]),
        ] {
            let path = dir.path().join("f");
            let mut file = File::create(&path).unwrap();
            let mut all = vec![b'a'; lead];
            all.extend_from_slice(needle);
            all.extend_from_slice(tail);
            all.extend(std::iter::repeat_n(b'z', BLOCK));
            if tail.is_empty() {
                all.truncate(lead + needle.len());
            }
            file.write_all(&all).unwrap();
            drop(file);
            let (digest, stamp, found) = digest_file(&path, &[needle, b"/absent"]).unwrap();
            assert_eq!(digest, *blake3::hash(&all).as_bytes());
            assert_eq!(stamp.size, all.len() as u64);
            assert_eq!(found, [true, false], "lead {lead} tail {tail:?}");
        }
    }

    #[test]
    fn the_loader_and_a_script_interpreter_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("s");
        std::fs::write(&script, "#! /bin/sh -e\necho\n").unwrap();
        assert_eq!(
            interpreter(&script).unwrap(),
            Some(Interpreter::Script("/bin/sh".into()))
        );
        std::fs::write(&script, "plain").unwrap();
        assert_eq!(interpreter(&script).unwrap(), None);
        if cfg!(target_os = "linux") {
            let Some(Interpreter::Loader(loader)) =
                interpreter(&std::env::current_exe().unwrap()).unwrap()
            else {
                panic!("expected a dynamic ELF executable");
            };
            assert!(loader.to_string_lossy().contains("ld-"), "{loader:?}");
        }
    }

    #[test]
    fn elf_loader_offsets_do_not_limit_or_extend_the_amount_read() {
        use std::os::unix::{ffi::OsStrExt, fs::FileExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("program");
        let file = File::create(&path).unwrap();
        // ELF64 little-endian. Neither the table nor the name is in the
        // first block. A sparse hole keeps the distant offsets inexpensive.
        let mut head = [0; 64];
        head[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        head[32..40].copy_from_slice(&8192u64.to_le_bytes());
        head[54..56].copy_from_slice(&56u16.to_le_bytes());
        head[56..58].copy_from_slice(&1u16.to_le_bytes());
        file.write_all_at(&head, 0).unwrap();
        let name = b"/lib/ld-\xff.so\0";
        let offset = 1u64 << 30;
        let mut ph = [0; 56];
        ph[..4].copy_from_slice(&object::elf::PT_INTERP.to_le_bytes());
        ph[8..16].copy_from_slice(&offset.to_le_bytes());
        ph[32..40].copy_from_slice(&(name.len() as u64).to_le_bytes());
        file.write_all_at(&ph, 8192).unwrap();
        assert!(interpreter(&path).is_err());
        file.write_all_at(name, offset).unwrap();
        let Some(Interpreter::Loader(loader)) = interpreter(&path).unwrap() else {
            panic!("missing ELF loader");
        };
        assert_eq!(loader.as_os_str().as_bytes(), &name[..name.len() - 1]);
        file.write_all_at(b"x", offset + name.len() as u64 - 1)
            .unwrap();
        assert!(interpreter(&path).is_err());
        file.write_all_at(&u64::MAX.to_le_bytes(), 8192 + 32)
            .unwrap();
        assert!(interpreter(&path).is_err());
        file.write_all_at(&object::elf::PT_LOAD.to_le_bytes(), 8192)
            .unwrap();
        assert_eq!(interpreter(&path).unwrap(), None);

        // ELF32 big-endian, with both reads in the initial block.
        let mut image = [0; 128];
        image[..7].copy_from_slice(b"\x7fELF\x01\x02\x01");
        image[28..32].copy_from_slice(&52u32.to_be_bytes());
        image[42..44].copy_from_slice(&32u16.to_be_bytes());
        image[44..46].copy_from_slice(&1u16.to_be_bytes());
        image[52..56].copy_from_slice(&object::elf::PT_INTERP.to_be_bytes());
        image[56..60].copy_from_slice(&96u32.to_be_bytes());
        image[68..72].copy_from_slice(&4u32.to_be_bytes());
        image[96..100].copy_from_slice(b"/ld\0");
        std::fs::write(&path, image).unwrap();
        assert_eq!(
            interpreter(&path).unwrap(),
            Some(Interpreter::Loader("/ld".into()))
        );
    }

    #[test]
    fn incremental_rlib_digest_ignores_only_session_suffix() {
        let make_ar = |members: &[(&str, &[u8])]| -> Vec<u8> {
            let mut out = b"!<arch>\n".to_vec();
            let mut strtab = Vec::new();
            let mut offs = Vec::new();
            for (name, _) in members {
                if name.len() > 15 && *name != "/" {
                    offs.push(Some(strtab.len()));
                    strtab.extend_from_slice(name.as_bytes());
                    strtab.extend_from_slice(b"/\n");
                } else {
                    offs.push(None);
                }
            }
            let push_member = |out: &mut Vec<u8>, hdr_name: &str, body: &[u8]| {
                out.extend_from_slice(
                    format!(
                        "{hdr_name:<16}0           0     0     100644  {:<10}`\n",
                        body.len()
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(body);
                if body.len() & 1 == 1 {
                    out.push(b'\n');
                }
            };
            if !strtab.is_empty() {
                push_member(&mut out, "//", &strtab);
            }
            for ((name, body), off) in members.iter().zip(offs) {
                let hdr_name = match off {
                    Some(off) => format!("/{off}"),
                    None if *name == "/" => "/".to_owned(),
                    None => format!("{name}/"),
                };
                push_member(&mut out, &hdr_name, body);
            }
            out
        };
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.rlib");
        let b = dir.path().join("b.rlib");
        let c = dir.path().join("c.rlib");
        std::fs::write(
            &a,
            make_ar(&[
                ("/", b"symtab"),
                ("lib.rmeta", b"meta"),
                ("crate-abc.5wad9z.03zh75l.rcgu.o", b"object-bytes"),
            ]),
        )
        .unwrap();
        std::fs::write(
            &b,
            make_ar(&[
                ("/", b"symtab"),
                ("lib.rmeta", b"meta"),
                ("crate-abc.5wad9z.9x1k2p.rcgu.o", b"object-bytes"),
            ]),
        )
        .unwrap();
        std::fs::write(
            &c,
            make_ar(&[
                ("/", b"symtab"),
                ("lib.rmeta", b"meta"),
                ("crate-abc.5wad9z.9x1k2p.rcgu.o", b"object-other"),
            ]),
        )
        .unwrap();
        let (da, _) = digest_rlib(&a).unwrap().expect("incremental rlib");
        let (db, _) = digest_rlib(&b).unwrap().expect("incremental rlib");
        let (dc, _) = digest_rlib(&c).unwrap().expect("incremental rlib");
        assert_eq!(da, db);
        assert_ne!(da, dc);
        // Non-incremental rlib returns None.
        let plain = dir.path().join("plain.rlib");
        std::fs::write(
            &plain,
            make_ar(&[("crate-abc.crate.1234-cgu.0.rcgu.o", b"object-bytes")]),
        )
        .unwrap();
        assert!(digest_rlib(&plain).unwrap().is_none());
    }
}
