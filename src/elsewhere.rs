//! What rustc saved for compiling a crate again, in the target directories
//! of other checkouts.
//!
//! A worktree that never compiled a crate, or did so hours ago, has no state
//! for it, and its compiler makes everything from nothing. The target
//! directory of another checkout often holds state that the same command
//! saved minutes ago. Clone that session into a private directory.
//! A failed clone leaves the candidate unused and lets the compiler
//! try another checkout or compile from its own state.
//!
//! A note beside the crates' directories says which command saved a crate's
//! state, how the state begins, and of which files it was made. A target
//! directory can come from anywhere, so a note counts only with a stamp made
//! with the secret of the cache directory it was written for. rustc still
//! checks every result in the state against the sources before it uses one.
use crate::cas::Store;
use crate::command::{Job, finished_session, log};
use crate::manifest::{Manifest, State};
use crate::observe::Stamp;
use crate::roots::{self, Roots};
use crate::scan::Digest;
use crate::wire::{Reader, Writer};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PREFIX: &str = ".jato-state.";
const MAGIC: &[u8; 4] = b"JSN1";
/// A note of 4096 files takes about 100 KB.
const MOST: u64 = 4 << 20;
const MOST_SEEN: usize = 4096;
/// Sources nobody hashed yet are read to choose between notes, up to this.
const MOST_READ: u64 = 16 << 20;
/// As for state from the cache.
const MOST_FILES: usize = 20_000;
/// A note whose state is gone still says how this command's state begins.
const NOTES_LAST: Duration = Duration::from_secs(7 * 86_400);
/// State another checkout saved takes the place of a compiler's own where
/// this many fewer of the files it was made of have changed since, and at
/// most half as many.
const NEARER_BY: usize = 4;

/// What is known of the state rustc saved for one crate of one command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    /// Which command, as [`crate::command::state_recipe`] says it.
    kept: Digest,
    /// `<crate>-<hash>`, the directory of the crate's sessions.
    crate_dir: OsString,
    /// How the state begins: the compiler's version and the bytes that
    /// stand for the options it was given.
    header: Vec<u8>,
    mark: [u8; 8],
    /// The options as the compiler was given them. Two command lines with
    /// the same have the same mark.
    given: Digest,
    at: u64,
    /// The files the compiler read, each with the start of its digest.
    seen: Vec<(u8, PathBuf, [u8; 8])>,
}

/// Whether compilers here start from state in other target directories, and
/// the state here is said to be of use there.
pub fn enabled() -> bool {
    std::env::var_os("JATO_STATE_FROM_CHECKOUTS").is_none_or(|v| v != "0")
}

fn name(crate_name: &str, kept: &Digest) -> String {
    format!(
        "{PREFIX}{crate_name}.{}",
        &blake3::Hash::from(*kept).to_hex()[..32]
    )
}

impl Note {
    fn stamp(secret: &Digest, name: &str, body: &[u8]) -> Digest {
        let mut hash = blake3::Hasher::new_keyed(secret);
        hash.update(&(name.len() as u64).to_le_bytes());
        hash.update(name.as_bytes());
        hash.update(body);
        *hash.finalize().as_bytes()
    }

