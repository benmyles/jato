//! Reclaim old compiler plans from the index in bounded batches.
//!
//! Only whole builds still add rows to `check_plans`. Their script files
//! stay with their build. Plans from older releases expire after fourteen
//! days, or sooner when this table is over its share of the cache.
//!
//! The supervisor scans the table outside the writer's lock, one stretch
//! at a time. The first scan reads only enough of an undated plan to
//! recover its age. No plan goes until the scan has covered the table.
//! An older writer may replace a plan without updating its age, or remove
//! the plan and leave its timestamp behind. Trimming clears both entries.

use crate::index::Tables;
use crate::mdbx::{RoTxn, RwTxn};
use anyhow::Result;
use std::io::Read;
use std::time::{Duration, Instant};

/// The share of the cache's limit: a hundredth, and no less than room for
/// the plans of a few large checkouts.
const SHARE: u64 = 100;
const LEAST: u64 = 256 << 20;
const MOST: u64 = 8 << 30;

const KEPT_FOR: u64 = 14 * 86_400;

/// Where the look through the table has got to, and that it went all the
/// way through once.
const SEEN_TO: &[u8] = b"plans_seen_to";
const SEEN_ALL: &[u8] = b"plans_seen_all";

/// Work per step of the build supervisor.
pub const LOOK: usize = 128;
pub const TRIM: usize = 32;
pub const PATIENCE: Duration = Duration::from_millis(100);

/// A plan that says nothing of when it was made, or says so in a form
/// that is no longer written, is older than any that does.
const BEFORE_ALL: u64 = 1;

pub fn room(limit: u64) -> u64 {
    if let Some(set) = std::env::var("JATO_PLANS_MAX")
        .ok()
        .and_then(|v| crate::cas::parse_size(&v).ok())
    {
        return set;
    }
    (limit / SHARE).clamp(LEAST, MOST)
}

/// What goes with a build's record and not by its age.
fn untimed(key: &[u8]) -> bool {
    key.first() == Some(&crate::script_files::SCOPE_SCRIPT_FILES)
}

fn known(key: &[u8]) -> Vec<u8> {
    let mut row = Vec::with_capacity(1 + key.len());
    row.push(b'k');
    row.extend_from_slice(key);
    row
}

fn order(secs: u64, key: &[u8]) -> Vec<u8> {
    let mut row = Vec::with_capacity(9 + key.len());
    row.push(b't');
    row.extend_from_slice(&secs.to_be_bytes());
    row.extend_from_slice(key);
    row
}

fn secs(row: &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(row.try_into().ok()?))
}

fn time(tx: &mut RwTxn<'_>, tables: &Tables, key: &[u8], at: u64) -> Result<()> {
    tx.put(tables.plan_times, &known(key), &at.to_le_bytes())?;
    tx.put(tables.plan_times, &order(at, key), &[])
}

fn forget(tx: &mut RwTxn<'_>, tables: &Tables, key: &[u8]) -> Result<()> {
    let row = known(key);
    if let Some(at) = tx.get(tables.plan_times, &row)?.and_then(secs) {
        tx.del(tables.plan_times, &order(at, key))?;
        tx.del(tables.plan_times, &row)?;
    }
    Ok(())
}

/// Only a build's own script files still get written here.
pub fn put(tx: &mut RwTxn<'_>, tables: &Tables, key: &[u8; 33], value: &[u8]) -> Result<()> {
    debug_assert!(untimed(key));
    tx.put(tables.check_plans, key, value)
}

pub fn del(tx: &mut RwTxn<'_>, tables: &Tables, key: &[u8]) -> Result<bool> {
    forget(tx, tables, key)?;
    tx.del(tables.check_plans, key)
}

/// A stretch of the table, looked at without the writer.
pub struct Seen {
    from: Vec<u8>,
    /// The last plan looked at, or nothing at the table's end.
    to: Option<Vec<u8>>,
    /// The plans without a time, and the time each gets.
    found: Vec<(Vec<u8>, u64)>,
}

