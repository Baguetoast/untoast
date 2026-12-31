//! The `.dat` files: `level.dat`, players, and everything under `data/`.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::codec;
use crate::nbt::{self, COMPOUND, INT_ARRAY, NbtError, Reader, STRING};
use crate::pos::ChunkPos;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatFault {
    Empty,
    /// What a power cut leaves behind.
    AllZeros,
    Garbled,
    NotNbt,
}

impl fmt::Display for DatFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "the file is empty",
            Self::AllZeros => "the file is all zeros, as after a power cut",
            Self::Garbled => "its compressed data is damaged",
            Self::NotNbt => "its content is not valid",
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
    /// World spawn, as a chunk of the Overworld.
    pub spawn: Option<ChunkPos>,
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
                    (b"SpawnX", _) => x = r.integer(tag)?,
                    (b"SpawnZ", _) => z = r.integer(tag)?,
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
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Chunks kept loaded with `/forceload`, from `data/chunks.dat` or, since 26.1,
/// `data/minecraft/chunk_tickets.dat`.
pub fn forced_chunks(nbt: &[u8]) -> Result<Vec<ChunkPos>, NbtError> {
    let mut chunks = Vec::new();
    Reader::root(nbt)?.entries(|name, tag, r| {
        if (name, tag) != (b"data", COMPOUND) {
            return r.skip(tag);
        }
        r.entries(|name, tag, r| match name {
            b"Forced" => {
                chunks.extend(r.long_array(tag)?.map(|v| ChunkPos::new(v as i32, (v >> 32) as i32)));
                Ok(())
            }
            b"tickets" => r.compounds(tag, |r| {
                let (mut forced, mut pos) = (false, None);
                r.entries(|name, tag, r| match (name, tag) {
                    (b"type", STRING) => {
                        forced = r.string()? == b"minecraft:forced";
                        Ok(())
                    }
                    (b"chunk_pos", _) => {
                        let mut values = r.int_array(tag)?;
                        pos = values.next().zip(values.next());
                        Ok(())
                    }
                    _ => r.skip(tag),
                })?;
                chunks.extend(pos.filter(|_| forced).map(|(x, z)| ChunkPos { x, z }));
                Ok(())
            }),
            _ => r.skip(tag),
        })
    })?;
    Ok(chunks)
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
    }

    #[test]
    fn reads_level_dat_before_and_after_26_1() {
        let mut old = Writer::root();
        old.compound("Data");
        old.string("LevelName", "My world");
        old.int("DataVersion", 3465);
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

        let mut new = Writer::root();
        new.compound("Data");
        new.compound("spawn");
        new.int_array("pos", &[160, 70, -1]);
        new.end();
        new.end();
        assert_eq!(Level::read(&new.finish()).unwrap().spawn, Some(ChunkPos::new(10, -1)));
    }

    #[test]
    fn reads_forced_chunks_before_and_after_26_1() {
        let mut old = Writer::root();
        old.compound("data");
        old.long_array("Forced", &[0x0000_0007_ffff_fffd]);
        old.end();
        assert_eq!(forced_chunks(&old.finish()).unwrap(), [ChunkPos::new(-3, 7)]);

        let mut new = Writer::root();
        new.compound("data");
        new.compounds("tickets", 2);
        new.string("type", "minecraft:forced");
        new.int_array("chunk_pos", &[4, -5]);
        new.end();
        new.string("type", "minecraft:portal");
        new.int_array("chunk_pos", &[9, 9]);
        new.end();
        new.end();
        assert_eq!(forced_chunks(&new.finish()).unwrap(), [ChunkPos::new(4, -5)]);
    }
}
