//! What untoast wants to know about a chunk.

use serde::{Deserialize, Serialize};

use crate::nbt::{COMPOUND, INT_ARRAY, LIST, NbtError, Reader, STRING};
use crate::pos::{ChunkPos, RegionPos};

/// The three kinds of region files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// `region/`: blocks, chests, structures.
    Terrain,
    /// `entities/`: animals, item frames, dropped items (since 1.17).
    Entities,
    /// `poi/`: beds, job sites, portals (since 1.14). The game can rebuild it.
    Poi,
}

impl Kind {
    pub fn from_folder(name: &str) -> Option<Self> {
        Some(match name {
            "region" => Self::Terrain,
            "entities" => Self::Entities,
            "poi" => Self::Poi,
            _ => return None,
        })
    }

    pub fn folder(self) -> &'static str {
        match self {
            Self::Terrain => "region",
            Self::Entities => "entities",
            Self::Poi => "poi",
        }
    }
}

/// Real chunks start a handful of structures. A file made on purpose could hold
/// millions, and use up the memory: beyond this, they count as one large one.
const MAX_STRUCTURES: usize = 16;

/// In chunks. No structure is wider. Beyond that the box is garbage.
const MAX_WIDTH: i64 = 128;

/// A rectangle of chunks, both ends included.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Area {
    pub min: ChunkPos,
    pub max: ChunkPos,
}

impl Area {
    pub fn chunks(self) -> impl Iterator<Item = ChunkPos> {
        (self.min.z..=self.max.z).flat_map(move |z| (self.min.x..=self.max.x).map(move |x| ChunkPos { x, z }))
    }

    /// Wider than any structure: garbage, or a trap. Never go through its regions.
    pub fn is_huge(self) -> bool {
        let wide = |min: i32, max: i32| i64::from(max) - i64::from(min) > MAX_WIDTH;
        wide(self.min.x, self.max.x) || wide(self.min.z, self.max.z)
    }

    pub fn regions(self) -> impl Iterator<Item = RegionPos> {
        let (min, max) = (self.min.region(), self.max.region());
        (min.z..=max.z).flat_map(move |z| (min.x..=max.x).map(move |x| RegionPos { x, z }))
    }

    pub fn touches(self, region: RegionPos) -> bool {
        let (min, max) = (self.min.region(), self.max.region());
        (min.x..=max.x).contains(&region.x) && (min.z..=max.z).contains(&region.z)
    }

    pub fn contains(self, pos: ChunkPos) -> bool {
        (self.min.x..=self.max.x).contains(&pos.x) && (self.min.z..=self.max.z).contains(&pos.z)
    }

    pub(crate) fn join(self, other: Self) -> Self {
        Self {
            min: ChunkPos::new(self.min.x.min(other.min.x), self.min.z.min(other.min.z)),
            max: ChunkPos::new(self.max.x.max(other.max.x), self.max.z.max(other.max.z)),
        }
    }

    /// From a structure's bounding box, in blocks. `None` when it makes no sense.
    fn from_blocks(mut bb: impl ExactSizeIterator<Item = i32>) -> Option<Self> {
        if bb.len() != 6 {
            return None;
        }
        let mut next = || bb.next().expect("six values");
        let (min_x, _, min_z, max_x, _, max_z) = (next(), next(), next(), next(), next(), next());
        let sane = |min: i32, max: i32| (0..MAX_WIDTH * 16).contains(&(max as i64 - min as i64));
        (sane(min_x, max_x) && sane(min_z, max_z)).then(|| Self {
            min: ChunkPos::new(min_x >> 4, min_z >> 4),
            max: ChunkPos::new(max_x >> 4, max_z >> 4),
        })
    }
}

/// The few facts untoast reads in a chunk.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    /// Where the chunk says it belongs. `poi` files do not say.
    pub pos: Option<ChunkPos>,
    pub data_version: Option<i32>,
    /// Game tick of the last save.
    pub last_update: Option<i64>,
    /// Ticks players have spent nearby.
    pub inhabited: Option<i64>,
    /// Extent of every structure that starts here.
    pub structures: Vec<Area>,
    /// Holds a named, tamed or leashed animal: somebody cares about it.
    pub cared_for: bool,
    /// Has the part that matters for its kind.
    pub has_content: bool,
}

