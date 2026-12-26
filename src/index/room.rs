//! Make room while Cargo runs. A publisher still enforces the limit.
//! The worker can disappear at any point. Keep one list of names in
//! the transaction that drops their last references, and check them
//! again before unlinking. Only the worker ever consumes that list.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::park_timeout;

const FILES: &[u8] = b"room_files";
const DONE: &[u8] = b"room_done";
const ROWS: usize = 8;
const RESERVE: usize = 8;
const CHECKPOINT: usize = 128;

pub(crate) struct Cache<'a> {
    pub env: &'a Env,
    pub tables: &'a Tables,
    pub dir: &'a Path,
    pub stamps: &'a crate::stamps::StampCache,
    pub objects: &'a Directory,
    pub limit: u64,
}

#[derive(Default)]
struct Cycle {
    owner: Option<OfdLock>,
    limit: Option<u64>,
}

enum Step {
    Idle,
    Busy,
    More,
}

// No lease or transaction survives a pause. Retry where we stopped,
// including when a publisher beat us to writing the checkpoint.
fn retry<T>(
    stop: &AtomicBool,
    mut attempt: impl FnMut() -> Result<Option<T>>,
) -> Result<Option<T>> {
    while !stop.load(Ordering::Acquire) {
        if let Some(done) = attempt()? {
            return Ok(Some(done));
        }
        park_timeout(Duration::from_millis(50));
    }
    Ok(None)
}