    fn encode(&self, secret: &Digest, name: &str) -> Option<Vec<u8>> {
        let mut w = Writer(Vec::with_capacity(self.seen.len() * 64 + 256));
        w.0.extend_from_slice(&self.kept);
        w.bytes(self.crate_dir.as_bytes());
        w.bytes(&self.header);
        w.0.extend_from_slice(&self.mark);
        w.0.extend_from_slice(&self.given);
        w.number(0); // JSN1 reserves this field for compilation time.
        w.number(self.at);
        w.number(self.seen.len() as u64);
        for (root, path, _) in &self.seen {
            w.path(*root, path);
        }
        for (_, _, digest) in &self.seen {
            w.0.extend_from_slice(digest);
        }
        let body = zstd::bulk::compress(&w.0, 1).ok()?;
        let mut file = Vec::with_capacity(MAGIC.len() + 32 + body.len());
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&Self::stamp(secret, name, &body));
        file.extend_from_slice(&body);
        Some(file)
    }

    fn decode(secret: &Digest, name: &str, file: &[u8]) -> Option<Self> {
        let (stamp, body) = file
            .strip_prefix(MAGIC.as_slice())?
            .split_first_chunk::<32>()?;
        if Self::stamp(secret, name, body) != *stamp {
            return None;
        }
        let body = zstd::bulk::decompress(body, MOST as usize * 4).ok()?;
        let mut r = Reader(&body);
        let kept = r.digest().ok()?;
        let crate_dir = OsString::from_vec(r.bytes().ok()?.to_vec());
        let header = r.bytes().ok()?.to_vec();
        let (mark, rest) = r.0.split_first_chunk::<8>()?;
        let mark = *mark;
        r.0 = rest;
        let given = r.digest().ok()?;
        r.number().ok()?; // Compilation time in earlier JSN1 notes.
        let at = r.number().ok()?;
        let count = r.count().ok()?;
        let mut paths = Vec::with_capacity(count.min(MOST_SEEN));
        for _ in 0..count {
            paths.push(r.path().ok()?);
        }
        let (digests, []) = r.0.as_chunks::<8>() else {
            return None;
        };
        if digests.len() != paths.len() {
            return None;
        }
        let seen = paths
            .into_iter()
            .zip(digests)
            .map(|((root, path), digest)| (root, path, *digest))
            .collect();
        // One name below the directory the note is in, and nothing else.
        let one = Path::new(&crate_dir).file_name() == Some(crate_dir.as_os_str());
        one.then_some(Self {
            kept,
            crate_dir,
            header,
            mark,
            given,
            at,
            seen,
        })
    }

    fn read(secret: &Digest, directory: &Path, name: &str) -> Option<Self> {
        let bytes = crate::kept::read_bounded(&directory.join(name), MOST)?;
        Self::decode(secret, name, &bytes)
    }

    fn write(&self, secret: &Digest, directory: &Path, name: &str) -> Option<()> {
        let bytes = self.encode(secret, name)?;
        let mut staging = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(fs::Permissions::from_mode(0o666))
            .tempfile_in(directory)
            .ok()?;
        staging.write_all(&bytes).ok()?;
        staging.persist(directory.join(name)).ok()?;
        Some(())
    }
}

/// The options this command's compiler is given, but for the crate it is
/// pointed at.
fn given(job: &Job) -> Option<Digest> {
    let mut hash = blake3::Hasher::new_derive_key("jato options given v1");
    let (argv, cwd) = job.options_given()?;
    hash.update(&(argv.len() as u64).to_le_bytes());
    for arg in argv
        .iter()
        .map(OsString::as_os_str)
        .chain([cwd.as_os_str()])
    {
        hash.update(&(arg.len() as u64).to_le_bytes());
        hash.update(arg.as_bytes());
    }
    Some(*hash.finalize().as_bytes())
}

/// How a session's state begins.
fn beginning(session: &Path) -> Option<(Vec<u8>, [u8; 8])> {
    let mut start = Vec::with_capacity(7 + 255 + 8);
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(session.join("dep-graph.bin"))
        .ok()?
        .take(7 + 255 + 8)
        .read_to_end(&mut start)
        .ok()?;
    let (header, mark) = crate::command::state_header(&start)?;
    Some((header.to_vec(), mark.try_into().ok()?))
}

/// What a compiler read that says how near its sources are to others.
fn seen(unit: &Manifest) -> Vec<(u8, PathBuf, [u8; 8])> {
    let short = |digest: &Digest| *digest.first_chunk::<8>().unwrap();
    crate::incremental::inputs(unit)
        .into_iter()
        .filter(|input| input.path.extension() != Some(OsStr::new("rlib")))
        .take(MOST_SEEN)
        .filter_map(|input| match &input.state {
            State::File(digest, _, _) => Some((input.root, input.path, short(digest))),
            _ => None,
        })
        .collect()
}

/// Say beside the state a compilation left which command saved it.
pub fn note(
    job: &Job,
    store: &Store,
    kept: &Digest,
    session: &Path,
    unit: Option<&Manifest>,
) -> bool {
    if !enabled() {
        return false;
    }
    let written = || {
        let crate_dir = session.parent()?;
        let directory = crate_dir.parent()?;
        let secret = store.secret()?;
        let name = name(job.name(), kept);
        let (header, mark) = beginning(session)?;
        let seen = match unit {
            Some(unit) => seen(unit),
            // Nobody saw what it read. It was much what the one before
            // read here.
            None => Note::read(&secret, directory, &name).map_or_else(Vec::new, |n| n.seen),
        };
        Note {
            kept: *kept,
            crate_dir: crate_dir.file_name()?.to_owned(),
            header,
            mark,
            given: given(job)?,
            at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            seen,
        }
        .write(&secret, directory, &name)
    };
    let noted = written().is_some();
    if !noted {
        log(job.name(), "could not note which command saved its state");
    }
    noted
}

