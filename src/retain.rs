//! Which records to give up when the cache is full.
//!
//! A record is worth the work it saves for the room only it takes. The
//! one given up first is the one idle longest for its worth:
//!
//! ```text
//! idle time * bytes its removal gives back
//! ----------------------------------------
//!   cost to make it again * expected use
//! ```
//!
//! Bytes are what the removal would return, not what the record names. A
//! file another record still holds comes back to nobody, so a compiler
//! result whose files a recorded build holds is kept for its metadata
//! alone, and the build answers for those files. Expected use is learned:
//! each record counts its own uses, each command line (recipe) and each
//! kind of record remembers how many of its records were used again, and
//! every record given up leaves a ghost. A ghost whose key is published
//! again was a mistake: the same inputs were made again. Mistakes count
//! as uses the record would have had, which is how a kind of record that
//! was always given up too early earns its place.
//!
//! A command line under edit stores a record a minute and uses one in
//! forty of them again, so by its uses for each record stored it is worth
//! the least there is, and its records went first: minutes after they
//! were made, while whoever made them was about to ask for them from
//! another directory. Two in three of those were made again. So a class
//! is also worth what giving its records up has cost: the share of them
//! that were mistakes, against the same share of all records. The larger
//! of the two counts. A record goes for room, or for a newer record of
//! its command line where that holds more than it may: both leave a
//! ghost, and both are counted.
//!
//! Everything here lives in tables of its own. A Jato from before them
//! reads and writes the index as it always did.

use crate::index::{self, EntryRow, ObjectRow, Tables};
use crate::mdbx::{Dbi, RoCursor, RoTxn, RwTxn};
use crate::scan::Digest;
use anyhow::Result;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// Entries scored for one batch. A cache with no more is scored whole.
const SAMPLE: usize = 512;
/// Never given up this soon after a use, as before.
pub(crate) const FRESH_US: i64 = 60_000_000;
/// A miss costs a process and a lookup beyond the work recorded.
const MISS_OVERHEAD_MS: f64 = 100.0;
/// A recorded build is weighed again after this long.
const WEIGH_TTL_US: i64 = 30 * 60_000_000;
/// Object rows one batch may read to weigh recorded builds.
const WEIGH_BUDGET: usize = 1 << 16;
/// Files another record holds cost a compiler result nothing this long.
const FREE_RIDER_US: i64 = 3 * 86_400_000_000;
/// What was learned fades by half in this time.
const HALF_LIFE_US: f64 = 3.0 * 86_400_000_000.0;
const LEARNED_TTL_US: i64 = 21 * 86_400_000_000;
const GHOST_TTL_US: i64 = 3 * 86_400_000_000;
const GHOST_MAX: i64 = 400_000;
/// A class says little before this many records.
const PRIOR: f64 = 4.0;
const LABEL_MAX: usize = 48;
/// Decayed saved-state publications with zero reuse before declining to save
/// compiler state for a recipe (7.5 = 8 recent saves under the 3-day half-life),
/// keeping one in `STATE_PROBE_EVERY` to notice when another checkout begins
/// using it.
pub const STATE_DECLINE_STORED: f32 = 7.5;
pub const STATE_PROBE_EVERY: u64 = 8;

const ALL: &[u8] = b"*";
const SWEEP_LEARNED: &[u8] = b"retain_sweep_learned";
const SWEEP_NOTES: &[u8] = b"retain_sweep_notes";
const SWEEP_LARGE: &[u8] = b"retain_sweep_large";
/// Cursor walking `tables.entries_by_lru` once to populate `entries_by_bytes`
/// for caches created by earlier Jatos (`<= 0.22.314`).
pub(crate) const LARGE_BACKFILL: &[u8] = b"retain_large_backfill";
pub(crate) const LARGE_BACKFILL_DONE: &[u8] = b"done";
const LARGE_BACKFILL_STEP: usize = 4096;
/// Rotating cursor over `tables.entries_by_bytes` so consecutive batches sweep
/// every `>= LARGE_ENTRY_BYTES` entry instead of only the largest head.
const LARGE_CURSOR: &[u8] = b"retain_large_cursor";
const LARGE_HEAD: usize = 64;
const LARGE_ROTATE: usize = 192;
const LRU_HEAD: usize = 64;
const RANDOM_DRAWS: usize = 256;
/// The worst records that samples have come across and not given up,
/// worst first. A sample sees a seventieth of a large cache: its worst
/// few are poor, but the poorest of the cache are mostly elsewhere, and
/// a record that holds gigabytes is one in a hundred. Each sample is
/// ranked together with these, so what is given up comes ever nearer
/// the worst there is, however little a single sample saw.
const POOL_KEYS: &[u8] = b"retain_pool";
const POOL: usize = 64;
pub const GHOSTS: &[u8] = b"_ghosts";
pub const REGRETS: &[u8] = b"_regrets";
pub const REGRET_MS: &[u8] = b"_regret_ms";
pub const REGRET_EXACT: &[u8] = b"_regret_exact";
pub const REGRET_BYTES: &[u8] = b"_regret_bytes";
/// Of the mistakes, the records that went for a newer one of their
/// command line, and the work to make them again.
pub const REGRETS_NEWER: &[u8] = b"_regrets_newer";
pub const REGRET_NEWER_MS: &[u8] = b"_regret_newer_ms";

#[cfg(test)]
thread_local! {
    /// A test of the oldest-first window turns scoring off for its thread.
    pub static OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn enabled() -> bool {
    #[cfg(test)]
    if OFF.with(std::cell::Cell::get) {
        return false;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("JATO_RETAIN").is_none_or(|v| v != "0"))
}

fn build_code() -> u8 {
    crate::stamps::producer_code("whole build")
}

fn is_state_kind(kind: u8) -> bool {
    kind == crate::stamps::producer_code("saved state")
        || kind == crate::stamps::producer_code(crate::incremental::PRODUCER)
}

/// The producer a list of outputs was published with.
pub fn kind_of(outputs: &[u8]) -> u8 {
    match outputs.as_chunks::<32>().1 {
        [code] => *code,
        _ => 0,
    }
}

// ---- what a record has earned ------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Note {
    pub hits: u32,
    pub weight: u64,
    pub weighed_at: i64,
    /// What the command read, or zeros where that is not kept.
    pub inputs: [u8; 16],
}

impl Note {
    fn encode(self) -> [u8; 36] {
        let mut out = [0; 36];
        out[..4].copy_from_slice(&self.hits.to_le_bytes());
        out[4..12].copy_from_slice(&self.weight.to_le_bytes());
        out[12..20].copy_from_slice(&self.weighed_at.to_le_bytes());
        out[20..].copy_from_slice(&self.inputs);
        out
    }

    fn decode(raw: &[u8]) -> Option<Self> {
        (raw.len() == 36).then(|| Self {
            hits: u32::from_le_bytes(raw[..4].try_into().unwrap()),
            weight: u64::from_le_bytes(raw[4..12].try_into().unwrap()),
            weighed_at: i64::from_le_bytes(raw[12..20].try_into().unwrap()),
            inputs: raw[20..].try_into().unwrap(),
        })
    }

    fn get(rw: &impl Reads, tables: &Tables, id: u64) -> Result<Self> {
        Ok(rw
            .read(tables.entry_notes, &id.to_be_bytes())?
            .and_then(Self::decode)
            .unwrap_or_default())
    }
}

/// What choosing reads: the write that is about to give records up, or a
/// snapshot of the index for a person who asks what would go. Asking
/// must never hold the lock every publisher waits for.
pub trait Reads {
    fn read(&self, table: Dbi, key: &[u8]) -> Result<Option<&[u8]>>;
    fn walk(&self, table: Dbi) -> Result<RoCursor<'_>>;
}

impl Reads for RwTxn<'_> {
    fn read(&self, table: Dbi, key: &[u8]) -> Result<Option<&[u8]>> {
        self.get(table, key)
    }

    fn walk(&self, table: Dbi) -> Result<RoCursor<'_>> {
        self.scan(table)
    }
}

impl Reads for RoTxn<'_> {
    fn read(&self, table: Dbi, key: &[u8]) -> Result<Option<&[u8]>> {
        self.get(table, key)
    }

    fn walk(&self, table: Dbi) -> Result<RoCursor<'_>> {
        self.cursor(table)
    }
}

/// Whether this record has never been counted as used.
pub fn unused(ro: &RoTxn<'_>, tables: &Tables, id: u64) -> Result<bool> {
    Ok(ro
        .get(tables.entry_notes, &id.to_be_bytes())?
        .and_then(Note::decode)
        .is_none_or(|note| note.hits == 0))
}

pub fn forget(rw: &mut RwTxn<'_>, tables: &Tables, id: u64) -> Result<()> {
    rw.del(tables.entry_notes, &id.to_be_bytes())?;
    Ok(())
}

// ---- what a class of records has shown -----------------------------------

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Learned {
    pub stored: f32,
    pub reused: f32,
    pub regrets: f32,
    pub evicted: f32,
    pub at: i64,
    pub kind: u8,
    pub label: Vec<u8>,
}

impl Learned {
    fn encode(&self) -> Vec<u8> {
        let label = &self.label[..self.label.len().min(LABEL_MAX)];
        let mut out = Vec::with_capacity(25 + label.len());
        for value in [self.stored, self.reused, self.regrets, self.evicted] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.at.to_le_bytes());
        out.push(self.kind);
        out.extend_from_slice(label);
        out
    }

    fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 25 || raw.len() > 25 + LABEL_MAX {
            return None;
        }
        let float = |at: usize| f32::from_le_bytes(raw[at..at + 4].try_into().unwrap());
        let row = Self {
            stored: float(0),
            reused: float(4),
            regrets: float(8),
            evicted: float(12),
            at: i64::from_le_bytes(raw[16..24].try_into().unwrap()),
            kind: raw[24],
            label: raw[25..].to_vec(),
        };
        [row.stored, row.reused, row.regrets, row.evicted]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0)
            .then_some(row)
    }

    fn faded(mut self, now: i64) -> Self {
        let age = now.saturating_sub(self.at).max(0) as f64;
        let keep = 0.5f64.powf(age / HALF_LIFE_US) as f32;
        self.stored *= keep;
        self.reused *= keep;
        self.regrets *= keep;
        self.evicted *= keep;
        self.at = now.max(self.at);
        self
    }

    fn read(rw: &impl Reads, tables: &Tables, class: &[u8], now: i64) -> Result<Option<Self>> {
        Ok(rw
            .read(tables.learned, class)?
            .and_then(Self::decode)
            .map(|row| row.faded(now)))
    }

    /// How often a record of this class was wanted again. A recorded
    /// build is used once by the build that follows it in its checkout,
    /// which says nothing of a later use: only its mistakes count.
    fn wanted(&self) -> f64 {
        if self.kind == build_code() {
            f64::from(self.regrets)
        } else {
            f64::from(self.reused) + f64::from(self.regrets)
        }
    }
}

fn kind_class(kind: u8) -> [u8; 2] {
    [b'k', kind]
}

/// Per-recipe counter of records dropped for a newer result of the same
/// command line and how many of those were made again. Uses the standard
/// `Learned` row layout under a 33-byte key so `summary` skips it and
/// `sweep` retires it after `LEARNED_TTL_US`, including on older Jatos.
fn newer_class(recipe: &Digest) -> [u8; 33] {
    let mut out = [0; 33];
    out[0] = b'n';
    out[1..].copy_from_slice(recipe);
    out
}

fn bump(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    class: &[u8],
    kind: u8,
    label: &[u8],
    now: i64,
    change: impl Fn(&mut Learned),
) -> Result<()> {
    let mut row = Learned::read(rw, tables, class, now)?.unwrap_or_default();
    row.at = now;
    row.kind = kind;
    if !label.is_empty() {
        row.label = label[..label.len().min(LABEL_MAX)].to_vec();
    }
    change(&mut row);
    rw.put(tables.learned, class, &row.encode())
}

fn bump_all(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    recipe: &Digest,
    kind: u8,
    label: &[u8],
    now: i64,
    change: impl Fn(&mut Learned),
) -> Result<()> {
    bump(rw, tables, recipe, kind, label, now, &change)?;
    bump(rw, tables, &kind_class(kind), kind, b"", now, &change)?;
    // Recorded builds are kept apart: what they show is not what the
    // records answered one command at a time show.
    if kind != build_code() {
        bump(rw, tables, ALL, 0, b"", now, &change)?;
    }
    Ok(())
}

/// What all records together have shown.
#[derive(Clone, Copy, Debug)]
struct Baseline {
    /// How often a record was wanted again.
    wanted: f64,
    /// How often giving a record up was a mistake, once enough were.
    mistaken: Option<f64>,
}

impl Baseline {
    fn of(all: Option<Learned>) -> Option<Self> {
        let row = all.filter(|row| row.stored >= 16.0)?;
        let wanted = row.wanted() / f64::from(row.stored);
        (wanted > 0.0).then(|| Self {
            wanted,
            mistaken: (row.evicted >= 16.0 && row.regrets > 0.0)
                .then(|| f64::from(row.regrets) / f64::from(row.evicted)),
        })
    }

    /// How much more than an ordinary record one of a class is expected
    /// to be used: by how many of its records were wanted again, or by
    /// how many of those given up were mistakes, whichever says more.
    /// The first says little of a class that stores many records and has
    /// had no time to use them, the second nothing of one that gave none
    /// up.
    fn keep(&self, own: Option<&Learned>, of_kind: Option<&Learned>) -> f64 {
        let rate = |row: &Learned, prior: f64| {
            (row.wanted() + PRIOR * prior) / (f64::from(row.stored) + PRIOR)
        };
        let kind_rate = of_kind.map_or(self.wanted, |row| rate(row, self.wanted));
        let used = own.map_or(kind_rate, |row| rate(row, kind_rate)) / self.wanted;
        let mistaken = self.mistaken.map_or(0.0, |all| {
            let share = |row: &Learned, prior: f64| {
                (f64::from(row.regrets) + PRIOR * prior) / (f64::from(row.evicted) + PRIOR)
            };
            let kind_share = of_kind.map_or(all, |row| share(row, all));
            own.map_or(kind_share, |row| share(row, kind_share)) / all
        });
        used.max(mistaken).clamp(0.25, 16.0)
    }
}

