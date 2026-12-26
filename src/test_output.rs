//! Capture a test (or its Cargo dispatcher) until the direct child exits.
//! Descendants can inherit either pipe, even after reparenting or setsid.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

const EXIT_GRACE: Duration = Duration::from_millis(100);

pub struct Output {
    pub status: ExitStatus,
    pub stdout: Printed,
    pub stderr: Printed,
    pub inherited: bool,
}

/// Only a complete in-memory copy can go into a cache entry. Parallel
/// workers must still deliver larger streams when their turn comes.
pub struct Printed {
    pub bytes: Option<Vec<u8>>,
    spill: Option<File>,
}

impl From<Vec<u8>> for Printed {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes: Some(bytes),
            spill: None,
        }
    }
}

impl Printed {
    pub fn write_to(self, mut out: impl Write) -> io::Result<()> {
        if let Some(mut file) = self.spill {
            file.rewind()?;
            io::copy(&mut file, &mut out)?;
        } else if let Some(bytes) = self.bytes {
            out.write_all(&bytes)?;
        }
        out.flush()
    }
}

struct Pipe {
    file: File,
    copy: Option<Box<dyn Write>>,
    printed: Printed,
    eof: bool,
}

impl Pipe {
    fn new(input: impl Into<OwnedFd>, copy: Option<Box<dyn Write>>) -> io::Result<Self> {
        let file = File::from(input.into());
        let fd = file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            file,
            copy,
            printed: Vec::new().into(),
            eof: false,
        })
    }

    fn read_ready(&mut self, mut count: usize, limit: usize) -> io::Result<()> {
        let mut buf = [0; 32 * 1024];
        while count > 0 {
            let n = count.min(buf.len());
            match self.file.read(&mut buf[..n]) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    let chunk = &buf[..n];
                    if let Some(copy) = &mut self.copy {
                        copy.write_all(chunk)?;
                        copy.flush()?;
                    } else if let Some(file) = &mut self.printed.spill {
                        file.write_all(chunk)?;
                    } else if let Some(bytes) = &self.printed.bytes
                        && n > limit.saturating_sub(bytes.len())
                    {
                        let mut file = tempfile::tempfile()?;
                        file.write_all(bytes)?;
                        file.write_all(chunk)?;
                        self.printed.spill = Some(file);
                    }
                    crate::command::keep_bytes(&mut self.printed.bytes, chunk, limit);
                    count -= n;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Snapshot the queue length once at the deadline. A steady writer
    /// cannot keep extending it. POLLHUP distinguishes an empty live pipe
    /// from one whose last writer closed during the final drain.
    fn finish(&mut self, limit: usize) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let fd = self.file.as_raw_fd();
        let mut pending: libc::c_int = 0;
        if unsafe { libc::ioctl(fd, libc::FIONREAD, &raw mut pending) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.read_ready(pending.max(0) as usize, limit)?;
        let mut p = pollfd(fd);
        poll(std::slice::from_mut(&mut p), 0)?;
        Ok(!self.eof && p.revents & libc::POLLHUP == 0)
    }
}

fn pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn poll(fds: &mut [libc::pollfd], millis: i32) -> io::Result<()> {
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, millis) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

pub fn capture(
    mut child: Child,
    label: &str,
    stream: bool,
    limit: usize,
    on_exit: impl FnOnce(),
) -> io::Result<Output> {
    let mut exited = Some(on_exit);
    let result = (|| {
        let mut pipes = [
            Pipe::new(
                child.stdout.take().unwrap(),
                stream.then(|| Box::new(io::stdout()) as Box<dyn Write>),
            )?,
            Pipe::new(
                child.stderr.take().unwrap(),
                stream.then(|| Box::new(io::stderr()) as Box<dyn Write>),
            )?,
        ];
        let process = crate::command::child_exit_fd(&child);
        let mut end = None;
        let mut status = None;
        let mut inherited = false;
        loop {
            let closed = pipes.iter().all(|p| p.eof);
            if status.is_none() {
                status = if closed {
                    Some(child.wait()?)
                } else {
                    child.try_wait()?
                };
                if status.is_some() {
                    end = Some(Instant::now() + EXIT_GRACE);
                    if let Some(f) = exited.take() {
                        f();
                    }
                }
            }
            if closed {
                break;
            }
            let timeout = if let Some(deadline) = end {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let mut writers = HashSet::new();
                    for pipe in &mut pipes {
                        if pipe.finish(limit)? {
                            inherited = true;
                            if let Ok(m) = pipe.file.metadata() {
                                writers.insert(PathBuf::from(format!("pipe:[{}]", m.ino())));
                            }
                        }
                    }
                    if inherited {
                        report_holders(label, child.id(), &writers);
                    }
                    break;
                }
                left.as_millis().max(1) as i32
            } else if process.is_none() {
                25 // pidfd_open unavailable: still check waitpid without waiting for pipe EOF.
            } else {
                -1
            };
            let read_fd = |p: &Pipe| if p.eof { -1 } else { p.file.as_raw_fd() };
            let mut fds = [
                pollfd(read_fd(&pipes[0])),
                pollfd(read_fd(&pipes[1])),
                pollfd(
                    process
                        .as_ref()
                        .filter(|_| status.is_none())
                        .map_or(-1, AsRawFd::as_raw_fd),
                ),
            ];
            poll(&mut fds, timeout)?;
            for (pipe, fd) in pipes.iter_mut().zip(fds) {
                if fd.revents != 0 {
                    pipe.read_ready(64 * 1024, limit)?;
                }
            }
        }
        let [out, err] = pipes;
        Ok(Output {
            status: status.expect("capture ends after child exit"),
            stdout: out.printed,
            stderr: err.printed,
            inherited,
        })
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        if let Some(f) = exited {
            f();
        }
    }
    result
}

/// The processes there are but this one: those started after `test` in the
/// order they were, then the others. Numbers that began again from the lowest
/// put a few of the first among the last.
fn likeliest_first(test: u32) -> Vec<u32> {
    let mut pids: Vec<u32> = fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid| *pid != std::process::id())
        .collect();
    pids.sort_unstable_by_key(|pid| (*pid < test, *pid));
    pids
}