impl Facts {
    /// Reads a whole chunk, checking every byte of it.
    pub fn read(nbt: &[u8], kind: Kind) -> Result<Self, NbtError> {
        let mut facts = Self::default();
        let (mut x, mut z) = (None, None);
        let mut root = Reader::root(nbt)?;
        root.entries(|name, tag, r| match (name, tag) {
            // Before 1.18 everything sat one level down.
            (b"Level", COMPOUND) => r.entries(|name, tag, r| facts.entry(name, tag, r, kind, &mut x, &mut z)),
            _ => facts.entry(name, tag, r, kind, &mut x, &mut z),
        })?;
        if let (Some(x), Some(z)) = (x, z) {
            facts.pos = Some(ChunkPos { x, z });
        }
        Ok(facts)
    }

    fn entry<'a>(
        &mut self,
        name: &[u8],
        tag: u8,
        r: &mut Reader<'a>,
        kind: Kind,
        x: &mut Option<i32>,
        z: &mut Option<i32>,
    ) -> Result<(), NbtError> {
        match name {
            b"xPos" => *x = r.integer(tag)?.map(|v| v as i32),
            b"zPos" => *z = r.integer(tag)?.map(|v| v as i32),
            b"Position" if tag == INT_ARRAY => {
                let mut values = r.int_array(tag)?;
                (*x, *z) = (values.next(), values.next());
            }
            b"DataVersion" => self.data_version = r.integer(tag)?.map(|v| v as i32),
            b"LastUpdate" => self.last_update = r.integer(tag)?,
            b"InhabitedTime" => self.inhabited = r.integer(tag)?,
            b"structures" | b"Structures" if tag == COMPOUND => {
                r.entries(|name, tag, r| match (name, tag) {
                    (b"starts" | b"Starts", COMPOUND) => r.entries(|_, tag, r| self.structure(tag, r)),
                    _ => r.skip(tag),
                })?
            }
            b"Entities" => {
                self.has_content |= kind == Kind::Entities;
                r.compounds(tag, |r| self.entity(r))?;
            }
            b"sections" | b"Sections" | b"Blocks" => {
                self.has_content |= kind == Kind::Terrain;
                r.skip(tag)?;
            }
            _ => r.skip(tag)?,
        }
        if kind == Kind::Poi && (name == b"Sections" || name == b"DataVersion") {
            self.has_content = true;
        }
        Ok(())
    }

    /// Reads one structure, in a chunk or in the files that listed them up to 1.12.
    pub(crate) fn structure(&mut self, tag: u8, r: &mut Reader) -> Result<(), NbtError> {
        if tag != COMPOUND {
            return r.skip(tag);
        }
        let mut area: Option<Area> = None;
        let mut add = |new: Option<Area>| area = [area, new].into_iter().flatten().reduce(Area::join);
        r.entries(|name, tag, r| match name {
            b"BB" => {
                add(Area::from_blocks(r.int_array(tag)?));
                Ok(())
            }
            b"Children" => r.compounds(tag, |piece| {
                piece.entries(|name, tag, r| {
                    if name == b"BB" {
                        add(Area::from_blocks(r.int_array(tag)?));
                        Ok(())
                    } else {
                        r.skip(tag)
                    }
                })
            }),
            _ => r.skip(tag),
        })?;
        let full = self.structures.len() >= MAX_STRUCTURES;
        match (self.structures.last_mut(), area) {
            (Some(last), Some(area)) if full => *last = last.join(area),
            _ => self.structures.extend(area),
        }
        Ok(())
    }

    fn entity(&mut self, r: &mut Reader) -> Result<(), NbtError> {
        r.entries(|name, tag, r| {
            match (name, tag) {
                (b"CustomName" | b"Owner" | b"OwnerName" | b"leash" | b"Leash", _)
                | (b"OwnerUUID", STRING) => {
                    // Old versions write empty names and owners for wild animals.
                    let empty = tag == STRING && r.clone().string()?.is_empty();
                    self.cared_for |= !empty;
                    r.skip(tag)
                }
                (b"Passengers", LIST) => r.compounds(tag, |r| self.entity(r)),
                _ => r.skip(tag),
            }
        })
    }
}