/// The directories that hold the same profile's state in the other target
/// directories Jato knows of.
fn others(store: &Store, target: &Path, directory: &Path) -> Vec<PathBuf> {
    let Ok(profile) = directory.strip_prefix(target) else {
        return Vec::new();
    };
    let own = fs::canonicalize(target).unwrap_or_else(|_| target.to_owned());
    store
        .tracked_target_paths()
        .unwrap_or_default()
        .into_iter()
        .filter(|other| *other != own && !other.starts_with(&own) && !own.starts_with(other))
        .map(|other| other.join(profile))
        .collect()
}

/// Whether another target directory holds state of this command.
pub fn is_held(job: &Job, store: &Store, kept: &Digest) -> bool {
    if !enabled() {
        return false;
    }
    let (Some(directory), Some(target), Some(secret)) = (
        job.facts.incremental.as_deref(),
        job.roots.path(roots::TARGET),
        store.secret(),
    ) else {
        return false;
    };
    let name = name(job.name(), kept);
    others(store, target, directory).iter().any(|other| {
        Note::read(&secret, other, &name).is_some_and(|note| {
            note.kept == *kept && finished_session(&other.join(note.crate_dir)).is_some()
        })
    })
}

/// State of this command in another target directory.
struct Found {
    note: Note,
    directory: PathBuf,
    session: PathBuf,
}

/// The note of the compilation that saved the state of a crate here last,
/// whichever command it was.
fn last_here(
    secret: &Digest,
    directory: &Path,
    crate_name: &str,
    crate_dir: &OsStr,
) -> Option<Note> {
    let prefix = format!("{PREFIX}{crate_name}.");
    fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix))
        .filter_map(|name| Note::read(secret, directory, &name))
        .filter(|note| note.crate_dir == crate_dir)
        .max_by_key(|note| note.at)
}

/// The start of the digest of a file as it is here.
fn here(root: u8, path: &Path, roots: &Roots, store: &Store, unread: &mut u64) -> Option<[u8; 8]> {
    let path = roots.join(root, path)?;
    let meta = fs::symlink_metadata(&path).ok().filter(|m| m.is_file())?;
    let stamp = Stamp::of(&meta);
    let digest = store.stamps().get(&stamp).or_else(|| {
        (root == roots::WORK).then(|| crate::incremental::workspace_digest(&path, stamp, unread))?
    })?;
    Some(*digest.first_chunk::<8>().unwrap())
}

/// Whether fewer than so many of the files state was made of are others here.
fn few_changed(note: &Note, fewer_than: usize, roots: &Roots, store: &Store) -> bool {
    let mut unread = MOST_READ;
    !note.seen.is_empty()
        && note
            .seen
            .iter()
            .filter(|(root, path, digest)| {
                here(*root, path, roots, store, &mut unread) != Some(*digest)
            })
            .take(fewer_than)
            .count()
            < fewer_than
}

/// How many of the files each of these was made of are others here. Files
/// all of them agree on say nothing and aren't counted.
fn changed_since(found: &[&Note], roots: &Roots, store: &Store) -> Vec<usize> {
    let mut changed = vec![0; found.len()];
    if found.len() < 2 {
        return changed;
    }
    let mut files: BTreeMap<(u8, &Path), Vec<Option<[u8; 8]>>> = BTreeMap::new();
    for (at, note) in found.iter().enumerate() {
        for (root, path, digest) in &note.seen {
            files
                .entry((*root, path))
                .or_insert_with(|| vec![None; found.len()])[at] = Some(*digest);
        }
    }
    let mut unread = MOST_READ;
    for ((root, path), theirs) in files
        .into_iter()
        .filter(|(_, theirs)| theirs[1..].iter().any(|one| *one != theirs[0]))
        .take(MOST_SEEN)
    {
        let here = here(root, path, roots, store, &mut unread);
        for (changed, theirs) in changed.iter_mut().zip(theirs) {
            *changed += usize::from(theirs != here);
        }
    }
    // Nobody saw what these were made of.
    for (changed, note) in changed.iter_mut().zip(found) {
        if note.seen.is_empty() {
            *changed = usize::MAX;
        }
    }
    changed
}

/// Hold a session so that neither rustc nor Jato removes it meanwhile.
/// rustc holds the session it starts from the same way.
pub(crate) fn hold_session(session: &Path) -> Option<File> {
    let name = session.file_name()?.to_str()?;
    let (stem, _) = name.rsplit_once('-')?;
    let path = session.with_file_name(format!("{stem}.lock"));
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let opened = lock.metadata().ok()?;
    if !opened.is_file()
        || unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0
    {
        return None;
    }
    let named = fs::symlink_metadata(&path).ok()?;
    ((opened.dev(), opened.ino()) == (named.dev(), named.ino())).then_some(lock)
}