/// How much more than an ordinary record this one is expected to be used.
struct Outlook<'a, R: Reads> {
    rw: &'a R,
    tables: &'a Tables,
    now: i64,
    all: Option<Baseline>,
    kinds: HashMap<u8, Option<Learned>>,
}

impl<'a, R: Reads> Outlook<'a, R> {
    fn new(rw: &'a R, tables: &'a Tables, now: i64) -> Result<Self> {
        let all = Baseline::of(Learned::read(rw, tables, ALL, now)?);
        Ok(Self {
            rw,
            tables,
            now,
            all,
            kinds: HashMap::new(),
        })
    }

    fn factor(&mut self, recipe: &Digest, kind: u8, hits: u32) -> Result<f64> {
        let own = Learned::read(self.rw, self.tables, recipe, self.now)?;
        if kind == build_code() {
            let rate = own.map_or(0.0, |row| row.wanted() / (f64::from(row.stored) + PRIOR));
            return Ok((1.0 + f64::from(hits.min(3))) * (1.0 + 16.0 * rate).clamp(1.0, 4.0));
        }
        let Some(all) = self.all else {
            return Ok(1.0 + f64::from(hits.min(31)));
        };
        if !self.kinds.contains_key(&kind) {
            let row = Learned::read(self.rw, self.tables, &kind_class(kind), self.now)?;
            self.kinds.insert(kind, row);
        }
        let of_kind = self.kinds.get(&kind).and_then(Option::as_ref);
        Ok((1.0 + f64::from(hits.min(31))) * all.keep(own.as_ref(), of_kind))
    }
}

/// Multiplier in `[0.5, 4.0]` applied to a command line's baseline variant
/// cap and per-recipe byte budget.
///
/// Repeated regrets — especially from records dropped for a newer result of
/// the same command line — expand the cap up to 4x so multi-worktree command
/// lines stop thrashing. Sustained newer-variant turnover with zero reuse and
/// zero regrets (at least a full generation dropped) halves the cap to 0.5x,
/// and self-heals as soon as evicted variants are made again.
pub fn variant_scale(
    rw: &impl Reads,
    tables: &Tables,
    recipe: &Digest,
    kind: u8,
    now: i64,
) -> Result<f64> {
    if !enabled() || is_state_kind(kind) {
        return Ok(1.0);
    }
    let own = Learned::read(rw, tables, recipe, now)?;
    let newer = Learned::read(rw, tables, &newer_class(recipe), now)?;
    variant_scale_for(rw, tables, kind, own.as_ref(), newer.as_ref(), now)
}

/// Whether `recipe`'s saved compiler state has been stored repeatedly
/// (`>= STATE_DECLINE_STORED`, decayed) without ever being given or
/// regretted. Returns the decayed `stored` count when declining applies.
pub fn state_never_given(
    ro: &impl Reads,
    tables: &Tables,
    recipe: &Digest,
    now: i64,
) -> Result<Option<f32>> {
    if !enabled() {
        return Ok(None);
    }
    let Some(row) = Learned::read(ro, tables, recipe, now)? else {
        return Ok(None);
    };
    if !is_state_kind(row.kind) {
        return Ok(None);
    }
    if row.stored >= STATE_DECLINE_STORED && row.reused < 0.5 && row.regrets < 0.5 {
        Ok(Some(row.stored))
    } else {
        Ok(None)
    }
}

/// Maximum number of candidates a lookup should read for `recipe`, matching
/// the variant cap this command line is allowed to keep.
pub fn candidate_cap(
    ro: &impl Reads,
    tables: &Tables,
    recipe: &Digest,
    default_variants: usize,
    min_variants: usize,
    max_variants: usize,
    now: i64,
) -> Result<usize> {
    if !enabled() {
        return Ok(default_variants);
    }
    let own = Learned::read(ro, tables, recipe, now)?;
    let newer = Learned::read(ro, tables, &newer_class(recipe), now)?;
    if own.is_none() && newer.is_none() {
        return Ok(default_variants);
    }
    let kind = own.as_ref().or(newer.as_ref()).map_or(0, |row| row.kind);
    if is_state_kind(kind) {
        return Ok(crate::incremental::VARIANTS);
    }
    let scale = variant_scale_for(ro, tables, kind, own.as_ref(), newer.as_ref(), now)?;
    Ok(((default_variants as f64) * scale)
        .round()
        .clamp(min_variants as f64, max_variants as f64) as usize)
}

fn variant_scale_for(
    rw: &impl Reads,
    tables: &Tables,
    kind: u8,
    own: Option<&Learned>,
    newer: Option<&Learned>,
    now: i64,
) -> Result<f64> {
    let regret_boost = |row: Option<&Learned>| -> f64 {
        row.filter(|row| row.regrets >= 1.5).map_or(1.0, |row| {
            let rate = f64::from(row.regrets) / (f64::from(row.evicted) + PRIOR);
            (1.0 + 6.0 * rate).clamp(1.0, 4.0)
        })
    };
    let newer_boost = regret_boost(newer);
    if kind == build_code() {
        let own_boost = own.filter(|row| row.regrets >= 1.5).map_or(1.0, |row| {
            let rate = row.wanted() / (f64::from(row.stored) + PRIOR);
            (1.0 + 16.0 * rate).clamp(1.0, 4.0)
        });
        return Ok(own_boost.max(newer_boost).clamp(1.0, 4.0));
    }
    let boost = newer_boost.max(regret_boost(own));
    if boost > 1.0 {
        return Ok(boost);
    }
    let Some(own) = own else {
        return Ok(1.0);
    };
    let Some(all) = Baseline::of(Learned::read(rw, tables, ALL, now)?) else {
        return Ok(1.0);
    };
    let of_kind = Learned::read(rw, tables, &kind_class(kind), now)?;
    let keep = all.keep(Some(own), of_kind.as_ref());
    if keep > 1.0 && (own.reused >= 4.0 || own.regrets >= 1.5) {
        return Ok(keep.clamp(1.0, 4.0));
    }
    // Shrink gently (at most in half) only after a full generation of newer
    // variants was shed with zero reuse and zero regrets, so warming up a
    // multi-worktree ring never prematurely evicts active variants.
    if keep < 1.0
        && own.stored >= 48.0
        && own.reused < 0.5
        && own.regrets < 0.5
        && newer.is_some_and(|row| row.evicted >= 24.0 && row.regrets < 0.5)
    {
        return Ok(keep.clamp(0.5, 1.0));
    }
    Ok(1.0)
}

// ---- events ---------------------------------------------------------------

/// A record given up and made again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regret {
    /// The same bytes were made again. Otherwise the key was the same:
    /// the same inputs, and a compiler that wrote other bytes from them.
    pub exact: bool,
    pub after_us: i64,
    /// It had gone for a newer record of its command line, not for room.
    pub newer: bool,
}

fn format_ago(after_us: i64) -> String {
    let minutes = after_us.max(0) / 60_000_000;
    if minutes >= 120 {
        format!("{} h", minutes / 60)
    } else {
        format!("{minutes} min")
    }
}

impl Regret {
    /// For a person who asks why a command ran.
    pub fn says(&self) -> String {
        let ago = format_ago(self.after_us);
        format!(
            "the cache held this result until {ago} ago and gave it up {}: it was made again from the same inputs, {}",
            if self.newer {
                "for a newer result of the same command line"
            } else {
                "for room"
            },
            if self.exact {
                "with the same bytes"
            } else {
                "with other bytes"
            }
        )
    }
}

/// A ghost remembered for a command line whose lookup found no live result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecipeGhost {
    pub after_us: i64,
    /// It had gone for a newer record of its command line, not for room.
    pub newer: bool,
}

impl RecipeGhost {
    /// For a person who asks why an empty lookup ran.
    pub fn says(&self) -> String {
        let ago = format_ago(self.after_us);
        format!(
            "a result of this command line was held until {ago} ago and given up {}",
            if self.newer {
                "for a newer result of the same command line"
            } else {
                "for room"
            }
        )
    }
}

/// What a record was given up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
    /// The cache was full.
    Room,
    /// Its command line held more records than it may.
    Newer,
}

/// In the byte of a ghost that says what kind of record it was.
const WENT_FOR_NEWER: u8 = 0x80;

fn outputs_mark(outputs: &[u8]) -> [u8; 16] {
    let mut mark = [0; 16];
    mark.copy_from_slice(
        &blake3::hash(outputs.as_chunks::<32>().0.as_flattened()).as_bytes()[..16],
    );
    mark
}

fn ghost_time_key(at: i64, key: &Digest) -> [u8; 16] {
    let mut out = [0; 16];
    out[..8].copy_from_slice(&(at.max(0) as u64).to_be_bytes());
    out[8..].copy_from_slice(&key[..8]);
    out
}

/// The files a command read, by what they held: every file, program and
/// update it examined outside rustc's own saved state, with no regard to
/// what else it looked for and did not find or which directories it
/// listed. Those differ between an empty target directory and one that
/// was built in, where the record given up would have served all the
/// same. A recorded build is known by its key and its bytes alone.
pub fn inputs_mark(manifest: &crate::manifest::Manifest) -> [u8; 16] {
    use crate::manifest::State;
    use std::os::unix::ffi::OsStrExt;
    if manifest.is_build_manifest() {
        return [0; 16];
    }
    let mut read: Vec<(u8, &[u8], &Digest)> = manifest
        .inputs
        .iter()
        .filter_map(|input| match &input.state {
            State::File(digest, ..) | State::Program(digest, ..) | State::Update(digest, ..) => {
                Some((input.root, input.path.as_os_str().as_bytes(), digest))
            }
            _ => None,
        })
        .filter(|(root, path, _)| {
            *root != crate::roots::TARGET
                || !std::path::Path::new(std::ffi::OsStr::from_bytes(path))
                    .components()
                    .any(|part| part.as_os_str() == "incremental")
        })
        .collect();
    if read.is_empty() {
        return [0; 16];
    }
    read.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jato inputs read");
    for (root, path, digest) in read {
        hasher.update(&[root]);
        hasher.update(&(path.len() as u64).to_le_bytes());
        hasher.update(path);
        hasher.update(digest);
    }
    let mut mark = [0; 16];
    mark.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    mark
}

/// Where a ghost is found by what its record held: the same command line
/// and the same bytes. A compiler writes the same files from the same
/// sources even where what Jato saw it examine differs.
fn bytes_key(recipe: &Digest, mark: &[u8; 16]) -> Digest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jato ghost by bytes");
    hasher.update(recipe);
    hasher.update(mark);
    *hasher.finalize().as_bytes()
}

/// And by what its command read. A compiler that keeps state between
/// runs does not always write the same bytes from the same sources.
fn inputs_key(recipe: &Digest, inputs: &[u8; 16]) -> Digest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jato ghost by inputs");
    hasher.update(recipe);
    hasher.update(inputs);
    *hasher.finalize().as_bytes()
}

/// The most recent ghost remembered for a command line, so an empty lookup
/// can report that a result was held and given up before a new store runs.
fn recipe_key(recipe: &Digest) -> Digest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"jato ghost by recipe");
    hasher.update(recipe);
    *hasher.finalize().as_bytes()
}

struct Ghost {
    at: i64,
    recipe: Digest,
    mark: [u8; 16],
    bytes: u64,
    inputs: [u8; 16],
    newer: bool,
}

impl Ghost {
    fn read(rw: &impl Reads, tables: &Tables, key: &[u8]) -> Result<Option<Self>> {
        Ok(rw
            .read(tables.ghosts, key)?
            .filter(|raw| raw.len() == GHOST_LEN)
            .map(|raw| Self {
                at: i64::from_le_bytes(raw[..8].try_into().unwrap()),
                recipe: raw[8..40].try_into().unwrap(),
                mark: raw[40..56].try_into().unwrap(),
                bytes: u64::from_le_bytes(raw[64..72].try_into().unwrap()),
                inputs: raw[81..].try_into().unwrap(),
                newer: raw[80] & WENT_FOR_NEWER != 0,
            }))
    }

    /// The ghost another name leads to, if that name is still its own.
    fn named(rw: &impl Reads, tables: &Tables, name: &Digest) -> Result<Option<(Digest, Self)>> {
        let Some((old, at)) = rw
            .read(tables.ghosts, name)?
            .filter(|raw| raw.len() == NAMED_LEN)
            .map(|raw| {
                let old: Digest = raw[..32].try_into().unwrap();
                (old, i64::from_le_bytes(raw[32..].try_into().unwrap()))
            })
        else {
            return Ok(None);
        };
        Ok(Self::read(rw, tables, &old)?
            .filter(|ghost| ghost.at == at)
            .map(|ghost| (old, ghost)))
    }

    /// Forget the ghost of `key` and the names it went by.
    fn remove(&self, rw: &mut RwTxn<'_>, tables: &Tables, key: &[u8]) -> Result<()> {
        if rw.del(tables.ghosts, key)? {
            index::add_counter(rw, tables, GHOSTS, -1)?;
        }
        for name in [
            bytes_key(&self.recipe, &self.mark),
            inputs_key(&self.recipe, &self.inputs),
            recipe_key(&self.recipe),
        ] {
            let ours = rw
                .get(tables.ghosts, &name)?
                .is_some_and(|raw| raw.len() == NAMED_LEN && &raw[..32] == key);
            if ours {
                rw.del(tables.ghosts, &name)?;
            }
        }
        Ok(())
    }
}

/// Whether the cache still remembers a ghost for `recipe`, lock-free for
/// lookup diagnostics when no live candidate exists.
pub fn recipe_ghost(
    ro: &impl Reads,
    tables: &Tables,
    recipe: &Digest,
    now: i64,
) -> Result<Option<RecipeGhost>> {
    if !enabled() {
        return Ok(None);
    }
    let Some((_, ghost)) = Ghost::named(ro, tables, &recipe_key(recipe))? else {
        return Ok(None);
    };
    let after_us = now.saturating_sub(ghost.at).max(0);
    if after_us >= GHOST_TTL_US {
        return Ok(None);
    }
    Ok(Some(RecipeGhost {
        after_us,
        newer: ghost.newer,
    }))
}

/// Where a new record comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Its command ran.
    Made,
    /// It was kept somewhere else, and nobody had to make it again.
    TakenBack,
}

