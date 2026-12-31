//! Decides which chunks can go.
//!
//! Minecraft counts the ticks players spend near each chunk (`InhabitedTime`).
//! A chunk still at zero was only ever seen from afar: the game can generate it
//! again, identical, for as long as the version stays the same.
//!
//! Removing exactly those leaves seams, because trees and buildings cross chunk
//! borders. So a margin of untouched chunks is kept around everything else, and a
//! structure is kept whole as soon as part of it is.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::chunk::Area;
use crate::pos::{CHUNKS, ChunkPos, ChunkSet, RegionPos};
use crate::region::{Builder, Built, External, Region, Stray};
use crate::repair::{Diagnosis, FileFault, extent};
use crate::world::{is_overworld, is_vanilla};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Chunks inhabited for this many ticks or less can go.
    pub max_ticks: i64,
    /// Chunks to keep around every chunk that stays.
    pub margin: u8,
    /// Areas to keep whatever happens.
    pub keep: Vec<Area>,
    /// Structures that the chunks do not name, see [`crate::dat::old_structures`].
    pub structures: Vec<Area>,
}

impl Default for Options {
    fn default() -> Self {
        Self { max_ticks: 0, margin: 2, keep: Vec::new(), structures: Vec::new() }
    }
}

/// What the planner needs to know about a region: small enough to hold a whole
/// world in memory.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub pos: RegionPos,
    pub present: ChunkSet,
    /// Never to be removed: damaged, unreadable, or somebody's pet lives there.
    pub protected: ChunkSet,
    /// Ticks per chunk; `-1` when the chunk is absent or does not say.
    pub inhabited: Vec<i64>,
    pub structures: Vec<Area>,
    /// The file is damaged or renamed, so it must not be rewritten.
    pub frozen: bool,
}

impl Summary {
    pub fn new(diagnosis: &Diagnosis, pos: RegionPos) -> Self {
        let mut summary = Self {
            pos,
            present: diagnosis.present,
            protected: ChunkSet::default(),
            inhabited: vec![-1; CHUNKS],
            structures: Vec::new(),
            frozen: diagnosis.report.is_damaged()
                || matches!(diagnosis.report.fault, Some(FileFault::Renamed { .. })),
        };
        for index in diagnosis.present.iter() {
            match diagnosis.facts.get(&index) {
                Some(facts) => {
                    summary.inhabited[index] = facts.inhabited.unwrap_or(-1);
                    summary.structures.extend(&facts.structures);
                    if facts.cared_for || facts.inhabited.is_none() {
                        summary.protected.insert(index);
                    }
                }
                None => summary.protected.insert(index),
            }
        }
        summary
    }
}

/// Why chunks stay, and how many go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    pub chunks: usize,
    /// Players have been there.
    pub visited: usize,
    /// Force-loaded, near spawn, holding a pet, asked for, or not readable.
    pub protected: usize,
    /// Part of a structure that is kept because of another part.
    pub structures: usize,
    /// Around the others.
    pub margin: usize,
    pub removed: usize,
}

/// Why a dimension is better left alone, unless somebody asks for it by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Doubt {
    /// Made by a mod or a data pack. Some store things there that no generator
    /// will ever make again, in chunks where nobody goes.
    Modded,
    /// Nobody ever went there: it may be a map made in an editor.
    Unvisited,
    /// `level.dat` cannot be read, and it says where the spawn is.
    NoSpawn,
}

impl Doubt {
    /// `level` tells whether there is a `level.dat` that can be read.
    pub fn about(dimension: &str, terrain: &[Summary], level: bool) -> Option<Self> {
        if !is_vanilla(dimension) {
            return Some(Self::Modded);
        }
        if !level && is_overworld(dimension) {
            return Some(Self::NoSpawn);
        }
        let visited = terrain.iter().any(|summary| summary.inhabited.iter().any(|ticks| *ticks > 0));
        (!visited).then_some(Self::Unvisited)
    }
}

pub struct Plan {
    pub remove: HashMap<RegionPos, ChunkSet>,
    pub tally: Tally,
}

/// Plans one dimension. `protected` holds chunks to keep on top of what the
/// summaries say: force-loaded ones, spawn, chunks with named animals.
pub fn plan(terrain: &[Summary], protected: &[ChunkPos], options: &Options) -> Plan {
    let mut keep: HashMap<RegionPos, ChunkSet> = HashMap::with_capacity(terrain.len());
    let mut tally = Tally::default();

    for summary in terrain {
        let kept = keep.entry(summary.pos).or_default();
        for index in summary.present.iter() {
            tally.chunks += 1;
            if summary.inhabited[index] > options.max_ticks {
                tally.visited += 1;
                kept.insert(index);
            } else if summary.frozen
                || summary.protected.contains(index)
                || options.keep.iter().any(|area| area.contains(summary.pos.chunk(index)))
            {
                tally.protected += 1;
                kept.insert(index);
            }
        }
    }

    let present: HashMap<RegionPos, &ChunkSet> = terrain.iter().map(|s| (s.pos, &s.present)).collect();
    let exists = |pos: ChunkPos| present.get(&pos.region()).is_some_and(|set| set.contains(pos.index()));
    let add = |keep: &mut HashMap<RegionPos, ChunkSet>, pos: ChunkPos| {
        let new = exists(pos) && !contains(keep, pos);
        if new {
            keep.entry(pos.region()).or_default().insert(pos.index());
        }
        new as usize
    };

    for pos in protected {
        tally.protected += add(&mut keep, *pos);
    }

    let mut structures = Structures::new(terrain, options);
    let all = |keep: &HashMap<RegionPos, ChunkSet>| -> Vec<ChunkPos> {
        keep.iter().flat_map(|(region, set)| set.iter().map(|index| region.chunk(index))).collect()
    };
    let reached = structures.reached_from(all(&keep), |pos| add(&mut keep, pos) > 0);
    tally.structures += reached;

    let margin = options.margin as i32;
    let mut around = Vec::new();
    for pos in all(&keep) {
        for (dx, dz) in (-margin..=margin).flat_map(|dz| (-margin..=margin).map(move |dx| (dx, dz))) {
            let pos = ChunkPos::new(pos.x + dx, pos.z + dz);
            if add(&mut keep, pos) > 0 {
                around.push(pos);
            }
        }
    }
    tally.margin = around.len();
    // The margin may have reached into another structure.
    tally.structures += structures.reached_from(around, |pos| add(&mut keep, pos) > 0);

    let mut remove = HashMap::new();
    for summary in terrain {
        let mut set = ChunkSet::default();
        let kept = keep.get(&summary.pos).copied().unwrap_or_default();
        summary.present.iter().filter(|index| !kept.contains(*index)).for_each(|index| set.insert(index));
        tally.removed += set.len();
        if !set.is_empty() {
            remove.insert(summary.pos, set);
        }
    }
    Plan { remove, tally }
}

