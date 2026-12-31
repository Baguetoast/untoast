//! Finds what is wrong in a region file, and the best way to put it right.
//!
//! For each damaged chunk, in this order:
//!
//! 1. the chunk itself, when only its address or its label was wrong, or when no
//!    block and no chest is missing;
//! 2. the most recent complete copy, from the same file or from the backups;
//! 3. what can still be read of the damaged one;
//! 4. nothing: the chunk is taken out and Minecraft generates it again.
//!
//! Healthy chunks are copied byte for byte, never re-encoded. What can be read but
//! not understood is left where it is. Whatever changes or goes is in the report.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::chunk::{Facts, Kind};
use crate::codec::{self, Decoded};
use crate::nbt;
use crate::pos::{CHUNKS, ChunkPos, ChunkSet, RegionPos};
use crate::region::{Builder, Built, EXTERNAL, External, Fault, HEADER, Look, Region, SECTOR, Stored, Stray};
use crate::salvage::salvage;

/// The same region file in a backup of the world.
pub struct Backup<'a> {
    pub region: Region<'a>,
    pub external: &'a External<'a>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Keep the readable part of a chunk that has no complete copy.
    pub salvage: bool,
    /// Also bring back complete chunks that an otherwise healthy header does not
    /// mention. They may have been deleted on purpose.
    pub resurrect: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { salvage: true, resurrect: false }
    }
}

/// What will become of a damaged chunk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "remedy")]
pub enum Remedy {
    /// The chunk is complete: only its address or its label was wrong.
    Found,
    /// A complete copy of it was still in the same file, but not the last save, or
    /// nothing proves that it is.
    Earlier,
    /// Taken from a backup, by its number in the list.
    Backup { number: usize },
    /// Read what could be read. `whole` when everything could: only a checksum was
    /// wrong, and at worst a few blocks have changed. Otherwise what came after the
    /// damage is gone, even when every section was before it. `chests` when these
    /// sections and all the block entities were.
    Partial { kept: usize, out_of: usize, chests: bool, whole: bool },
    /// Damaged for good, but the game rebuilds this kind of data by itself.
    Rebuilt,
    /// There never was such a chunk: the header had one address too many, that of
    /// another chunk, which is in its own place.
    Moved,
    /// It can be read, but does not belong here. Left as it is.
    Left,
    /// Nothing left. The game will generate the chunk again.
    Lost,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub chunk: ChunkPos,
    /// `None` when the chunk is fine but the header lost its address.
    #[serde(flatten)]
    pub fault: Option<Fault>,
    #[serde(flatten)]
    pub remedy: Remedy,
    /// How much older the chosen copy is, in seconds, when that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub older: Option<u64>,
}

impl Problem {
    /// Whether a complete copy was found without anything to compare it with: the
    /// last save may have been a later one.
    pub fn maybe_older(&self) -> bool {
        let nothing_left = self.fault.as_ref().is_none_or(Fault::in_header);
        self.remedy == Remedy::Earlier && self.older.is_none() && nothing_left
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "chunk {}, {}: ", self.chunk.x, self.chunk.z)?;
        match &self.fault {
            Some(fault) => write!(f, "{fault}"),
            None => f.write_str("the file header lost its address"),
        }
    }
}

/// Trouble with the file as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFault {
    /// Too short to hold even the header.
    HeaderCut,
    /// The header is blank, but something follows it.
    HeaderWiped,
    /// The file is empty although a backup, or `.mcc` files, have chunks for it.
    Emptied,
    /// Most chunks say they belong to another region: somebody renamed the
    /// file. Not damage, so untoast leaves it alone.
    Renamed { from: RegionPos },
}

/// The state of a region file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub fault: Option<FileFault>,
    /// Chunks that read fine.
    pub healthy: usize,
    pub problems: Vec<Problem>,
    /// Chunks compressed by a mod, or too big to look at. Left alone.
    pub unknown: usize,
    /// Complete chunks that a healthy header does not mention. Usually deleted
    /// on purpose; see [`Options::resurrect`].
    pub unlisted: Vec<ChunkPos>,
    /// Bytes that no chunk uses.
    pub wasted: usize,
    /// Damage that a repair does not remove, because there is nothing to put in
    /// its place, or because the data may still be of use.
    pub stays: bool,
}

impl Report {
    pub fn is_damaged(&self) -> bool {
        !self.problems.is_empty() || !matches!(self.fault, None | Some(FileFault::Renamed { .. }))
    }

