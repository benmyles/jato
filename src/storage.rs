//! Storage accounting is separate from replay identity. Only the transaction
//! that inserts an object charges it, even if many builds refer to it.
use crate::manifest::{Manifest, Output};
use crate::scan::Digest;
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

const MINUTE: i64 = 60_000_000; // index timestamps are microseconds
pub const SCHEMA: &str = "
BEGIN IMMEDIATE;
CREATE TABLE IF NOT EXISTS storage_minutes(
 minute INTEGER NOT NULL, checkout TEXT NOT NULL, producer TEXT NOT NULL, artifact TEXT NOT NULL,
 items INTEGER NOT NULL, bytes INTEGER NOT NULL,
 PRIMARY KEY(minute,checkout,producer,artifact)
) WITHOUT ROWID;
INSERT OR IGNORE INTO settings(name,value) VALUES ('storage_tracking_since',unixepoch());
COMMIT;";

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

/// Runs inside the writer transaction after insert-if-absent and before any
/// retirements. A second reference contributes just its own record overhead.
pub fn note(
    tx: &Transaction<'_>,
    time: i64,
    checkout: &str,
    producer: &str,
    metadata: u64,
    manifest: &Manifest,
    mut inserted: HashMap<Digest, u64>,
) -> Result<()> {
    let minute = time / MINUTE;
    let mut totals = BTreeMap::from([("record", (1u64, metadata))]);
    for (outputs, saved) in [(&manifest.outputs, false), (&manifest.saved, true)] {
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
    let mut stmt = tx.prepare_cached(
        "INSERT INTO storage_minutes VALUES (?1,?2,?3,?4,?5,?6)
        ON CONFLICT(minute,checkout,producer,artifact) DO UPDATE SET
        items=items+excluded.items, bytes=bytes+excluded.bytes",
    )?;
    for (kind, (count, bytes)) in totals {
        stmt.execute(params![minute, checkout, producer, kind, count, bytes])?;
    }
    tx.prepare_cached("DELETE FROM storage_minutes WHERE minute <= ?1")?
        .execute([minute - 60])?;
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

pub fn recent(conn: &Connection, time: i64) -> Result<Recent> {
    let minute = time / MINUTE;
    let started: Option<i64> = conn.query_row(
        "SELECT min(value) FROM settings WHERE name='storage_tracking_since'",
        [],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT checkout,producer,artifact,sum(items),sum(bytes)
        FROM storage_minutes WHERE minute BETWEEN ?1 AND ?2 GROUP BY 1,2,3 ORDER BY 5 DESC,1,2,3",
    )?;
    let admissions = stmt
        .query_map([minute - 59, minute], |r| {
            Ok(Admission {
                checkout: r.get(0)?,
                producer: r.get(1)?,
                artifact: r.get(2)?,
                items: r.get(3)?,
                bytes: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Recent {
        since_unix_seconds: ((minute - 59) * 60).max(started.unwrap_or(0)),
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

fn btrfs_bytes(objects: &Path, helper: &[OsString]) -> Result<(u64, u64)> {
    // Scan digest shards only. Temporary staging files are still owned by a
    // writer and may vanish during the scan. compsize can deduplicate across
    // all of its directory arguments in a single invocation.
    let mut shards = Vec::new();
    for entry in fs::read_dir(objects)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.as_encoded_bytes().len() != 2
            || !name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
            || !entry.file_type()?.is_dir()
        {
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
        if !shard.file_type()?.is_dir() {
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

/// Optional live scan, outside any SQLite transaction. A failure preserves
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
    fn btrfs_sample_reads_the_total_and_propagates_reader_errors() {
        let dir = tempfile::tempdir().unwrap();
        let reader = dir.path().join("extent reader");
        fs::write(&reader, "#!/bin/sh\n[ \"$1\" = -b ] && [ \"$2\" = -x ] && [ \"$3\" = \"$0.objects/aa\" ] || exit 3\necho 'TOTAL 50% 2048 4096 8192'\n").unwrap();
        fs::set_permissions(&reader, fs::Permissions::from_mode(0o700)).unwrap();
        let objects = dir.path().join("extent reader.objects");
        fs::create_dir_all(objects.join("aa")).unwrap();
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
