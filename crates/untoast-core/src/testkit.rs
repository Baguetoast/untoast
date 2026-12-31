//! Builds small worlds to break. Used by the tests of this crate and of the
//! command line tool; not part of the public API.

use std::io::Write;

use crate::codec;
use crate::nbt::Writer;
use crate::pos::{ChunkPos, RegionPos};
use crate::region::{Builder, External, Stored};

pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).expect("writing to memory");
    encoder.finish().expect("writing to memory")
}

pub const NO_EXTERNAL: &External<'static> = &|_| None;

/// A chunk in the format of a given Minecraft version.
#[derive(Clone)]
pub struct Chunk {
    pub pos: ChunkPos,
    pub data_version: i32,
    pub last_update: i64,
    pub inhabited: i64,
    /// Bounding boxes in blocks: min x, y, z then max x, y, z.
    pub structures: Vec<[i32; 6]>,
    pub sections: i8,
    /// Made of a single block, so that it takes no room.
    pub plain: bool,
    pub scheme: u8,
}

impl Chunk {
    pub fn new(x: i32, z: i32) -> Self {
        Self {
            pos: ChunkPos { x, z },
            data_version: 4774,
            last_update: 1000,
            inhabited: 0,
            structures: Vec::new(),
            sections: 24,
            plain: false,
            scheme: codec::ZLIB,
        }
    }

    pub fn inhabited(self, inhabited: i64) -> Self {
        Self { inhabited, ..self }
    }

    pub fn updated(self, last_update: i64) -> Self {
        Self { last_update, ..self }
    }

    pub fn version(self, data_version: i32) -> Self {
        Self { data_version, ..self }
    }

    pub fn scheme(self, scheme: u8) -> Self {
        Self { scheme, ..self }
    }

    pub fn structure(mut self, bb: [i32; 6]) -> Self {
        self.structures.push(bb);
        self
    }

    pub fn nbt(&self) -> Vec<u8> {
        let modern = self.data_version >= 2844;
        let mut w = Writer::root();
        w.int("DataVersion", self.data_version);
        if !modern {
            w.compound("Level");
        }
        w.int("xPos", self.pos.x);
        w.int("zPos", self.pos.z);
        w.long("LastUpdate", self.last_update);
        w.long("InhabitedTime", self.inhabited);
        w.string("Status", "minecraft:full");
        w.compound(if modern { "structures" } else { "Structures" });
        w.compound(if modern { "starts" } else { "Starts" });
        for (i, bb) in self.structures.iter().enumerate() {
            w.compound(&format!("minecraft:thing_{i}"));
            w.compounds("Children", 1);
            w.int_array("BB", bb);
            w.end();
            w.end();
        }
        w.end();
        w.end();
        w.compounds(if modern { "sections" } else { "Sections" }, self.sections as usize);
        for y in 0..self.sections {
            self.section(&mut w, y, modern);
        }
        w.compounds(if modern { "block_entities" } else { "TileEntities" }, 1);
        w.string("id", "minecraft:chest");
        w.int("x", self.pos.x * 16);
        w.end();
        if !modern {
            w.end();
        }
        w.finish()
    }

    fn section(&self, w: &mut Writer, y: i8, modern: bool) {
        // Four bits per block, sixteen kinds, in an order that compresses badly.
        let mut state = (self.pos.x as u64) << 32 ^ self.pos.z as u64 ^ (y as u64) << 16 ^ 0x9e37;
        let blocks: Vec<i64> = (0..256)
            .map(|_| {
                state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
                if self.plain { 0 } else { (state ^ state >> 29) as i64 }
            })
            .collect();
        w.byte("Y", y);
        if modern {
            w.compound("block_states");
        }
        w.compounds(if modern { "palette" } else { "Palette" }, 16);
        for i in 0..16 {
            w.string("Name", &format!("minecraft:block_{i}"));
            w.end();
        }
        w.long_array(if modern { "data" } else { "BlockStates" }, &blocks);
        if modern {
            w.end();
        }
        w.end();
    }

    pub fn stored(&self) -> Stored<'static> {
        let nbt = self.nbt();
        let data = match self.scheme {
            codec::GZIP => gzip(&nbt),
            codec::ZLIB => codec::deflate(&nbt),
            codec::LZ4 => codec::lz4_encode(&nbt),
            _ => nbt,
        };
        Stored { scheme: self.scheme, data: data.into(), external: false }
    }
}

/// An entry of an `entities` file, with one cow.
pub fn entities(pos: ChunkPos, name: Option<&str>) -> Stored<'static> {
    let mut w = Writer::root();
    w.int("DataVersion", 4774);
    w.int_array("Position", &[pos.x, pos.z]);
    w.compounds("Entities", 1);
    w.string("id", "minecraft:cow");
    if let Some(name) = name {
        w.string("CustomName", name);
    }
    w.end();
    Stored { scheme: codec::ZLIB, data: codec::deflate(&w.finish()).into(), external: false }
}

/// An entry of a `poi` file.
pub fn poi() -> Stored<'static> {
    let mut w = Writer::root();
    w.int("DataVersion", 4774);
    w.compound("Sections");
    w.end();
    Stored { scheme: codec::ZLIB, data: codec::deflate(&w.finish()).into(), external: false }
}

pub fn file(pos: RegionPos, chunks: impl IntoIterator<Item = (ChunkPos, Stored<'static>)>) -> Vec<u8> {
    let mut builder = Builder::new(pos);
    for (chunk, stored) in chunks {
        assert_eq!(chunk.region(), pos);
        builder.set(chunk.index(), stored, 1_700_000_000);
    }
    builder.build().bytes
}

/// A terrain file holding these chunks.
pub fn terrain(chunks: &[Chunk]) -> Vec<u8> {
    let pos = chunks.first().map_or(RegionPos::new(0, 0), |c| c.pos.region());
    file(pos, chunks.iter().map(|c| (c.pos, c.stored())))
}

/// A `level.dat` for a world named `name`.
pub fn level(name: &str) -> Vec<u8> {
    let mut w = Writer::root();
    w.compound("Data");
    w.string("LevelName", name);
    w.int("DataVersion", 4774);
    w.int("SpawnX", 0);
    w.int("SpawnZ", 0);
    w.compound("Version");
    w.string("Name", "26.1");
    w.end();
    w.end();
    gzip(&w.finish())
}