    fn renamed(&self) -> bool {
        matches!(self.fault, Some(FileFault::Renamed { .. }))
    }
}

/// A region file that was looked at, ready to be put right.
pub struct Diagnosis<'a> {
    pub report: Report,
    /// Chunks that read fine, by position in the header.
    pub facts: BTreeMap<usize, Facts>,
    /// Chunks present in the file, damaged or not.
    pub present: ChunkSet,
    region: Region<'a>,
    kept: BTreeMap<usize, Stored<'a>>,
    fixes: BTreeMap<usize, Stored<'a>>,
    /// Readable, but listed nowhere: stays in the file, as it was.
    loose: Vec<Stored<'a>>,
}

/// Looks at every chunk of a region file.
pub fn diagnose<'a>(
    region: Region<'a>,
    external: &External,
    backups: &[Backup<'a>],
    options: Options,
) -> Diagnosis<'a> {
    let mut diagnosis = Diagnosis {
        report: Report::default(),
        facts: BTreeMap::new(),
        present: ChunkSet::default(),
        region,
        kept: BTreeMap::new(),
        fixes: BTreeMap::new(),
        loose: Vec::new(),
    };
    let mut broken: BTreeMap<usize, Option<Fault>> = BTreeMap::new();
    let mut used = Vec::new();
    for index in 0..CHUNKS {
        let Some(look) = region.look(index, external) else {
            continue;
        };
        diagnosis.present.insert(index);
        match look {
            Look::Fine { stored, facts } => {
                used.extend(extent(&region, index, &stored));
                diagnosis.facts.insert(index, facts);
                diagnosis.kept.insert(index, stored);
            }
            Look::Unknown { stored } if mislabelled(&region, index, &stored, external, options) => {
                broken.insert(index, Some(Fault::BadCompression { id: stored.scheme }));
            }
            Look::Unknown { stored } => {
                used.extend(extent(&region, index, &stored));
                diagnosis.report.unknown += 1;
                diagnosis.kept.insert(index, stored);
            }
            Look::Broken { fault } => {
                broken.insert(index, Some(fault));
            }
        }
    }
    diagnosis.report.wasted = wasted(&region, &used);

    if let Some(from) = renamed(&region, &diagnosis, &broken) {
        diagnosis.report.fault = Some(FileFault::Renamed { from });
        broken.retain(|_, fault| !matches!(fault, Some(Fault::Misplaced { .. })));
        for (index, fault) in broken {
            let chunk = region.pos.chunk(index);
            diagnosis.report.problems.push(Problem { chunk, fault, remedy: Remedy::Left, older: None });
        }
        diagnosis.report.stays = !diagnosis.report.problems.is_empty();
        diagnosis.report.healthy = diagnosis.facts.len();
        return diagnosis;
    }
    // The name of a `.mcc` file says which chunk it holds, whatever the header says.
    let outside: BTreeMap<usize, Stray> = (0..CHUNKS)
        .filter(|index| !diagnosis.kept.contains_key(index))
        .filter_map(|index| Some((index, unlabelled(&region, index, external)?)))
        .collect();
    // Nothing in the file says which chunks were there: ask the backups.
    let wiped = region.header_wiped();
    let in_backup = |index: &usize| backups.iter().any(|backup| backup.region.address(*index).is_some());
    let saved: BTreeSet<usize> =
        (0..CHUNKS).filter(|index| outside.contains_key(index) || in_backup(index)).collect();
    diagnosis.report.fault = if region.header_cut() {
        Some(FileFault::HeaderCut)
    } else if wiped {
        Some(FileFault::HeaderWiped)
    } else if region.is_empty() && (region.kind == Kind::Terrain || options.resurrect) && !saved.is_empty() {
        Some(FileFault::Emptied)
    } else {
        None
    };

    // The most recent copy of each chunk found outside the addresses that work.
    let mut strays: BTreeMap<usize, Stray> = BTreeMap::new();
    let mut undated = BTreeSet::new();
    let found = region.strays(&used, external);
    if wiped && found.foreign > 0 {
        // A repair would throw away all that only a mod can read.
        diagnosis.report.stays = true;
        return diagnosis;
    }
    for stray in found.complete.into_iter().chain(outside.into_values()) {
        let index = stray.pos.index();
        if let Some(known) = strays.get(&index) {
            if stray.last_update < known.last_update {
                continue;
            }
            if stray.last_update == known.last_update && stray.stored != known.stored {
                undated.insert(index);
            } else {
                undated.remove(&index);
            }
        }
        strays.insert(index, stray);
    }
    // The game never blanks a sector: something was lost there. When no address says
    // what, it may be the last save of any chunk that lost its own.
    let owned: Vec<_> = broken
        .iter()
        .filter(|(_, fault)| !fault.as_ref().is_none_or(Fault::in_header))
        .filter_map(|(index, _)| region.address(*index))
        .collect();
    let hole = found
        .blank
        .iter()
        .any(|sector| !owned.iter().any(|(start, count)| (*start..start + count).contains(sector)));
    let mut rubble: BTreeMap<usize, usize> = BTreeMap::new();
    if diagnosis.report.fault.is_some() {
        for index in (0..CHUNKS).filter(|index| !diagnosis.present.contains(*index)) {
            // The second half of the header dates every chunk that was there.
            let dated = wiped && region.kind == Kind::Terrain && region.timestamp(index) != 0;
            if saved.contains(&index) || dated {
                broken.insert(index, None);
            }
        }
        for (pos, sector) in found.damaged {
            broken.entry(pos.index()).or_insert(None);
            rubble.insert(pos.index(), sector);
        }
    }
    // The address of a misplaced chunk gives away the one that its own place lost.
    let mut misplaced = Vec::new();
    for (index, fault) in &broken {
        if let Some(Fault::Misplaced { belongs }) = fault {
            misplaced.push((*index, *belongs));
        }
    }
    for (index, belongs) in &misplaced {
        let home = belongs.index();
        let Some(stray) = strays.get(&home).filter(|_| belongs.region() == region.pos) else {
            continue;
        };
        match diagnosis.facts.get(&home) {
            // Its own place has an older save.
            Some(facts)
                if stray.last_update > facts.last_update
                    && region.address(*index).is_some_and(|(sector, _)| sector == stray.sector) =>
            {
                diagnosis.facts.remove(&home);
                diagnosis.kept.remove(&home);
                broken.insert(home, None);
            }
            None if !diagnosis.present.contains(home) => {
                broken.insert(home, None);
            }
            _ => {}
        }
    }
    diagnosis.report.healthy = diagnosis.facts.len();
    for (index, stray) in &strays {
        if diagnosis.present.contains(*index) || broken.contains_key(index) {
            continue;
        }
        if options.resurrect || wiped {
            broken.insert(*index, None);
        } else {
            diagnosis.report.unlisted.push(stray.pos);
        }
    }

    let version = diagnosis.facts.values().find_map(|facts| facts.data_version);
    let chooser = Chooser { region, external, backups, options, version };
    for (index, fault) in broken {
        let stray = strays.remove(&index).map(|stray| {
            // Addresses only lead to last saves, even those in the wrong slot.
            let live = misplaced
                .iter()
                .filter_map(|(slot, _)| region.address(*slot))
                .any(|(sector, _)| sector == stray.sector);
            let last = !undated.contains(&index) && (live || !hole);
            (stray, last)
        });
        let choice = chooser.choose(index, fault.as_ref(), stray, rubble.get(&index).copied());
        let chunk = region.pos.chunk(index);
        if choice.fix.is_none() && region.header_cut() {
            continue;
        }
        let Choice { remedy, fix, older } = choice;
        diagnosis.report.problems.push(Problem { chunk, fault, remedy, older });
        diagnosis.fixes.extend(fix.map(|stored| (index, stored)));
    }
    for pos in &diagnosis.report.unlisted {
        diagnosis.loose.extend(strays.remove(&pos.index()).map(|stray| stray.stored));
    }
    diagnosis.settle(&misplaced, external);
    diagnosis
}

