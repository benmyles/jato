//! Rustc copies a reused codegen unit's split DWARF under a new session
//! filename. Its skeleton still refers to the name in the original DWARF.
use anyhow::{Context, Result, ensure};
use object::{Object, ObjectSection};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Return the crate name portion of a split-debug `krate` prefix, stripping
/// Cargo's optional `-<16-hex>` `-C extra-filename` metadata hash (present on
/// libraries/tests, omitted on plain binaries under Cargo's `build-dir` layout).
pub fn crate_stem(krate: &str) -> &str {
    match krate.rsplit_once('-') {
        Some((name, hash))
            if !name.is_empty()
                && hash.len() == 16
                && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            name
        }
        _ => krate,
    }
}

/// Only Rust incremental codegen companions. Other outputs retain exact
/// path validation, including user-provided .dwo files.
pub fn unit_name(path: &Path) -> Option<(&str, &str)> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".rcgu.dwo")?;
    let (prefix, session) = stem.rsplit_once('.')?;
    let (krate, cgu) = prefix.rsplit_once('.')?;
    let base36 = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    };
    let valid_krate = match krate.rsplit_once('-') {
        Some((name, hash)) => {
            !name.is_empty() && hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
        }
        None => {
            !krate.is_empty()
                && krate
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        }
    };
    (valid_krate
        && (1..=25).contains(&cgu.len())
        && base36(cgu)
        && session.len() == 7
        && base36(session))
    .then_some((krate, cgu))
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    const LIMIT: u64 = 256 << 20;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= LIMIT,
        "unsupported split debug file {} ({} bytes)",
        path.display(),
        meta.len()
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == meta.len(),
        "split debug file changed size"
    );
    Ok(bytes)
}

/// Get the compilation unit's own name from the ELF DWARF sections. String
/// constants in the program can contain arbitrary filenames. Empty LLVM CGU
/// stubs without a `.debug_info.dwo` section (or with a 0-byte section) carry
/// no skeleton reference and return `Ok(None)`.
fn referenced(file: &object::File<'_>) -> Result<Option<PathBuf>> {
    match file.section_by_name(".debug_info.dwo") {
        None => return Ok(None),
        Some(sec) if sec.data()?.is_empty() => return Ok(None),
        Some(_) => (),
    }
    let endian = if file.is_little_endian() {
        gimli::RunTimeEndian::Little
    } else {
        gimli::RunTimeEndian::Big
    };
    let mut dwarf = gimli::Dwarf::load(|id: gimli::SectionId| -> Result<_> {
        let section = id.dwo_name().and_then(|n| file.section_by_name(n));
        let bytes = section.map(|s| s.data()).transpose()?.unwrap_or_default();
        Ok(gimli::EndianSlice::new(bytes, endian))
    })?;
    dwarf.file_type = gimli::DwarfFileType::Dwo;
    let mut units = dwarf.units();
    let header = units
        .next()?
        .context("split debug file has no compilation unit")?;
    let unit = dwarf.unit(header)?;
    ensure!(
        unit.dwo_id.is_some() && units.next()?.is_none(),
        "unexpected split debug unit"
    );
    let attr = unit
        .dwo_name()?
        .context("split debug unit did not identify its companion")?;
    let name = dwarf.attr_string(&unit, attr)?;
    Ok(Some(PathBuf::from(OsStr::from_bytes(name.slice()))))
}

/// Return the referenced sibling, installing the exact observed bytes there
/// if the compiler gave them a new name. Never replace an existing file or
/// write to a directory selected by debug information.
pub fn companion(path: &Path, relative: &Path) -> Result<Option<PathBuf>> {
    let Some(identity) = unit_name(path) else {
        return Ok(None);
    };
    let data = read_regular(path)?;
    let object = object::File::parse(data.as_slice())?;
    let Some(reference) = referenced(&object)? else {
        return Ok(None);
    };
    ensure!(
        unit_name(&reference) == Some(identity),
        "split debug name belongs to another codegen unit"
    );
    let dir = reference
        .parent()
        .context("missing split debug directory")?;
    ensure!(
        dir.as_os_str().is_empty()
            || dir.ends_with(relative.parent().context("missing target directory")?),
        "split debug reference points outside its output directory"
    );
    let expected = path.with_file_name(
        reference
            .file_name()
            .context("missing split debug filename")?,
    );
    if expected == path {
        return Ok(None);
    }
    match fs::hard_link(path, &expected) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                read_regular(&expected)? == data,
                "split debug companion differs at {}",
                expected.display()
            );
        }
        Err(e) => return Err(e).context("installing split debug companion"),
    }
    Ok(Some(expected))
}