/// Clone each file into the private session. A failure discards the
/// entire staging directory before anything can reach the compiler.
pub(crate) fn take(source: &Path, dest: &Path) -> io::Result<()> {
    let from = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(source)?;
    let size = from.metadata()?.len();
    let to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(dest)?;
    if size == 0 {
        return Ok(());
    }
    crate::cas::clone_file(&from, &to)
}

/// Give the compiler what another checkout's saved, where it has nothing of
/// its own that it could start from or that is as near. Whether it was given
/// any.
pub fn give(job: &Job, store: &mut Store, kept: &Digest) -> bool {
    if !enabled() || !given_any(job, store, kept) {
        return false;
    }
    store.count("state_given", 1);
    store.count("state_from_checkout", 1);
    true
}

fn given_any(job: &Job, store: &Store, kept: &Digest) -> bool {
    let given = || {
        let directory = job.facts.incremental.as_deref()?;
        let target = job.roots.path(roots::TARGET)?;
        let secret = store.secret()?;
        let name = name(job.name(), kept);
        let mine = Note::read(&secret, directory, &name);
        let own = |crate_dir: &OsStr| finished_session(&directory.join(crate_dir));
        let begins_as = |note: &Note, begins: &(Vec<u8>, [u8; 8])| {
            note.header == begins.0 && note.mark == begins.1
        };
        // Most compilers start from what they saved an edit ago.
        if let Some(note) = &mine
            && let Some(session) = own(&note.crate_dir)
        {
            let begins = beginning(&session)?;
            let last = last_here(&secret, directory, job.name(), &note.crate_dir)?;
            if begins_as(note, &begins)
                && (!begins_as(&last, &begins) || few_changed(&last, NEARER_BY, &job.roots, store))
            {
                return None;
            }
        }
        let mut found: Vec<Found> = others(store, target, directory)
            .into_iter()
            .filter_map(|directory| {
                let note = Note::read(&secret, &directory, &name)?;
                let session = finished_session(&directory.join(&note.crate_dir))?;
                (note.kept == *kept).then_some(Found {
                    note,
                    directory,
                    session,
                })
            })
            .collect();
        found.sort_by_key(|one| Reverse(one.note.at));
        let crate_dir = found.first()?.note.crate_dir.clone();
        let own = own(&crate_dir);
        // What the compiler has here, and whether it would start from it: it
        // turns down state that was saved under other options, and saves its
        // own in the place of it.
        let last = match &own {
            None => None,
            Some(session) => {
                let begins = beginning(session)?;
                let known = mine
                    .iter()
                    .chain(found.iter().map(|one| &one.note))
                    .any(|note| begins_as(note, &begins));
                if known || crate::command::starts_from(job, store, &begins.0, &begins.1)? {
                    let last = last_here(&secret, directory, job.name(), &crate_dir)?;
                    if !begins_as(&last, &begins) || last.seen.is_empty() {
                        return None;
                    }
                    Some(last)
                } else {
                    None
                }
            }
        };
        let notes: Vec<&Note> = found
            .iter()
            .map(|one| &one.note)
            .chain(last.as_ref())
            .collect();
        let changed = changed_since(&notes, &job.roots, store);
        let mut order: Vec<usize> = (0..found.len()).collect();
        if last.is_some() {
            let here = changed[found.len()];
            order.retain(|&at| {
                changed[at]
                    .checked_mul(2)
                    .is_some_and(|twice| twice <= here && here - changed[at] >= NEARER_BY)
            });
        }
        order.sort_by_key(|&at| (changed[at], at));
        if order.is_empty() {
            return None;
        }
        let instead = match (&own, &last) {
            (None, _) => String::new(),
            (Some(_), None) => "; what is here was saved under other options".to_owned(),
            (Some(_), Some(_)) => format!(
                "; of what is here, {} more files changed since",
                changed[found.len()] - changed[order[0]]
            ),
        };
        let given = given(job)?;
        // The beginning of this command's own state: as the compiler wrote
        // it here before, or in another checkout for the very same options,
        // or as it says when asked.
        let known = mine
            .iter()
            .chain(found.iter().map(|one| &one.note))
            .find(|note| note.given == given)
            .map(|note| (note.header.clone(), note.mark));
        let mut asked = None;
        for at in order {
            let one = &found[at];
            let begins = match &known {
                Some(known) => Some(known),
                None => asked
                    .get_or_insert_with(|| crate::command::mark_now(job, store))
                    .as_ref(),
            };
            let (header, mark) = begins?;
            if one.note.header != *header {
                log(
                    job.name(),
                    format_args!(
                        "left the state in {}: another compiler saved it",
                        one.session.display()
                    ),
                );
                continue;
            }
            match place(job, directory, one, mark, own.as_deref()) {
                Ok(()) => {
                    let said = format!(
                        "its compiler starts from what one of {} saved ({} of {} checkouts with such state{instead})",
                        one.directory.display(),
                        if found.len() > 1 {
                            "the nearest"
                        } else {
                            "the only"
                        },
                        found.len(),
                    );
                    log(job.name(), &said);
                    job.explain(&said);
                    return Some(());
                }
                Err(why) => log(
                    job.name(),
                    format_args!("left the state in {}: {why:#}", one.session.display()),
                ),
            }
        }
        None
    };
    given().is_some()
}