/// What the `.mcc` file of a chunk holds, without the label that goes with it.
fn unlabelled<'a>(region: &Region, index: usize, external: &External) -> Option<Stray<'a>> {
    let pos = region.pos.chunk(index);
    let data = external(pos)?;
    [codec::ZLIB, codec::LZ4, codec::GZIP, codec::NONE].into_iter().find_map(|scheme| {
        let decoded = codec::decode(scheme, &data).filter(|decoded| decoded.clean)?;
        let facts = Facts::read(&decoded.data, region.kind).ok()?;
        let stored = Stored { scheme, data: data.clone().into(), external: true };
        (facts.has_content && facts.pos == Some(pos)).then_some(Stray {
            pos,
            sector: 0,
            stored,
            last_update: facts.last_update,
        })
    })
}

/// Whether a type of compression that does not exist is only a damaged label.
fn mislabelled(
    region: &Region,
    index: usize,
    stored: &Stored,
    external: &External,
    options: Options,
) -> bool {
    let sector = region.address(index).map(|(sector, _)| sector);
    !matches!(stored.scheme, codec::GZIP | codec::ZLIB | codec::NONE | codec::LZ4)
        && sector
            .is_some_and(|sector| reread(region, index, sector, external, options.salvage, None).is_some())
}

/// What to put in place of a damaged chunk.
struct Choice<'a> {
    remedy: Remedy,
    fix: Option<Stored<'a>>,
    older: Option<u64>,
}