/// Old records keep their time either in the first sixteen decompressed
/// bytes or in a bounded summary after the checksum. Neither body is used.
fn made_at(key: &[u8], value: &[u8], now: u64) -> u64 {
    let header = || -> Option<u64> {
        match key.first().copied()? {
            3..=5 => {
                let mut head = [0u8; 16];
                let mut frame = zstd::stream::read::Decoder::with_buffer(value)
                    .ok()?
                    .single_frame();
                frame.window_log_max(24).ok()?;
                frame.read_exact(&mut head).ok()?;
                head.starts_with(b"JCP")
                    .then(|| u64::from_le_bytes(head[8..].try_into().unwrap()))
            }
            7 | 8 | 12 => {
                #[derive(serde::Deserialize)]
                struct Time {
                    recorded_at_secs: u64,
                }
                let mut record = crate::wire::Reader(value.strip_prefix(b"JBP2")?);
                record.digest().ok()?;
                let summary = record.bytes().ok()?;
                if summary.len() > 64 << 10 {
                    return None;
                }
                let time: Time = serde_json::from_slice(summary).ok()?;
                Some(time.recorded_at_secs)
            }
            _ => Some(now),
        }
    };
    match header() {
        Some(at) if at != 0 => at.min(now),
        _ => BEFORE_ALL,
    }
}

pub fn seen_all(ro: &RoTxn<'_>, tables: &Tables) -> Result<bool> {
    ro.exists(tables.settings, SEEN_ALL)
}

/// Look at the next plans, at most so many and for at most so long.
pub fn look(
    ro: &RoTxn<'_>,
    tables: &Tables,
    now: u64,
    most: usize,
    patience: Duration,
) -> Result<Seen> {
    let started = Instant::now();
    // Seen once, a plan without a time is a new one.
    let read = !seen_all(ro, tables)?;
    let from = ro
        .get(tables.settings, SEEN_TO)?
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    let mut cursor = ro.cursor(tables.check_plans)?;
    let mut item = if from.is_empty() {
        cursor.first()?
    } else {
        match cursor.set_range(&from)? {
            Some((key, _)) if key == from => cursor.next()?,
            other => other,
        }
    };
    let mut seen = Seen {
        from,
        to: None,
        found: Vec::new(),
    };
    let mut looked = 0;
    while let Some((key, value)) = item {
        if untimed(key) {
            item = cursor.set_range(&[crate::script_files::SCOPE_SCRIPT_FILES + 1])?;
            continue;
        }
        if looked == most || (looked > 0 && started.elapsed() >= patience) {
            return Ok(seen);
        }
        looked += 1;
        if !ro.exists(tables.plan_times, &known(key))? {
            let at = if read { made_at(key, value, now) } else { now };
            seen.found.push((key.to_vec(), at));
        }
        seen.to = Some(key.to_vec());
        item = cursor.next()?;
    }
    // The end of the table.
    seen.to = None;
    Ok(seen)
}

/// Keep what a look found, unless another writer has been over the same
/// stretch meanwhile.
pub fn note(tx: &mut RwTxn<'_>, tables: &Tables, seen: Seen) -> Result<()> {
    let at = tx
        .get(tables.settings, SEEN_TO)?
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    if at != seen.from {
        return Ok(());
    }
    for (key, secs) in seen.found {
        if tx.exists(tables.check_plans, &key)? && !tx.exists(tables.plan_times, &known(&key))? {
            time(tx, tables, &key, secs)?;
        }
    }
    match seen.to {
        Some(to) => tx.put(tables.settings, SEEN_TO, &to),
        None => {
            tx.del(tables.settings, SEEN_TO)?;
            tx.put(tables.settings, SEEN_ALL, &[1])
        }
    }
}

fn oldest(row: Option<(&[u8], &[u8])>) -> Option<(u64, Vec<u8>)> {
    let (row, _) = row?;
    (row.len() >= 9 && row[0] == b't').then(|| {
        (
            u64::from_be_bytes(row[1..9].try_into().unwrap()),
            row.to_vec(),
        )
    })
}