/// The name of a session with the time of now in it: `s-`, the microseconds
/// since 1970 to the base of 36, and what tells it from others.
fn named_now(name: &str) -> Option<String> {
    let (then, rest) = name.strip_prefix("s-")?.split_once('-')?;
    let mut now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_micros();
    let mut digits = Vec::new();
    while now > 0 {
        digits.push(char::from_digit((now % 36) as u32, 36)?);
        now /= 36;
    }
    let now: String = digits.into_iter().rev().collect();
    (now.len() == then.len()).then(|| format!("s-{now}-{rest}"))
}

/// Put it where the compiler looks, beside what it has there of its own. It
/// takes the session with the latest time in its name, and removes the others
/// once it has saved the next.
fn place(
    job: &Job,
    directory: &Path,
    one: &Found,
    mark: &[u8; 8],
    own: Option<&Path>,
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    let _held = hold_session(&one.session).context("its session is in use")?;
    let (header, theirs) = beginning(&one.session).context("it has no beginning")?;
    ensure!(
        header == one.note.header && theirs == one.note.mark,
        "it was saved by another command since"
    );
    place_session(
        job,
        directory,
        &one.session,
        (theirs != *mark).then_some((header.len() as u64, mark)),
        own,
    )
}

/// Clone the complete, locked session into the compiler's directory.
/// A managed checkout always uses the original command and option bytes.
pub(crate) fn place_session(
    job: &Job,
    directory: &Path,
    source: &Path,
    adjust: Option<(u64, &[u8; 8])>,
    own: Option<&Path>,
) -> anyhow::Result<()> {
    use anyhow::{Context, bail, ensure};
    let staging =
        crate::incremental::staging_directory(directory).context("no place to put it together")?;
    let uid = unsafe { libc::geteuid() };
    let mut debug = Vec::new();
    let mut count = 0;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        count += 1;
        ensure!(
            meta.is_file() && meta.uid() == uid && count <= MOST_FILES,
            "{} is not what a compiler leaves",
            entry.path().display()
        );
        let dest = staging.path().join(entry.file_name());
        take(&entry.path(), &dest)?;
        if dest.extension() == Some(OsStr::new("dwo")) {
            debug.push(dest);
        }
    }
    if let Some((offset, mark)) = adjust {
        OpenOptions::new()
            .write(true)
            .open(staging.path().join("dep-graph.bin"))?
            .write_all_at(mark, offset)?;
    }
    // An object the compiler takes from the state names the file its
    // debugging information was written to first.
    let mut companions = Vec::new();
    if !debug.is_empty() {
        let out = job.facts.hint.as_deref().context("no output directory")?;
        ensure!(
            job.roots.split(out).0 == roots::TARGET,
            "its output directory is elsewhere"
        );
        for file in debug {
            if let Some(name) = crate::split_debug::first_name(&file, job.name())? {
                companions.push((file, out.join(name)));
            }
        }
    }
    let crate_dir = directory.join(
        source
            .parent()
            .and_then(Path::file_name)
            .context("no crate")?,
    );
    fs::create_dir_all(&crate_dir)?;
    let name = source
        .file_name()
        .and_then(OsStr::to_str)
        .context("no name")?;
    let session = crate_dir.join(match own {
        Some(_) => named_now(name).context("it is named otherwise than rustc's are")?,
        None => name.to_owned(),
    });
    let stem = session
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.rsplit_once('-'))
        .context("no name")?
        .0
        .to_owned();
    let _publication =
        crate::command::session_publication_lock(&session.with_file_name(format!("{stem}.lock")))
            .context("a compiler holds the name")?;
    if finished_session(&crate_dir).as_deref() != own
        || crate::command::compiler_writing(&crate_dir)
    {
        bail!("a compiler saved its own meanwhile");
    }
    ensure!(
        crate::split_debug::link_beside(&companions, staging.path(), &session),
        "a file of debugging information is in the way"
    );
    Ok(())
}