/// A chunk that could replace a damaged one.
struct Candidate<'a> {
    remedy: Remedy,
    stored: Stored<'a>,
    /// In game ticks. Only terrain says it.
    last_update: Option<i64>,
    /// In seconds since 1970, from the header of its file.
    saved: Option<u32>,
    /// No block and no chest is missing, so an older copy is worth less.
    solid: bool,
}

impl Candidate<'_> {
    /// Whether it is more recent than another one, when that can be told.
    fn newer(&self, other: &Self) -> Option<bool> {
        match (self.last_update, other.last_update) {
            (Some(ours), Some(theirs)) => Some(ours > theirs),
            _ => Some(self.saved? > other.saved?),
        }
    }

    /// Seconds between its save and a later one.
    fn older_than(&self, last_update: Option<i64>, saved: Option<u32>) -> Option<u64> {
        let ticks = last_update.zip(self.last_update).and_then(|(new, old)| new.checked_sub(old));
        let gap = match ticks {
            Some(ticks) => ticks / 20,
            None => i64::from(saved?) - i64::from(self.saved?),
        };
        u64::try_from(gap).ok().filter(|gap| *gap > 0)
    }
}

/// No region file is that long: an address beyond it was never right.
const LARGEST: usize = 2 << 30;

struct Chooser<'c, 'a> {
    region: Region<'a>,
    external: &'c External<'c>,
    backups: &'c [Backup<'a>],
    options: Options,
    version: Option<i32>,
}

impl<'a> Chooser<'_, 'a> {
    /// `stray` comes with whether it is the last of the copies found in the file.
    /// `rubble` is the sector of a damaged chunk that no address leads to.
    fn choose(
        &self,
        index: usize,
        fault: Option<&Fault>,
        stray: Option<(Stray<'a>, bool)>,
        rubble: Option<usize>,
    ) -> Choice<'a> {
        let Self { region, external, options, .. } = self;
        // What sits in a misplaced chunk's slot is another chunk, whole.
        let sector = match fault {
            None => rubble,
            Some(Fault::Misplaced { .. }) => None,
            Some(_) => region.address(index).map(|(sector, _)| sector),
        };
        let mut own = sector
            .and_then(|sector| reread(region, index, sector, external, options.salvage, self.version))
            .or_else(|| {
                let data = external(region.pos.chunk(index)).filter(|_| stray.is_none())?;
                reread_as(region, index, &data, &[], options.salvage, self.version)
            });
        let saved = date(region, index);
        if let Some(own) = own.take_if(|own| own.remedy == Remedy::Found) {
            return Choice { remedy: own.remedy, fix: Some(own.stored), older: None };
        }
        if let Some(own) = &mut own {
            own.saved = saved;
        }

        // Its address was wrong, or the chunk itself: then this is an older save. So it
        // is, most of the time, when the file was cut: the last saves are at the end.
        let cut = fault == Some(&Fault::PastEnd)
            && region.address(index).is_some_and(|(sector, _)| sector < LARGEST / SECTOR);
        let lost_address = fault.is_none_or(Fault::in_header) && !cut;
        let stray = stray.map(|(stray, last)| {
            let sure = lost_address && last && own.is_none() && rubble.is_none();
            Candidate {
                remedy: if sure || stray.stored.external { Remedy::Found } else { Remedy::Earlier },
                stored: stray.stored,
                last_update: stray.last_update,
                saved: None,
                solid: true,
            }
        });
        let copies = self.backups.iter().enumerate().filter_map(|(number, backup)| {
            match backup.region.look(index, backup.external)? {
                Look::Fine { stored, facts } => Some(Candidate {
                    remedy: Remedy::Backup { number },
                    stored,
                    last_update: facts.last_update,
                    saved: date(&backup.region, index),
                    solid: true,
                }),
                _ => None,
            }
        });
        // An undated copy in the file loses to a dated one from a backup.
        let copy = stray.into_iter().chain(copies).reduce(|best, copy| {
            let better = copy.newer(&best).unwrap_or(best.saved.is_none() && copy.saved.is_some());
            if better { copy } else { best }
        });

        // With every block still there, only a later save is worth more.
        let copy =
            copy.filter(|copy| own.as_ref().is_none_or(|own| !own.solid || own.newer(copy) == Some(false)));
        let last_update = own.as_ref().and_then(|own| own.last_update);
        match copy.or(own) {
            Some(best) => {
                let older =
                    if best.remedy == Remedy::Found { None } else { best.older_than(last_update, saved) };
                Choice { remedy: best.remedy, fix: Some(best.stored), older }
            }
            None if region.kind == Kind::Poi => Choice { remedy: Remedy::Rebuilt, fix: None, older: None },
            None => Choice { remedy: Remedy::Lost, fix: None, older: None },
        }
    }
}