/// A new record. Returns the mistake it corrects: a record given up for
/// room that had the same key, or the same command line with the same
/// bytes or the same files read.
#[allow(clippy::too_many_arguments)]
pub fn published(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    id: u64,
    key: &Digest,
    recipe: &Digest,
    outputs: &[u8],
    inputs: &[u8; 16],
    label: &[u8],
    cost_ms: u64,
    now: i64,
    origin: Origin,
) -> Result<Option<Regret>> {
    let kind = kind_of(outputs);
    let mark = outputs_mark(outputs);
    let note = Note {
        inputs: *inputs,
        ..Note::default()
    };
    rw.put(tables.entry_notes, &id.to_be_bytes(), &note.encode())?;
    let mut found = None;
    if let Some(ghost) = Ghost::read(rw, tables, key)? {
        ghost.remove(rw, tables, key)?;
        found = Some((ghost.mark == mark, ghost));
    }
    // A record that wrote nothing, or read nothing, is no evidence.
    let names = [
        (outputs.len() >= 32).then(|| bytes_key(recipe, &mark)),
        (*inputs != [0; 16]).then(|| inputs_key(recipe, inputs)),
    ];
    for name in names.into_iter().flatten() {
        if found.is_some() {
            break;
        }
        if let Some((old, ghost)) = Ghost::named(rw, tables, &name)? {
            ghost.remove(rw, tables, &old)?;
            found = Some((ghost.mark == mark, ghost));
        } else {
            // Whatever it led to was published again or has expired.
            rw.del(tables.ghosts, &name)?;
        }
    }
    let regret = match found {
        Some((exact, ghost)) => {
            // It was wanted again either way, which the learned rows below
            // are told. The totals count work that was done twice.
            if origin == Origin::Made {
                index::add_counter(rw, tables, REGRETS, 1)?;
                index::add_counter(rw, tables, REGRET_MS, cost_ms.min(i64::MAX as u64) as i64)?;
                let bytes = ghost.bytes.min(i64::MAX as u64) as i64;
                index::add_counter(rw, tables, REGRET_BYTES, bytes)?;
                index::add_counter(rw, tables, REGRET_EXACT, i64::from(exact))?;
                if ghost.newer {
                    index::add_counter(rw, tables, REGRETS_NEWER, 1)?;
                    index::add_counter(
                        rw,
                        tables,
                        REGRET_NEWER_MS,
                        cost_ms.min(i64::MAX as u64) as i64,
                    )?;
                }
            }
            Some(Regret {
                exact,
                after_us: now.saturating_sub(ghost.at).max(0),
                newer: ghost.newer,
            })
        }
        None => None,
    };
    bump_all(rw, tables, recipe, kind, label, now, |row| {
        row.stored += 1.0;
        if regret.is_some() {
            row.regrets += 1.0;
        }
    })?;
    if regret.is_some_and(|r| r.newer) {
        bump(rw, tables, &newer_class(recipe), kind, b"", now, |row| {
            row.regrets += 1.0;
        })?;
    }
    Ok(regret)
}

/// A record was used. The first use says its class is used again.
/// Returns whether its time of use stays as it is: a first use so soon
/// after the record was stored that only this count brought it here. A
/// build that started from another is recorded in the same write, and
/// has to stay the more recent of the two for the next that looks.
pub fn used(rw: &mut RwTxn<'_>, tables: &Tables, key: &Digest, now: i64) -> Result<bool> {
    let Some(row) = rw.get(tables.entries, key)?.and_then(EntryRow::decode) else {
        return Ok(false);
    };
    let mut note = Note::get(rw, tables, row.id)?;
    let first = note.hits == 0;
    note.hits = note.hits.saturating_add(1);
    rw.put(tables.entry_notes, &row.id.to_be_bytes(), &note.encode())?;
    if first {
        let kind = rw
            .get(tables.entry_outputs, &row.id.to_be_bytes())?
            .map_or(0, kind_of);
        bump_all(rw, tables, &row.recipe, kind, b"", now, |learned| {
            learned.reused += 1.0;
        })?;
    }
    Ok(first && (0..=index::TOUCH_INTERVAL_US).contains(&now.saturating_sub(row.used)))
}

const GHOST_LEN: usize = 97;
const NAMED_LEN: usize = 40;

/// Remember a record that is about to go for a newer one of its command
/// line. Saved state is no such record: the next compilation saves other
/// state, and nothing of it is ever made again.
pub fn superseded(rw: &mut RwTxn<'_>, tables: &Tables, key: &Digest, now: i64) -> Result<()> {
    let Some(row) = rw.get(tables.entries, key)?.and_then(EntryRow::decode) else {
        return Ok(());
    };
    let kind = rw
        .get(tables.entry_outputs, &row.id.to_be_bytes())?
        .map_or(0, kind_of);
    if is_state_kind(kind) {
        return Ok(());
    }
    ghost(rw, tables, key, now, None, Gone::Newer)
}

/// Remember a record that is about to be given up, with what its removal
/// gives back where the batch that chose it weighed that.
pub fn ghost(
    rw: &mut RwTxn<'_>,
    tables: &Tables,
    key: &Digest,
    now: i64,
    weighed: Option<u64>,
    gone: Gone,
) -> Result<()> {
    let Some(row) = rw.get(tables.entries, key)?.and_then(EntryRow::decode) else {
        return Ok(());
    };
    let note = Note::get(rw, tables, row.id)?;
    let id = row.id.to_be_bytes();
    let (kind, mark, wrote) = match rw.get(tables.entry_outputs, &id)? {
        Some(outputs) => (kind_of(outputs), outputs_mark(outputs), outputs.len() >= 32),
        None => (0, [0; 16], false),
    };
    let bytes = match rw.get(tables.entries_by_lru, &index::lru_idx_key(row.used, row.id))? {
        _ if weighed.is_some() => weighed.unwrap_or_default(),
        Some(v) if v.len() == 80 && kind != build_code() => {
            u64::from_le_bytes(v[72..80].try_into().unwrap())
        }
        _ => note.weight,
    };
    let idle = (now.saturating_sub(row.used).max(0) / 1_000_000).min(i64::from(u32::MAX)) as u32;
    let mut val = [0; GHOST_LEN];
    val[..8].copy_from_slice(&now.to_le_bytes());
    val[8..40].copy_from_slice(&row.recipe);
    val[40..56].copy_from_slice(&mark);
    val[56..64].copy_from_slice(&row.cost_ms.to_le_bytes());
    val[64..72].copy_from_slice(&bytes.to_le_bytes());
    val[72..76].copy_from_slice(&idle.to_le_bytes());
    val[76..80].copy_from_slice(&note.hits.to_le_bytes());
    // An earlier Jato reads nothing of this byte.
    val[80] = match gone {
        Gone::Room => kind,
        Gone::Newer => kind | WENT_FOR_NEWER,
    };
    val[81..].copy_from_slice(&note.inputs);
    if !rw.exists(tables.ghosts, key)? {
        index::add_counter(rw, tables, GHOSTS, 1)?;
    }
    rw.put(tables.ghosts, key, &val)?;
    rw.put(tables.ghosts_by_at, &ghost_time_key(now, key), key)?;
    let mut named = [0; NAMED_LEN];
    named[..32].copy_from_slice(key);
    named[32..].copy_from_slice(&now.to_le_bytes());
    if wrote {
        rw.put(tables.ghosts, &bytes_key(&row.recipe, &mark), &named)?;
    }
    if note.inputs != [0; 16] {
        rw.put(
            tables.ghosts,
            &inputs_key(&row.recipe, &note.inputs),
            &named,
        )?;
    }
    rw.put(tables.ghosts, &recipe_key(&row.recipe), &named)?;
    bump_all(rw, tables, &row.recipe, kind, b"", now, |learned| {
        learned.evicted += 1.0;
    })?;
    if gone == Gone::Newer {
        bump(
            rw,
            tables,
            &newer_class(&row.recipe),
            kind,
            b"",
            now,
            |learned| {
                learned.evicted += 1.0;
            },
        )?;
    }
    // Two old ghosts go for each new one, so the table shrinks to its
    // bounds however far a busier day took it past them.
    for _ in 0..2 {
        let Some((at_key, old)) = rw
            .scan(tables.ghosts_by_at)?
            .first()?
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
        else {
            break;
        };
        let at = at_key
            .get(..8)
            .map_or(0, |raw| u64::from_be_bytes(raw.try_into().unwrap()))
            .min(i64::MAX as u64) as i64;
        let count = index::get_counter_rw(rw, tables, GHOSTS)?;
        if at_key.len() == 16 && now.saturating_sub(at) < GHOST_TTL_US && count <= GHOST_MAX {
            break;
        }
        rw.del(tables.ghosts_by_at, &at_key)?;
        // A key given up twice has a newer ghost under the same name.
        if let Some(expired) = Ghost::read(rw, tables, &old)?.filter(|ghost| ghost.at == at) {
            expired.remove(rw, tables, &old)?;
        }
    }
    Ok(())
}

// ---- choosing --------------------------------------------------------------

/// What one record's removal would give back, and the object rows read.
fn weigh(
    rw: &impl Reads,
    tables: &Tables,
    row: &EntryRow,
    build: bool,
    idle_us: i64,
) -> Result<(u64, usize)> {
    let meta = index::ENTRY_OVERHEAD.saturating_add(row.meta_len);
    let Some(outputs) = rw.read(tables.entry_outputs, &row.id.to_be_bytes())? else {
        return Ok((meta, 0));
    };
    let digests = outputs.as_chunks::<32>().0;
    let mut sole = 0u64;
    let mut shared = 0u64;
    for digest in digests {
        let Some(object) = rw.read(tables.objects, digest)?.and_then(ObjectRow::decode) else {
            continue;
        };
        if object.refcount <= 1 {
            sole = sole.saturating_add(object.stored);
        } else if build {
            // One of the others is as a rule the compiler result, which
            // is kept for as long as a build holds its files.
            shared = shared.saturating_add(object.stored / (object.refcount - 1));
        } else if idle_us >= FREE_RIDER_US {
            // Two results with the same files would keep each other.
            shared = shared.saturating_add(object.stored / object.refcount);
        }
    }
    Ok((
        meta.saturating_add(sole).saturating_add(shared),
        digests.len(),
    ))
}

struct Scored {
    worse: u64,
    exact: bool,
    row: EntryRow,
    key: Digest,
    build: bool,
    factor: f64,
    kind: u8,
    hits: u32,
    weight: u64,
}

impl Scored {
    fn score(&mut self, weight: u64, now: i64) {
        self.weight = weight;
        let idle = (now.saturating_sub(self.row.used).max(1)) as f64 / 1e6;
        let cost = self.row.cost_ms.max(0) as f64 + MISS_OVERHEAD_MS;
        let worse = idle * weight.max(4096) as f64 / (cost * self.factor.max(1e-3));
        // Nonnegative floats order as their bits do.
        self.worse = worse.max(0.0).to_bits();
    }
}

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        (self.worse, self.row.id) == (other.worse, other.row.id)
    }
}
impl Eq for Scored {}
impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Scored {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Of two as bad, the one idle longer goes first.
        (self.worse, std::cmp::Reverse((self.row.used, self.row.id))).cmp(&(
            other.worse,
            std::cmp::Reverse((other.row.used, other.row.id)),
        ))
    }
}

