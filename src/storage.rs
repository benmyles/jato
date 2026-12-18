//! Storage accounting is separate from replay identity. Only the transaction
//! that inserts an object charges it, even if many builds refer to it.
use crate::manifest::{Manifest, Output};
use crate::mdbx::{Dbi, RoTxn, RwTxn};
use crate::scan::Digest;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

const MINUTE: i64 = 60_000_000; // index timestamps are microseconds

fn encode_minute_key(minute: i64, checkout: &str, producer: &str, artifact: &str) -> Vec<u8> {
    let mut start = checkout.len().saturating_sub(512);
    while !checkout.is_char_boundary(start) {
        start += 1;
    }
    let co = &checkout[start..];
    let mut k = Vec::with_capacity(8 + co.len() + producer.len() + artifact.len() + 2);
    k.extend_from_slice(&(minute.max(0) as u64).to_be_bytes());
    k.extend_from_slice(co.as_bytes());
    k.push(0);
    k.extend_from_slice(producer.as_bytes());
    k.push(0);
    k.extend_from_slice(artifact.as_bytes());
    k
}

fn decode_minute_key(raw: &[u8]) -> Option<(i64, &str, &str, &str)> {
    if raw.len() < 10 {
        return None;
    }
    let minute = u64::from_be_bytes(raw[..8].try_into().ok()?) as i64;
    let rest = std::str::from_utf8(&raw[8..]).ok()?;
    let mut parts = rest.splitn(3, '\0');
    let checkout = parts.next()?;
    let producer = parts.next()?;
    let artifact = parts.next()?;
    Some((minute, checkout, producer, artifact))
}

fn encode_counts(items: u64, bytes: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&items.to_le_bytes());
    out[8..16].copy_from_slice(&bytes.to_le_bytes());
    out
}

fn decode_counts(raw: &[u8]) -> Option<(u64, u64)> {
    if raw.len() != 16 {
        return None;
    }
    let items = u64::from_le_bytes(raw[..8].try_into().ok()?);
    let bytes = u64::from_le_bytes(raw[8..16].try_into().ok()?);
    Some((items, bytes))
}

fn artifact(output: &Output, saved: bool) -> &'static str {
    let name = output.path.file_name().and_then(OsStr::to_str);
    if saved {
        return match name {
            Some("dep-graph.bin") => "incremental dependency graph",
            Some("query-cache.bin") => "incremental query cache",
            _ => "incremental work products and other files",
        };
    }
    match output.path.extension().and_then(OsStr::to_str) {
        Some("rlib") => "rlib",
        Some("rmeta") => "rmeta",
        Some("so" | "dylib" | "dll") => "shared library",
        Some("o" | "obj" | "a") => "native object or archive",
        _ if output.mode & 0o111 != 0 => "executable",
        _ => "other output",
    }
}

/// A publisher needs only the output list and the storage class once
/// the manifest is encoded. Joining a transaction should not require
/// copying all the compiler's observations a second time.
#[derive(Clone, Copy)]
pub struct Record<'a> {
    pub outputs: &'a [Output],
    pub saved: &'a [Output],
    pub build: bool,
    pub pinned: bool,
    /// What the command read, whatever else it looked at (`retain.rs`).
    pub inputs: [u8; 16],
}

impl<'a> From<&'a Manifest> for Record<'a> {
    fn from(m: &'a Manifest) -> Self {
        Self {
            outputs: &m.outputs,
            saved: &m.saved,
            build: m.is_build_manifest(),
            pinned: !m.pins.is_empty(),
            inputs: crate::retain::inputs_mark(m),
        }
    }
}

