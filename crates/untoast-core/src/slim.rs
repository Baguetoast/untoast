//! Decides which chunks can go.
//!
//! Minecraft counts the ticks players spend near each chunk (`InhabitedTime`).
//! A chunk still at zero was only ever seen from afar: the game can generate it
//! again, identical, for as long as the version stays the same.
//!
//! Removing exactly those leaves seams, because trees and buildings cross chunk
//! borders. So whole structures are kept as soon as someone visited part of
//! one, and a margin of untouched chunks is kept around everything else.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::chunk::Area;
use crate::pos::{CHUNKS, ChunkPos, ChunkSet, RegionPos};
use crate::region::{Builder, Built, External, Region};
use crate::repair::{Diagnosis, FileFault};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Chunks inhabited for this many ticks or less can go.
    pub max_ticks: i64,
    /// Chunks to keep around every chunk that stays.
    pub margin: u8,
    /// Areas to keep whatever happens.
    pub keep: Vec<Area>,
}

impl Default for Options {
    fn default() -> Self {
        Self { max_ticks: 0, margin: 2, keep: Vec::new() }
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
    /// Part of a structure that is partly visited.
    pub structures: usize,
    /// Around the others.
    pub margin: usize,
    pub removed: usize,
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
    let touched: Vec<Area> = terrain
        .iter()
        .flat_map(|summary| &summary.structures)
        .filter(|area| area.chunks().any(|pos| contains(&keep, pos)))
        .copied()
        .collect();
    for pos in touched.iter().flat_map(|area| area.chunks()) {
        tally.structures += add(&mut keep, pos);
    }

    let core: Vec<ChunkPos> =
        keep.iter().flat_map(|(region, set)| set.iter().map(|index| region.chunk(index))).collect();
    let margin = options.margin as i32;
    for pos in core {
        for (dx, dz) in (-margin..=margin).flat_map(|dz| (-margin..=margin).map(move |dx| (dx, dz))) {
            tally.margin += add(&mut keep, ChunkPos::new(pos.x + dx, pos.z + dz));
        }
    }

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

fn contains(keep: &HashMap<RegionPos, ChunkSet>, pos: ChunkPos) -> bool {
    keep.get(&pos.region()).is_some_and(|set| set.contains(pos.index()))
}

/// Writes a region again without some of its chunks, and without the holes that
/// years of saving left in it. Works for all three kinds: a chunk that goes must
/// take its entities and points of interest along, or they come back twice.
///
/// Call it only on files that [`crate::repair::diagnose`] found healthy.
pub fn trim(region: Region, external: &External, remove: &ChunkSet) -> Built {
    let mut builder = Builder::new(region.pos);
    for index in (0..CHUNKS).filter(|index| !remove.contains(*index)) {
        if let Some(Ok(stored)) = region.stored(index, external) {
            builder.set(index, stored, region.timestamp(index));
        }
    }
    builder.build()
}

/// Chunks of an `entities` file where somebody's named or tamed animal lives.
pub fn cared_for(diagnosis: &Diagnosis, pos: RegionPos) -> Vec<ChunkPos> {
    diagnosis.facts.iter().filter(|(_, facts)| facts.cared_for).map(|(index, _)| pos.chunk(*index)).collect()
}
