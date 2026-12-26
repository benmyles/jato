//! Make room while Cargo runs. A publisher still enforces the limit.
//! The worker can disappear at any point. Keep batches of names in
//! the transaction that drops their last references, and check them
//! again before unlinking. Only the worker ever consumes the queue.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::park_timeout;

const QUEUE: &[u8] = b"room_queue";
const SLOTS: u8 = 64;
const ROWS: usize = 8;
const RESERVE: usize = 8;
const CHECKPOINT: usize = 128;

// One immutable value per batch. A publisher reads only the six-byte
// header and writes its own names. Count even a partly drained batch in
// full so a stalled queue can never hold more than UNLINK_BATCH names.
#[derive(Default)]
struct Queue {
    head: u8,
    batches: u8,
    names: u16,
    done: u16,
}

fn slot(at: u8) -> [u8; 11] {
    let mut key = *b"room_batch\0";
    key[10] = at;
    key
}

impl Queue {
    fn read(view: &impl crate::retain::Reads, tables: &Tables) -> Result<Option<Self>> {
        let Some(raw) = view.read(tables.settings, QUEUE)? else {
            return Ok(Some(Self::default()));
        };
        let &[head, batches, n, m, d, e] = raw else {
            return Ok(None);
        };
        let names = u16::from_le_bytes([n, m]);
        let done = u16::from_le_bytes([d, e]);
        Ok((head < SLOTS
            && (1..=SLOTS).contains(&batches)
            && (usize::from(batches)..=UNLINK_BATCH).contains(&usize::from(names))
            && done < names)
            .then_some(Self {
                head,
                batches,
                names,
                done,
            }))
    }

    fn save(&self, rw: &mut RwTxn<'_>, tables: &Tables) -> Result<()> {
        if self.batches == 0 {
            rw.del(tables.settings, QUEUE)?;
        } else {
            let [n, m] = self.names.to_le_bytes();
            let [d, e] = self.done.to_le_bytes();
            rw.put(
                tables.settings,
                QUEUE,
                &[self.head, self.batches, n, m, d, e],
            )?;
        }
        Ok(())
    }

    fn push(mut self, rw: &mut RwTxn<'_>, tables: &Tables, names: &[[u8; 33]]) -> Result<bool> {
        if self.batches == SLOTS
            || names.is_empty()
            || usize::from(self.names) + names.len() > UNLINK_BATCH
        {
            return Ok(false);
        }
        let tail = slot((self.head + self.batches) % SLOTS);
        if !rw.put_if_absent(tables.settings, &tail, names.as_flattened())? {
            return Ok(false);
        }
        self.batches += 1;
        self.names += names.len() as u16;
        self.save(rw, tables)?;
        Ok(true)
    }
}