/// A short name for what a record holds, for a person reading what the
/// cache learned to keep: the largest file it made without Cargo's hash,
/// or the crate whose saved state it is.
pub fn label(record: Record<'_>) -> Vec<u8> {
    if record.build {
        return b"whole build".to_vec();
    }
    fn largest(outputs: &[Output]) -> Option<&Output> {
        outputs.iter().max_by_key(|out| out.size)
    }
    let name = if let Some(out) = largest(record.outputs) {
        out.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    } else {
        largest(record.saved).and_then(|out| {
            let mut parts = out
                .path
                .components()
                .map(|c| c.as_os_str().to_string_lossy());
            parts.find(|part| part == "incremental")?;
            parts.next().map(|crate_dir| format!("{crate_dir} state"))
        })
    };
    let Some(name) = name else {
        return Vec::new();
    };
    // `libserde-0123456789abcdef.rlib` is `libserde.rlib` in every checkout.
    let (stem, rest) = name
        .split_once('.')
        .map_or((name.as_str(), ""), |(a, b)| (a, b));
    let (stem, tail) = stem.split_once(' ').map_or((stem, ""), |(a, b)| (a, b));
    let plain = match stem.rsplit_once('-') {
        Some((base, hash))
            if hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            base
        }
        _ => stem,
    };
    let mut label = plain.to_owned();
    if !rest.is_empty() {
        label.push('.');
        label.push_str(rest);
    }
    if !tail.is_empty() {
        label.push(' ');
        label.push_str(tail);
    }
    let mut end = label.len().min(48);
    while !label.is_char_boundary(end) {
        end -= 1;
    }
    label.truncate(end);
    label.into_bytes()
}

/// Runs inside the writer transaction after insert-if-absent and before any
/// retirements. A second reference contributes just its own record overhead.
#[allow(clippy::too_many_arguments)]
pub fn note(
    tx: &mut RwTxn<'_>,
    storage_dbi: Dbi,
    time: i64,
    checkout: &str,
    producer: &str,
    metadata: u64,
    manifest: Record<'_>,
    mut inserted: HashMap<Digest, u64>,
) -> Result<()> {
    let minute = time / MINUTE;
    let mut totals = BTreeMap::from([("record", (1u64, metadata))]);
    for (outputs, saved) in [(manifest.outputs, false), (manifest.saved, true)] {
        for out in outputs {
            if inserted.is_empty() {
                break;
            }
            if let Some(bytes) = inserted.remove(&out.digest) {
                let (count, size) = totals.entry(artifact(out, saved)).or_default();
                *count += 1;
                *size += bytes;
            }
        }
    }
    if !inserted.is_empty() {
        totals.insert(
            "other object",
            (inserted.len() as u64, inserted.values().sum()),
        );
    }
    for (kind, (count, bytes)) in totals {
        let key = encode_minute_key(minute, checkout, producer, kind);
        let (prev_items, prev_bytes) = tx
            .get(storage_dbi, &key)?
            .and_then(decode_counts)
            .unwrap_or((0, 0));
        let val = encode_counts(
            prev_items.saturating_add(count),
            prev_bytes.saturating_add(bytes),
        );
        tx.put(storage_dbi, &key, &val)?;
    }
    // Inline O(expired) pruning of buckets older than 60 minutes from the front
    // of the chronologically sorted B+tree.
    let cutoff = (minute - 60).max(0) as u64;
    let mut cur = tx.cursor(storage_dbi)?;
    let mut item = cur.first()?;
    while let Some((k, _)) = item {
        if k.len() < 8 {
            break;
        }
        let m = u64::from_be_bytes(k[..8].try_into().unwrap());
        if m > cutoff {
            break;
        }
        cur.del_current()?;
        item = cur.next()?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Admission {
    pub checkout: String,
    pub producer: String,
    pub artifact: String,
    pub items: u64,
    pub bytes: u64,
}

#[derive(Serialize)]
pub struct Recent {
    pub since_unix_seconds: i64,
    pub through_unix_seconds: i64,
    pub admissions: Vec<Admission>,
}

pub fn recent(ro: &RoTxn<'_>, settings_dbi: Dbi, storage_dbi: Dbi, time: i64) -> Result<Recent> {
    let minute = time / MINUTE;
    let started: Option<i64> = ro
        .get(settings_dbi, b"storage_tracking_since")?
        .and_then(|b| (b.len() == 8).then(|| i64::from_le_bytes(b.try_into().unwrap())));
    let start_minute = (minute - 59).max(0);
    let mut grouped: BTreeMap<(String, String, String), (u64, u64)> = BTreeMap::new();
    let mut cur = ro.cursor(storage_dbi)?;
    let mut item = cur.set_range(&(start_minute as u64).to_be_bytes())?;
    while let Some((k, v)) = item {
        if let Some((m, checkout, producer, art)) = decode_minute_key(k) {
            if m > minute {
                break;
            }
            if let Some((items, bytes)) = decode_counts(v) {
                let entry = grouped
                    .entry((checkout.to_owned(), producer.to_owned(), art.to_owned()))
                    .or_default();
                entry.0 = entry.0.saturating_add(items);
                entry.1 = entry.1.saturating_add(bytes);
            }
        }
        item = cur.next()?;
    }
    let mut admissions: Vec<Admission> = grouped
        .into_iter()
        .map(
            |((checkout, producer, artifact), (items, bytes))| Admission {
                checkout,
                producer,
                artifact,
                items,
                bytes,
            },
        )
        .collect();
    admissions.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.checkout.cmp(&b.checkout))
            .then_with(|| a.producer.cmp(&b.producer))
            .then_with(|| a.artifact.cmp(&b.artifact))
    });
    Ok(Recent {
        since_unix_seconds: (start_minute * 60).max(started.unwrap_or(0)),
        through_unix_seconds: time / 1_000_000,
        admissions,
    })
}

