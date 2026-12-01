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

/// Only Rust incremental codegen companions. Other outputs retain exact
/// path validation, including user-provided .dwo files.
pub fn unit_name(path: &Path) -> Option<(&str, &str)> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".rcgu.dwo")?;
    let (prefix, session) = stem.rsplit_once('.')?;
    let (krate, cgu) = prefix.rsplit_once('.')?;
    let (name, hash) = krate.rsplit_once('-')?;
    let base36 = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    };
    (!name.is_empty()
        && hash.len() == 16
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && (1..=25).contains(&cgu.len())
        && base36(cgu)
        && session.len() == 7
        && base36(session))
    .then_some((krate, cgu))
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    const LIMIT: u64 = 64 << 20;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= LIMIT,
        "unsupported split debug file {}",
        path.display()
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
/// constants in the program can contain arbitrary filenames.
fn referenced(file: &object::File<'_>) -> Result<PathBuf> {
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
    Ok(PathBuf::from(OsStr::from_bytes(name.slice())))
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
    let reference = referenced(&object)?;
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
        if krate.rsplit_once('-')?.0 != job.name() {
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
pub fn install_saved(
    job: &crate::command::Job,
    store: &mut crate::cas::Store,
    pairs: &[(&crate::manifest::Output, &crate::manifest::Output)],
) -> bool {
    let mut created = Vec::new();
    let placed = pairs.iter().all(|(source, out)| {
        let Some(src) = job.roots.join(source.root, &source.path) else {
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
        match fs::hard_link(src, &dst) {
            Ok(()) => {
                created.push(dst);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                store.holds(out, &dst, &job.roots)
            }
            Err(_) => false,
        }
    });
    if !placed {
        for path in created {
            let _ = fs::remove_file(path);
        }
    }
    placed
}
