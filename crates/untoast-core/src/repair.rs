//! Finds what is wrong in a region file, and the best way to put it right.
//!
//! For each damaged chunk, in this order:
//!
//! 1. a complete copy elsewhere in the same file, or in one of the backups,
//!    whichever is the most recent;
//! 2. what can still be read of the damaged one;
//! 3. nothing: the chunk is taken out and Minecraft generates it again.
//!
//! Healthy chunks are copied byte for byte, never re-encoded.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::chunk::{Facts, Kind};
use crate::codec;
use crate::pos::{CHUNKS, ChunkPos, ChunkSet, RegionPos};
use crate::region::{Builder, Built, External, Fault, HEADER, Look, Region, SECTOR, Stored, Stray};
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
    /// A complete copy was found in the same file.
    Found,
    /// Taken from a backup, by its number in the list.
    Backup { number: usize },
    /// Read what could be read. When everything could (`kept == out_of`), only a
    /// checksum was wrong, and at worst a few blocks have changed.
    Partial { kept: usize, out_of: usize },
    /// Damaged for good, but the game rebuilds this kind of data by itself.
    Rebuilt,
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
    /// The header is blank, the chunks are still there.
    HeaderWiped,
    /// Every chunk says it belongs to another region: somebody renamed the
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
    /// Chunks compressed by a mod, left alone.
    pub unknown: usize,
    /// Complete chunks that a healthy header does not mention. Usually deleted
    /// on purpose; see [`Options::resurrect`].
    pub unlisted: Vec<ChunkPos>,
    /// Bytes that no chunk uses.
    pub wasted: usize,
}

impl Report {
    pub fn is_damaged(&self) -> bool {
        !self.problems.is_empty() || matches!(self.fault, Some(FileFault::HeaderCut | FileFault::HeaderWiped))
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
    kept: Vec<(usize, Stored<'a>)>,
    fixes: Vec<(usize, Stored<'a>)>,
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
        kept: Vec::new(),
        fixes: Vec::new(),
    };
    if region.is_empty() {
        return diagnosis;
    }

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
                diagnosis.kept.push((index, stored));
            }
            Look::Unknown { stored } => {
                used.extend(extent(&region, index, &stored));
                diagnosis.report.unknown += 1;
                diagnosis.kept.push((index, stored));
            }
            Look::Broken { fault } => {
                broken.insert(index, Some(fault));
            }
        }
    }
    diagnosis.report.healthy = diagnosis.facts.len();
    diagnosis.report.wasted = wasted(&region, &used);

    if let Some(from) = renamed(&region, &diagnosis, &broken) {
        diagnosis.report.fault = Some(FileFault::Renamed { from });
        return diagnosis;
    }
    if region.header_cut() {
        diagnosis.report.fault = Some(FileFault::HeaderCut);
    } else if region.header_wiped() {
        diagnosis.report.fault = Some(FileFault::HeaderWiped);
    }

    // The most recent copy of each chunk found outside the addresses that work.
    let mut strays: BTreeMap<usize, Stray> = BTreeMap::new();
    for stray in region.strays(&used, external) {
        let index = stray.pos.index();
        if strays.get(&index).is_none_or(|known| stray.last_update >= known.last_update) {
            strays.insert(index, stray);
        }
    }
    // A chunk stored in another one's place gives away its own missing address.
    let displaced: Vec<ChunkPos> = broken
        .values()
        .filter_map(|fault| match fault {
            Some(Fault::Misplaced { belongs }) => Some(*belongs),
            _ => None,
        })
        .collect();
    let trust_all = options.resurrect || diagnosis.report.fault == Some(FileFault::HeaderWiped);
    for (index, stray) in &strays {
        if diagnosis.present.contains(*index) {
            continue;
        }
        if trust_all || displaced.contains(&stray.pos) {
            broken.insert(*index, None);
        } else {
            diagnosis.report.unlisted.push(stray.pos);
        }
    }
    if region.header_cut() {
        // Nothing says which chunks were there: take all that the backups have.
        for backup in backups {
            for index in (0..CHUNKS).filter(|i| backup.region.address(*i).is_some()) {
                broken.entry(index).or_insert(None);
            }
        }
    }

    let version = diagnosis.facts.values().find_map(|facts| facts.data_version);
    for (index, fault) in broken {
        let chunk = region.pos.chunk(index);
        let stray = strays.remove(&index);
        let (remedy, fix) =
            choose(&region, index, fault.as_ref(), stray, external, backups, options, version);
        if region.header_cut() && fix.is_none() {
            continue;
        }
        diagnosis.report.problems.push(Problem { chunk, fault, remedy });
        diagnosis.fixes.extend(fix.map(|stored| (index, stored)));
    }
    diagnosis
}