/// When the header says that a chunk was saved, if that makes sense.
fn date(region: &Region, index: usize) -> Option<u32> {
    // Between 2009 and 2100.
    Some(region.timestamp(index)).filter(|seconds| (1_230_000_000..4_102_000_000).contains(seconds))
}

/// Goes back to the raw bytes of a damaged chunk, ignoring what its label says.
fn reread(
    region: &Region,
    index: usize,
    sector: usize,
    external: &External,
    partial: bool,
    version: Option<i32>,
) -> Option<Candidate<'static>> {
    let chunk = region.pos.chunk(index);
    let room = region.room(sector).filter(|_| sector >= 2)?;
    let scheme = room[4];
    let outside = if scheme & EXTERNAL != 0 { external(chunk) } else { None };
    let data = outside.as_deref().unwrap_or(&room[5..]);
    reread_as(region, index, data, &[scheme & !EXTERNAL], partial, version)
}

/// Same, from the compressed data alone. `first` is the likely compression.
fn reread_as(
    region: &Region,
    index: usize,
    data: &[u8],
    first: &[u8],
    partial: bool,
    version: Option<i32>,
) -> Option<Candidate<'static>> {
    let chunk = region.pos.chunk(index);
    let others = [codec::ZLIB, codec::LZ4, codec::GZIP, codec::NONE];
    for scheme in first.iter().chain(others.iter().filter(|scheme| !first.contains(scheme))) {
        let decoded = if *scheme == codec::NONE { bare(data) } else { codec::decode(*scheme, data) };
        let Some(decoded) = decoded.filter(|decoded| !decoded.data.is_empty()) else {
            continue;
        };
        // Only the label was wrong: the chunk itself is complete.
        if decoded.clean
            && let Ok(facts) = Facts::read(&decoded.data, region.kind)
            && facts.has_content
            && facts.pos == Some(chunk)
        {
            return Some(Candidate {
                remedy: Remedy::Found,
                stored: Stored::compress(&decoded.data),
                last_update: facts.last_update,
                saved: None,
                solid: true,
            });
        }
        if partial && let Some(saved) = salvage(&decoded.data, region.kind, chunk, version) {
            return Some(Candidate {
                remedy: Remedy::Partial {
                    kept: saved.kept,
                    out_of: saved.out_of,
                    chests: saved.chests,
                    whole: saved.whole,
                },
                stored: Stored::compress(&saved.nbt),
                last_update: saved.last_update,
                saved: None,
                solid: saved.chests || saved.whole,
            });
        }
    }
    None
}

/// Data that was not compressed ends where its last value does.
fn bare(data: &[u8]) -> Option<Decoded> {
    // What follows belongs to other chunks: no need for all of it.
    const ENOUGH: usize = 8 << 20;
    data.first().filter(|tag| **tag == nbt::COMPOUND)?;
    let end = nbt::length(data);
    let decoded = codec::decode(codec::NONE, &data[..end.unwrap_or(data.len().min(ENOUGH))])?;
    Some(Decoded { clean: end.is_ok(), ..decoded })
}

/// The region that most readable chunks claim to come from, when it is another one.
fn renamed(
    region: &Region,
    diagnosis: &Diagnosis,
    broken: &BTreeMap<usize, Option<Fault>>,
) -> Option<RegionPos> {
    let mut votes: HashMap<RegionPos, usize> = HashMap::new();
    let mut readable = diagnosis.facts.len();
    for (index, fault) in broken {
        if let Some(Fault::Misplaced { belongs }) = fault {
            readable += 1;
            if belongs.index() == *index && belongs.region() != region.pos {
                *votes.entry(belongs.region()).or_default() += 1;
            }
        }
    }
    votes.into_iter().find(|(_, votes)| votes * 2 > readable).map(|(from, _)| from)
}