impl WriteGuard<'_> {
    /// The last step of a publication. Do this only after the last
    /// group member has checked the names that earlier members gave up.
    pub(crate) fn offer_removals(&mut self, tables: &Tables, dir: &Path) -> Result<()> {
        let Some((variants, capacity)) = &mut self.timing.removals else {
            return Ok(());
        };
        let variant_names = variants.unlinks;
        let count = variant_names + capacity.unlinks;
        if count == 0 {
            return Ok(());
        }
        let started = Instant::now();
        let outcome = if std::env::var_os("JATO_TRIM_AHEAD").is_some_and(|v| v == "0") {
            "index_room_disabled"
        } else if !self.ofd.worker_present() {
            "index_room_no_worker"
        } else if count > UNLINK_BATCH as u64 {
            "index_room_oversize"
        } else if !capacity
            .headroom
            .unwrap_or_else(|| crate::cas::filesystem_deficit(dir) == Some(0))
        {
            "index_room_pressure"
        } else if let Some(queue) = Queue::read(&self.tx, tables)? {
            // A spill always contains at least one full batch plus a
            // tail, so the size check above excluded it.
            let both;
            let names = match (variants.in_memory_names(), capacity.in_memory_names()) {
                (Some(a), Some(b)) => {
                    both = [a, b].concat();
                    &both[..]
                }
                (Some(a), None) | (None, Some(a)) => a,
                _ => &[],
            };
            if names.len() as u64 == count && queue.push(&mut self.tx, tables, names)? {
                variants.files = None;
                capacity.files = None;
                variants.unlinks = 0;
                capacity.unlinks = 0;
                add_counter(&mut self.tx, tables, b"index_room_names", count as i64)?;
                "index_room_queued"
            } else {
                "index_room_full"
            }
        } else {
            "index_room_invalid"
        };
        add_counter(&mut self.tx, tables, outcome.as_bytes(), 1)?;
        self.timing.room = Some((outcome, count));
        if variant_names > 0 {
            variants.elapsed += started.elapsed();
        } else {
            capacity.elapsed += started.elapsed();
        }
        Ok(())
    }
}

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
                    cycle.limit = None;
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
        // Hold the byte even when below the limit. A publisher replacing
        // an older result may have files for us at any time.
        if cycle.owner.is_none() {
            cycle.owner = IndexLock::try_worker(self.dir)?;
            return Ok(if cycle.owner.is_some() {
                Step::More
            } else {
                Step::Idle
            });
        }
        let ro = self.env.begin_ro()?;
        if ro.exists(self.tables.settings, QUEUE)? {
            return self.drain(ro, stop);
        }
        let limit = get_u64_setting(&ro, self.tables, b"limit")?.unwrap_or(self.limit);
        let target = crate::cas::trim_target(limit);
        let used = get_counter_ro(&ro, self.tables, b"bytes")?.max(0) as u64;
        if used <= target || (cycle.limit != Some(limit) && used < target + (limit - target) / 2) {
            return Ok(Step::Idle);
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
            || rw.exists(tables.settings, QUEUE)?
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
        if let Some(files) = removed.files.take() {
            anyhow::ensure!(
                files.spill.is_none() && Queue::default().push(rw, tables, &files.records)?,
                "too many files for a background trim"
            );
            removed.unlinks = 0;
        }
        removed.elapsed = start.elapsed();
        writer.record_removals(Removals::default(), removed);
        writer.commit_deferred(self.env, self.stamps)?;
        Ok(Step::More)
    }

    fn drain(&self, ro: RoTxn<'_>, stop: &AtomicBool) -> Result<Step> {
        let queue = Queue::read(&ro, self.tables)?.context("invalid room queue")?;
        let key = slot(queue.head);
        let bytes = ro
            .get(self.tables.settings, &key)?
            .context("missing room files")?;
        let (names, tail) = bytes.as_chunks::<33>();
        let count = names.len();
        let done = usize::from(queue.done);
        anyhow::ensure!(
            tail.is_empty() && count <= usize::from(queue.names) && done < count,
            "invalid room files"
        );
        let end = count.min(done + CHECKPOINT);
        let mut next = names[done..end].to_vec();
        drop(ro);
        next.sort_unstable_by_key(|name| name[0]);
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
        // Publishers can append while we have no lease. Only this
        // worker advances the head. Preserve the new tail.
        let mut latest = Queue::read(&writer.tx, self.tables)?.context("invalid room queue")?;
        anyhow::ensure!(
            (latest.head, latest.done) == (queue.head, queue.done)
                && latest.batches >= queue.batches
                && latest.names >= queue.names,
            "room queue changed while draining"
        );
        if end == count {
            writer.tx.del(self.tables.settings, &key)?;
            latest.batches -= 1;
            latest.names -= count as u16;
            latest.head = (latest.head + 1) % SLOTS;
            latest.done = 0;
        } else {
            latest.done = end as u16;
        }
        latest.save(&mut writer.tx, self.tables)?;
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

    fn offer<'a>(cache: &Cache<'a>, variant: u64, evict: Option<u64>) -> Result<WriteGuard<'a>> {
        let Cache {
            env, tables, dir, ..
        } = *cache;
        let mut writer = WriteGuard::begin(env, dir, "publish")?;
        let variants = Removals::retire(&mut writer.tx, tables, dir, &trim_key(variant))?;
        let mut capacity = match evict {
            Some(n) => Removals::retire(&mut writer.tx, tables, dir, &trim_key(n))?,
            None => Removals::default(),
        };
        capacity.headroom = Some(true);
        writer.record_removals(variants, capacity);
        writer.offer_removals(tables, dir)?;
        Ok(writer)
    }

    #[test]
    fn a_publisher_can_outlive_the_worker_it_saw_before_commit() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env,
                tables,
                dir,
                stamps,
                ..
            } = *cache;
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 0..3, 1, 10)?;
            rw.commit()?;
            let variant = file(cache, 0, false)?;
            let evicted = file(cache, 1, false)?;
            let alone = file(cache, 2, false)?;
            let worker = IndexLock::try_worker(dir)?.unwrap();
            drop(offer(cache, 0, Some(1))?);
            let ro = env.begin_ro()?;
            assert!(!ro.exists(tables.settings, QUEUE)?);
            assert!(ro.exists(tables.objects, &trim_key(0))?);
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_queued")?, 0);
            drop(ro);

            let writer = offer(cache, 0, Some(1))?;
            drop(worker);
            writer.commit_synced(env, stamps)?;
            offer(cache, 2, None)?.commit_synced(env, stamps)?;
            assert!(variant.exists() && evicted.exists() && !alone.exists());
            let ro = env.begin_ro()?;
            assert!(!ro.exists(tables.objects, &trim_key(0))?);
            assert!(!ro.exists(tables.objects, &trim_key(1))?);
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_queued")?, 1);
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_names")?, 2);
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_no_worker")?, 1);
            drop(ro);
            let mut next = Cycle::default();
            let stop = AtomicBool::new(false);
            cache.step(&mut next, &stop)?;
            cache.step(&mut next, &stop)?;
            assert!(!variant.exists() && !evicted.exists());
            assert!(!env.begin_ro()?.exists(tables.settings, QUEUE)?);
            Ok(())
        })
    }

    #[test]
    fn a_checkpoint_keeps_a_batch_appended_since_its_snapshot() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env,
                tables,
                dir,
                stamps,
                ..
            } = *cache;
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 0..2, 1, 10)?;
            rw.commit()?;
            let first = file(cache, 0, false)?;
            let second = file(cache, 1, false)?;
            let _worker = IndexLock::try_worker(dir)?.unwrap();
            offer(cache, 0, None)?.commit_synced(env, stamps)?;
            let before = env.begin_ro()?;
            std::thread::scope(|scope| {
                scope
                    .spawn(|| offer(cache, 1, None)?.commit_synced(env, stamps))
                    .join()
                    .unwrap()
            })?;
            let stop = AtomicBool::new(false);
            cache.drain(before, &stop)?;
            assert!(!first.exists() && second.exists());
            let pending = Queue::read(&env.begin_ro()?, tables)?.unwrap();
            assert_eq!((pending.head, pending.batches, pending.names), (1, 1, 1));
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(!second.exists());
            assert!(!env.begin_ro()?.exists(tables.settings, QUEUE)?);
            Ok(())
        })
    }

    #[test]
    fn a_publisher_keeps_spills_and_removals_needed_for_disk_space() -> Result<()> {
        exercise(|cache| {
            let Cache {
                env,
                tables,
                dir,
                stamps,
                ..
            } = *cache;
            let _worker = IndexLock::try_worker(dir)?.unwrap();
            let offer = |count: usize, headroom| -> Result<WriteGuard<'_>> {
                let mut files = PendingUnlinks {
                    dir: dir.into(),
                    ..Default::default()
                };
                for i in 0..count {
                    files.push(&trim_key(i as u64), false)?;
                }
                let mut writer = WriteGuard::begin(env, dir, "remote_publish")?;
                writer.record_removals(
                    Removals::default(),
                    Removals {
                        entries: 1,
                        files: Some(Box::new(files)),
                        unlinks: count as u64,
                        headroom: Some(headroom),
                        ..Default::default()
                    },
                );
                writer.offer_removals(tables, dir)?;
                Ok(writer)
            };
            let path = file(cache, 0, false)?;
            offer(1, false)?.commit_synced(env, stamps)?;
            assert!(!path.exists());
            let spill = offer(UNLINK_BATCH + 1, true)?;
            assert_eq!(spill.timing.room.unwrap().0, "index_room_oversize");
            assert!(!spill.tx.exists(tables.settings, QUEUE)?);
            drop(spill);
            offer(UNLINK_BATCH, true)?.commit_synced(env, stamps)?;
            let more = offer(1, true)?;
            assert_eq!(more.timing.room.unwrap().0, "index_room_full");
            drop(more);
            let ro = env.begin_ro()?;
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_pressure")?, 1);
            assert_eq!(
                get_counter_ro(&ro, tables, b"index_room_names")?,
                UNLINK_BATCH as i64
            );
            Ok(())
        })
    }

    #[test]
    fn a_full_queue_survives_a_killed_worker_and_publishers_fall_back() -> Result<()> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        const CHILD: &str = "JATO_TEST_ROOM_OWNER";
        if let Some(dir) = std::env::var_os(CHILD) {
            let _worker = IndexLock::try_worker(Path::new(&dir))?.unwrap();
            println!("ready");
            std::io::stdout().flush()?;
            // EOF if the parent exits early.
            std::io::stdin().read_exact(&mut [0])?;
            return Ok(());
        }
        exercise(|cache| {
            let Cache {
                env,
                tables,
                dir,
                stamps,
                ..
            } = *cache;
            let mut child = Command::new(std::env::current_exe()?)
                .args([
                    "--nocapture",
                    "a_full_queue_survives_a_killed_worker_and_publishers_fall_back",
                ])
                .env(CHILD, dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            assert!(
                BufReader::new(child.stdout.take().unwrap())
                    .lines()
                    .any(|s| s.unwrap().ends_with("ready"))
            );
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 0..4, 1, 10)?;
            rw.commit()?;
            let first = file(cache, 0, false)?;
            let alone = file(cache, 1, false)?;
            let full = file(cache, 2, false)?;
            let accepted = file(cache, 3, false)?;
            offer(cache, 0, None)?.commit_synced(env, stamps)?;
            let mut rw = env.begin_rw()?;
            for _ in 1..SLOTS {
                let queue = Queue::read(&rw, tables)?.unwrap();
                assert!(queue.push(&mut rw, tables, &[[0; 33]])?);
            }
            rw.commit()?;
            child.kill()?;
            child.wait()?;
            offer(cache, 1, None)?.commit_synced(env, stamps)?;
            let _next = IndexLock::try_worker(dir)?.unwrap();
            offer(cache, 2, None)?.commit_synced(env, stamps)?;
            assert!(first.exists() && !alone.exists() && !full.exists());
            cache.drain(env.begin_ro()?, &AtomicBool::new(false))?;
            offer(cache, 3, None)?.commit_synced(env, stamps)?;
            assert!(!first.exists() && accepted.exists());
            let ro = env.begin_ro()?;
            let queue = Queue::read(&ro, tables)?.unwrap();
            assert_eq!((queue.head, queue.batches), (1, SLOTS));
            assert_eq!(
                &ro.get(tables.settings, &slot(0))?.unwrap()[..32],
                &trim_key(3)
            );
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_queued")?, 2);
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_no_worker")?, 1);
            assert_eq!(get_counter_ro(&ro, tables, b"index_room_full")?, 1);
            Ok(())
        })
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
            assert!(matches!(cache.step(&mut first, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut first, &stop)?, Step::Idle));
            let mut rw = env.begin_rw()?;
            charge_entries(&mut rw, tables, dir, 18..19, 1, 1 << 20)?;
            rw.commit()?;
            assert!(matches!(cache.step(&mut first, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut other, &stop)?, Step::Idle));
            assert!(env.begin_ro()?.exists(tables.settings, QUEUE)?);
            drop(first);
            assert!(matches!(cache.step(&mut other, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut other, &stop)?, Step::More));
            assert!(matches!(cache.step(&mut other, &stop)?, Step::Idle));
            let ro = env.begin_ro()?;
            assert!(!ro.exists(tables.settings, QUEUE)?);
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
            assert!(!ro.exists(tables.settings, QUEUE)?);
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
                .get(tables.settings, &slot(0))?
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
            assert!(!env.begin_ro()?.exists(tables.settings, QUEUE)?);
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
            assert!(Queue::default().push(&mut rw, tables, &files.records)?);
            rw.commit()?;
            assert!(cache.drain(env.begin_ro()?, &stop).is_err());
            assert_eq!(fs::read(&path)?, b"original");
            assert!(env.begin_ro()?.exists(tables.settings, QUEUE)?);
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
            assert!(Queue::default().push(&mut rw, tables, &files.records)?);
            rw.commit()?;
            let stop = AtomicBool::new(false);
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(!first.exists());
            assert!(adopted.exists(), "an owner protects both storage encodings");
            assert_eq!(
                Queue::read(&env.begin_ro()?, tables)?.unwrap().done,
                CHECKPOINT as u16
            );
            stop.store(true, Ordering::Release);
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(last.exists());
            stop.store(false, Ordering::Release);
            cache.drain(env.begin_ro()?, &stop)?;
            assert!(!last.exists());
            let ro = env.begin_ro()?;
            assert!(!ro.exists(tables.settings, QUEUE)?);
            assert!(!ro.exists(tables.settings, &slot(0))?);
            Ok(())
        })
    }
}