#[allow(clippy::too_many_arguments)]
fn choose<'a>(
    region: &Region<'a>,
    index: usize,
    fault: Option<&Fault>,
    stray: Option<Stray<'a>>,
    external: &External,
    backups: &[Backup<'a>],
    options: Options,
    version: Option<i32>,
) -> (Remedy, Option<Stored<'a>>) {
    let backup = backups.iter().enumerate().find_map(|(number, backup)| {
        match backup.region.look(index, backup.external)? {
            Look::Fine { stored, facts } => Some((number, stored, facts.last_update)),
            _ => None,
        }
    });
    match (stray, backup) {
        (Some(stray), Some((number, stored, saved))) if saved > stray.last_update => {
            return (Remedy::Backup { number }, Some(stored));
        }
        (Some(stray), _) => return (Remedy::Found, Some(stray.stored)),
        (None, Some((number, stored, _))) => return (Remedy::Backup { number }, Some(stored)),
        (None, None) => {}
    }
    // What sits in a misplaced chunk's slot is another chunk, whole.
    let ours = !matches!(fault, None | Some(Fault::Misplaced { .. }));
    if ours && let Some((remedy, stored)) = reread(region, index, external, options.salvage, version) {
        return (remedy, Some(stored));
    }
    let remedy = if region.kind == Kind::Poi { Remedy::Rebuilt } else { Remedy::Lost };
    (remedy, None)
}

/// Goes back to the raw bytes of a damaged chunk, ignoring what its label says.
fn reread(
    region: &Region,
    index: usize,
    external: &External,
    partial: bool,
    version: Option<i32>,
) -> Option<(Remedy, Stored<'static>)> {
    let chunk = region.pos.chunk(index);
    let (sector, _) = region.address(index)?;
    let room = region.bytes.get(sector * SECTOR..).filter(|room| sector >= 2 && room.len() > 5)?;
    let scheme = room[4];
    let outside = if scheme & crate::region::EXTERNAL != 0 { external(chunk) } else { None };
    let data = outside.as_deref().unwrap_or(&room[5..]);
    let schemes = [scheme & !crate::region::EXTERNAL, codec::ZLIB, codec::LZ4, codec::GZIP];
    for (i, scheme) in schemes.iter().enumerate() {
        if schemes[..i].contains(scheme) || *scheme == codec::NONE {
            continue;
        }
        let Some(decoded) = codec::decode(*scheme, data).filter(|decoded| !decoded.data.is_empty()) else {
            continue;
        };
        // Only the label was wrong: the chunk itself is complete.
        if decoded.clean
            && let Ok(facts) = Facts::read(&decoded.data, region.kind)
            && facts.has_content
            && facts.pos == Some(chunk)
        {
            return Some((Remedy::Found, Stored::compress(&decoded.data)));
        }
        if partial && let Some(saved) = salvage(&decoded.data, region.kind, chunk, version) {
            let remedy = Remedy::Partial { kept: saved.kept, out_of: saved.out_of };
            return Some((remedy, Stored::compress(&saved.nbt)));
        }
    }
    None
}

/// The region every chunk claims to come from, when they all agree on another one.
fn renamed(
    region: &Region,
    diagnosis: &Diagnosis,
    broken: &BTreeMap<usize, Option<Fault>>,
) -> Option<RegionPos> {
    if !diagnosis.facts.is_empty() {
        return None;
    }
    let mut from = None;
    for (index, fault) in broken {
        let Some(Fault::Misplaced { belongs }) = fault else {
            return None;
        };
        if belongs.index() != *index || *from.get_or_insert(belongs.region()) != belongs.region() {
            return None;
        }
    }
    from.filter(|from| *from != region.pos)
}

/// The sectors a chunk really takes.
fn extent(region: &Region, index: usize, stored: &Stored) -> Option<(usize, usize)> {
    region.address(index).map(|(sector, _)| (sector, stored.sectors()))
}

fn wasted(region: &Region, used: &[(usize, usize)]) -> usize {
    let used: usize = used.iter().map(|(_, count)| count * SECTOR).sum();
    region.bytes.len().saturating_sub(HEADER + used)
}

impl<'a> Diagnosis<'a> {
    /// Writes the region again, repaired. `None` when there is nothing to do.
    pub fn repair(self) -> Option<Built> {
        if !self.report.is_damaged() || self.report.renamed() {
            return None;
        }
        let mut builder = Builder::new(self.region.pos);
        for (index, stored) in self.kept.into_iter().chain(self.fixes) {
            builder.set(index, stored, self.region.timestamp(index));
        }
        Some(builder.build())
    }
}
