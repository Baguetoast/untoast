//! The `.dat` files: `level.dat`, players, and everything under `data/`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::chunk::{Area, Facts};
use crate::codec;
use crate::nbt::{self, COMPOUND, INT_ARRAY, LIST, LONG, NbtError, Reader, STRING};
use crate::pos::ChunkPos;
use crate::world::dimension_id;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatFault {
    Empty,
    /// What a power cut leaves behind.
    AllZeros,
    Garbled,
    NotNbt,
    /// Not damage: it may be fine, but nobody looked.
    TooBig,
}

impl fmt::Display for DatFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the file is empty",
            Self::AllZeros => "the file is all zeros, as after a power cut",
            Self::Garbled => "its compressed data is damaged",
            Self::NotNbt => "its content is not valid",
            Self::TooBig => "it is too big to be checked",
        })
    }
}

/// Decompresses and checks a file that must be NBT.
pub fn read(bytes: &[u8]) -> Result<Vec<u8>, DatFault> {
    if bytes.is_empty() {
        return Err(DatFault::Empty);
    }
    if bytes.iter().all(|b| *b == 0) {
        return Err(DatFault::AllZeros);
    }
    let (data, clean) = if bytes.starts_with(&[0x1f, 0x8b]) {
        let decoded = codec::gunzip(bytes);
        if decoded.too_big {
            return Err(DatFault::TooBig);
        }
        (decoded.data, decoded.clean)
    } else {
        (bytes.to_vec(), true)
    };
    match nbt::validate(&data) {
        Ok(()) => Ok(data),
        Err(_) if clean => Err(DatFault::NotNbt),
        Err(_) => Err(DatFault::Garbled),
    }
}

/// Same, for files that mods may have written in their own format: those are
/// left alone unless they are plainly destroyed.
pub fn check_loosely(bytes: &[u8]) -> Result<(), DatFault> {
    match read(bytes) {
        Err(DatFault::NotNbt) => Ok(()),
        other => other.map(drop),
    }
}

/// The parts of `level.dat` worth showing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub name: Option<String>,
    pub version: Option<String>,
    pub data_version: Option<i32>,
    pub spawn: Option<ChunkPos>,
    /// `None` before 26.1: the Overworld.
    pub spawn_dimension: Option<String>,
    /// Since 26.1 it has a file of its own, see [`seed`].
    pub seed: Option<i64>,
    /// When it was last played, in milliseconds since 1970.
    pub played: Option<i64>,
}

impl Level {
    pub fn read(nbt: &[u8]) -> Result<Self, NbtError> {
        let mut level = Self::default();
        let (mut x, mut z) = (None, None);
        Reader::root(nbt)?.entries(|name, tag, r| {
            if (name, tag) != (b"Data", COMPOUND) {
                return r.skip(tag);
            }
            r.entries(|name, tag, r| {
                match (name, tag) {
                    (b"LevelName", STRING) => level.name = Some(text(r.string()?)),
                    (b"DataVersion", _) => level.data_version = r.integer(tag)?.map(|v| v as i32),
                    (b"LastPlayed", LONG) => level.played = Some(r.i64()?),
                    (b"SpawnX", _) => x = r.integer(tag)?,
                    (b"SpawnZ", _) => z = r.integer(tag)?,
                    (b"RandomSeed", LONG) => level.seed = Some(r.i64()?),
                    (b"WorldGenSettings", COMPOUND) => r.entries(|name, tag, r| match (name, tag) {
                        (b"seed", LONG) => {
                            level.seed = Some(r.i64()?);
                            Ok(())
                        }
                        _ => r.skip(tag),
                    })?,
                    (b"Version", COMPOUND) => r.entries(|name, tag, r| match (name, tag) {
                        (b"Name", STRING) => {
                            level.version = Some(text(r.string()?));
                            Ok(())
                        }
                        _ => r.skip(tag),
                    })?,
                    (b"spawn", COMPOUND) => r.entries(|name, tag, r| match (name, tag) {
                        (b"pos", INT_ARRAY) => {
                            let pos: Vec<i32> = r.int_array(tag)?.collect();
                            if let [px, _, pz] = pos[..] {
                                (x, z) = (Some(px as i64), Some(pz as i64));
                            }
                            Ok(())
                        }
                        (b"dimension", STRING) => {
                            level.spawn_dimension = Some(text(r.string()?));
                            Ok(())
                        }
                        _ => r.skip(tag),
                    })?,
                    _ => r.skip(tag)?,
                }
                Ok(())
            })
        })?;
        level.spawn = x.zip(z).map(|(x, z)| ChunkPos::new((x >> 4) as i32, (z >> 4) as i32));
        Ok(level)
    }

