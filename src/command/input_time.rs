//! Wall time within the input phase of a whole build. The caller waits
//! for all readers. Its CPU and scheduling delay exclude those threads.
use std::fmt::Write;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

struct Usage {
    cpu: u64,
    waiting: u64,
    blocks: libc::c_long,
    faults: libc::c_long,
}

impl Usage {
    #[cfg(target_os = "linux")]
    fn sample() -> Option<Self> {
        let stats = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
        let mut ns = stats.split_whitespace();
        let mut usage = std::mem::MaybeUninit::uninit();
        // SAFETY: getrusage initializes the structure on success.
        let usage = unsafe {
            if libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) != 0 {
                return None;
            }
            usage.assume_init()
        };
        Some(Self {
            cpu: ns.next()?.parse().ok()?,
            waiting: ns.next()?.parse().ok()?,
            blocks: usage.ru_inblock,
            faults: usage.ru_majflt,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn sample() -> Option<Self> {
        None
    }

    fn since(before: Option<Self>) -> Option<Self> {
        let before = before?;
        let now = Self::sample()?;
        Some(Self {
            cpu: now.cpu.saturating_sub(before.cpu),
            waiting: now.waiting.saturating_sub(before.waiting),
            blocks: now.blocks - before.blocks,
            faults: now.faults - before.faults,
        })
    }

    fn report(&self, name: &str, line: &mut String) {
        let _ = write!(
            line,
            " {name}_cpu_ms={} {name}_runnable_ms={} {name}_inblock={} {name}_majflt={}",
            self.cpu / 1_000_000,
            self.waiting / 1_000_000,
            self.blocks,
            self.faults
        );
    }
}

#[derive(Default)]
pub(super) struct Reader {
    usage: Option<Usage>,
    wall: Duration,
    meta: Duration,
    pub times: crate::cas::CheckTimes,
    pub check_time: Duration,
    deps: Duration,
    reads: u64,
    bytes: u64,
}

impl Reader {
    pub fn start() -> Self {
        Self {
            usage: Usage::sample(),
            ..Self::default()
        }
    }

    pub fn finish(mut self, start: Instant) -> Self {
        self.usage = Usage::since(self.usage);
        self.wall = start.elapsed();
        self
    }

    pub fn metadata<T>(&mut self, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = f();
        self.meta += start.elapsed();
        result
    }

    pub fn read(&mut self, path: &Path) -> io::Result<Vec<u8>> {
        let start = Instant::now();
        let result = std::fs::read(path);
        self.deps += start.elapsed();
        if let Ok(bytes) = &result {
            self.reads += 1;
            self.bytes += bytes.len() as u64;
        }
        result
    }

    pub fn hashed(&mut self, bytes: u64) {
        if bytes > 0 {
            self.reads += 1;
            self.bytes += bytes;
        }
    }
}

pub(super) struct Inputs {
    caller: Option<Usage>,
    phase: &'static str,
    since: Instant,
    phases: Vec<(&'static str, Duration)>,
    pub readers: Vec<Reader>,
}

impl Inputs {
    pub fn new(start: Instant) -> Self {
        Self {
            caller: Usage::sample(),
            phase: "previous",
            since: start,
            phases: Vec::new(),
            readers: Vec::new(),
        }
    }

    pub fn next(&mut self, name: &'static str, now: Instant) {
        self.phases.push((self.phase, now - self.since));
        self.since = now;
        self.phase = name;
    }

    pub fn report(mut self, end: Instant, line: &mut String) {
        self.next("done", end);
        let caller = Usage::since(self.caller);
        for (name, took) in self.phases {
            let _ = write!(line, " in_{name}_ms={}", took.as_millis());
        }
        if let Some(caller) = caller {
            caller.report("in_main", line);
        }
        let Some(last) = self.readers.iter().max_by_key(|r| r.wall) else {
            return;
        };
        let readers = &self.readers;
        let mean = readers.iter().map(|r| r.wall).sum::<Duration>() / readers.len() as u32;
        // Counts cover all readers. The slowest reader gives the breakdown.
        // Writes to the mapped file are part of the time spent on stamps.
        let _ = write!(
            line,
            " in_workers={} in_files={} in_bytes={} in_mean_ms={} in_max_ms={} in_max_meta_ms={} in_max_file_ms={} in_max_stamps_ms={} in_max_put_ms={} in_max_deps_ms={}",
            readers.len(),
            readers.iter().map(|r| r.reads).sum::<u64>(),
            readers.iter().map(|r| r.bytes).sum::<u64>(),
            mean.as_millis(),
            last.wall.as_millis(),
            last.meta.as_millis(),
            last.times.file.get().as_millis(),
            last.check_time
                .saturating_sub(last.times.file.get())
                .as_millis(),
            last.times.put.get().as_millis(),
            last.deps.as_millis()
        );
        if let Some(usage) = &last.usage {
            usage.report("in_max", line);
            if let Some(blocks) = readers
                .iter()
                .map(|r| r.usage.as_ref().map(|u| u.blocks))
                .sum::<Option<libc::c_long>>()
            {
                let _ = write!(line, " in_workers_inblock={blocks}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_cover_every_reader_and_the_breakdown_follows_the_slowest() {
        let ms = Duration::from_millis;
        let now = Instant::now();
        let mut inputs = Inputs {
            caller: None,
            phase: "paths",
            since: now,
            phases: Vec::new(),
            readers: vec![
                Reader {
                    wall: ms(400),
                    meta: ms(40),
                    times: crate::cas::CheckTimes {
                        file: ms(180).into(),
                        put: ms(80).into(),
                    },
                    check_time: ms(300),
                    deps: ms(30),
                    reads: 2,
                    bytes: 512,
                    ..Reader::default()
                },
                Reader {
                    wall: ms(100),
                    reads: 5,
                    bytes: 256,
                    ..Reader::default()
                },
            ],
        };
        inputs.next("readers", now + ms(50));
        let mut line = String::new();
        inputs.report(now + ms(500), &mut line);
        assert_eq!(
            line,
            " in_paths_ms=50 in_readers_ms=450 in_workers=2 in_files=7 in_bytes=768 \
             in_mean_ms=250 in_max_ms=400 in_max_meta_ms=40 in_max_file_ms=180 \
             in_max_stamps_ms=120 in_max_put_ms=80 in_max_deps_ms=30"
        );
    }
}
