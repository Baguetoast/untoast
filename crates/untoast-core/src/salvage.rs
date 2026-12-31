//! Last resort: keep the readable part of a damaged chunk.
//!
//! A chunk is a pile of independent 16-block sections. When its data stops
//! half-way, the sections before the damage are intact, and Minecraft happily
//! loads a chunk that lacks some: they are filled with air. Everything kept is
//! checked, because garbled data can still look like NBT for a while.

use crate::chunk::{Facts, Kind};
use crate::nbt::{BYTE, BYTE_ARRAY, COMPOUND, INT, LIST, LONG_ARRAY, NbtError, Reader, STRING, Writer};
use crate::pos::ChunkPos;

/// First version with sections made of a palette (1.13).
const FLATTENING: i32 = 1451;
/// For all the lists of a chunk together, and far above any real one. A file made
/// on purpose could announce millions of tiny entries, and use up the memory.
const MAX_ENTRIES: usize = 1 << 17;

pub struct Salvaged {
    pub nbt: Vec<u8>,
    /// Sections kept, or entities in an `entities` file.
    pub kept: usize,
    /// How many there were, when the data says so.
    pub out_of: usize,
    /// Every section is there, and every chest: what is gone matters less.
    pub chests: bool,
    /// Everything was read, down to the last chest and animal.
    pub whole: bool,
    pub last_update: Option<i64>,
}

struct Entry<'a> {
    name: &'a [u8],
    tag: u8,
    value: Value<'a>,
}