    /// Chunks around the world spawn, when it is in this dimension.
    pub fn spawn_chunks(&self, dimension: &str) -> Vec<ChunkPos> {
        let home = self.spawn_dimension.as_deref().unwrap_or("minecraft:overworld");
        let Some(spawn) = self.spawn.filter(|_| dimension_id(dimension) == home) else {
            return Vec::new();
        };
        let near = |at: i32| (-3..=3).map(move |d| at.saturating_add(d));
        near(spawn.z).flat_map(|z| near(spawn.x).map(move |x| ChunkPos { x, z })).collect()
    }
}

/// The seed, from the file that holds it since 26.1.
pub fn seed(nbt: &[u8]) -> Result<Option<i64>, NbtError> {
    let mut seed = None;
    Reader::root(nbt)?.entries(|name, tag, r| {
        if (name, tag) != (b"data", COMPOUND) {
            return r.skip(tag);
        }
        r.entries(|name, tag, r| {
            if (name, tag) == (b"seed", LONG) {
                seed = Some(r.i64()?);
                return Ok(());
            }
            r.skip(tag)
        })
    })?;
    Ok(seed)
}

/// Many times what the largest worlds hold.
const MAX_OLD_STRUCTURES: usize = 1 << 18;

/// Structures from `data/Village.dat` and its likes: up to 1.12.2 the chunks did
/// not name theirs.
pub fn old_structures(nbt: &[u8]) -> Result<Vec<Area>, NbtError> {
    let mut found = Vec::new();
    Reader::root(nbt)?.entries(|name, tag, r| {
        if (name, tag) != (b"data", COMPOUND) {
            return r.skip(tag);
        }
        r.entries(|name, tag, r| {
            if (name, tag) != (b"Features", COMPOUND) {
                return r.skip(tag);
            }
            r.entries(|_, tag, r| {
                let mut facts = Facts::default();
                facts.structure(tag, r)?;
                found.extend(facts.structures);
                if found.len() > MAX_OLD_STRUCTURES { Err(NbtError::BadLength) } else { Ok(()) }
            })
        })
    })?;
    Ok(found)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Chunks that stay loaded, by `/forceload` or by a mod: from `data/chunks.dat`
/// or, since 26.1, `data/minecraft/chunk_tickets.dat`.
pub fn forced_chunks(nbt: &[u8]) -> Result<Vec<ChunkPos>, NbtError> {
    let mut chunks = Vec::new();
    Reader::root(nbt)?.entries(|name, tag, r| {
        if (name, tag) != (b"data", COMPOUND) {
            return r.skip(tag);
        }
        r.entries(|name, tag, r| match name {
            b"Forced" => {
                chunks.extend(r.long_array(tag)?.map(unpack));
                Ok(())
            }
            b"tickets" => r.compounds(tag, |r| {
                r.entries(|name, tag, r| {
                    if name == b"chunk_pos" {
                        let mut values = r.int_array(tag)?;
                        chunks.extend(values.next().zip(values.next()).map(|(x, z)| ChunkPos { x, z }));
                        return Ok(());
                    }
                    r.skip(tag)
                })
            }),
            _ => tickets_of_mods(tag, r, &mut chunks),
        })
    })?;
    Ok(chunks)
}

fn unpack(chunk: i64) -> ChunkPos {
    ChunkPos::new(chunk as i32, (chunk >> 32) as i32)
}

/// Forge and NeoForge list the chunks that mods force further down in the same
/// file, each as a number named `Chunk`.
fn tickets_of_mods(tag: u8, r: &mut Reader, chunks: &mut Vec<ChunkPos>) -> Result<(), NbtError> {
    let mut entry = |r: &mut Reader| {
        r.entries(|name, tag, r| {
            if (name, tag) == (b"Chunk", LONG) {
                chunks.push(unpack(r.i64()?));
                return Ok(());
            }
            tickets_of_mods(tag, r, chunks)
        })
    };
    match tag {
        COMPOUND => entry(r),
        LIST => r.compounds(tag, entry),
        _ => r.skip(tag),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nbt::Writer;
    use crate::testkit::gzip;

    #[test]
    fn tells_broken_files_apart() {
        let good = gzip(&Writer::root().finish());
        assert!(read(&good).is_ok());
        assert_eq!(read(&[]), Err(DatFault::Empty));
        assert_eq!(read(&[0; 900]), Err(DatFault::AllZeros));
        assert_eq!(read(&good[..good.len() / 2]), Err(DatFault::Garbled));
        assert_eq!(read(b"{\"json\":true}"), Err(DatFault::NotNbt));
        assert_eq!(check_loosely(b"{\"json\":true}"), Ok(()));
        assert_eq!(check_loosely(&[0; 900]), Err(DatFault::AllZeros));
        let mut big = Writer::root();
        big.long_array("everything", &vec![7; 9 << 20]);
        assert_eq!(read(&gzip(&big.finish())), Err(DatFault::TooBig));
    }

    #[test]
    fn reads_level_dat_before_and_after_26_1() {
        let mut old = Writer::root();
        old.compound("Data");
        old.string("LevelName", "My world");
        old.int("DataVersion", 3465);
        old.long("RandomSeed", -7);
        old.int("SpawnX", -20);
        old.int("SpawnZ", 40);
        old.compound("Version");
        old.string("Name", "1.20.1");
        old.end();
        old.end();
        let level = Level::read(&old.finish()).unwrap();
        assert_eq!(level.name.as_deref(), Some("My world"));
        assert_eq!(level.version.as_deref(), Some("1.20.1"));
        assert_eq!(level.spawn, Some(ChunkPos::new(-2, 2)));
        assert_eq!(level.seed, Some(-7));
        assert_eq!(level.spawn_chunks("").len(), 49);
        assert!(level.spawn_chunks("DIM-1").is_empty());

        let mut new = Writer::root();
        new.compound("Data");
        new.compound("spawn");
        new.int_array("pos", &[160, 70, -1]);
        new.string("dimension", "minecraft:the_nether");
        new.end();
        new.compound("WorldGenSettings");
        new.long("seed", 12);
        new.end();
        new.end();
        let level = Level::read(&new.finish()).unwrap();
        assert_eq!(level.spawn, Some(ChunkPos::new(10, -1)));
        assert_eq!(level.seed, Some(12));
        assert!(level.spawn_chunks("dimensions/minecraft/overworld").is_empty());
        let nether = level.spawn_chunks("dimensions/minecraft/the_nether");
        assert!(nether.contains(&ChunkPos::new(7, 2)) && !nether.contains(&ChunkPos::new(6, 2)));

        let mut apart = Writer::root();
        apart.compound("data");
        apart.long("seed", 99);
        apart.end();
        assert_eq!(seed(&apart.finish()).unwrap(), Some(99));
    }

    #[test]
    fn reads_the_structures_that_1_12_kept_apart() {
        let mut w = Writer::root();
        w.compound("data");
        w.compound("Features");
        w.compound("[8,8]");
        w.string("id", "Village");
        w.int_array("BB", &[128, 64, 128, 255, 80, 200]);
        w.end();
        w.end();
        w.end();
        let area = Area { min: ChunkPos::new(8, 8), max: ChunkPos::new(15, 12) };
        assert_eq!(old_structures(&w.finish()).unwrap(), [area]);
    }

    #[test]
    fn reads_forced_chunks_before_and_after_26_1() {
        let mut old = Writer::root();
        old.compound("data");
        old.long_array("Forced", &[0x0000_0007_ffff_fffd]);
        old.compounds("ForgeForced", 1);
        old.string("Mod", "chunkloaders");
        old.compounds("ModForced", 1);
        old.long("Chunk", 0x0000_0002_0000_0001);
        old.end();
        old.end();
        old.end();
        assert_eq!(forced_chunks(&old.finish()).unwrap(), [ChunkPos::new(-3, 7), ChunkPos::new(1, 2)]);

        let mut new = Writer::root();
        new.compound("data");
        new.compounds("tickets", 2);
        new.string("type", "minecraft:forced");
        new.int_array("chunk_pos", &[4, -5]);
        new.end();
        new.string("type", "somemod:loader");
        new.int_array("chunk_pos", &[9, 9]);
        new.end();
        new.end();
        assert_eq!(forced_chunks(&new.finish()).unwrap(), [ChunkPos::new(4, -5), ChunkPos::new(9, 9)]);
    }
}