/// The structures that nothing kept has touched yet, by region.
struct Structures {
    waiting: HashMap<RegionPos, Vec<Area>>,
    /// Chunks that may still have to be added, so that a file full of overlapping
    /// structures does not take forever.
    missing: HashMap<RegionPos, Vec<ChunkPos>>,
}

impl Structures {
    fn new(terrain: &[Summary], options: &Options) -> Self {
        let known = terrain.iter().flat_map(|summary| &summary.structures).chain(&options.structures);
        let (huge, known): (HashSet<Area>, HashSet<Area>) = known.copied().partition(|area| area.is_huge());
        // Each of these could cover the whole world: one is enough.
        let huge = huge.into_iter().reduce(Area::join);

        let chunks = |s: &Summary| s.present.iter().map(|index| s.pos.chunk(index)).collect();
        let missing = terrain.iter().map(|s| (s.pos, chunks(s))).collect();
        let mut structures = Self { waiting: HashMap::new(), missing };
        for area in known.into_iter().chain(huge) {
            for region in structures.regions(area) {
                structures.waiting.entry(region).or_default().push(area);
            }
        }
        structures
    }

    /// The regions of the world that an area reaches.
    fn regions(&self, area: Area) -> Vec<RegionPos> {
        if area.is_huge() {
            self.missing.keys().copied().filter(|region| area.touches(*region)).collect()
        } else {
            area.regions().filter(|region| self.missing.contains_key(region)).collect()
        }
    }

    /// Adds every structure that these chunks touch, then those that touch these,
    /// and so on. Gives the number of chunks that `add` found new.
    fn reached_from(&mut self, mut chunks: Vec<ChunkPos>, mut add: impl FnMut(ChunkPos) -> bool) -> usize {
        let mut added = 0;
        while let Some(pos) = chunks.pop() {
            let Some(waiting) = self.waiting.get_mut(&pos.region()) else {
                continue;
            };
            let touched: Vec<Area> = waiting.extract_if(.., |area| area.contains(pos)).collect();
            for area in touched {
                for region in self.regions(area) {
                    let Some(missing) = self.missing.get_mut(&region) else {
                        continue;
                    };
                    let new = missing.extract_if(.., |pos| area.contains(*pos)).filter(|pos| add(*pos));
                    let before = chunks.len();
                    chunks.extend(new);
                    added += chunks.len() - before;
                }
            }
        }
        added
    }
}

fn contains(keep: &HashMap<RegionPos, ChunkSet>, pos: ChunkPos) -> bool {
    keep.get(&pos.region()).is_some_and(|set| set.contains(pos.index()))
}

/// Writes a region again without some of its chunks, and without the holes that
/// years of saving left in it. Works for all three kinds: a chunk that goes must
/// take its entities and points of interest along, or they come back twice.
///
/// `loose` names the chunks that stay in the file although nothing lists them, see
/// [`Diagnosis::loose`].
///
/// Call it only on files that [`crate::repair::diagnose`] found healthy.
pub fn trim(region: Region, external: &External, remove: &ChunkSet, loose: &[ChunkPos]) -> Built {
    let mut builder = Builder::new(region.pos);
    let mut used = Vec::new();
    for index in 0..CHUNKS {
        let Some(Ok(stored)) = region.stored(index, external) else {
            continue;
        };
        used.extend(extent(&region, index, &stored));
        if !remove.contains(index) {
            builder.set(index, stored, region.timestamp(index));
        }
    }
    if !loose.is_empty() {
        let mut last: BTreeMap<ChunkPos, Stray> = BTreeMap::new();
        for stray in region.strays(&used, external).complete {
            let newer = |known: &Stray| stray.last_update >= known.last_update;
            if loose.contains(&stray.pos) && last.get(&stray.pos).is_none_or(newer) {
                last.insert(stray.pos, stray);
            }
        }
        last.into_values().for_each(|stray| builder.set_loose(stray.stored));
    }
    builder.build()
}

/// Chunks of an `entities` file where somebody's named or tamed animal lives, or
/// may live. All of them when the file is damaged: it will not be rewritten, so
/// the terrain must stay too.
pub fn cared_for(diagnosis: &Diagnosis, pos: RegionPos) -> Vec<ChunkPos> {
    let frozen = Summary::new(diagnosis, pos).frozen;
    let matters = |index: &usize| match diagnosis.facts.get(index) {
        Some(facts) => facts.cared_for,
        None => diagnosis.present.contains(*index),
    };
    (0..CHUNKS).filter(|index| frozen || matters(index)).map(|index| pos.chunk(index)).collect()
}