enum Value<'a> {
    /// The bytes of a complete value.
    Whole(&'a [u8]),
    /// A list of compounds: the complete ones, and how many were announced.
    Compounds(Vec<&'a [u8]>, usize),
}

/// Where a damaged chunk says it belongs, when that part can still be read.
pub fn position(nbt: &[u8]) -> Option<ChunkPos> {
    let (mut x, mut z) = (None, None);
    let mut entries = Vec::new();
    read_entries(&mut Reader::root(nbt).ok()?, &mut entries, &mut false, &mut { MAX_ENTRIES });
    for entry in entries {
        let Value::Whole(raw) = entry.value else { continue };
        let mut value = Reader::new(raw);
        match entry.name {
            b"xPos" => x = value.integer(entry.tag).ok().flatten().map(|v| v as i32),
            b"zPos" => z = value.integer(entry.tag).ok().flatten().map(|v| v as i32),
            b"Position" => {
                let mut values = value.int_array(entry.tag).ok()?;
                (x, z) = (values.next(), values.next());
            }
            _ => {}
        }
    }
    Some(ChunkPos { x: x?, z: z? })
}

/// Rebuilds a chunk from the beginning of its data. `None` when nothing worth
/// keeping is left.
pub fn salvage(nbt: &[u8], kind: Kind, pos: ChunkPos, data_version: Option<i32>) -> Option<Salvaged> {
    let mut entries = Vec::new();
    let mut reader = Reader::root(nbt).ok()?;
    let mut nested = false;
    let mut whole = read_entries(&mut reader, &mut entries, &mut nested, &mut { MAX_ENTRIES });

    let number = |name: &str| {
        entries.iter().find(|e| e.name == name.as_bytes()).and_then(|e| match e.value {
            Value::Whole(raw) => Reader::new(raw).integer(e.tag).ok().flatten(),
            Value::Compounds(..) => None,
        })
    };
    let data_version =
        number("DataVersion").map(|v| v as i32).filter(|v| (100..100_000).contains(v)).or(data_version)?;
    let stated = (number("xPos"), number("zPos"));
    if stated.0.is_some_and(|x| x != pos.x as i64) || stated.1.is_some_and(|z| z != pos.z as i64) {
        return None;
    }

    let mut out = Writer::root();
    out.int("DataVersion", data_version);
    if nested {
        out.compound("Level");
    }
    match kind {
        Kind::Terrain => {
            out.int("xPos", pos.x);
            out.int("zPos", pos.z);
            out.long("LastUpdate", number("LastUpdate").unwrap_or(0));
            // Not zero: the slimmer must never take it for an unvisited chunk.
            out.long("InhabitedTime", number("InhabitedTime").unwrap_or(0).max(1));
            if data_version < FLATTENING {
                out.byte("TerrainPopulated", 1);
            } else if !entries.iter().any(|e| e.name == b"Status") {
                out.string("Status", "minecraft:full");
            }
        }
        Kind::Entities => out.int_array("Position", &[pos.x, pos.z]),
        Kind::Poi => return None,
    }

    let (mut kept, mut out_of, mut worth_it) = (0, 0, kind != Kind::Terrain);
    let mut chests = kind == Kind::Entities;
    for entry in &entries {
        match (entry.name, &entry.value) {
            // Written above, or recomputed by the game when absent.
            (
                b"DataVersion" | b"xPos" | b"zPos" | b"Position" | b"LastUpdate" | b"InhabitedTime"
                | b"TerrainPopulated" | b"LightPopulated" | b"isLightOn" | b"Heightmaps" | b"HeightMap",
                _,
            ) => {}
            (b"sections" | b"Sections", Value::Compounds(all, announced)) if kind == Kind::Terrain => {
                let good: Vec<_> = all
                    .iter()
                    .filter(|raw| {
                        let verdict = judge_section(raw).unwrap_or(Section::Garbage);
                        worth_it |= verdict == Section::Blocks;
                        verdict != Section::Garbage
                    })
                    .collect();
                (kept, out_of) = (good.len(), *announced);
                whole &= kept == out_of;
                write_list(&mut out, entry.name, &good);
            }
            (b"Entities", Value::Compounds(all, announced)) => {
                let good: Vec<_> = all.iter().filter(|raw| has_id(raw).unwrap_or(false)).collect();
                if kind == Kind::Entities {
                    (kept, out_of) = (good.len(), *announced);
                }
                whole &= good.len() == *announced;
                write_list(&mut out, entry.name, &good);
            }
            (b"block_entities" | b"TileEntities", Value::Compounds(all, announced)) => {
                let good: Vec<_> = all.iter().filter(|raw| has_id(raw).unwrap_or(false)).collect();
                chests = good.len() == *announced;
                whole &= chests;
                write_list(&mut out, entry.name, &good);
            }
            // A half-read list of anything else is not worth the risk.
            (_, Value::Compounds(all, announced)) if all.len() == *announced => {
                write_list(&mut out, entry.name, &all.iter().collect::<Vec<_>>());
            }
            (_, Value::Compounds(..)) => whole = false,
            (name, Value::Whole(raw)) => {
                // An empty list does not say what it could have held.
                chests |= matches!(name, b"block_entities" | b"TileEntities") && entry.tag == LIST;
                out.raw(&[entry.tag]);
                out.raw(&(name.len() as u16).to_be_bytes());
                out.raw(name);
                out.raw(raw);
            }
        }
    }
    if nested {
        out.end();
    }
    let nbt = out.finish();
    let sound = Facts::read(&nbt, kind).is_ok_and(|facts| facts.pos == Some(pos) && facts.has_content);
    let last_update = number("LastUpdate");
    let chests = chests && kept == out_of;
    (kept > 0 && worth_it && sound).then_some(Salvaged { nbt, kept, out_of, chests, whole, last_update })
}

fn write_list(out: &mut Writer, name: &[u8], items: &[&&[u8]]) {
    // Every name that reaches this point comes from the game and is ASCII.
    let Ok(name) = std::str::from_utf8(name) else {
        return;
    };
    out.compounds(name, items.len());
    items.iter().for_each(|raw| out.raw(raw));
}

/// Collects the entries of a compound until it, or the data, ends. Before 1.18
/// they sat inside `Level`; `nested` says so. Gives whether the end was reached.
fn read_entries<'a>(
    r: &mut Reader<'a>,
    entries: &mut Vec<Entry<'a>>,
    nested: &mut bool,
    room: &mut usize,
) -> bool {
    loop {
        let (name, tag) = match r.entry() {
            Ok(Some(entry)) => entry,
            Ok(None) => return true,
            Err(_) => return false,
        };
        let complete = if (name, tag) == (b"Level", COMPOUND) && !*nested {
            *nested = true;
            read_entries(r, entries, nested, room)
        } else {
            let value = if tag == LIST { read_list(r, room) } else { read_value(r, tag) };
            let Some((value, complete)) = value else {
                return false;
            };
            entries.push(Entry { name, tag, value });
            complete
        };
        if !complete || *room == 0 {
            return false;
        }
        *room -= 1;
    }
}