fn last_update(stored: &Stored, kind: Kind) -> Option<i64> {
    let decoded = codec::decode(stored.scheme, &stored.data)?;
    Facts::read(&decoded.data, kind).ok()?.last_update
}

/// The sectors a chunk really takes.
pub(crate) fn extent(region: &Region, index: usize, stored: &Stored) -> Option<(usize, usize)> {
    region.address(index).map(|(sector, _)| (sector, stored.sectors()))
}

fn wasted(region: &Region, used: &[(usize, usize)]) -> usize {
    let used: usize = used.iter().map(|(_, count)| count * SECTOR).sum();
    region.bytes.len().saturating_sub(HEADER + used)
}

impl<'a> Diagnosis<'a> {
    /// Decides on the misplaced chunks, once it is known what became of the others.
    fn settle(&mut self, misplaced: &[(usize, ChunkPos)], external: &External<'_>) {
        for (index, belongs) in misplaced {
            let Some(Ok(stored)) = self.region.stored(*index, external) else {
                continue;
            };
            let home = belongs.index();
            let here = belongs.region() == self.region.pos;
            let at_home = self.fixes.get(&home).or(self.kept.get(&home)).filter(|_| here);
            let is_home = at_home == Some(&stored);
            // Of a chunk that has a later save at its own place, this is only an old copy.
            let saved = |stored: &Stored| last_update(stored, self.region.kind);
            let is_old = !is_home
                && at_home.and_then(saved).zip(saved(&stored)).is_some_and(|(home, this)| home > this);
            let chunk = self.region.pos.chunk(*index);
            let told = |report: &Report, pos: ChunkPos| report.problems.iter().position(|p| p.chunk == pos);
            // The slot may have its own chunk back already.
            match (self.fixes.contains_key(index), is_home || is_old) {
                (true, _) if is_home => {}
                (true, _) => self.loose.push(stored),
                (false, true) => {
                    self.loose.extend(is_old.then_some(stored));
                    // A slot that never had a chunk has no date either. Otherwise the
                    // chunk that was here is lost, as the report already says.
                    let never = self.region.timestamp(*index) == 0 && self.region.timestamp(home) != 0;
                    let Some(at) = told(&self.report, chunk).filter(|_| never) else {
                        continue;
                    };
                    if told(&self.report, *belongs).is_some() {
                        self.report.problems.remove(at);
                    } else {
                        self.report.problems[at].remedy = Remedy::Moved;
                    }
                }
                (false, false) => {
                    self.kept.insert(*index, stored);
                    if let Some(at) = told(&self.report, chunk) {
                        self.report.problems[at].remedy = Remedy::Left;
                    }
                }
            }
        }
        let nothing = self.kept.is_empty() && self.fixes.is_empty();
        let whole_file = !matches!(self.report.fault, None | Some(FileFault::Renamed { .. }));
        self.report.stays = self.report.problems.iter().any(|problem| problem.remedy == Remedy::Left)
            || (whole_file && nothing && self.region.kind != Kind::Poi);
    }

    /// Chunks that a smaller version of the file must still hold, although nothing
    /// lists them. The game drops the last animals of a place in the same way, so
    /// that says little in an `entities` file, unless the whole list is gone.
    pub fn loose(&self) -> &[ChunkPos] {
        let normal = self.region.kind != Kind::Terrain && !self.present.is_empty();
        if normal { &[] } else { &self.report.unlisted }
    }

    /// Writes the region again, repaired. `None` when there is nothing to do.
    pub fn repair(self) -> Option<Built> {
        let nothing_to_write = self.kept.is_empty() && self.fixes.is_empty();
        let only_left = self.report.fault.is_none()
            && self.report.problems.iter().all(|problem| problem.remedy == Remedy::Left);
        if !self.report.is_damaged()
            || self.report.renamed()
            || only_left
            || (nothing_to_write && self.report.stays)
        {
            return None;
        }
        let mut builder = Builder::new(self.region.pos);
        for (index, stored) in self.kept.into_iter().chain(self.fixes) {
            builder.set(index, stored, self.region.timestamp(index));
        }
        self.loose.into_iter().for_each(|stored| builder.set_loose(stored));
        Some(builder.build())
    }
}