/// The name the object of a saved codegen unit has for the file its
/// debugging information went to, where that is a unit's of this crate.
pub fn first_name(saved: &Path, crate_name: &str) -> Result<Option<std::ffi::OsString>> {
    let data = read_regular(saved)?;
    let object = object::File::parse(data.as_slice())?;
    let Some(reference) = referenced(&object)? else {
        return Ok(None);
    };
    let (krate, cgu) = unit_name(&reference).context("not a codegen unit's file")?;
    ensure!(
        crate_stem(krate) == crate_name && Some(OsStr::new(cgu)) == saved.file_stem(),
        "the file belongs to another codegen unit"
    );
    Ok(reference.file_name().map(OsStr::to_owned))
}

/// Give files of a session that is being put together their other names,
/// then the session its own. Everything or nothing: a file that is in the
/// way with other bytes leaves all as it was.
pub fn link_beside(pairs: &[(PathBuf, PathBuf)], staging: &Path, session: &Path) -> bool {
    let mut created = Vec::new();
    let placed = pairs
        .iter()
        .all(|(from, to)| match fs::hard_link(from, to) {
            Ok(()) => {
                created.push(to);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_regular(to)
                .and_then(|there| Ok(there == read_regular(from)?))
                .unwrap_or(false),
            Err(_) => false,
        });
    if placed && fs::rename(staging, session).is_ok() {
        return true;
    }
    for name in created {
        let _ = fs::remove_file(name);
    }
    false
}

/// Match opaque saved work products by byte digest to the external outputs
/// of one verified rustc invocation. A cache entry with just incremental
/// state cannot establish which names the finished objects reference.
pub fn pairs<'a>(
    job: &crate::command::Job,
    saved: &'a [crate::manifest::Output],
    outputs: &'a [crate::manifest::Output],
) -> Option<Vec<(&'a crate::manifest::Output, &'a crate::manifest::Output)>> {
    use crate::manifest::Encoding;
    use crate::roots::TARGET;
    let mut products = std::collections::HashMap::new();
    for s in saved
        .iter()
        .filter(|s| s.path.extension() == Some(OsStr::new("dwo")))
    {
        products.insert((s.path.file_stem()?.to_str()?, s.digest), s);
    }
    if products.is_empty() {
        return Some(Vec::new());
    }
    let (root, dir) = job.roots.split(job.facts.hint.as_deref()?);
    if root != TARGET {
        return None;
    }
    let mut matched = std::collections::HashSet::new();
    let mut pairs = Vec::new();
    for out in outputs {
        if out.root != TARGET || out.encoding != Encoding::Raw || out.path.parent() != Some(dir) {
            continue;
        }
        let Some((krate, cgu)) = unit_name(&out.path) else {
            continue;
        };
        if crate_stem(krate) != job.name() {
            continue;
        }
        if let Some(&source) = products.get(&(cgu, out.digest)) {
            matched.insert((cgu, out.digest));
            pairs.push((source, out));
        }
    }
    (matched.len() == products.len()).then_some(pairs)
}