fn read_value<'a>(r: &mut Reader<'a>, tag: u8) -> Option<(Value<'a>, bool)> {
    raw(r, |r| r.skip(tag)).ok().map(|raw| (Value::Whole(raw), true))
}

fn read_list<'a>(r: &mut Reader<'a>, room: &mut usize) -> Option<(Value<'a>, bool)> {
    let mut inside = r.clone();
    let (tag, len) = inside.list().ok()?;
    if tag != COMPOUND {
        return read_value(r, LIST);
    }
    let mut items = Vec::new();
    while items.len() < len {
        match raw(&mut inside, |r| r.skip(COMPOUND)) {
            Ok(item) if *room > 0 => {
                *room -= 1;
                items.push(item);
            }
            _ => return Some((Value::Compounds(items, len), false)),
        }
    }
    *r = inside;
    Some((Value::Compounds(items, len), true))
}

/// The bytes that `f` walks over.
fn raw<'a>(
    r: &mut Reader<'a>,
    f: impl FnOnce(&mut Reader<'a>) -> Result<(), NbtError>,
) -> Result<&'a [u8], NbtError> {
    let start = r.clone();
    f(r)?;
    start.clone().bytes(r.position() - start.position())
}

fn has_id(raw: &[u8]) -> Result<bool, NbtError> {
    let mut found = false;
    Reader::new(raw).entries(|name, tag, r| {
        if (name, tag) == (b"id", STRING) {
            found = is_identifier(r.string()?);
            return Ok(());
        }
        r.skip(tag)
    })?;
    Ok(found)
}

/// `minecraft:oak_log`, or `Chest` in old worlds.
fn is_identifier(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|b| b.is_ascii_alphanumeric() || b"_-./:".contains(b))
}

#[derive(PartialEq)]
enum Section {
    Blocks,
    /// Only light, as above the highest block.
    Light,
    Garbage,
}

/// Whether Minecraft would accept this section, in any format since 1.2.
fn judge_section(raw: &[u8]) -> Result<Section, NbtError> {
    let (mut y, mut blocks, mut sound) = (false, false, true);
    let (mut palette, mut states) = (None, None);
    Reader::new(raw).entries(|name, tag, r| {
        match (name, tag) {
            (b"Y", BYTE | INT) => {
                y = r.integer(tag)?.is_some_and(|y| (-128..128).contains(&y));
            }
            // 1.18 and later.
            (b"block_states", COMPOUND) => {
                blocks = true;
                sound &= palette_is_sound(r, 4096, 4)?;
            }
            (b"biomes", COMPOUND) => sound &= palette_is_sound(r, 64, 1)?,
            // 1.13 to 1.17.
            (b"Palette", LIST) => {
                blocks = true;
                palette = palette_names(r)?;
                sound &= palette.is_some();
            }
            (b"BlockStates", LONG_ARRAY) => states = Some(r.long_array(tag)?.collect::<Vec<_>>()),
            // Before 1.13.
            (b"Blocks", BYTE_ARRAY) => {
                blocks = true;
                sound &= byte_array(r)? == 4096;
            }
            (b"Data" | b"Add" | b"BlockLight" | b"SkyLight", BYTE_ARRAY) => sound &= byte_array(r)? == 2048,
            _ => r.skip(tag)?,
        }
        Ok(())
    })?;
    if let (Some(len), Some(states)) = (palette, &states) {
        sound &= indexes_exist(states, 4096, len, 4);
    }
    Ok(match (y && sound, blocks) {
        (false, _) => Section::Garbage,
        (true, true) => Section::Blocks,
        (true, false) => Section::Light,
    })
}