/// What a sweep of a target directory has to know of the others.
pub struct Copies {
    secret: Digest,
    target: PathBuf,
    others: Vec<PathBuf>,
    /// The notes beside the crates' directories: which of them speak of
    /// each, by the directory they are in.
    notes: RefCell<HashMap<PathBuf, HashMap<OsString, Vec<String>>>>,
}

impl Copies {
    pub fn of(store: &Store, target: &Path) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let target = fs::canonicalize(target).ok()?;
        let others = store
            .tracked_target_paths()
            .ok()?
            .into_iter()
            .filter(|other| *other != target)
            .collect();
        Some(Self {
            secret: store.secret()?,
            target,
            others,
            notes: RefCell::default(),
        })
    }

    /// Whether this is the newest state any target directory has of a
    /// command. The others may go: their crate is compiled from this.
    pub fn is_newest(&self, crate_dir: &Path, at: SystemTime) -> bool {
        let newest = || {
            let crate_dir = fs::canonicalize(crate_dir).ok()?;
            let directory = crate_dir.parent()?;
            let profile = directory.strip_prefix(&self.target).ok()?;
            let mut known = self.notes.borrow_mut();
            let notes = known
                .entry(directory.to_owned())
                .or_insert_with(|| self.notes_in(directory))
                .get(crate_dir.file_name()?)?;
            let newer = |name: &String| {
                self.others.iter().any(|other| {
                    let there = other.join(profile);
                    Note::read(&self.secret, &there, name).is_some_and(|note| {
                        let theirs = there.join(note.crate_dir);
                        finished_session(&theirs).is_some()
                            && crate::sweep::dir_latest_mtime(&theirs)
                                .is_some_and(|then| (then, other) > (at, &self.target))
                    })
                })
            };
            Some(!notes.iter().any(newer))
        };
        newest().unwrap_or(false)
    }

    fn notes_in(&self, directory: &Path) -> HashMap<OsString, Vec<String>> {
        let mut notes: HashMap<OsString, Vec<String>> = HashMap::new();
        for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && name.starts_with(PREFIX)
                && let Some(note) = Note::read(&self.secret, directory, &name)
            {
                notes.entry(note.crate_dir).or_default().push(name);
            }
        }
        notes
    }
}