/// Only a pipe still open after the grace needs a procfs lookup. Check
/// stdout/stderr first so large descriptor tables cannot hide common holders,
/// and first of all in what was started after the `test` itself: on a host
/// with thousands of processes the time is up before all were looked at.
fn report_holders(label: &str, test: u32, pipes: &HashSet<PathBuf>) {
    let until = Instant::now() + Duration::from_millis(200);
    let mut holders = BTreeMap::new();
    let mut pids = Vec::new();
    let holds = |proc: &Path, fd: &std::ffi::OsStr| {
        fs::read_link(proc.join("fd").join(fd)).is_ok_and(|target| pipes.contains(&target))
            && fs::read_to_string(proc.join("fdinfo").join(fd)).is_ok_and(|info| {
                info.lines()
                    .find_map(|l| {
                        l.strip_prefix("flags:")
                            .and_then(|s| i32::from_str_radix(s.trim(), 8).ok())
                    })
                    .is_some_and(|flags| flags & libc::O_ACCMODE != libc::O_RDONLY)
            })
    };
    let name = |p: &Path| {
        fs::read_to_string(p.join("comm"))
            .unwrap_or_default()
            .trim()
            .replace(char::is_control, "?")
    };
    for pid in likeliest_first(test) {
        if Instant::now() >= until {
            break;
        }
        let p = Path::new("/proc").join(pid.to_string());
        if holds(&p, "1".as_ref()) || holds(&p, "2".as_ref()) {
            holders.insert(pid, name(&p));
        } else {
            pids.push((pid, p));
        }
    }
    'pids: for (pid, p) in pids {
        if Instant::now() >= until {
            break;
        }
        if let Ok(fds) = fs::read_dir(p.join("fd")) {
            for fd in fds.flatten() {
                if Instant::now() >= until {
                    break 'pids;
                }
                let n = fd.file_name();
                if n != "1" && n != "2" && holds(&p, &n) {
                    holders.insert(pid, name(&p));
                    break;
                }
            }
        }
    }
    let names: Vec<_> = holders
        .iter()
        .take(12)
        .map(|(pid, n)| format!("{n} (pid {pid})"))
        .collect();
    let mut msg = format!("{label} exited with output pipes still open");
    if !names.is_empty() {
        let count = holders.len();
        let kind = if count == 1 { "process" } else { "processes" };
        msg.push_str(&format!(
            ", held by {count} observed {kind} [{}]",
            names.join(", ")
        ));
    }
    let _ = writeln!(io::stderr(), "jato: {msg}");
    crate::command::log(label, &msg);
    crate::why::event(label, &msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_started_after_a_test_is_looked_at_before_anything_else() {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let looked_at = likeliest_first(child.id());
        let later = looked_at.iter().take_while(|pid| **pid >= child.id());
        assert!(later.clone().any(|pid| *pid == child.id()));
        let rest = &looked_at[later.count()..];
        assert!(rest.iter().all(|pid| *pid < child.id()), "{looked_at:?}");
        assert!(!looked_at.contains(&std::process::id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