/// Whether there is a plan to take away.
pub fn due(ro: &RoTxn<'_>, tables: &Tables, room: u64, now: u64) -> Result<bool> {
    if !seen_all(ro, tables)? {
        return Ok(false);
    }
    // A large set of script records alone can exceed this budget. With
    // no plans to trim, taking a writer would never make progress.
    let Some((at, _)) = oldest(ro.cursor(tables.plan_times)?.set_range(b"t")?) else {
        return Ok(false);
    };
    Ok(at.saturating_add(KEPT_FOR) < now || ro.table_bytes(tables.check_plans)? > room)
}

/// Take away the plans written longest ago, while they are over their room
/// or too old to be used: how many went, and their bytes.
pub fn trim(
    tx: &mut RwTxn<'_>,
    tables: &Tables,
    room: u64,
    now: u64,
    most: usize,
) -> Result<(u64, u64)> {
    let mut gone = (0, 0);
    if !tx.exists(tables.settings, SEEN_ALL)? {
        return Ok(gone);
    }
    for _ in 0..most {
        let Some((at, row)) = oldest(tx.scan(tables.plan_times)?.set_range(b"t")?) else {
            break;
        };
        if at.saturating_add(KEPT_FOR) >= now && tx.table_bytes(tables.check_plans)? <= room {
            break;
        }
        let key = &row[9..];
        // A time an earlier Jato left behind is of no plan any more.
        if tx.get(tables.plan_times, &known(key))?.and_then(secs) == Some(at) {
            if !untimed(key)
                && let Some(len) = tx.get(tables.check_plans, key)?.map(<[u8]>::len)
            {
                tx.del(tables.check_plans, key)?;
                gone.0 += 1;
                gone.1 += len as u64;
            }
            tx.del(tables.plan_times, &known(key))?;
        }
        tx.del(tables.plan_times, &row)?;
    }
    Ok(gone)
}