/// Take away notes nobody wrote again for a week.
pub fn drop_old_notes(directory: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().as_bytes().starts_with(PREFIX.as_bytes())
            && entry.metadata().is_ok_and(|meta| {
                meta.is_file()
                    && meta
                        .modified()
                        .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > NOTES_LAST))
            })
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(crate_dir: &str) -> Note {
        Note {
            kept: [7; 32],
            crate_dir: crate_dir.into(),
            header: b"RSIC\x01\x00\x031.9".to_vec(),
            mark: [3; 8],
            given: [9; 32],
            at: 1_797_951_000,
            seen: (0..300u16)
                .map(|n| {
                    let mut digest = [0; 8];
                    digest[..2].copy_from_slice(&n.to_le_bytes());
                    (roots::WORK, PathBuf::from(format!("src/m{n}.rs")), digest)
                })
                .collect(),
        }
    }

    #[test]
    fn a_note_with_a_compilation_duration_still_identifies_the_same_session() {
        let secret = [1; 32];
        let mut old = note("one-1kofbmie1o30d");
        old.seen.clear();
        let name = name("one", &old.kept);
        let mut w = Writer(old.kept.to_vec());
        w.bytes(old.crate_dir.as_bytes());
        w.bytes(&old.header);
        w.0.extend_from_slice(&old.mark);
        w.0.extend_from_slice(&old.given);
        w.number(1234);
        w.number(old.at);
        w.number(0);
        let body = zstd::bulk::compress(&w.0, 1).unwrap();
        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&Note::stamp(&secret, &name, &body));
        file.extend_from_slice(&body);
        assert_eq!(Note::decode(&secret, &name, &file), Some(old));
    }

    #[test]
    fn a_note_counts_only_under_its_name_and_with_the_secret_it_was_made_with() {
        let dir = tempfile::tempdir().unwrap();
        let secret = [1; 32];
        let written = note("one-1kofbmie1o30d");
        let name = name("one", &written.kept);
        written.write(&secret, dir.path(), &name).unwrap();
        assert_eq!(
            Note::read(&secret, dir.path(), &name),
            Some(written.clone())
        );
        // Another cache directory's, or one somebody made up.
        assert_eq!(Note::read(&[2; 32], dir.path(), &name), None);
        // The note of another command, moved to this name.
        let other = super::name("one", &[8; 32]);
        fs::copy(dir.path().join(&name), dir.path().join(&other)).unwrap();
        assert_eq!(Note::read(&secret, dir.path(), &other), None);
        // Every byte of it counts.
        let bytes = fs::read(dir.path().join(&name)).unwrap();
        for at in [0, 4, 35, 36, bytes.len() / 2, bytes.len() - 1] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            assert_eq!(Note::decode(&secret, &name, &changed), None, "byte {at}");
        }
        assert_eq!(
            Note::decode(&secret, &name, &bytes[..bytes.len() - 1]),
            None
        );
        assert_eq!(Note::decode(&secret, &name, &[]), None);
        // No link is followed and nothing but a file is opened.
        let link = super::name("one", &[6; 32]);
        std::os::unix::fs::symlink(dir.path().join(&name), dir.path().join(&link)).unwrap();
        assert_eq!(Note::read(&secret, dir.path(), &link), None);
    }

    #[test]
    fn a_note_names_a_directory_beside_it_and_none_elsewhere() {
        let secret = [1; 32];
        for crate_dir in ["../one-1kofbmie1o30d", "/tmp/one-1", "a/one-1", "..", "."] {
            let written = note(crate_dir);
            let name = name("one", &written.kept);
            let bytes = written.encode(&secret, &name).unwrap();
            assert_eq!(Note::decode(&secret, &name, &bytes), None, "{crate_dir}");
        }
    }

    #[test]
    fn notes_go_a_week_after_they_were_written_and_nothing_else_does() {
        let dir = tempfile::tempdir().unwrap();
        let written = note("one-1kofbmie1o30d");
        let name = name("one", &written.kept);
        written.write(&[1; 32], dir.path(), &name).unwrap();
        fs::write(dir.path().join("somebody's file"), "").unwrap();
        fs::create_dir(dir.path().join(format!("{PREFIX}directory"))).unwrap();
        let now = SystemTime::now();
        drop_old_notes(dir.path(), now + NOTES_LAST - Duration::from_secs(60));
        assert!(dir.path().join(&name).exists());
        drop_old_notes(dir.path(), now + NOTES_LAST + Duration::from_secs(60));
        assert!(!dir.path().join(&name).exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_session_is_named_later_than_the_one_it_was_taken_from() {
        // Midnight of December 1, 2026, as rustc writes it.
        let then = "s-hlv6ihvk1s-1a2b3c4-9svhsvhsvh";
        let now = named_now(then).unwrap();
        assert!(now.ends_with("-1a2b3c4-9svhsvhsvh"), "{now}");
        assert_eq!(now.len(), then.len());
        assert!(now.as_str() > then, "{now}");
        let time = |name: &str| {
            let digits = name.strip_prefix("s-").unwrap().split_once('-').unwrap().0;
            u128::from_str_radix(digits, 36).unwrap()
        };
        let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        assert!(since.as_micros() - time(&now) < 60_000_000, "{now}");
        // A name rustc would read otherwise is left alone.
        for other in [
            "",
            "s",
            "s-",
            "hlv6ihvk1s-1a2b3c4",
            "s-hlv6ihvk1s",
            "s-hlv6-1a2b3c4-9svh",
        ] {
            assert_eq!(named_now(other), None, "{other}");
        }
    }

    #[test]
    fn state_is_as_far_as_files_it_was_made_of_changed_since() {
        let dir = tempfile::tempdir().unwrap();
        let [cache, work, target] = ["cache", "work", "target"].map(|name| {
            let path = dir.path().join(name);
            fs::create_dir(&path).unwrap();
            path
        });
        let store = Store::open_at(cache).unwrap();
        let roots = Roots {
            work: roots::Root::new(&work),
            target: roots::Root::new(&target),
        };
        let start = |text: &str| {
            *blake3::hash(text.as_bytes())
                .as_bytes()
                .first_chunk()
                .unwrap()
        };
        for n in 0..8 {
            fs::write(work.join(format!("m{n}.rs")), format!("now {n}")).unwrap();
        }
        // Made of these files as they are, but for the first few.
        let made = |others: usize| Note {
            seen: (0..8)
                .map(|n| {
                    let text = if n < others {
                        "before".to_owned()
                    } else {
                        format!("now {n}")
                    };
                    (roots::WORK, PathBuf::from(format!("m{n}.rs")), start(&text))
                })
                .collect(),
            ..note("one-1kofbmie1o30d")
        };
        let unseen = Note {
            seen: Vec::new(),
            ..made(0)
        };
        assert!(few_changed(&made(0), 1, &roots, &store));
        assert!(few_changed(&made(3), 4, &roots, &store));
        assert!(!few_changed(&made(4), 4, &roots, &store));
        assert!(
            !few_changed(&unseen, 4, &roots, &store),
            "nobody saw its files"
        );

        let changed = |notes: &[&Note]| changed_since(notes, &roots, &store);
        assert_eq!(changed(&[&made(3)]), [0], "nothing to choose from");
        // Two files differ from both of them, and say nothing.
        assert_eq!(changed(&[&made(2), &made(5)]), [0, 3]);
        assert_eq!(changed(&[&made(0), &unseen, &made(8)]), [0, usize::MAX, 8]);
        // A file that only one of them was made of, and one that is gone.
        let mut fewer = made(1);
        fewer.seen.pop();
        assert_eq!(changed(&[&fewer, &made(1)]), [1, 0]);
        fs::remove_file(work.join("m7.rs")).unwrap();
        assert_eq!(changed(&[&fewer, &made(1)]), [0, 1]);
        // What lies in the target directory is only read where its digest is known.
        let mut built = made(1);
        built.seen[7] = (roots::TARGET, "out/made.rs".into(), start("made"));
        fs::create_dir(target.join("out")).unwrap();
        fs::write(target.join("out/made.rs"), "made").unwrap();
        assert!(!few_changed(&built, 2, &roots, &store));
        assert!(few_changed(&built, 3, &roots, &store));
    }

    #[test]
    fn the_last_compilation_that_saved_state_for_a_crate_is_known_by_its_note() {
        let dir = tempfile::tempdir().unwrap();
        let secret = [1; 32];
        let crate_dir = OsStr::new("one-1kofbmie1o30d");
        let last = || last_here(&secret, dir.path(), "one", crate_dir).map(|note| note.kept);
        assert_eq!(last(), None);
        let write = |crate_name: &str, kept: u8, at: u64, crate_dir: &str| {
            let note = Note {
                kept: [kept; 32],
                at,
                ..note(crate_dir)
            };
            let name = name(crate_name, &note.kept);
            note.write(&secret, dir.path(), &name).unwrap();
        };
        write("one", 1, 1_797_951_000, "one-1kofbmie1o30d");
        write("one", 2, 1_797_951_900, "one-1kofbmie1o30d");
        write("one", 3, 1_797_951_500, "one-1kofbmie1o30d");
        assert_eq!(last(), Some([2; 32]));
        // The crate's other directories, other crates and other caches say nothing of it.
        write("one", 4, 1_797_952_000, "one-3another");
        write("one_more", 5, 1_797_952_000, "one-1kofbmie1o30d");
        assert_eq!(last(), Some([2; 32]));
        assert!(last_here(&[2; 32], dir.path(), "one", crate_dir).is_none());
    }

    #[test]
    fn a_session_in_use_is_left_alone_and_one_that_is_read_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s-hc1x2y3z-0abcdef-1svh");
        fs::create_dir(&session).unwrap();
        // Without rustc's lock file nobody can say that it is not in use.
        assert!(hold_session(&session).is_none());
        let lock = dir.path().join("s-hc1x2y3z-0abcdef.lock");
        fs::write(&lock, "").unwrap();
        let held = File::open(&lock).unwrap();
        let flock = |how| assert_eq!(unsafe { libc::flock(held.as_raw_fd(), how) }, 0);
        flock(libc::LOCK_SH);
        assert!(hold_session(&session).is_some());
        flock(libc::LOCK_EX);
        assert!(hold_session(&session).is_none());
        flock(libc::LOCK_UN);
        assert!(hold_session(&session).is_some());
    }

    #[test]
    fn every_file_of_a_borrowed_session_is_private() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        fs::create_dir(&from)?;
        fs::create_dir(&to)?;
        for (name, size) in [
            ("dep-graph.bin", 9000),
            ("query-cache.bin", 9000),
            ("a.o", 9000),
            ("empty", 0),
        ] {
            let source = from.join(name);
            let dest = to.join(name);
            let original = vec![5; size];
            fs::write(&source, &original)?;
            take(&source, &dest)?;
            assert_eq!(fs::read(&dest)?, original);
            assert_ne!(fs::metadata(&source)?.ino(), fs::metadata(&dest)?.ino());
            fs::write(&dest, b"new compiler options")?;
            assert_eq!(fs::read(&source)?, original);
            assert!(take(&source, &dest).is_err());
            assert_eq!(fs::read(&dest)?, b"new compiler options");
        }
        Ok(())
    }
}