/// Publish previously recorded names by linking already verified session
/// bytes. Collisions decline the handoff and leave existing files intact.
pub fn publish_saved(
    job: &crate::command::Job,
    store: &mut crate::cas::Store,
    pairs: &[(&crate::manifest::Output, &crate::manifest::Output)],
    staging: &Path,
    session: &Path,
) -> bool {
    let mut created = Vec::new();
    let placed = pairs.iter().all(|(source, out)| {
        let Some(src) = source.path.file_name().map(|name| staging.join(name)) else {
            return false;
        };
        let Some(dst) = job.roots.join(out.root, &out.path) else {
            return false;
        };
        use std::os::unix::fs::PermissionsExt;
        if !fs::symlink_metadata(&src)
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o777 == out.mode & 0o777)
        {
            return false;
        }
        match fs::hard_link(&src, &dst) {
            Ok(()) => {
                created.push((src, dst));
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                store.holds(out, &dst, &job.roots)
            }
            Err(_) => false,
        }
    });
    if placed && fs::rename(staging, session).is_ok() {
        return true;
    }
    use std::os::unix::fs::MetadataExt;
    for (source, dest) in created {
        if fs::symlink_metadata(source)
            .ok()
            .zip(fs::symlink_metadata(&dest).ok())
            .is_some_and(|(a, b)| a.dev() == b.dev() && a.ino() == b.ino())
        {
            let _ = fs::remove_file(dest);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal valid 64-bit little-endian ELF relocatable object with
    /// only `NULL` and `.strtab` (matching LLVM's empty CGU `.rcgu.dwo` stub).
    fn empty_elf_stub() -> Vec<u8> {
        let mut buf = vec![0u8; 64 + 16 + 2 * 64];
        // ELF64 header
        buf[0..4].copy_from_slice(b"\x7fELF");
        buf[4] = 2; // ELFCLASS64
        buf[5] = 1; // ELFDATA2LSB
        buf[6] = 1; // EV_CURRENT
        buf[16..18].copy_from_slice(&1u16.to_le_bytes()); // ET_REL
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        buf[40..48].copy_from_slice(&(64u64 + 16).to_le_bytes()); // e_shoff
        buf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        buf[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        buf[60..62].copy_from_slice(&2u16.to_le_bytes()); // e_shnum
        buf[62..64].copy_from_slice(&1u16.to_le_bytes()); // e_shstrndx
        // .strtab payload at offset 64
        let strtab = b"\0.strtab\0";
        buf[64..64 + strtab.len()].copy_from_slice(strtab);
        // Section header 1 (.strtab) at offset 64 + 16 + 64 = 144
        let sh1 = 64 + 16 + 64;
        buf[sh1..sh1 + 4].copy_from_slice(&1u32.to_le_bytes()); // sh_name -> ".strtab"
        buf[sh1 + 4..sh1 + 8].copy_from_slice(&3u32.to_le_bytes()); // SHT_STRTAB
        buf[sh1 + 24..sh1 + 32].copy_from_slice(&64u64.to_le_bytes()); // sh_offset
        buf[sh1 + 32..sh1 + 40].copy_from_slice(&(strtab.len() as u64).to_le_bytes()); // sh_size
        buf[sh1 + 48..sh1 + 56].copy_from_slice(&1u64.to_le_bytes()); // sh_addralign
        buf
    }

    #[test]
    fn empty_cgu_split_debug_stub_is_ignored_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let name = "shiftup_seed-46e0cce2fbbe245f.4s8q8digvyz74rfvfejne37wl.0d9ex9d.rcgu.dwo";
        let path = dir.path().join(name);
        fs::write(&path, empty_elf_stub()).unwrap();
        let rel = Path::new("debug/build/shiftup-seed/46e0cce2fbbe245f/out").join(name);
        assert_eq!(companion(&path, &rel).unwrap(), None);
    }

    #[test]
    fn unit_name_accepts_hashless_binary_and_hashed_library_dwos() {
        let bin_dwo = Path::new(
            "debug/build/shiftup-server/0e6deb40c4aa298a/out/shiftup.emr55bbamfpg2kje0vk2tn0f1.1q48lm8.rcgu.dwo",
        );
        assert_eq!(
            unit_name(bin_dwo),
            Some(("shiftup", "emr55bbamfpg2kje0vk2tn0f1"))
        );
        assert_eq!(crate_stem("shiftup"), "shiftup");

        let lib_dwo = Path::new(
            "debug/build/shiftup-server/4e382a6a62eaaf5a/out/shiftup_server-4e382a6a62eaaf5a.cjzvpthp1lv5ytk58qge40hmy.095bvpm.rcgu.dwo",
        );
        assert_eq!(
            unit_name(lib_dwo),
            Some((
                "shiftup_server-4e382a6a62eaaf5a",
                "cjzvpthp1lv5ytk58qge40hmy"
            ))
        );
        assert_eq!(
            crate_stem("shiftup_server-4e382a6a62eaaf5a"),
            "shiftup_server"
        );

        // Non-incremental `-cgu.00.rcgu.dwo`, bad hex hashes, and user `.dwo` stay rejected.
        assert_eq!(
            unit_name(Path::new("shiftup.0123456789abcdef-cgu.00.rcgu.dwo")),
            None
        );
        assert_eq!(
            unit_name(Path::new(
                "bad-hash.emr55bbamfpg2kje0vk2tn0f1.1q48lm8.rcgu.dwo"
            )),
            None
        );
        assert_eq!(unit_name(Path::new("user.dwo")), None);
    }
}