impl Cache<'_> {
    pub fn tend(&self, stop: &AtomicBool) {
        let mut cycle = Cycle::default();
        while !stop.load(Ordering::Acquire) {
            match self.step(&mut cycle, stop) {
                Ok(Step::Idle) => {
                    cycle = Cycle::default();
                    park_timeout(Duration::from_secs(1));
                }
                Ok(Step::Busy) => park_timeout(Duration::from_millis(50)),
                Ok(Step::More) => {}
                Err(err) => {
                    crate::command::log("room", format_args!("stopped: {err:#}"));
                    return;
                }
            }
        }
    }

    fn step(&self, cycle: &mut Cycle, stop: &AtomicBool) -> Result<Step> {
        let ro = self.env.begin_ro()?;
        let limit = get_u64_setting(&ro, self.tables, b"limit")?.unwrap_or(self.limit);
        let target = crate::cas::trim_target(limit);

        let pending = ro.exists(self.tables.settings, FILES)?;
        if !pending {
            let used = get_counter_ro(&ro, self.tables, b"bytes")?.max(0) as u64;
            if used <= target
                || (cycle.limit != Some(limit) && used < target + (limit - target) / 2)
            {
                return Ok(Step::Idle);
            }
        }
        if cycle.owner.is_none() {
            cycle.owner = OfdLock::try_lock(self.dir, "room", 0)?;
            // Take a new snapshot after acquiring ownership.
            return Ok(if cycle.owner.is_some() {
                Step::More
            } else {
                Step::Idle
            });
        }
        if pending {
            return self.drain(ro, stop);
        }
        cycle.limit = Some(limit);
        self.trim(ro, limit, target, stop)
    }

    fn trim(&self, ro: RoTxn<'_>, limit: u64, target: u64, stop: &AtomicBool) -> Result<Step> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
        let tables = self.tables;
        // Score against a snapshot. Keep the exact row to notice a
        // replacement or a use since then, including by another process.
        let learning = crate::retain::enabled();
        let scored = if learning {
            crate::retain::choose(&ro, tables, now, ROWS, false)?
        } else {
            crate::retain::Batch::default()
        };
        let weights = scored.weights();
        let mut removed = Removals::default();
        let choices = if learning {
            EvictionCandidate::scored(&scored)
        } else {
            scan_eviction_batch(&ro, tables, now, &mut removed, &mut None)?
        };
        let mut batch = Vec::new();
        let mut left = UNLINK_BATCH;
        for choice in choices {
            let Some(row) = ro
                .get(tables.entries, &choice.key)?
                .and_then(EntryRow::decode)
            else {
                continue;
            };
            // A publisher can have to make room even where everything
            // is in use. This worker can afford to wait.
            if now.saturating_sub(row.used) < crate::retain::FRESH_US {
                continue;
            }
            let count = ro
                .get(tables.entry_outputs, &row.id.to_be_bytes())?
                .map_or(0, |v| v.len() / 32);
            if count > left {
                continue;
            }
            left -= count;
            batch.push((choice, row.encode()));
            if batch.len() == ROWS || left == 0 {
                break;
            }
        }
        drop(ro);
        if batch.is_empty() || stop.load(Ordering::Acquire) {
            return Ok(Step::Idle);
        }
        let Some(mut writer) = WriteGuard::try_begin(self.env, self.dir, "room")? else {
            return Ok(Step::Busy);
        };
        let start = Instant::now();
        let rw = &mut writer.tx;
        let before = usage_rw(rw, tables)?;
        if before <= target
            || get_u64_setting_rw(rw, tables, b"limit")?.unwrap_or(self.limit) != limit
            || rw.exists(tables.settings, FILES)?
        {
            return Ok(Step::Idle);
        }
        let mut used = before;
        for (choice, row) in batch {
            if stop.load(Ordering::Acquire) {
                return Ok(Step::Idle);
            }
            if rw.get(tables.entries, &choice.key)? != Some(&row[..]) {
                continue;
            }
            choice.evict(
                rw,
                tables,
                self.dir,
                now,
                learning.then_some(&weights),
                &mut removed,
            )?;
            used = usage_rw(rw, tables)?;
            if used <= target || removed.unlinks >= EVICT_UNLINKS {
                break;
            }
        }
        if removed.entries == 0 {
            return Ok(Step::Busy);
        }
        if stop.load(Ordering::Acquire) {
            return Ok(Step::Idle);
        }
        if learning {
            crate::retain::settle(rw, tables, &scored, now)?;
        }
        add_counter(rw, tables, b"evicted", removed.entries as i64)?;
        add_counter(
            rw,
            tables,
            b"evicted_bytes",
            before.saturating_sub(used) as i64,
        )?;
        if let Some(mut files) = removed.files.take() {
            anyhow::ensure!(
                files.spill.is_none(),
                "too many files for a background trim"
            );
            files.records.sort_unstable_by_key(|name| name[0]);
            rw.put(tables.settings, FILES, files.records.as_flattened())?;
            removed.unlinks = 0;
        }
        removed.elapsed = start.elapsed();
        writer.record_removals(Removals::default(), removed);
        writer.commit_deferred(self.env, self.stamps)?;
        Ok(Step::More)
    }

    fn drain(&self, ro: RoTxn<'_>, stop: &AtomicBool) -> Result<Step> {
        let bytes = ro
            .get(self.tables.settings, FILES)?
            .context("missing room files")?;
        let (names, tail) = bytes.as_chunks::<33>();
        let done = get_u64_setting(&ro, self.tables, DONE)?.unwrap_or(0);
        anyhow::ensure!(
            tail.is_empty() && names.len() <= UNLINK_BATCH && done <= names.len() as u64,
            "invalid room files"
        );
        let end = names.len().min(done as usize + CHECKPOINT);
        let finished = end == names.len();
        let next = names[done as usize..end].to_vec();
        drop(ro);
        for group in next.chunks(RESERVE) {
            if retry(stop, || self.unlink(group, || stop.load(Ordering::Acquire)))?.is_none() {
                return Ok(Step::Idle);
            }
        }
        // A lost checkpoint only costs another check of these names.
        let Some(mut writer) = retry(stop, || WriteGuard::try_begin(self.env, self.dir, "room"))?
        else {
            return Ok(Step::Idle);
        };
        if finished {
            writer.tx.del(self.tables.settings, FILES)?;
            writer.tx.del(self.tables.settings, DONE)?;
        } else {
            set_u64_setting(&mut writer.tx, self.tables, DONE, end as u64)?;
        }
        writer.commit_deferred(self.env, self.stamps)?;
        Ok(Step::More)
    }

    fn unlink(&self, group: &[[u8; 33]], mut stopped: impl FnMut() -> bool) -> Result<Option<()>> {
        let requested = Instant::now();
        let Some(gate) = IndexLock::try_for_cleanup(self.dir)? else {
            return Ok(None);
        };
        let acquired = Instant::now();
        let ro = self.env.begin_ro()?;
        let mut free = Vec::with_capacity(group.len());
        for name in group {
            // A new owner under either storage encoding takes precedence.
            if !ro.exists(self.tables.objects, &name[..32])? {
                free.push(*name);
            }
        }
        drop(ro);
        if !free.is_empty() && !gate.reserve(&free, &[]) {
            return Ok(None);
        }
        let released = Instant::now();
        let mut count = 0;
        for name in &free {
            if stopped() {
                break;
            }
            let (digest, packed) = name.split_first_chunk::<32>().unwrap();
            let path = crate::cas::object_path(self.dir, digest, packed[0] != 0);
            match self
                .objects
                .child(&format!("{:02x}", digest[0]))
                .and_then(|dir| dir.remove_file(&path))
            {
                Ok(()) => count += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
            }
        }
        drop(gate);
        let elapsed = released.elapsed();
        let mut timing = WriterTiming::new("room", requested, acquired, acquired, false);
        timing.released = Some(released);
        timing.phases.check = released.duration_since(acquired);
        if count == 0 {
            timing.report(self.stamps, released, false);
            return Ok(Some(()));
        }
        timing.deferred_time = elapsed;
        timing.deferred_unlinks = count;
        timing.removals = Some((
            Removals::default(),
            Removals {
                elapsed,
                unlink_time: elapsed,
                unlinks: count,
                ..Default::default()
            },
        ));
        timing.report(self.stamps, released, false);
        for (counter, n) in [
            ("index_room_unlinks", count),
            ("index_room_unlink_us", elapsed.as_micros() as u64),
        ] {
            self.stamps
                .add_counter(crate::stamps::counter_slot(counter).unwrap(), n);
        }
        Ok(Some(()))
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{charge_entries, trim_key};
    use super::*;

    fn exercise(test: impl FnOnce(&Cache<'_>) -> Result<()>) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let (env, tables) = open_index(dir)?;
        fs::create_dir_all(dir.join("objects"))?;
        test(&Cache {
            env: &env,
            tables: &tables,
            dir,
            stamps: &crate::stamps::StampCache::open(dir)?,
            objects: &Directory::in_cache(dir, "objects")?,
            limit: 20 * (ENTRY_OVERHEAD + (1 << 20)),
        })
    }

    fn file(cache: &Cache<'_>, n: u64, packed: bool) -> Result<PathBuf> {
        let path = object_path(cache.dir, &trim_key(n), packed);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"original")?;
        Ok(path)
    }

    #[test]
    fn halfway_into_the_cushion_one_supervisor_starts_and_another_can_finish() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env, tables, dir, ..
            } = *cache;
            let stop = AtomicBool::new(false);
            let mut first = Cycle::default();
            let mut other = Cycle::default();
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 0..18, 1, 1 << 20)?;
            rw.commit()?;
            assert!(matches!(cache.step(&mut first, &stop)?, Step::Idle));
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 18..19, 1, 1 << 20)?;
            rw.commit()?;
            assert!(matches!(cache.step(&mut first, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut other, &stop)?, Step::Idle));
            assert!(matches!(cache.step(&mut first, &stop)?, Step::More));
            assert!(env.begin_ro()?.exists(tables.settings, FILES)?);
            drop(first);
            assert!(matches!(cache.step(&mut other, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut other, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut other, &stop)?, Step::Idle));
            let ro = env.begin_ro()?;
            assert!(!ro.exists(tables.settings, FILES)?);
            assert_eq!(get_counter_ro(&ro, tables, b"evicted")?, 1);
            Ok(())
        })
    }

    #[test]
    fn a_use_after_the_snapshot_spares_the_record_until_it_is_idle_again() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env,
                tables,
                dir,
                limit,
                ..
            } = *cache;
            let target = crate::cas::trim_target(limit);
            let stop = AtomicBool::new(false);
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 0..20, 1, 1 << 20)?;
            rw.commit()?;

            let old = env.begin_ro()?;
            std::thread::scope(|scope| {
                scope
                    .spawn(|| -> Result<()> {
                        let mut rw = env.begin_rw()?;
                        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as i64;
                        for n in 0..20 {
                            touch_entry(&mut rw, tables, &trim_key(n), now)?;
                        }
                        rw.commit()
                    })
                    .join()
                    .unwrap()
            })?;
            assert!(matches!(cache.trim(old, limit, target, &stop)?, Step::Busy));
            assert!(matches!(
                cache.trim(env.begin_ro()?, limit, target, &stop)?,
                Step::Idle
            ));
            let ro = env.begin_ro()?;
            assert_eq!(get_counter_ro(&ro, tables, b"bytes")? as u64, limit);
            assert!(!ro.exists(tables.settings, FILES)?);
            Ok(())
        })
    }

    #[test]
    fn rows_and_names_go_together_and_the_next_build_spares_a_new_owner() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env,
                tables,
                dir,
                limit,
                ..
            } = *cache;
            let target = crate::cas::trim_target(limit);
            let stop = AtomicBool::new(false);
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 0..20, 1, 1 << 20)?;
            rw.commit()?;
            let mut files = HashMap::new();
            for n in 0..20 {
                files.insert(trim_key(n), (n, file(cache, n, false)?));
            }
            let busy = IndexLock::try_lock(dir)?.unwrap();
            assert!(matches!(
                cache.trim(env.begin_ro()?, limit, target, &stop)?,
                Step::Busy
            ));
            drop(busy);
            assert!(matches!(
                cache.trim(env.begin_ro()?, limit, target, &stop)?,
                Step::More
            ));
            let ro = env.begin_ro()?;
            let names = ro
                .get(tables.settings, FILES)?
                .unwrap()
                .as_chunks::<33>()
                .0
                .to_vec();
            assert_eq!(names.len(), 2);
            assert!(get_u64_setting(&ro, tables, b"capacity_trim_limit")?.is_none());
            assert_eq!(get_counter_ro(&ro, tables, b"bytes")? as u64, target);
            for name in &names {
                assert!(!ro.exists(tables.objects, &name[..32])?);
                assert!(files[&name[..32]].1.exists());
            }
            drop(ro);
            let busy = IndexLock::try_lock(dir)?.unwrap();
            assert!(cache.unlink(&names, || false)?.is_none());
            drop(busy);

            // Stop between names, before the checkpoint. The next
            // supervisor finds them again, including one adopted anew.
            let mut calls = 0;
            cache
                .unlink(&names, || {
                    assert!(OfdLock::try_lock(dir, "index-writer", 1).unwrap().is_some());
                    calls += 1;
                    calls > 1
                })?
                .unwrap();
            let (n, first) = &files[&names[0][..32]];
            let second = &files[&names[1][..32]].1;
            assert!(!first.exists());
            assert!(second.exists());
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, *n..*n + 1, 2, 1 << 20)?;
            fs::write(first, b"new")?;
            rw.commit()?;
            cache.drain(env.begin_ro()?, &stop)?;
            assert_eq!(fs::read(first)?, b"new");
            assert!(!second.exists());
            assert!(!env.begin_ro()?.exists(tables.settings, FILES)?);
            let counts = cache
                .stamps
                .read_counters()
                .into_iter()
                .collect::<BTreeMap<_, _>>();
            assert_eq!(counts["index_unlinks"], 2);
            assert_eq!(counts["index_room_unlinks"], 2);
            assert_eq!(counts["index_deferred_unlinks"], 2);
            Ok(())
        })
    }

    #[test]
    fn a_replaced_shard_keeps_its_files_and_the_list_for_another_build() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env, tables, dir, ..
            } = *cache;
            let stop = AtomicBool::new(false);
            let path = file(cache, 0, false)?;
            let shard = path.parent().unwrap();
            let elsewhere = dir.join("elsewhere");
            fs::rename(shard, &elsewhere)?;
            std::os::unix::fs::symlink(&elsewhere, shard)?;
            let mut files = PendingUnlinks::default();
            files.push(&trim_key(0), false)?;
            let mut rw = env.begin_rw()?;
            rw.put(tables.settings, FILES, files.records.as_flattened())?;
            rw.commit()?;
            assert!(cache.drain(env.begin_ro()?, &stop).is_err());
            assert_eq!(fs::read(&path)?, b"original");
            assert!(env.begin_ro()?.exists(tables.settings, FILES)?);
            fs::remove_file(shard)?;
            fs::rename(elsewhere, shard)?;
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(!path.exists());
            Ok(())
        })
    }

    #[test]
    fn a_checkpoint_bounds_how_many_names_can_be_examined_twice() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env, tables, dir, ..
            } = *cache;
            let mut files = PendingUnlinks::default();
            for n in 0..=CHECKPOINT as u64 {
                files.push(&trim_key(n), true)?;
            }
            let first = file(cache, 0, true)?;
            let adopted = file(cache, 1, true)?;
            let last = file(cache, CHECKPOINT as u64, true)?;
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 1..2, 1, 1 << 20)?;
            rw.put(tables.settings, FILES, files.records.as_flattened())?;
            rw.commit()?;
            let stop = AtomicBool::new(false);
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(!first.exists());
            assert!(adopted.exists(), "an owner protects both storage encodings");
            assert_eq!(
                get_u64_setting(&env.begin_ro()?, tables, DONE)?,
                Some(CHECKPOINT as u64)
            );
            stop.store(true, Ordering::Release);
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(last.exists());
            stop.store(false, Ordering::Release);
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(!last.exists());
            let ro = env.begin_ro()?;
            assert!(!ro.exists(tables.settings, FILES)?);
            assert!(!ro.exists(tables.settings, DONE)?);
            Ok(())
        })
    }
}