#[derive(Serialize, Deserialize)]
pub struct DiskSample {
    pub at_unix_seconds: u64,
    pub method: String,
    pub object_data_bytes: u64,
    pub referenced_bytes: u64,
}

fn digest_shard(entry: &fs::DirEntry) -> std::io::Result<bool> {
    let name = entry.file_name();
    Ok(name.as_encoded_bytes().len() == 2
        && name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
        && entry.file_type()?.is_dir())
}

fn btrfs_bytes(objects: &Path, helper: &[OsString]) -> Result<(u64, u64)> {
    // Scan digest shards only. Temporary staging files are still owned by a
    // writer and may vanish during the scan. compsize can deduplicate across
    // all of its directory arguments in a single invocation.
    let mut shards = Vec::new();
    for entry in fs::read_dir(objects)? {
        let entry = entry?;
        if !digest_shard(&entry)? {
            continue;
        }
        for file in fs::read_dir(entry.path())? {
            let file = file?;
            match file.metadata() {
                Ok(m) if m.is_file() && m.len() > 0 => {
                    shards.push(entry.path());
                    break;
                }
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    if shards.is_empty() {
        return Ok((0, 0));
    }
    let (program, args) = helper
        .split_first()
        .map_or((OsStr::new("compsize"), &[][..]), |(program, args)| {
            (program.as_os_str(), args)
        });
    let mut child = Command::new(program)
        .args(args)
        .args(["-b", "-x"])
        .args(shards)
        .stdout(Stdio::piped())
        .env("LC_ALL", "C")
        .spawn()
        .context("starting the Btrfs data-extent reader (compsize)")?;
    // A successful compsize report is a small table. Leave diagnostics on stderr.
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(65537)
        .read_to_end(&mut bytes);
    let status = child.wait()?;
    read?;
    ensure!(
        status.success(),
        "Btrfs extent measurement failed ({status}); the reader needs tree-search permission, e.g. jato stats --disk -- sudo /usr/bin/compsize"
    );
    ensure!(bytes.len() <= 65536, "oversize compsize report");
    let text = std::str::from_utf8(&bytes)?;
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if let ["TOTAL", _, disk, _, referenced] = fields.as_slice() {
            return Ok((disk.parse()?, referenced.parse()?));
        }
    }
    bail!("compsize did not report a TOTAL")
}

fn inode_bytes(objects: &Path) -> Result<(u64, u64)> {
    let mut disk = 0;
    let mut apparent = 0;
    let mut hardlinks = HashSet::new();
    for shard in fs::read_dir(objects)? {
        let shard = shard?;
        if !digest_shard(&shard)? {
            continue;
        }
        for file in fs::read_dir(shard.path())? {
            let file = file?;
            let m = match fs::symlink_metadata(file.path()) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if !m.is_file() || (m.nlink() > 1 && !hardlinks.insert((m.dev(), m.ino()))) {
                continue;
            }
            disk += m.blocks() * 512;
            apparent += m.len();
        }
    }
    Ok((disk, apparent))
}

/// Optional live scan, outside any index transaction. A failure preserves
/// the last successful sample. No Jato process needs to elevate privileges.
pub fn sample(dir: &Path, btrfs: bool, helper: &[OsString]) -> Result<DiskSample> {
    let objects = dir.join("objects");
    let (method, (object_data_bytes, referenced_bytes)) = if btrfs {
        ("btrfs compressed extents", btrfs_bytes(&objects, helper)?)
    } else {
        ensure!(
            helper.is_empty(),
            "a compsize launcher applies only to Btrfs"
        );
        ("inode blocks", inode_bytes(&objects)?)
    };
    Ok(DiskSample {
        at_unix_seconds: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
        method: method.into(),
        object_data_bytes,
        referenced_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn long_checkout_admissions_start_on_a_character_boundary() {
        for prefix in ["é", "界", "🦀"] {
            let suffix = "a".repeat(511);
            let checkout = format!("/work/{prefix}{suffix}");
            let key = encode_minute_key(7, &checkout, "Cargo", "record");
            assert_eq!(
                decode_minute_key(&key),
                Some((7, suffix.as_str(), "Cargo", "record"))
            );
        }
    }

    #[test]
    fn btrfs_sample_reads_the_total_and_propagates_reader_errors() {
        let dir = tempfile::tempdir().unwrap();
        let reader = dir.path().join("extent reader");
        fs::write(&reader, "#!/bin/sh\n[ \"$1\" = -b ] && [ \"$2\" = -x ] && [ \"$3\" = \"$0.objects/aa\" ] || exit 3\necho 'TOTAL 50% 2048 4096 8192'\n").unwrap();
        fs::set_permissions(&reader, fs::Permissions::from_mode(0o700)).unwrap();
        let objects = dir.path().join("extent reader.objects");
        fs::create_dir_all(objects.join("aa")).unwrap();
        fs::create_dir(objects.join("stage-aa")).unwrap();
        fs::write(objects.join("stage-aa/tmp-unit-still-writing"), b"x").unwrap();
        assert_eq!(inode_bytes(&objects).unwrap(), (0, 0));
        let cmd = [reader.clone().into_os_string()];
        assert_eq!(btrfs_bytes(&objects, &cmd).unwrap(), (0, 0));
        fs::write(objects.join("aa/file"), b"").unwrap();
        assert_eq!(btrfs_bytes(&objects, &cmd).unwrap(), (0, 0));
        fs::write(objects.join("aa/file"), b"x").unwrap();
        assert_eq!(btrfs_bytes(&objects, &cmd).unwrap(), (2048, 8192));
        fs::write(&reader, "#!/bin/sh\necho 'wrong format'\n").unwrap();
        assert!(btrfs_bytes(&objects, &cmd).is_err());
        fs::write(
            &reader,
            "#!/bin/sh\necho 'TOTAL 50% 2048 4096 8192'\nexit 1\n",
        )
        .unwrap();
        assert!(btrfs_bytes(&objects, &cmd).is_err());
    }

    #[test]
    fn inode_allocation_counts_hardlinks_once_and_excludes_holes() {
        let dir = tempfile::tempdir().unwrap();
        let shard = dir.path().join("aa");
        fs::create_dir(&shard).unwrap();
        let path = shard.join("sparse");
        fs::File::create(&path).unwrap().set_len(16 << 20).unwrap();
        fs::hard_link(&path, shard.join("link")).unwrap();
        let m = path.metadata().unwrap();
        assert_eq!(
            inode_bytes(dir.path()).unwrap(),
            (m.blocks() * 512, m.len())
        );
    }
}