fn random(state: &mut u64) -> u64 {
    // xorshift64*
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

#[derive(Default)]
pub struct Batch {
    /// Key and recipe of the records to give up next, worst first.
    pub victims: Vec<(Digest, Digest)>,
    /// Recorded builds weighed for this batch, by id.
    weighed: Vec<(u64, u64)>,
    /// The same victims for a person to read.
    pub explained: Vec<Victim>,
    /// These and the next worst that were scored, for the next sample.
    pool: Vec<Digest>,
    /// Next rotating position in `tables.entries_by_bytes`.
    large_cursor: Option<Vec<u8>>,
    /// Stale `entries_by_bytes` keys whose entries were removed by an earlier
    /// Jato without updating this table.
    stale_large: Vec<[u8; 16]>,
}

impl Batch {
    /// What the removal of each victim gives back.
    pub fn weights(&self) -> HashMap<Digest, u64> {
        self.victims
            .iter()
            .zip(&self.explained)
            .map(|((key, _), victim)| (*key, victim.bytes))
            .collect()
    }
}

/// One record that would be given up next, and what decided it.
#[derive(serde::Serialize, Debug)]
pub struct Victim {
    pub name: String,
    pub kind: &'static str,
    pub idle_secs: u64,
    /// What its removal would give back.
    pub bytes: u64,
    pub cost_ms: u64,
    pub uses: u32,
    /// Expected use beside an ordinary record's.
    pub keep: f64,
}

/// Incrementally populate `tables.entries_by_bytes` from `tables.entries_by_lru`
/// on caches upgraded from earlier Jatos (`<= 0.22.314`). Scans at most
/// `LARGE_BACKFILL_STEP` rows per call from the oldest end first so even the
/// first trim surfaces the oldest multi-megabyte entries without blocking.
fn backfill_large(rw: &mut RwTxn<'_>, tables: &Tables) -> Result<()> {
    let saved = rw.get(tables.settings, LARGE_BACKFILL)?;
    if saved == Some(LARGE_BACKFILL_DONE) {
        return Ok(());
    }
    let from = saved.map(<[u8]>::to_vec);
    let mut found = Vec::new();
    let mut next_cursor: Option<Vec<u8>> = None;
    {
        let mut cursor = rw.scan(tables.entries_by_lru)?;
        let mut item = match &from {
            Some(key) => cursor.set_range(key)?,
            None => cursor.first()?,
        };
        for _ in 0..LARGE_BACKFILL_STEP {
            let Some((k, v)) = item else {
                next_cursor = None;
                break;
            };
            if k.len() == 16 && v.len() == 80 {
                let stored_bytes = u64::from_le_bytes(v[72..80].try_into().unwrap());
                if stored_bytes >= index::LARGE_ENTRY_BYTES {
                    let id = u64::from_be_bytes(k[8..16].try_into().unwrap());
                    let key: Digest = v[0..32].try_into().unwrap();
                    found.push((index::bytes_idx_key(stored_bytes, id), key));
                }
            }
            item = cursor.next()?;
            next_cursor = item.map(|(nk, _)| nk.to_vec());
        }
    }
    for (idx_key, key) in found {
        rw.put(tables.entries_by_bytes, &idx_key, &key)?;
    }
    match next_cursor {
        Some(next) => rw.put(tables.settings, LARGE_BACKFILL, &next)?,
        None => rw.put(tables.settings, LARGE_BACKFILL, LARGE_BACKFILL_DONE)?,
    }
    Ok(())
}

/// The records to give up next, worst first: up to `want` of them, and in
/// a cache too large to score whole only the worst few of a sample.
/// None where everything scored was used within the last minute.
pub fn candidates(rw: &mut RwTxn<'_>, tables: &Tables, now: i64, want: usize) -> Result<Batch> {
    backfill_large(rw, tables)?;
    choose(rw, tables, now, want, false)
}

/// What would be given up next, or every record in that order, for a
/// person to read.
pub fn preview(ro: &RoTxn<'_>, tables: &Tables, now: i64, all: bool) -> Result<Vec<Victim>> {
    let want = if all { usize::MAX } else { 64 };
    Ok(choose(ro, tables, now, want, all)?.explained)
}

pub(crate) fn choose(
    rw: &impl Reads,
    tables: &Tables,
    now: i64,
    want: usize,
    all: bool,
) -> Result<Batch> {
    let count = rw
        .read(tables.counters, b"_entry_count")?
        .and_then(|raw| Some(i64::from_le_bytes(raw.try_into().ok()?)))
        .unwrap_or(0)
        .max(0) as usize;
    let whole = all || count <= SAMPLE;
    let mut outlook = Outlook::new(rw, tables, now)?;
    let mut heap = BinaryHeap::<Scored>::with_capacity(SAMPLE);
    let mut seen = HashSet::<u64>::with_capacity(SAMPLE);
    let mut budget = if all { usize::MAX } else { WEIGH_BUDGET };
    let mut weighed = Vec::new();
    let mut cursor = rw.walk(tables.entries)?;
    let mut state = (now as u64) ^ ((count as u64) << 32) ^ u64::from(std::process::id()) | 1;
    let mut item = if whole { cursor.first()? } else { None };
    // The count is kept by every writer. Allow for one that is behind.
    let most = match (all, whole) {
        (true, _) => usize::MAX,
        (false, true) => 2 * SAMPLE,
        (false, false) => RANDOM_DRAWS,
    };
    let mut held = Vec::new();
    let mut pool_live = 0usize;
    let mut large_cursor: Option<Vec<u8>> = None;
    let mut stale_large: Vec<[u8; 16]> = Vec::new();
    if !whole {
        let mut held_ids =
            HashSet::<u64>::with_capacity(POOL + LARGE_HEAD + LARGE_ROTATE + LRU_HEAD);
        if let Some(keys) = rw.read(tables.settings, POOL_KEYS)? {
            for key in keys.as_chunks::<32>().0.iter().take(POOL) {
                if let Some(row) = rw.read(tables.entries, key)?.and_then(EntryRow::decode) {
                    pool_live += 1;
                    if held_ids.insert(row.id) {
                        held.push((*key, row));
                    }
                }
            }
        }
        // Always inspect the largest entries in the cache (`entries_by_bytes`
        // head) plus a rotating window across the rest of `entries_by_bytes`,
        // because multi-megabyte entries and whole builds are <2% of rows by
        // count yet hold almost all eviction-worthy bytes.
        let mut large_cur = rw.walk(tables.entries_by_bytes)?;
        let mut head_taken = 0usize;
        let mut head_steps = 0usize;
        let mut litem = large_cur.first()?;
        while head_taken < LARGE_HEAD && head_steps < LARGE_HEAD * 2 {
            let Some((k, v)) = litem else {
                break;
            };
            head_steps += 1;
            if let (Ok(idx_key), Ok(key)) = (<[u8; 16]>::try_from(k), Digest::try_from(v)) {
                let id = u64::from_be_bytes(idx_key[8..16].try_into().unwrap());
                match rw.read(tables.entries, &key)?.and_then(EntryRow::decode) {
                    Some(row) if row.id == id => {
                        if now.saturating_sub(row.used) >= FRESH_US && held_ids.insert(row.id) {
                            held.push((key, row));
                            head_taken += 1;
                        }
                    }
                    _ => stale_large.push(idx_key),
                }
            }
            litem = large_cur.next()?;
        }
        let saved_rot = rw.read(tables.settings, LARGE_CURSOR)?.map(<[u8]>::to_vec);
        let mut rot_item = match &saved_rot {
            Some(k) => match large_cur.set_range(k)? {
                Some(found) => Some(found),
                None => large_cur.first()?,
            },
            None => large_cur.first()?,
        };
        let mut start_key: Option<Vec<u8>> = None;
        let mut rot_taken = 0usize;
        let mut rot_steps = 0usize;
        let mut wrapped = false;
        while rot_taken < LARGE_ROTATE && rot_steps < LARGE_ROTATE * 2 {
            let Some((k, v)) = rot_item else {
                if wrapped {
                    break;
                }
                wrapped = true;
                rot_item = large_cur.first()?;
                continue;
            };
            if let Some(ref start) = start_key {
                if wrapped && k >= start.as_slice() {
                    large_cursor = None;
                    break;
                }
            } else {
                start_key = Some(k.to_vec());
            }
            rot_steps += 1;
            if let (Ok(idx_key), Ok(key)) = (<[u8; 16]>::try_from(k), Digest::try_from(v)) {
                let id = u64::from_be_bytes(idx_key[8..16].try_into().unwrap());
                match rw.read(tables.entries, &key)?.and_then(EntryRow::decode) {
                    Some(row) if row.id == id => {
                        if now.saturating_sub(row.used) >= FRESH_US && held_ids.insert(row.id) {
                            held.push((key, row));
                            rot_taken += 1;
                        }
                    }
                    _ => stale_large.push(idx_key),
                }
            }
            rot_item = large_cur.next()?;
            large_cursor = rot_item.map(|(nk, _)| nk.to_vec());
        }
        // Also inspect the oldest idle entries at the head of `entries_by_lru`
        // so genuinely ancient small entries are never invisible either.
        let mut lru_cur = rw.walk(tables.entries_by_lru)?;
        let mut lru_taken = 0usize;
        let mut lru_item = lru_cur.first()?;
        while lru_taken < LRU_HEAD {
            let Some((k, v)) = lru_item else {
                break;
            };
            if k.len() == 16 && v.len() >= 32 {
                let used = u64::from_be_bytes(k[0..8].try_into().unwrap()) as i64;
                if now.saturating_sub(used) < FRESH_US {
                    break;
                }
                let key: Digest = v[0..32].try_into().unwrap();
                if let Some(row) = rw.read(tables.entries, &key)?.and_then(EntryRow::decode)
                    && held_ids.insert(row.id)
                {
                    held.push((key, row));
                    lru_taken += 1;
                }
            }
            lru_item = lru_cur.next()?;
        }
    }
    // A first sample knows little, and takes only its very worst.
    let warm = pool_live >= POOL / 2;
    let mut held = held.into_iter();
    let mut drawn = 0;
    loop {
        let (key, row) = if let Some(known) = held.next() {
            known
        } else {
            if drawn == most {
                break;
            }
            drawn += 1;
            if !whole {
                let mut at = [0; 32];
                at[..8].copy_from_slice(&random(&mut state).to_le_bytes());
                at[8..16].copy_from_slice(&random(&mut state).to_le_bytes());
                item = match cursor.set_range(&at)? {
                    Some(found) => Some(found),
                    None => cursor.first()?,
                };
            }
            let Some((key, raw)) = item else {
                break;
            };
            if whole {
                item = cursor.next()?;
            }
            let (Ok(key), Some(row)) = (Digest::try_from(key), EntryRow::decode(raw)) else {
                continue;
            };
            (key, row)
        };
        let idle = now.saturating_sub(row.used);
        if idle < FRESH_US || !seen.insert(row.id) {
            continue;
        }
        let id = row.id.to_be_bytes();
        let kind = rw.read(tables.entry_outputs, &id)?.map_or(0, kind_of);
        let build = kind == build_code();
        let note = Note::get(rw, tables, row.id)?;
        let factor = outlook.factor(&row.recipe, kind, note.hits)?;
        let mut scored = Scored {
            worse: 0,
            exact: build,
            row,
            key,
            build,
            factor,
            kind,
            hits: note.hits,
            weight: 0,
        };
        let weight = if build {
            if note.weighed_at != 0 && now.saturating_sub(note.weighed_at) < WEIGH_TTL_US {
                note.weight
            } else if budget > 0 {
                let (weight, read) = weigh(rw, tables, &scored.row, true, idle)?;
                budget = budget.saturating_sub(read.max(1));
                weighed.push((scored.row.id, weight));
                weight
            } else if note.weighed_at != 0 {
                note.weight
            } else {
                // Not weighed and no room to weigh it in this batch.
                continue;
            }
        } else {
            // Everything it names: no less than its removal gives back.
            match rw.read(
                tables.entries_by_lru,
                &index::lru_idx_key(scored.row.used, scored.row.id),
            )? {
                Some(v) if v.len() == 80 => u64::from_le_bytes(v[72..80].try_into().unwrap())
                    .saturating_add(index::ENTRY_OVERHEAD + scored.row.meta_len),
                _ => {
                    scored.exact = true;
                    weigh(rw, tables, &scored.row, false, idle)?.0
                }
            }
        };
        scored.score(weight, now);
        heap.push(scored);
    }
    // The worst few of a sample are among the worst of the cache. Further
    // down a sample's list are records a larger sample would have spared.
    let limit = match (whole, warm) {
        (true, _) => want,
        (false, true) => want.min(SAMPLE / 32),
        (false, false) => want.min(SAMPLE / 128),
    };
    let mut victims = Vec::with_capacity(limit.min(SAMPLE));
    let mut explained = Vec::with_capacity(limit.min(SAMPLE));
    let mut top_score: Option<f64> = None;
    let mut victims_bytes = 0u64;
    while victims.len() < limit
        && let Some(mut worst) = heap.pop()
    {
        if worst.exact {
            let score = f64::from_bits(worst.worse);
            // Once this batch already holds at least one multi-megabyte victim,
            // do not drain tiny `< COMPACT` entries (such as metadata-only
            // compiler records whose files a live whole build still holds)
            // whose score is far below the batch's worst; let the next sample
            // advance through `entries_by_bytes` instead.
            if !whole
                && !victims.is_empty()
                && worst.weight < index::COMPACT
                && victims_bytes >= index::LARGE_ENTRY_BYTES
                && top_score.is_some_and(|top| score * 64.0 < top)
            {
                break;
            }
            top_score.get_or_insert(score);
            victims_bytes = victims_bytes.saturating_add(worst.weight);
            victims.push((worst.key, worst.row.recipe));
            let names = crate::stamps::producer_names();
            explained.push(Victim {
                name: rw
                    .read(tables.learned, &worst.row.recipe)?
                    .and_then(Learned::decode)
                    .map(|row| String::from_utf8_lossy(&row.label).into_owned())
                    .unwrap_or_default(),
                kind: names
                    .get(usize::from(worst.kind))
                    .copied()
                    .unwrap_or("unknown"),
                idle_secs: (now.saturating_sub(worst.row.used).max(0) / 1_000_000) as u64,
                bytes: worst.weight,
                cost_ms: worst.row.cost_ms.max(0) as u64,
                uses: worst.hits,
                keep: worst.factor,
            });
            continue;
        }
        let idle = now.saturating_sub(worst.row.used);
        let (weight, _) = weigh(rw, tables, &worst.row, worst.build, idle)?;
        worst.exact = true;
        worst.score(weight, now);
        heap.push(worst);
    }
    let mut pool = Vec::new();
    if !whole {
        pool.extend(victims.iter().map(|(key, _)| *key));
        while pool.len() < limit + POOL
            && let Some(next) = heap.pop()
        {
            pool.push(next.key);
        }
    }
    Ok(Batch {
        victims,
        weighed,
        explained,
        pool,
        large_cursor,
        stale_large,
    })
}

/// Keep what a batch learned about recorded builds, and tidy a little.
pub fn settle(rw: &mut RwTxn<'_>, tables: &Tables, batch: &Batch, now: i64) -> Result<()> {
    for &(id, weight) in &batch.weighed {
        // A victim of this batch is gone, and its note with it.
        if !rw.exists(tables.entry_outputs, &id.to_be_bytes())? {
            continue;
        }
        let mut note = Note::get(rw, tables, id)?;
        note.weight = weight;
        note.weighed_at = now.max(1);
        rw.put(tables.entry_notes, &id.to_be_bytes(), &note.encode())?;
    }
    for key in &batch.stale_large {
        let _ = rw.del(tables.entries_by_bytes, key)?;
    }
    match &batch.large_cursor {
        Some(next) => rw.put(tables.settings, LARGE_CURSOR, next)?,
        None => {
            let _ = rw.del(tables.settings, LARGE_CURSOR)?;
        }
    }
    if !batch.pool.is_empty() {
        let mut keys = Vec::with_capacity(POOL * 32);
        for key in &batch.pool {
            if keys.len() < POOL * 32 && rw.exists(tables.entries, key)? {
                keys.extend_from_slice(key);
            }
        }
        rw.put(tables.settings, POOL_KEYS, &keys)?;
    }
    sweep(rw, tables, now)
}

/// Drop a few notes of records that are gone and classes long unseen. A
/// Jato from before these tables removes records without their notes.
fn sweep(rw: &mut RwTxn<'_>, tables: &Tables, now: i64) -> Result<()> {
    const STEP: usize = 32;
    for (table, setting) in [
        (tables.entry_notes, SWEEP_NOTES),
        (tables.learned, SWEEP_LEARNED),
        (tables.entries_by_bytes, SWEEP_LARGE),
    ] {
        let from = rw.get(tables.settings, setting)?.map(<[u8]>::to_vec);
        let mut gone = Vec::new();
        let mut last = None;
        {
            let mut cursor = rw.scan(table)?;
            let mut item = match &from {
                Some(key) => cursor.set_range(key)?,
                None => cursor.first()?,
            };
            for _ in 0..STEP {
                let Some((k, v)) = item else {
                    last = None;
                    break;
                };
                let stale = if table == tables.entry_notes {
                    // Every published record has its list of outputs.
                    !rw.exists(tables.entry_outputs, k)?
                } else if table == tables.entries_by_bytes {
                    let live = k.len() == 16
                        && v.len() == 32
                        && rw
                            .get(tables.entries, v)?
                            .and_then(EntryRow::decode)
                            .is_some_and(|row| {
                                row.id == u64::from_be_bytes(k[8..16].try_into().unwrap())
                            });
                    !live
                } else {
                    Learned::decode(v).is_none_or(|row| now.saturating_sub(row.at) > LEARNED_TTL_US)
                };
                if stale {
                    gone.push(k.to_vec());
                }
                let mut next = k.to_vec();
                next.push(0);
                last = Some(next);
                item = cursor.next()?;
            }
        }
        for key in gone {
            rw.del(table, &key)?;
        }
        match last {
            Some(next) => rw.put(tables.settings, setting, &next)?,
            None => {
                rw.del(tables.settings, setting)?;
            }
        }
    }
    Ok(())
}

// ---- reporting ---------------------------------------------------------------

#[derive(serde::Serialize, Default, Debug)]
pub struct Class {
    pub name: String,
    pub kind: &'static str,
    /// Records stored, used again, given up, and given up by mistake,
    /// each fading by half in three days.
    pub stored: f32,
    pub reused: f32,
    pub evicted: f32,
    pub regrets: f32,
    /// How much longer than an ordinary record one of these is kept
    /// before its own uses count.
    pub keep: f64,
}

#[derive(serde::Serialize, Default, Debug)]
pub struct Summary {
    pub enabled: bool,
    /// Records given up for room and then made again from the same inputs.
    pub regrets: u64,
    /// Of those, the ones whose outputs were the same bytes.
    pub regrets_exact: u64,
    pub regret_ms: u64,
    pub regret_bytes: u64,
    /// Of the mistakes, the records that had gone for a newer record of
    /// their command line and not for room, and the work they took.
    pub regrets_newer: u64,
    pub regret_newer_ms: u64,
    /// Records given up that are still remembered.
    pub ghosts: u64,
    /// Saved-state command lines stored repeatedly without ever being given,
    /// now probed one in eight.
    pub state_declined_recipes: u64,
    pub kinds: Vec<Class>,
    /// The command lines most often given up by mistake.
    pub regretted: Vec<Class>,
    /// The command lines kept longest for what they have shown.
    pub kept: Vec<Class>,
}

pub fn summary(ro: &RoTxn<'_>, tables: &Tables, now: i64) -> Result<Summary> {
    let counter = |name: &[u8]| -> Result<u64> {
        Ok(ro
            .get(tables.counters, name)?
            .and_then(|b| (b.len() == 8).then(|| i64::from_le_bytes(b.try_into().unwrap())))
            .unwrap_or(0)
            .max(0) as u64)
    };
    let names = crate::stamps::producer_names();
    let read = |class: &[u8]| -> Result<Option<Learned>> {
        Ok(ro
            .get(tables.learned, class)?
            .and_then(Learned::decode)
            .map(|row| row.faded(now)))
    };
    let all = Baseline::of(read(ALL)?);
    let mut kinds = HashMap::new();
    for code in 0..names.len() {
        if let Some(row) = read(&kind_class(code as u8))? {
            kinds.insert(code as u8, row);
        }
    }
    let keep = |row: &Learned, of_kind: Option<&Learned>| -> f64 {
        if row.kind == build_code() {
            let rate = row.wanted() / (f64::from(row.stored) + PRIOR);
            return (1.0 + 16.0 * rate).clamp(1.0, 4.0);
        }
        all.map_or(1.0, |all| all.keep(Some(row), of_kind))
    };
    let class = |name: String, row: &Learned, of_kind: Option<&Learned>| Class {
        name,
        kind: names
            .get(usize::from(row.kind))
            .copied()
            .unwrap_or("unknown"),
        stored: row.stored,
        reused: row.reused,
        evicted: row.evicted,
        regrets: row.regrets,
        keep: keep(row, of_kind),
    };
    let mut out = Summary {
        enabled: enabled(),
        regrets: counter(REGRETS)?,
        regrets_exact: counter(REGRET_EXACT)?,
        regret_ms: counter(REGRET_MS)?,
        regret_bytes: counter(REGRET_BYTES)?,
        regrets_newer: counter(REGRETS_NEWER)?,
        regret_newer_ms: counter(REGRET_NEWER_MS)?,
        ghosts: counter(GHOSTS)?,
        ..Summary::default()
    };
    for (code, name) in names.iter().enumerate() {
        if let Some(row) = kinds.get(&(code as u8)) {
            out.kinds.push(class((*name).to_owned(), row, None));
        }
    }
    let mut recipes = Vec::new();
    let mut cursor = ro.cursor(tables.learned)?;
    let mut item = cursor.first()?;
    while let Some((k, v)) = item {
        if k.len() == 32
            && let Some(row) = Learned::decode(v)
        {
            let row = row.faded(now);
            if is_state_kind(row.kind)
                && row.stored >= STATE_DECLINE_STORED
                && row.reused < 0.5
                && row.regrets < 0.5
            {
                out.state_declined_recipes += 1;
            }
            if row.stored >= 0.5 {
                recipes.push(row);
            }
        }
        item = cursor.next()?;
    }
    let named = |row: &Learned| {
        let label = String::from_utf8_lossy(&row.label).into_owned();
        class(label, row, kinds.get(&row.kind))
    };
    recipes.sort_by(|a, b| b.regrets.total_cmp(&a.regrets));
    out.regretted = recipes
        .iter()
        .filter(|row| row.regrets >= 0.5)
        .take(12)
        .map(named)
        .collect();
    let mut kept: Vec<Class> = recipes
        .iter()
        .filter(|row| row.stored >= 2.0 && row.kind != build_code())
        .map(named)
        .collect();
    kept.sort_by(|a, b| {
        b.keep
            .total_cmp(&a.keep)
            .then(b.stored.total_cmp(&a.stored))
    });
    kept.truncate(12);
    out.kept = kept;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{
        NewObjects, add_counter, insert_entry, open_index, remove_entry_with, set_entry_lru_bytes,
    };
    use std::path::Path;

    const MIB: u64 = 1 << 20;
    const HOUR: i64 = 3_600_000_000;

    fn digest(n: u64) -> Digest {
        *blake3::hash(&n.to_be_bytes()).as_bytes()
    }

    /// Real rows, references and charges without the files themselves.
    #[allow(clippy::too_many_arguments)]
    fn store(
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        n: u64,
        recipe: u64,
        kind: &str,
        used: i64,
        cost_ms: u64,
        objects: &[(u64, u64)],
    ) -> Result<Digest> {
        let (key, trimmed) = store_keeping(
            rw, tables, dir, n, recipe, kind, used, cost_ms, objects, 64, None,
        )?;
        assert_eq!(trimmed, 0);
        Ok(key)
    }

    /// The same, for a command line that keeps so many records, and
    /// how many went for this one.
    #[allow(clippy::too_many_arguments)]
    fn store_keeping(
        rw: &mut RwTxn<'_>,
        tables: &Tables,
        dir: &Path,
        n: u64,
        recipe: u64,
        kind: &str,
        used: i64,
        cost_ms: u64,
        objects: &[(u64, u64)],
        keep: usize,
        learn_at: Option<i64>,
    ) -> Result<(Digest, u64)> {
        let (key, recipe) = (digest(n), digest(recipe));
        let id = insert_entry(rw, tables, &key, &recipe, used, cost_ms, &[], &[])?;
        let mut new = NewObjects::default();
        let mut outputs = Vec::new();
        let mut charge = index::ENTRY_OVERHEAD;
        for &(object, bytes) in objects {
            let object = digest(object);
            if !rw.exists(tables.objects, &object)? {
                new.insert(rw, tables, &object, bytes, bytes, false)?;
                charge += bytes;
            }
            outputs.extend_from_slice(&object);
        }
        outputs.push(crate::stamps::producer_code(kind));
        let links = new.link_entry_outputs(rw, tables, id, &outputs)?.unwrap();
        let named = links.stored;
        let links = match learn_at {
            Some(now) => links.remembering(now),
            None => links,
        };
        let trimmed = links.trim_recipe_variants(rw, tables, dir, &recipe, keep, None)?;
        set_entry_lru_bytes(rw, tables, id, &key, &recipe, used, cost_ms, named)?;
        add_counter(rw, tables, b"bytes", charge as i64)?;
        // What it read is one byte of the test's choosing above the key's.
        let read = [(n >> 32) as u8; 16];
        let label = kind.as_bytes();
        published(
            rw,
            tables,
            id,
            &key,
            &recipe,
            &outputs,
            &read,
            label,
            cost_ms,
            used,
            Origin::Made,
        )?;
        Ok((key, trimmed.entries))
    }

    fn order(rw: &RwTxn<'_>, tables: &Tables, now: i64, want: usize) -> Result<Vec<Digest>> {
        Ok(choose(rw, tables, now, want, false)?
            .victims
            .into_iter()
            .map(|(key, _)| key)
            .collect())
    }

    fn counter(rw: &RwTxn<'_>, tables: &Tables, name: &[u8]) -> i64 {
        index::get_counter_rw(rw, tables, name).unwrap()
    }

    #[test]
    fn a_result_is_given_up_after_the_build_that_holds_its_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let held = store(
            &mut rw,
            &tables,
            dir,
            1,
            101,
            "Rust compiler",
            1,
            10_000,
            &[(1001, 100 * MIB)],
        )?;
        let build = store(
            &mut rw,
            &tables,
            dir,
            2,
            102,
            "whole build",
            1,
            60_000,
            &[(1001, 100 * MIB), (1002, 50 * MIB)],
        )?;
        let alone = store(
            &mut rw,
            &tables,
            dir,
            3,
            103,
            "Rust compiler",
            1,
            10_000,
            &[(1003, 100 * MIB)],
        )?;
        // Removing the held result would give back its metadata alone. The
        // build answers for the library both name and for its own program.
        assert_eq!(order(&rw, &tables, HOUR, 8)?, [alone, build, held]);
        let row = |rw: &RwTxn<'_>, key: &Digest| {
            EntryRow::decode(rw.get(tables.entries, key).unwrap().unwrap()).unwrap()
        };
        assert_eq!(
            weigh(&rw, &tables, &row(&rw, &held), false, HOUR)?.0,
            index::ENTRY_OVERHEAD
        );
        assert_eq!(
            weigh(&rw, &tables, &row(&rw, &build), true, HOUR)?.0,
            index::ENTRY_OVERHEAD + 150 * MIB
        );
        // Two results with the same files do not keep each other for ever.
        assert_eq!(
            weigh(&rw, &tables, &row(&rw, &held), false, FREE_RIDER_US)?.0,
            index::ENTRY_OVERHEAD + 50 * MIB
        );
        // With the build gone the library is the result's to answer for.
        assert!(remove_entry_with(&mut rw, &tables, &build, |_, _| Ok(()))?);
        assert_eq!(
            weigh(&rw, &tables, &row(&rw, &held), false, HOUR)?.0,
            index::ENTRY_OVERHEAD + 100 * MIB
        );
        assert_eq!(order(&rw, &tables, HOUR, 8)?, [held, alone]);
        Ok(())
    }

    #[test]
    fn a_build_is_weighed_by_what_no_other_build_holds() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        store(
            &mut rw,
            &tables,
            dir,
            1,
            101,
            "Rust compiler",
            HOUR,
            10_000,
            &[(1001, 100 * MIB)],
        )?;
        let shared = [(1001, 100 * MIB)];
        let first = store(
            &mut rw,
            &tables,
            dir,
            2,
            102,
            "whole build",
            1,
            60_000,
            &shared,
        )?;
        let second = store(
            &mut rw,
            &tables,
            dir,
            3,
            102,
            "whole build",
            2,
            60_000,
            &shared,
        )?;
        let own = store(
            &mut rw,
            &tables,
            dir,
            4,
            103,
            "whole build",
            3,
            60_000,
            &[(1002, 80 * MIB)],
        )?;
        // A one-off program costs its build more than a library two
        // builds and a compiler result name, though it is the smaller.
        let builds = order(&rw, &tables, 2 * HOUR, 3)?;
        assert_eq!(builds, [own, first, second]);
        // The weight is kept for the next batch and goes with the record.
        let batch = candidates(&mut rw, &tables, 2 * HOUR, 3)?;
        assert_eq!(batch.weighed.len(), 3);
        settle(&mut rw, &tables, &batch, 2 * HOUR)?;
        let id = EntryRow::decode(rw.get(tables.entries, &own)?.unwrap())
            .unwrap()
            .id;
        let note = Note::get(&rw, &tables, id)?;
        assert_eq!(
            (note.weight, note.weighed_at),
            (index::ENTRY_OVERHEAD + 80 * MIB, 2 * HOUR)
        );
        assert!(
            candidates(&mut rw, &tables, 2 * HOUR, 3)?
                .weighed
                .is_empty()
        );
        assert!(remove_entry_with(&mut rw, &tables, &own, |_, _| Ok(()))?);
        assert_eq!(Note::get(&rw, &tables, id)?, Note::default());
        Ok(())
    }

    #[test]
    fn what_is_used_again_is_kept_longer_and_a_mistake_is_remembered() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let kind = "Rust compiler";
        let mut cold = Vec::new();
        for n in 0..20 {
            let objects = [(1000 + n, MIB)];
            cold.push(store(
                &mut rw,
                &tables,
                dir,
                n,
                200 + n,
                kind,
                1,
                1000,
                &objects,
            )?);
        }
        let mut warm = Vec::new();
        for n in 20..24 {
            let objects = [(1000 + n, MIB)];
            warm.push(store(
                &mut rw, &tables, dir, n, 300, kind, 1, 1000, &objects,
            )?);
        }
        // Three of the four records of one command line are used again.
        for key in &warm[..3] {
            used(&mut rw, &tables, key, 2)?;
        }
        let all = Learned::read(&rw, &tables, ALL, 2)?.unwrap();
        assert_eq!((all.stored, all.reused), (24.0, 3.0));
        let mut outlook = Outlook::new(&rw, &tables, 2)?;
        let keep_warm = outlook.factor(&digest(300), crate::stamps::producer_code(kind), 0)?;
        let keep_cold = outlook.factor(&digest(200), crate::stamps::producer_code(kind), 0)?;
        assert!(
            keep_warm > 3.0 && keep_cold < 1.0,
            "{keep_warm} {keep_cold}"
        );
        drop(outlook);
        // The fourth was never used itself and is still kept longer than
        // any record of a command line whose records never were, and the
        // three that were used are kept longest.
        let victims = order(&rw, &tables, HOUR, 64)?;
        assert_eq!(victims.len(), 24);
        assert!(victims[..20].iter().all(|key| cold.contains(key)));
        assert_eq!(victims[20], warm[3]);

        // Give one up and make it again from the same inputs.
        let lost = cold[0];
        ghost(&mut rw, &tables, &lost, HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(&mut rw, &tables, &lost, |_, _| Ok(()))?);
        assert_eq!(counter(&rw, &tables, GHOSTS), 1);
        let again = store(
            &mut rw,
            &tables,
            dir,
            0,
            200,
            kind,
            HOUR + 5,
            1000,
            &[(1000, MIB)],
        )?;
        assert_eq!(again, lost);
        assert_eq!(counter(&rw, &tables, GHOSTS), 0);
        assert_eq!(counter(&rw, &tables, REGRETS), 1);
        assert_eq!(counter(&rw, &tables, REGRET_EXACT), 1);
        assert_eq!(counter(&rw, &tables, REGRET_MS), 1000);
        assert_eq!(counter(&rw, &tables, REGRET_BYTES), MIB as i64);
        let learned = Learned::read(&rw, &tables, &digest(200), HOUR + 5)?.unwrap();
        assert!(learned.regrets > 0.99 && learned.evicted > 0.99 && learned.stored > 1.9);
        assert_eq!(learned.label, kind.as_bytes());
        // The mistake counts as a use the record would have had.
        let mut outlook = Outlook::new(&rw, &tables, HOUR + 5)?;
        let after = outlook.factor(&digest(200), crate::stamps::producer_code(kind), 0)?;
        assert!(after > 2.0 * keep_cold, "{after} {keep_cold}");
        drop(outlook);
        // Other bytes from the same inputs are still a mistake, not an exact one.
        ghost(&mut rw, &tables, &lost, 2 * HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(&mut rw, &tables, &lost, |_, _| Ok(()))?);
        store(
            &mut rw,
            &tables,
            dir,
            0,
            200,
            kind,
            2 * HOUR + 5,
            1000,
            &[(5000, MIB)],
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 2);
        assert_eq!(counter(&rw, &tables, REGRET_EXACT), 1);
        assert_eq!(counter(&rw, &tables, GHOSTS), 0);

        // The same command line writes the same bytes under another key:
        // what the compiler examined looked different, as it does between
        // an empty target and a built one. The record given up held
        // exactly what was made again.
        ghost(&mut rw, &tables, &cold[1], 3 * HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(
            &mut rw,
            &tables,
            &cold[1],
            |_, _| Ok(())
        )?);
        store(
            &mut rw,
            &tables,
            dir,
            901,
            201,
            kind,
            3 * HOUR + 5,
            1000,
            &[(1001, MIB)],
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 3);
        assert_eq!(counter(&rw, &tables, REGRET_EXACT), 2);
        assert_eq!(counter(&rw, &tables, GHOSTS), 0);
        assert!(!rw.exists(tables.ghosts, &cold[1])?);
        // Other bytes under another key are another result: no mistake.
        ghost(&mut rw, &tables, &cold[2], 4 * HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(
            &mut rw,
            &tables,
            &cold[2],
            |_, _| Ok(())
        )?);
        store(
            &mut rw,
            &tables,
            dir,
            902,
            202,
            kind,
            4 * HOUR + 5,
            1000,
            &[(9002, MIB)],
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 3);
        assert_eq!(counter(&rw, &tables, GHOSTS), 1);
        // Nor are the same bytes from another command line.
        store(
            &mut rw,
            &tables,
            dir,
            903,
            203,
            kind,
            4 * HOUR + 6,
            1000,
            &[(1002, MIB)],
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 3);
        assert_eq!(counter(&rw, &tables, GHOSTS), 1);
        // The same command line reads the same files and writes other
        // bytes under another key, as a compiler that keeps state between
        // its runs can. That is a mistake too, though not an exact one.
        let read = 7 << 32;
        let stateful = store(
            &mut rw,
            &tables,
            dir,
            read | 1,
            207,
            kind,
            4 * HOUR,
            1000,
            &[(8001, MIB)],
        )?;
        ghost(&mut rw, &tables, &stateful, 5 * HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(&mut rw, &tables, &stateful, |_, _| Ok(
            ()
        ))?);
        store(
            &mut rw,
            &tables,
            dir,
            read | 2,
            207,
            kind,
            5 * HOUR + 5,
            1000,
            &[(8002, MIB)],
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 4);
        assert_eq!(counter(&rw, &tables, REGRET_EXACT), 2);
        assert_eq!(counter(&rw, &tables, GHOSTS), 1);
        // Other files read are another compilation.
        let other = store(
            &mut rw,
            &tables,
            dir,
            read | 3,
            208,
            kind,
            5 * HOUR,
            1000,
            &[(8003, MIB)],
        )?;
        ghost(&mut rw, &tables, &other, 6 * HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(&mut rw, &tables, &other, |_, _| Ok(()))?);
        store(
            &mut rw,
            &tables,
            dir,
            (8 << 32) | 4,
            208,
            kind,
            6 * HOUR + 5,
            1000,
            &[(8004, MIB)],
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 4);
        assert_eq!(counter(&rw, &tables, GHOSTS), 2);
        Ok(())
    }

    #[test]
    fn a_large_cache_is_sampled_and_gives_up_only_what_is_worth_least() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let now = 10 * HOUR;
        let mut poor = HashSet::new();
        for n in 0..1500u64 {
            // A third are large, cheap and idle. A tenth are as poor but
            // were used within the last minute.
            let fresh = n % 10 == 9;
            let (bytes, cost) = if n % 3 == 0 || fresh {
                (MIB, 10)
            } else {
                (4096, 5000)
            };
            let used = if fresh { now - 1_000_000 } else { 1 + n as i64 };
            let key = store(
                &mut rw,
                &tables,
                dir,
                n,
                5000 + n,
                "Rust compiler",
                used,
                cost,
                &[(10_000 + n, bytes)],
            )?;
            if n % 3 == 0 && !fresh {
                poor.insert(key);
            }
        }
        // A first sample gives up only its very worst.
        for _ in 0..4 {
            let victims = order(&rw, &tables, now, 64)?;
            assert_eq!(victims.len(), SAMPLE / 128);
            assert!(victims.iter().all(|key| poor.contains(key)));
            assert_eq!(victims.iter().collect::<HashSet<_>>().len(), SAMPLE / 128);
        }
        Ok(())
    }

    #[test]
    fn what_a_sample_passed_over_is_ranked_with_the_next() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let now = 10 * HOUR;
        // Every record is worth another amount for its room: the larger
        // its number, the worse. One in fifty holds a hundred times more.
        let mut rank = HashMap::new();
        for n in 0..3000u64 {
            let bytes = if n % 50 == 0 { 100 * MIB } else { MIB };
            let used = now - HOUR - (n as i64) * 1_000_000;
            let key = store(
                &mut rw,
                &tables,
                dir,
                n,
                5000 + n,
                "Rust compiler",
                used,
                1000,
                &[(10_000 + n, bytes)],
            )?;
            let idle = (now - used) as f64;
            rank.insert(key, idle * bytes as f64);
        }
        // Nothing has to go yet. Each sample is settled as a publication
        // would, and what it found worst is not forgotten: the worst of
        // the next is never better than the worst of the one before.
        let mut worst = 0.0;
        let mut last = Vec::new();
        for round in 0..40 {
            let batch = candidates(&mut rw, &tables, now, 64)?;
            let found: Vec<f64> = batch.victims.iter().map(|(key, _)| rank[key]).collect();
            assert!(found.windows(2).all(|pair| pair[0] >= pair[1]), "{found:?}");
            assert!(
                found[0] >= worst,
                "round {round}: {} after {worst}",
                found[0]
            );
            // A cold sample gives up four, one that has the pool sixteen.
            assert_eq!(found.len(), if round == 0 { 4 } else { 16 });
            worst = found[0];
            last = batch.victims.iter().map(|(key, _)| *key).collect();
            settle(&mut rw, &tables, &batch, now)?;
        }
        // What a batch weighed goes into the ghost of what it gave up.
        let batch = candidates(&mut rw, &tables, now, 64)?;
        let (weights, taken) = (batch.weights(), batch.victims[0].0);
        assert_eq!(weights.len(), batch.victims.len());
        ghost(
            &mut rw,
            &tables,
            &taken,
            now,
            weights.get(&taken).copied(),
            Gone::Room,
        )?;
        let kept = rw.get(tables.ghosts, &taken)?.unwrap();
        let bytes = u64::from_le_bytes(kept[64..72].try_into().unwrap());
        assert!(bytes > 0 && bytes == weights[&taken]);
        // Give one up. It leaves the pool, and the rest stay in order.
        let gone = last[0];
        assert!(remove_entry_with(&mut rw, &tables, &gone, |_, _| Ok(()))?);
        let batch = candidates(&mut rw, &tables, now, 64)?;
        assert!(batch.victims.iter().all(|(key, _)| *key != gone));
        // The next worst is still known, whatever this sample found.
        assert!(rank[&batch.victims[0].0] >= rank[&last[1]]);
        settle(&mut rw, &tables, &batch, now)?;
        let kept = rw.get(tables.settings, POOL_KEYS)?.unwrap();
        assert_eq!(kept.len(), POOL * 32);
        assert!(kept.as_chunks::<32>().0.iter().all(|key| *key != gone));
        // A cache small enough to be scored whole keeps no pool.
        let small = tempfile::tempdir()?;
        let (env, tables) = open_index(small.path())?;
        let mut rw = env.begin_rw()?;
        for n in 0..20u64 {
            let kind = "Rust compiler";
            store(
                &mut rw,
                &tables,
                small.path(),
                n,
                n,
                kind,
                HOUR,
                1000,
                &[(n, MIB)],
            )?;
        }
        let batch = candidates(&mut rw, &tables, now, 64)?;
        assert_eq!(batch.victims.len(), 20);
        settle(&mut rw, &tables, &batch, now)?;
        assert!(rw.get(tables.settings, POOL_KEYS)?.is_none());
        Ok(())
    }

    #[test]
    fn a_first_use_is_counted_and_keeps_a_record_behind_the_one_made_from_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (env, tables) = open_index(temp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = temp.path();
        let kind = "whole build";
        let first = |rw: &RwTxn<'_>| -> Result<Digest> {
            let mut cursor = rw.scan(tables.entries_by_recipe)?;
            let (_, value) = cursor.set_range(&digest(900))?.unwrap();
            Ok(value[..32].try_into().unwrap())
        };
        let hits = |rw: &RwTxn<'_>, key: &Digest| -> Result<u32> {
            let row = EntryRow::decode(rw.get(tables.entries, key)?.unwrap()).unwrap();
            Ok(Note::get(rw, &tables, row.id)?.hits)
        };
        let used = |rw: &RwTxn<'_>, key: &Digest| {
            EntryRow::decode(rw.get(tables.entries, key).unwrap().unwrap())
                .unwrap()
                .used
        };
        // A build starts from an earlier one a second after that was
        // stored, and is recorded in the write that counts the use.
        let old = store(&mut rw, &tables, dir, 1, 900, kind, HOUR, 1000, &[(1, MIB)])?;
        let at = HOUR + 1_000_000;
        let new = store(&mut rw, &tables, dir, 2, 900, kind, at, 1000, &[(2, MIB)])?;
        let none = std::collections::BTreeMap::new();
        index::write_bookkeeping(&mut rw, &tables, &none, &[old, old], &[], at)?;
        assert_eq!(hits(&rw, &old)?, 1);
        assert_eq!(used(&rw, &old), HOUR);
        assert_eq!(first(&rw)?, new);
        // A use that a store writes after that moves the record as before.
        index::write_bookkeeping(&mut rw, &tables, &none, &[old], &[], at + 1)?;
        assert_eq!(hits(&rw, &old)?, 2);
        assert_eq!(used(&rw, &old), at + 1);
        assert_eq!(first(&rw)?, old);
        // So does a first use after the interval.
        let late = at + index::TOUCH_INTERVAL_US + 2;
        index::write_bookkeeping(&mut rw, &tables, &none, &[new], &[], late)?;
        assert_eq!(hits(&rw, &new)?, 1);
        assert_eq!(used(&rw, &new), late);
        assert_eq!(first(&rw)?, new);
        Ok(())
    }

    #[test]
    fn ghosts_and_notes_stay_within_their_bounds() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let mut keys = Vec::new();
        for n in 0..8 {
            keys.push(store(
                &mut rw,
                &tables,
                dir,
                n,
                100 + n,
                "native tool",
                1,
                10,
                &[(1000 + n, 4096)],
            )?);
        }
        for key in &keys[..6] {
            ghost(&mut rw, &tables, key, HOUR, None, Gone::Room)?;
            assert!(remove_entry_with(&mut rw, &tables, key, |_, _| Ok(()))?);
        }
        assert_eq!(counter(&rw, &tables, GHOSTS), 6);
        // Each later ghost takes two that have outlived their time.
        ghost(
            &mut rw,
            &tables,
            &keys[6],
            HOUR + GHOST_TTL_US,
            None,
            Gone::Room,
        )?;
        assert_eq!(counter(&rw, &tables, GHOSTS), 5);
        ghost(
            &mut rw,
            &tables,
            &keys[7],
            HOUR + GHOST_TTL_US + 1,
            None,
            Gone::Room,
        )?;
        assert_eq!(counter(&rw, &tables, GHOSTS), 4);
        assert!(!rw.exists(tables.ghosts, &keys[0])?);
        assert!(rw.exists(tables.ghosts, &keys[5])? && rw.exists(tables.ghosts, &keys[7])?);
        // A ghost past its time is no mistake any more once it is gone.
        assert_eq!(counter(&rw, &tables, REGRETS), 0);

        // A Jato from before these tables removes a record and leaves
        // its note, and a class nobody stored for three weeks is dropped.
        rw.put(
            tables.entry_notes,
            &999u64.to_be_bytes(),
            &Note {
                hits: 3,
                ..Note::default()
            }
            .encode(),
        )?;
        used(&mut rw, &tables, &keys[7], HOUR)?;
        let kept = EntryRow::decode(rw.get(tables.entries, &keys[7])?.unwrap())
            .unwrap()
            .id;
        let later = HOUR + LEARNED_TTL_US + 1;
        store(
            &mut rw,
            &tables,
            dir,
            50,
            150,
            "native tool",
            later,
            10,
            &[(1050, 4096)],
        )?;
        settle(&mut rw, &tables, &Batch::default(), later)?;
        assert!(!rw.exists(tables.entry_notes, &999u64.to_be_bytes())?);
        assert_eq!(Note::get(&rw, &tables, kept)?.hits, 1);
        assert!(!rw.exists(tables.learned, &digest(100))?);
        assert!(rw.exists(tables.learned, &digest(150))?);
        Ok(())
    }

    /// A command line under edit stores many records and uses few of
    /// them again. Where most of those it gave up were made again, it is
    /// kept longer than a command line that gave up as many and missed
    /// none, whatever the share of its records that were used.
    #[test]
    fn a_command_line_is_kept_for_what_giving_its_records_up_has_cost() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let kind = "Rust compiler";
        let code = crate::stamps::producer_code(kind);
        let (edited, quiet, steady) = (700, 701, 702);
        // Sixty records of a crate under edit and sixty of one whose
        // records nobody asks for twice, beside a crate that is used.
        let make = |rw: &mut RwTxn<'_>, n: u64, recipe: u64, at: i64| -> Result<Digest> {
            store(
                rw,
                &tables,
                dir,
                n,
                recipe,
                kind,
                at,
                1000,
                &[(5000 + n, MIB)],
            )
        };
        let mut of_edited = Vec::new();
        let mut of_quiet = Vec::new();
        for n in 0..60u64 {
            of_edited.push((n, make(&mut rw, n, edited, 1)?));
            of_quiet.push(make(&mut rw, 100 + n, quiet, 1)?);
        }
        for n in 200..208u64 {
            let key = make(&mut rw, n, steady, 1)?;
            used(&mut rw, &tables, &key, 2)?;
        }
        // By its uses alone each of the two is worth the least there is.
        let keep = |rw: &RwTxn<'_>, recipe: u64, now: i64| -> Result<f64> {
            Outlook::new(rw, &tables, now)?.factor(&digest(recipe), code, 0)
        };
        assert_eq!(keep(&rw, edited, 2)?, keep(&rw, quiet, 2)?);
        assert!(keep(&rw, edited, 2)? < 0.5 && keep(&rw, steady, 2)? > 3.0);

        // Twenty of each are given up. Fourteen of the first are made
        // again from the same inputs, none of the second.
        let mut again = Vec::new();
        for (at, (lost, spare)) in of_edited.drain(..20).zip(of_quiet.drain(..20)).enumerate() {
            for key in [&lost.1, &spare] {
                ghost(&mut rw, &tables, key, HOUR, None, Gone::Room)?;
                assert!(remove_entry_with(&mut rw, &tables, key, |_, _| Ok(()))?);
            }
            if at < 14 {
                again.push(lost);
            }
        }
        for (at, (n, lost)) in again.iter().enumerate() {
            let key = make(&mut rw, *n, edited, HOUR + 10 + at as i64)?;
            assert_eq!(key, *lost);
        }
        assert_eq!(counter(&rw, &tables, REGRETS), 14);
        assert_eq!(counter(&rw, &tables, REGRETS_NEWER), 0);
        let now = 2 * HOUR;
        let learned = Learned::read(&rw, &tables, &digest(edited), now)?.unwrap();
        assert!(
            learned.evicted > 19.0 && learned.regrets > 13.0,
            "{learned:?}"
        );
        let (keep_edited, keep_quiet) = (keep(&rw, edited, now)?, keep(&rw, quiet, now)?);
        assert!(
            keep_edited > 1.5 && keep_quiet < 0.5 && keep_edited > 4.0 * keep_quiet,
            "{keep_edited} {keep_quiet}"
        );
        // Of two records alike in everything else, the one of the crate
        // nobody asked for twice goes first.
        let last_edited = make(&mut rw, 300, edited, now)?;
        let last_quiet = make(&mut rw, 301, quiet, now)?;
        let victims = order(&rw, &tables, now + HOUR, 256)?;
        let place = |key: &Digest| victims.iter().position(|v| v == key).unwrap();
        assert!(
            place(&last_quiet) < place(&last_edited),
            "{} {}",
            place(&last_quiet),
            place(&last_edited)
        );
        Ok(())
    }

    /// A record that goes for a newer one of its command line is given
    /// up as much as one that goes for room: made again, it is a mistake
    /// of its own count, and its command line learns from it. Saved
    /// state leaves no such trace.
    #[test]
    fn a_record_that_goes_for_a_newer_one_is_remembered() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let kind = "Rust compiler";
        let recipe = 800;
        // A command line that keeps three records is given five.
        let mut keys = Vec::new();
        let mut gone = 0;
        for n in 1..=5u64 {
            let (key, trimmed) = store_keeping(
                &mut rw,
                &tables,
                dir,
                n,
                recipe,
                kind,
                HOUR + n as i64,
                4000,
                &[(6000 + n, MIB)],
                3,
                Some(HOUR + n as i64),
            )?;
            keys.push(key);
            gone += trimmed;
        }
        assert_eq!(gone, 2);
        // The two used longest ago went, and each is remembered.
        for (at, key) in keys.iter().enumerate() {
            assert_eq!(rw.exists(tables.entries, key)?, at >= 2, "{at}");
            assert_eq!(rw.exists(tables.ghosts, key)?, at < 2, "{at}");
        }
        assert_eq!(counter(&rw, &tables, GHOSTS), 2);
        let learned = Learned::read(&rw, &tables, &digest(recipe), HOUR + 5)?.unwrap();
        assert!(
            learned.stored > 4.99 && learned.evicted > 1.99 && learned.regrets == 0.0,
            "{learned:?}"
        );

        // The first is made again from the same inputs.
        let (again, trimmed) = store_keeping(
            &mut rw,
            &tables,
            dir,
            1,
            recipe,
            kind,
            2 * HOUR,
            4000,
            &[(6001, MIB)],
            3,
            Some(2 * HOUR),
        )?;
        assert_eq!((again, trimmed), (keys[0], 1));
        assert_eq!(counter(&rw, &tables, REGRETS), 1);
        assert_eq!(counter(&rw, &tables, REGRETS_NEWER), 1);
        assert_eq!(counter(&rw, &tables, REGRET_NEWER_MS), 4000);
        assert_eq!(counter(&rw, &tables, REGRET_MS), 4000);
        let learned = Learned::read(&rw, &tables, &digest(recipe), 2 * HOUR)?.unwrap();
        assert!(
            learned.regrets > 0.99 && learned.evicted > 2.9,
            "{learned:?}"
        );
        rw.commit()?;
        let summary = summary(&env.begin_ro()?, &tables, 2 * HOUR)?;
        assert_eq!((summary.regrets, summary.regrets_newer), (1, 1));
        assert_eq!(summary.regret_newer_ms, 4000);

        // One given up for room and made again counts as that alone.
        let mut rw = env.begin_rw()?;
        ghost(&mut rw, &tables, &keys[4], 3 * HOUR, None, Gone::Room)?;
        assert!(remove_entry_with(
            &mut rw,
            &tables,
            &keys[4],
            |_, _| Ok(())
        )?);
        store_keeping(
            &mut rw,
            &tables,
            dir,
            5,
            recipe,
            kind,
            3 * HOUR + 1,
            4000,
            &[(6005, MIB)],
            64,
            Some(3 * HOUR + 1),
        )?;
        assert_eq!(counter(&rw, &tables, REGRETS), 2);
        assert_eq!(counter(&rw, &tables, REGRETS_NEWER), 1);

        // Saved state is replaced, never made again.
        let state = "saved state";
        let mut states = Vec::new();
        for n in 20..23u64 {
            let (key, _) = store_keeping(
                &mut rw,
                &tables,
                dir,
                n,
                801,
                state,
                4 * HOUR + n as i64,
                10,
                &[(6000 + n, MIB)],
                1,
                Some(4 * HOUR + n as i64),
            )?;
            states.push(key);
        }
        for key in &states[..2] {
            assert!(!rw.exists(tables.entries, key)? && !rw.exists(tables.ghosts, key)?);
        }
        assert_eq!(
            Learned::read(&rw, &tables, &digest(801), 5 * HOUR)?
                .unwrap()
                .evicted,
            0.0
        );
        Ok(())
    }

    #[test]
    fn variant_scale_expands_on_newer_regrets_and_shrinks_unregretted_churn() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let kind = "Rust compiler";
        let code = crate::stamps::producer_code(kind);
        let thrashing = 900u64;
        let churn = 901u64;
        let steady = 902u64;

        // Fresh recipes start at baseline scale (1.0) and baseline lookup cap (24).
        assert_eq!(
            variant_scale(&rw, &tables, &digest(thrashing), code, HOUR)?,
            1.0
        );
        assert_eq!(
            candidate_cap(&rw, &tables, &digest(thrashing), 24, 2, 96, HOUR)?,
            24
        );

        // Store 5 variants keeping 3 -> 2 evicted for newer.
        for n in 1..=5u64 {
            store_keeping(
                &mut rw,
                &tables,
                dir,
                n,
                thrashing,
                kind,
                HOUR + n as i64,
                4000,
                &[(9000 + n, MIB)],
                3,
                Some(HOUR + n as i64),
            )?;
        }
        // Single newer regret does not immediately jump past baseline.
        store_keeping(
            &mut rw,
            &tables,
            dir,
            1,
            thrashing,
            kind,
            HOUR + 10,
            4000,
            &[(9001, MIB)],
            3,
            Some(HOUR + 10),
        )?;
        assert_eq!(
            variant_scale(&rw, &tables, &digest(thrashing), code, HOUR + 10)?,
            1.0
        );

        // Second newer regret expands scale and lookup candidate cap even on a
        // fresh cache before global baseline evictions reach 16.
        store_keeping(
            &mut rw,
            &tables,
            dir,
            2,
            thrashing,
            kind,
            HOUR + 20,
            4000,
            &[(9002, MIB)],
            3,
            Some(HOUR + 20),
        )?;
        let scale = variant_scale(&rw, &tables, &digest(thrashing), code, HOUR + 20)?;
        let cap = candidate_cap(&rw, &tables, &digest(thrashing), 24, 2, 96, HOUR + 20)?;
        assert!(scale > 2.0 && scale <= 4.0, "scale={scale}");
        assert!(cap > 48 && cap <= 96, "cap={cap}");

        // Saved state always keeps its fixed small cap.
        let state_code = crate::stamps::producer_code("saved state");
        store_keeping(
            &mut rw,
            &tables,
            dir,
            50,
            903,
            "saved state",
            HOUR + 25,
            100,
            &[(9050, MIB)],
            1,
            Some(HOUR + 25),
        )?;
        assert_eq!(
            variant_scale(&rw, &tables, &digest(903), state_code, HOUR + 25)?,
            1.0
        );
        assert_eq!(
            candidate_cap(&rw, &tables, &digest(903), 24, 2, 96, HOUR + 25)?,
            crate::incremental::VARIANTS
        );

        // Establish a reused steady recipe so Baseline::of(ALL) is warm.
        for n in 100..120u64 {
            let key = store(
                &mut rw,
                &tables,
                dir,
                n,
                steady,
                kind,
                2 * HOUR + n as i64,
                1000,
                &[(9100 + n, MIB)],
            )?;
            used(&mut rw, &tables, &key, 2 * HOUR + 500 + n as i64)?;
        }
        // Unregretted sustained churn (>= 48 stored, >= 24 dropped for newer)
        // with zero reuse shrinks cleanly toward 0.5x (12 variants).
        for n in 200..252u64 {
            store_keeping(
                &mut rw,
                &tables,
                dir,
                n,
                churn,
                kind,
                2 * HOUR + 1000 + n as i64,
                1000,
                &[(9200 + n, MIB)],
                3,
                Some(2 * HOUR + 1000 + n as i64),
            )?;
        }
        let churn_scale = variant_scale(&rw, &tables, &digest(churn), code, 3 * HOUR)?;
        let churn_cap = candidate_cap(&rw, &tables, &digest(churn), 24, 2, 96, 3 * HOUR)?;
        assert!(
            (0.5..0.75).contains(&churn_scale),
            "churn_scale={churn_scale}"
        );
        assert!((12..18).contains(&churn_cap), "churn_cap={churn_cap}");

        // Self-healing: if two evicted churn variants are made again, scale rebounds.
        for (i, n) in [200u64, 201].into_iter().enumerate() {
            store_keeping(
                &mut rw,
                &tables,
                dir,
                n,
                churn,
                kind,
                3 * HOUR + 10 + i as i64,
                1000,
                &[(9200 + n, MIB)],
                3,
                Some(3 * HOUR + 10 + i as i64),
            )?;
        }
        let healed = variant_scale(&rw, &tables, &digest(churn), code, 3 * HOUR + 20)?;
        assert!(
            healed > 1.0,
            "expected self-healing scale > 1.0, got {healed}"
        );

        // Turning retention off restores baseline scale and lookup cap.
        OFF.with(|flag| flag.set(true));
        let off_scale = variant_scale(&rw, &tables, &digest(thrashing), code, 3 * HOUR + 20)?;
        let off_cap = candidate_cap(&rw, &tables, &digest(thrashing), 24, 2, 96, 3 * HOUR + 20)?;
        OFF.with(|flag| flag.set(false));
        assert_eq!((off_scale, off_cap), (1.0, 24));

        // 33-byte newer rows are invisible to summary() and retired by sweep() after TTL.
        rw.commit()?;
        let ro = env.begin_ro()?;
        let sum = summary(&ro, &tables, 3 * HOUR + 20)?;
        assert!(sum.regretted.iter().all(|c| !c.name.is_empty()));
        drop(ro);
        let mut rw = env.begin_rw()?;
        assert!(rw.exists(tables.learned, &newer_class(&digest(thrashing)))?);
        sweep(&mut rw, &tables, 3 * HOUR + LEARNED_TTL_US + HOUR)?;
        assert!(!rw.exists(tables.learned, &newer_class(&digest(thrashing)))?);
        Ok(())
    }

    #[test]
    fn recipe_ghost_reports_evicted_and_superseded_and_clears_on_republish() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let kind = "Rust compiler";
        let recipe = 950u64;
        let recipe_digest = digest(recipe);

        assert_eq!(recipe_ghost(&rw, &tables, &recipe_digest, HOUR)?, None);

        // Eviction for room records a lookup ghost.
        let k1 = store(
            &mut rw,
            &tables,
            dir,
            1,
            recipe,
            kind,
            HOUR,
            2000,
            &[(9501, MIB)],
        )?;
        ghost(&mut rw, &tables, &k1, HOUR + 60_000_000, None, Gone::Room)?;
        assert!(remove_entry_with(&mut rw, &tables, &k1, |_, _| Ok(()))?);
        let g1 = recipe_ghost(&rw, &tables, &recipe_digest, HOUR + 11 * 60_000_000)?
            .expect("room ghost should be visible");
        assert!(!g1.newer && g1.after_us == 10 * 60_000_000, "{g1:?}");
        assert!(
            g1.says().contains("10 min ago") && g1.says().contains("given up for room"),
            "{}",
            g1.says()
        );

        // A second, newer eviction for a newer result updates the recipe pointer,
        // and removing the older ghost does not clobber the newer pointer.
        let k2 = store(
            &mut rw,
            &tables,
            dir,
            2,
            recipe,
            kind,
            2 * HOUR,
            2000,
            &[(9502, MIB)],
        )?;
        ghost(
            &mut rw,
            &tables,
            &k2,
            2 * HOUR + 5 * 60_000_000,
            None,
            Gone::Newer,
        )?;
        assert!(remove_entry_with(&mut rw, &tables, &k2, |_, _| Ok(()))?);
        let older = Ghost::read(&rw, &tables, &k1)?.unwrap();
        older.remove(&mut rw, &tables, &k1)?;
        let g2 = recipe_ghost(&rw, &tables, &recipe_digest, 2 * HOUR + 8 * 60_000_000)?
            .expect("newer ghost should survive older ghost removal");
        assert!(g2.newer && g2.after_us == 3 * 60_000_000, "{g2:?}");
        assert!(
            g2.says()
                .contains("given up for a newer result of the same command line"),
            "{}",
            g2.says()
        );

        // Expired ghosts are ignored on read even before sweep runs.
        assert_eq!(
            recipe_ghost(
                &rw,
                &tables,
                &recipe_digest,
                2 * HOUR + 5 * 60_000_000 + GHOST_TTL_US
            )?,
            None
        );

        // Reading via RoTxn works lock-free; republishing clears the recipe ghost.
        rw.commit()?;
        {
            let ro = env.begin_ro()?;
            assert!(
                recipe_ghost(&ro, &tables, &recipe_digest, 2 * HOUR + 9 * 60_000_000)?.is_some()
            );
            OFF.with(|flag| flag.set(true));
            let disabled = recipe_ghost(&ro, &tables, &recipe_digest, 2 * HOUR + 9 * 60_000_000)?;
            OFF.with(|flag| flag.set(false));
            assert_eq!(disabled, None);
        }
        let mut rw = env.begin_rw()?;
        store(
            &mut rw,
            &tables,
            dir,
            2,
            recipe,
            kind,
            3 * HOUR,
            2000,
            &[(9502, MIB)],
        )?;
        assert_eq!(
            recipe_ghost(&rw, &tables, &recipe_digest, 3 * HOUR + 10)?,
            None
        );
        Ok(())
    }

    #[test]
    fn state_never_given_declines_after_threshold_and_resumes_on_use() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let (env, tables) = open_index(dir)?;
        let mut rw = env.begin_rw()?;
        let plain = 801;
        let ranked = 802;
        let unit = 803;
        let plain_recipe = digest(plain);
        let ranked_recipe = digest(ranked);
        let unit_recipe = digest(unit);
        let mut t = HOUR;

        // 7 unused saves stay below STATE_DECLINE_STORED (8.0).
        for i in 1..=7 {
            let k = store(
                &mut rw,
                &tables,
                dir,
                1000 + i,
                plain,
                "saved state",
                t,
                1000,
                &[(2000 + i, MIB)],
            )?;
            let rk = store(
                &mut rw,
                &tables,
                dir,
                3000 + i,
                ranked,
                crate::incremental::PRODUCER,
                t,
                1000,
                &[(4000 + i, MIB)],
            )?;
            // Superseding ranked saved state leaves no Gone::Newer ghost.
            superseded(&mut rw, &tables, &rk, t + 1)?;
            assert_eq!(recipe_ghost(&rw, &tables, &ranked_recipe, t + 2)?, None);
            let _ = k;
            t += 10_000_000;
        }
        assert_eq!(state_never_given(&rw, &tables, &plain_recipe, t)?, None);
        assert_eq!(state_never_given(&rw, &tables, &ranked_recipe, t)?, None);

        // Regular compiler recipes are never treated as saved state.
        for i in 1..=9 {
            store(
                &mut rw,
                &tables,
                dir,
                5000 + i,
                unit,
                "Rust compiler",
                t,
                1000,
                &[(6000 + i, MIB)],
            )?;
        }
        assert_eq!(state_never_given(&rw, &tables, &unit_recipe, t)?, None);

        // The 8th unused save crosses the threshold for both plain and ranked saved state.
        let eighth_plain = store(
            &mut rw,
            &tables,
            dir,
            1008,
            plain,
            "saved state",
            t,
            1000,
            &[(2008, MIB)],
        )?;
        let eighth_ranked = store(
            &mut rw,
            &tables,
            dir,
            3008,
            ranked,
            crate::incremental::PRODUCER,
            t,
            1000,
            &[(4008, MIB)],
        )?;
        assert!(
            state_never_given(&rw, &tables, &plain_recipe, t)?.is_some_and(|s| s >= 7.5),
            "plain state should decline after 8 unused saves"
        );
        assert!(
            state_never_given(&rw, &tables, &ranked_recipe, t)?.is_some_and(|s| s >= 7.5),
            "ranked state should decline after 8 unused saves"
        );

        // Retention disabled (`JATO_RETAIN=0`) never declines saved state.
        OFF.with(|flag| flag.set(true));
        let off = state_never_given(&rw, &tables, &plain_recipe, t)?;
        OFF.with(|flag| flag.set(false));
        assert_eq!(off, None);

        // Summary counts both declining saved-state recipes.
        rw.commit()?;
        {
            let ro = env.begin_ro()?;
            let s = summary(&ro, &tables, t)?;
            assert_eq!(s.state_declined_recipes, 2, "{s:?}");
        }

        // Giving the state once immediately stops declining for that recipe.
        let mut rw = env.begin_rw()?;
        used(&mut rw, &tables, &eighth_plain, t + 1_000_000)?;
        assert_eq!(
            state_never_given(&rw, &tables, &plain_recipe, t + 2_000_000)?,
            None
        );
        assert!(
            state_never_given(&rw, &tables, &ranked_recipe, t + 2_000_000)?.is_some(),
            "unrelated ranked recipe must stay declined"
        );
        let _ = eighth_ranked;

        // After reuse decays below 0.5 (> 1 half-life) while saves continue,
        // declining smoothly resumes.
        let later = t + (HALF_LIFE_US as i64) + HOUR;
        for i in 1..=9 {
            store(
                &mut rw,
                &tables,
                dir,
                7000 + i,
                plain,
                "saved state",
                later + (i as i64) * 1_000_000,
                1000,
                &[(8000 + i, MIB)],
            )?;
        }
        assert!(
            state_never_given(&rw, &tables, &plain_recipe, later + 10_000_000)?.is_some(),
            "plain recipe should decline again once old reuse decays"
        );
        Ok(())
    }

    #[test]
    fn large_entries_are_evicted_ahead_of_tiny_entries_and_removed_from_size_index() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let now = 20 * HOUR;
        let mut tiny = HashSet::new();
        for n in 0..700u64 {
            let key = store(
                &mut rw,
                &tables,
                dir,
                n,
                1000 + n,
                "Rust compiler",
                now - 2 * HOUR - (n as i64) * 1_000_000,
                1000,
                &[(10_000 + n, 4096)],
            )?;
            tiny.insert(key);
        }
        let mut large = HashSet::new();
        for n in 0..12u64 {
            let key = store(
                &mut rw,
                &tables,
                dir,
                2000 + n,
                5000 + n,
                "Rust compiler",
                now - 2 * HOUR - (n as i64) * 1_000_000,
                1000,
                &[(20_000 + n, 4 * MIB)],
            )?;
            large.insert(key);
        }
        let before = index::usage_rw(&rw, &tables)?;
        let limit = before - 12 * MIB;
        let trim = index::evict_entries(&mut rw, &tables, dir, limit, limit, now, false)?;
        assert!(
            trim.entries <= 4,
            "should free 12 MiB by evicting only 3-4 large entries, evicted {}",
            trim.entries
        );
        for key in &tiny {
            assert!(
                rw.exists(tables.entries, key)?,
                "tiny entry must not be evicted while large idle entries exist"
            );
        }
        let remaining_large: usize = large
            .iter()
            .filter(|key| rw.exists(tables.entries, *key).unwrap())
            .count();
        assert_eq!(remaining_large, 12 - trim.entries as usize);
        // `entries_by_bytes` must stay in exact sync with surviving large entries.
        let mut indexed = 0usize;
        {
            let mut cur = rw.scan(tables.entries_by_bytes)?;
            let mut item = cur.first()?;
            while item.is_some() {
                indexed += 1;
                item = cur.next()?;
            }
        }
        assert_eq!(indexed, remaining_large);
        Ok(())
    }

    #[test]
    fn tiny_entries_are_not_drained_behind_large_victims_but_tiny_caches_still_evict() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let now = 20 * HOUR;
        let mut tiny = HashSet::new();
        for n in 0..600u64 {
            let key = store(
                &mut rw,
                &tables,
                dir,
                n,
                1000 + n,
                "Rust compiler",
                now - HOUR - (n as i64) * 1_000_000,
                1000,
                &[(10_000 + n, 4096)],
            )?;
            tiny.insert(key);
        }
        let mut large = HashSet::new();
        for n in 0..3u64 {
            let key = store(
                &mut rw,
                &tables,
                dir,
                2000 + n,
                5000 + n,
                "Rust compiler",
                now - HOUR - (n as i64) * 1_000_000,
                1000,
                &[(20_000 + n, 8 * MIB)],
            )?;
            large.insert(key);
        }
        // Warm the pool first without deleting large entries, then inspect:
        // with only 3 large victims and 600 tiny entries, candidates must stop
        // after the 3 large victims rather than filling the rest of the 16-slot
        // batch with tiny entries.
        let cold = candidates(&mut rw, &tables, now, 64)?;
        assert_eq!(cold.victims.len(), 3);
        assert!(cold.victims.iter().all(|(k, _)| large.contains(k)));
        settle(&mut rw, &tables, &cold, now)?;
        let warm = candidates(&mut rw, &tables, now, 64)?;
        assert_eq!(warm.victims.len(), 3);
        assert!(warm.victims.iter().all(|(k, _)| large.contains(k)));
        // Once all large entries are gone, tiny entries evict normally without starving.
        for key in &large {
            assert!(remove_entry_with(&mut rw, &tables, key, |_, _| Ok(()))?);
        }
        let after = candidates(&mut rw, &tables, now, 64)?;
        assert!(!after.victims.is_empty());
        assert!(after.victims.iter().all(|(k, _)| tiny.contains(k)));
        Ok(())
    }

    #[test]
    fn large_entries_from_earlier_jato_are_backfilled_and_stale_rows_cleaned() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (env, tables) = open_index(tmp.path())?;
        let mut rw = env.begin_rw()?;
        let dir = tmp.path();
        let now = 20 * HOUR;
        for n in 0..600u64 {
            store(
                &mut rw,
                &tables,
                dir,
                n,
                1000 + n,
                "Rust compiler",
                now - 2 * HOUR - (n as i64) * 1_000_000,
                1000,
                &[(10_000 + n, 4096)],
            )?;
        }
        let mut large = HashSet::new();
        for n in 0..6u64 {
            let key = store(
                &mut rw,
                &tables,
                dir,
                2000 + n,
                5000 + n,
                "Rust compiler",
                now - 2 * HOUR - (n as i64) * 1_000_000,
                1000,
                &[(20_000 + n, 4 * MIB)],
            )?;
            large.insert(key);
        }
        // Simulate an index upgraded from `<= 0.22.314`: clear `entries_by_bytes`,
        // delete `LARGE_BACKFILL`, and add a stale row pointing to a removed key.
        let mut to_clear = Vec::new();
        {
            let mut cur = rw.scan(tables.entries_by_bytes)?;
            let mut item = cur.first()?;
            while let Some((k, _)) = item {
                to_clear.push(k.to_vec());
                item = cur.next()?;
            }
        }
        for k in to_clear {
            rw.del(tables.entries_by_bytes, &k)?;
        }
        rw.del(tables.settings, LARGE_BACKFILL)?;
        let stale_key = index::bytes_idx_key(100 * MIB, 999_999);
        rw.put(tables.entries_by_bytes, &stale_key, &digest(999_999))?;

        let batch = candidates(&mut rw, &tables, now, 64)?;
        assert_eq!(batch.victims.len(), 4);
        assert!(batch.victims.iter().all(|(k, _)| large.contains(k)));
        assert!(batch.stale_large.contains(&stale_key));
        settle(&mut rw, &tables, &batch, now)?;
        assert!(!rw.exists(tables.entries_by_bytes, &stale_key)?);
        assert_eq!(
            rw.get(tables.settings, LARGE_BACKFILL)?,
            Some(LARGE_BACKFILL_DONE)
        );
        Ok(())
    }
}