/// The room the plans take, and whether all were seen.
pub fn size(ro: &RoTxn<'_>, tables: &Tables) -> Result<(u64, bool)> {
    Ok((ro.table_bytes(tables.check_plans)?, seen_all(ro, tables)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cas::Store;

    const LONG: Duration = Duration::from_secs(60);

    /// A plan as an earlier Jato leaves one: no time beside it.
    fn bare(store: &Store, key: &[u8], value: &[u8]) {
        let mut tx = store.index().begin_rw().unwrap();
        tx.put(store.tables().check_plans, key, value).unwrap();
        tx.commit().unwrap();
    }

    /// Simulate a plan written with its timestamp by a previous release.
    fn write(store: &Store, key: &[u8], value: &[u8], at: u64) {
        let mut tx = store.index().begin_rw().unwrap();
        tx.put(store.tables().check_plans, key, value).unwrap();
        forget(&mut tx, store.tables(), key).unwrap();
        time(&mut tx, store.tables(), key, at).unwrap();
        tx.commit().unwrap();
    }

    /// One look and what is kept of it. True at the table's end.
    fn stretch(store: &Store, now: u64) -> bool {
        let seen = {
            let ro = store.index().begin_ro().unwrap();
            look(&ro, store.tables(), now, LOOK, LONG).unwrap()
        };
        let end = seen.to.is_none();
        let mut tx = store.index().begin_rw().unwrap();
        note(&mut tx, store.tables(), seen).unwrap();
        tx.commit().unwrap();
        end
    }

    fn take(store: &Store, room: u64, now: u64, most: usize) -> (u64, u64) {
        let mut tx = store.index().begin_rw().unwrap();
        let gone = trim(&mut tx, store.tables(), room, now, most).unwrap();
        tx.commit().unwrap();
        gone
    }

    fn bytes(store: &Store) -> u64 {
        let ro = store.index().begin_ro().unwrap();
        size(&ro, store.tables()).unwrap().0
    }

    fn plans(store: &Store) -> u64 {
        let ro = store.index().begin_ro().unwrap();
        ro.entries(store.tables().check_plans).unwrap()
    }

    fn times(store: &Store) -> Vec<(u8, Vec<u8>)> {
        let ro = store.index().begin_ro().unwrap();
        let mut cursor = ro.cursor(store.tables().plan_times).unwrap();
        let mut rows = Vec::new();
        let mut item = cursor.first().unwrap();
        while let Some((row, _)) = item {
            rows.push((row[0], row[1..].to_vec()));
            item = cursor.next().unwrap();
        }
        rows
    }

    fn key(id: u32) -> Vec<u8> {
        let mut key = vec![40];
        key.extend_from_slice(&id.to_be_bytes());
        key
    }

    #[test]
    fn plans_over_their_room_go_by_when_they_were_last_written() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let plan = vec![7u8; 40 << 10];
        // Written out of order, and the second one again much later.
        for (id, at) in [(3, 300), (1, 100), (2, 200), (4, 400), (5, 500), (6, 600)] {
            write(&store, &key(id), &plan, at);
        }
        write(&store, &key(2), &plan, 700);
        assert!(stretch(&store, 1_000));
        let all = bytes(&store);
        assert!(all >= 6 * plan.len() as u64);

        // Nothing goes while there is room, and no more than a writer may take.
        assert_eq!(take(&store, all, 1_000, 48), (0, 0));
        assert_eq!(take(&store, 0, 1_000, 1), (1, plan.len() as u64));
        assert!(store.get_check_plan(&key(1)).is_none());

        // Room for three: the three written last stay, the rewritten one among them.
        let gone = take(&store, 3 * (plan.len() as u64 + 8192), 1_000, 48);
        assert_eq!(gone.0, 2);
        for id in [1, 3, 4] {
            assert!(store.get_check_plan(&key(id)).is_none(), "{id}");
        }
        for id in [5, 6, 2] {
            assert_eq!(store.get_check_plan(&key(id)), Some(plan.clone()), "{id}");
        }
        // One time by the plan and one in order for each plan that is left.
        let rows = times(&store);
        assert_eq!(rows.iter().filter(|row| row.0 == b'k').count(), 3);
        assert_eq!(rows.iter().filter(|row| row.0 == b't').count(), 3);

        // A plan that is removed leaves no time behind.
        let mut tx = store.index().begin_rw().unwrap();
        assert!(del(&mut tx, store.tables(), &key(5)).unwrap());
        tx.commit().unwrap();
        assert_eq!(times(&store).len(), 4);
    }

    #[test]
    fn a_plan_too_old_to_be_used_goes_whatever_room_there_is() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let now = 10 * KEPT_FOR;
        write(&store, &key(1), b"old", now - KEPT_FOR - 1);
        write(&store, &key(2), b"kept", now - KEPT_FOR);
        write(&store, &key(3), b"new", now - 5);
        let due_now = |room| {
            let ro = store.index().begin_ro().unwrap();
            due(&ro, store.tables(), room, now).unwrap()
        };
        // Not before every plan was seen once.
        assert!(!due_now(u64::MAX));
        assert_eq!(take(&store, u64::MAX, now, 48), (0, 0));
        assert!(stretch(&store, now));
        assert!(due_now(u64::MAX));
        assert_eq!(take(&store, u64::MAX, now, 48), (1, 3));
        assert!(!due_now(u64::MAX));
        assert!(due_now(0));
        assert!(store.get_check_plan(&key(1)).is_none());
        assert_eq!(store.get_check_plan(&key(2)), Some(b"kept".to_vec()));
        assert_eq!(store.get_check_plan(&key(3)), Some(b"new".to_vec()));
    }

    #[test]
    fn script_files_expire_only_with_the_build() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let proof = crate::script_files::record_key(&[9; 32]);
        let mut tx = store.index().begin_rw().unwrap();
        put(&mut tx, store.tables(), &proof, b"proof").unwrap();
        tx.commit().unwrap();
        bare(
            &store,
            &crate::script_files::record_key(&[8; 32]),
            b"earlier",
        );
        write(&store, &key(1), b"plan", 100);
        bare(&store, &[1, 1], b"before it");
        assert!(stretch(&store, 10 * KEPT_FOR));
        // Neither has a time, and neither goes for room or for its age.
        assert_eq!(times(&store).len(), 4);
        assert_eq!(take(&store, 0, 10 * KEPT_FOR, 48).0, 2);
        assert_eq!(plans(&store), 2);
        assert_eq!(store.get_check_plan(&proof), Some(b"proof".to_vec()));
        // Even a stale timestamp cannot make the script files expire.
        let mut tx = store.index().begin_rw().unwrap();
        time(&mut tx, store.tables(), &proof, 100).unwrap();
        tx.commit().unwrap();
        assert_eq!(take(&store, 0, 10 * KEPT_FOR, 48), (0, 0));
        assert_eq!(store.get_check_plan(&proof), Some(b"proof".to_vec()));
        {
            let ro = store.index().begin_ro().unwrap();
            assert!(!due(&ro, store.tables(), 0, 10 * KEPT_FOR).unwrap());
        }
        // The index takes it away with the build's record.
        let mut tx = store.index().begin_rw().unwrap();
        assert!(del(&mut tx, store.tables(), &proof).unwrap());
        tx.commit().unwrap();
        assert_eq!(plans(&store), 1);
        assert!(times(&store).is_empty());
    }

    #[test]
    fn plans_an_earlier_jato_wrote_are_looked_at_before_any_goes() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let plan = vec![9u8; 24 << 10];
        // More than one stretch of plans without a time, as an earlier
        // Jato left them, and one this Jato wrote a long time ago.
        let old = LOOK as u32 + 40;
        for id in 0..old {
            bare(&store, &key(id), &plan);
        }
        write(&store, &key(old), &plan, 50);

        // Over their room, and nothing goes: the one plan with a time is
        // not the oldest for all anybody knows.
        assert_eq!(take(&store, 0, 1_000, 48), (0, 0));
        assert!(!stretch(&store, 1_000));
        assert_eq!(take(&store, 0, 1_000, 48), (0, 0));
        // A look another writer made of the same stretch is not kept twice.
        let late = {
            let ro = store.index().begin_ro().unwrap();
            look(&ro, store.tables(), 2_000, LOOK, LONG).unwrap()
        };
        assert!(stretch(&store, 1_000));
        let mut tx = store.index().begin_rw().unwrap();
        note(&mut tx, store.tables(), late).unwrap();
        tx.commit().unwrap();
        let rows = times(&store);
        assert_eq!(
            rows.iter().filter(|row| row.0 == b'k').count(),
            old as usize + 1
        );
        assert_eq!(
            rows.iter().filter(|row| row.0 == b't').count(),
            old as usize + 1
        );

        // Seen once, the oldest go: the plan this Jato wrote at 50 first,
        // then those found at 1000.
        assert_eq!(take(&store, 0, 1_000, 1).0, 1);
        assert!(store.get_check_plan(&key(old)).is_none());
        assert_eq!(take(&store, 0, 1_000, 16).0, 16);
        assert_eq!(plans(&store), old as u64 - 16);

        // What an earlier Jato writes afterwards is found by a later look
        // that reads no plan, and what it removed leaves a time that goes
        // without taking anything with it.
        bare(&store, &key(900_000), b"not read");
        let mut tx = store.index().begin_rw().unwrap();
        tx.del(store.tables().check_plans, &key(100)).unwrap();
        tx.commit().unwrap();
        let before = times(&store).len();
        while !stretch(&store, 3_000) {}
        assert_eq!(times(&store).len(), before + 2);
        // Room for one plan: the one written last is the one that stays.
        while plans(&store) > 1 {
            assert!(take(&store, 4096, 3_000, 48).0 > 0);
        }
        assert_eq!(
            store.get_check_plan(&key(900_000)),
            Some(b"not read".to_vec())
        );
        assert_eq!(times(&store).len(), 2);
    }

    #[test]
    fn a_look_ends_when_its_time_is_up() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        for id in 0..10 {
            bare(&store, &key(id), b"plan");
        }
        let ro = store.index().begin_ro().unwrap();
        let short = look(&ro, store.tables(), 1_000, LOOK, Duration::ZERO).unwrap();
        assert_eq!(short.found.len(), 1);
        assert_eq!(short.to, Some(key(0)));
        let few = look(&ro, store.tables(), 1_000, 4, LONG).unwrap();
        assert_eq!(few.found.len(), 4);
        assert_eq!(few.to, Some(key(3)));
    }

    /// A build's supervisor catching up with what an earlier Jato left.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_supervisor_reclaims_old_plans_under_a_small_limit() {
        const ROOM: &str = "400KiB";
        const NAME: &str = "plans::tests::the_supervisor_reclaims_old_plans_under_a_small_limit";
        if std::env::var("JATO_PLANS_MAX").as_deref() != Ok(ROOM) {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env("JATO_PLANS_MAX", ROOM)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let plan = vec![3u8; 30 << 10];
        let old = 3 * LOOK as u32;
        for id in 0..old {
            bare(&store, &key(id), &plan);
        }
        write(&store, &key(old), &plan, u64::MAX / 2);
        let first = bytes(&store);
        let stop = std::sync::atomic::AtomicBool::new(true);
        // A build that is over, and a cache another process is tending.
        store.tend_plans_until(&stop);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let other = crate::ofd_lock::OfdLock::try_lock(&store.dir, "plans", 0)
            .unwrap()
            .unwrap();
        store.tend_plans_until(&stop);
        assert_eq!(bytes(&store), first);
        assert!(times(&store).len() == 2 && !store.stats(false).unwrap().plans_seen);
        drop(other);
        // It goes on until there is nothing left to do.
        store.tend_plans_until(&stop);
        let stats = store.stats(false).unwrap();
        assert!(stats.plans_seen);
        assert_eq!(stats.plan_room, 400 << 10);
        assert_eq!(stats.plan_bytes, bytes(&store));
        assert!(bytes(&store) <= (400 << 10) + 4096);
        assert_eq!(store.get_check_plan(&key(old)), Some(plan.clone()));
        assert_eq!(times(&store).len() as u64, 2 * plans(&store));
        let ro = store.index().begin_ro().unwrap();
        assert!(!due(&ro, store.tables(), 400 << 10, 1_000).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_plan_without_a_time_gets_the_time_it_says_it_was_made_at() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("cache")).unwrap();
        let record = |at: u64| {
            let mut raw = b"JCP3".to_vec();
            raw.extend_from_slice(&1u32.to_le_bytes());
            raw.extend_from_slice(&at.to_le_bytes());
            raw.extend_from_slice(&[5u8; 9000]);
            zstd::bulk::compress(&raw, 1).unwrap()
        };
        let made = |id: u8| vec![4, id];
        bare(&store, &made(1), &record(800));
        bare(&store, &made(2), &record(200));
        // One that says a time still to come, one that says nothing, one
        // in the form test plans had before, and a kind that is not read.
        bare(&store, &made(3), &record(5_000));
        bare(&store, &made(4), b"no plan");
        bare(&store, &[8, 5], b"JBP1 and the rest");
        bare(&store, &[9, 6], b"JTB1 and the rest");
        let mut summary = crate::wire::Writer(b"JBP2".to_vec());
        summary.0.extend_from_slice(&[0; 32]);
        summary.bytes(br#"{"recorded_at_secs":400,"other":false}"#);
        bare(&store, &[8, 7], &summary.0);
        let mut big = crate::wire::Writer(summary.0[..36].to_vec());
        let mut json = br#"{"recorded_at_secs":500}"#.to_vec();
        json.resize((64 << 10) + 1, b' ');
        big.bytes(&json);
        bare(&store, &[12, 8], &big.0);
        assert!(stretch(&store, 1_000));
        let order: Vec<_> = times(&store)
            .into_iter()
            .filter(|row| row.0 == b't')
            .map(|row| (u64::from_be_bytes(row.1[..8].try_into().unwrap()), row.1[9]))
            .collect();
        assert_eq!(
            order,
            [
                (1, 4),
                (1, 5),
                (1, 8),
                (200, 2),
                (400, 7),
                (800, 1),
                (1_000, 3),
                (1_000, 6)
            ]
        );
        assert_eq!(take(&store, 0, 1_000, 4).0, 4);
        assert!(store.get_check_plan(&made(2)).is_none());
        assert!(store.get_check_plan(&made(1)).is_some());
    }
}