fn byte_array(r: &mut Reader) -> Result<usize, NbtError> {
    let len = usize::try_from(r.i32()?).map_err(|_| NbtError::BadLength)?;
    r.bytes(len).map(<[u8]>::len)
}

/// Reads a palette and checks its names. `None` when one of them is garbage.
fn palette_names(r: &mut Reader) -> Result<Option<usize>, NbtError> {
    let (tag, len) = r.list()?;
    let mut sound = true;
    for _ in 0..len {
        match tag {
            STRING => sound &= is_identifier(r.string()?),
            COMPOUND => {
                let mut named = false;
                r.entries(|name, tag, r| {
                    if (name, tag) == (b"Name", STRING) {
                        named = is_identifier(r.string()?);
                        return Ok(());
                    }
                    r.skip(tag)
                })?;
                sound &= named;
            }
            _ => {
                r.skip(tag)?;
                sound = false;
            }
        }
    }
    Ok(sound.then_some(len))
}

/// Checks a palette and that every index in `data` exists in it.
fn palette_is_sound(r: &mut Reader, values: usize, min_bits: u32) -> Result<bool, NbtError> {
    let mut palette = None;
    let mut data: Option<Vec<i64>> = None;
    r.entries(|name, tag, r| {
        match (name, tag) {
            (b"palette", LIST) => palette = palette_names(r)?,
            (b"data", LONG_ARRAY) => data = Some(r.long_array(tag)?.collect()),
            _ => r.skip(tag)?,
        }
        Ok(())
    })?;
    let Some(len) = palette.filter(|len| *len > 0) else {
        return Ok(false);
    };
    if len == 1 {
        return Ok(true);
    }
    let Some(data) = data else { return Ok(false) };
    Ok(indexes_exist(&data, values, len, min_bits))
}

/// Whether every index packed in `data` is below `len`. Until 1.15 an index
/// could straddle two longs; since 1.16 the leftover bits stay unused.
fn indexes_exist(data: &[i64], values: usize, len: usize, min_bits: u32) -> bool {
    let bits = (usize::BITS - len.saturating_sub(1).leading_zeros()).max(min_bits) as usize;
    let mask = (1u64 << bits) - 1;
    let per_long = 64 / bits;
    let long = |i: usize| data[i] as u64;
    if data.len() == values.div_ceil(per_long) {
        (0..values).all(|i| ((long(i / per_long) >> (i % per_long * bits) & mask) as usize) < len)
    } else if data.len() == (values * bits).div_ceil(64) {
        (0..values).all(|i| {
            let (at, shift) = (i * bits / 64, i * bits % 64);
            let low = long(at) >> shift;
            let high = if shift + bits > 64 { long(at + 1) << (64 - shift) } else { 0 };
            (((low | high) & mask) as usize) < len
        })
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_inside_levels_do_not_exhaust_the_stack() {
        let mut nbt = vec![COMPOUND, 0, 0];
        for _ in 0..1_000_000 {
            nbt.extend([COMPOUND, 0, 5]);
            nbt.extend(b"Level");
        }
        assert!(salvage(&nbt, Kind::Terrain, ChunkPos::new(0, 0), Some(4000)).is_none());
    }

    #[test]
    fn packed_indexes_in_both_layouts() {
        // 17 kinds need five bits: 12 per long since 1.16, end to end before.
        let values: Vec<u64> = (0..4096).map(|i| i % 17).collect();
        let mut padded = vec![0i64; 342];
        let mut straddling = vec![0i64; 320];
        for (i, value) in values.iter().enumerate() {
            padded[i / 12] |= (value << (i % 12 * 5)) as i64;
            let (at, shift) = (i * 5 / 64, i * 5 % 64);
            straddling[at] |= (value << shift) as i64;
            if shift > 59 {
                straddling[at + 1] |= (value >> (64 - shift)) as i64;
            }
        }
        for data in [&padded, &straddling] {
            assert!(indexes_exist(data, 4096, 17, 4));
            assert!(!indexes_exist(&data[1..], 4096, 17, 4));
            let mut wrong = data.clone();
            wrong[100] = -1;
            assert!(!indexes_exist(&wrong, 4096, 17, 4));
        }
    }
}
