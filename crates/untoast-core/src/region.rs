//! Region files (`.mca`): 1024 chunks behind an 8 KiB header.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::chunk::{Facts, Kind};
use crate::codec::{self, Decoded};
use crate::pos::{CHUNKS, ChunkPos, RegionPos};
use crate::salvage;

pub const SECTOR: usize = 4096;
pub const HEADER: usize = 2 * SECTOR;
/// Set on the compression byte when the data lives in its own `.mcc` file.
pub const EXTERNAL: u8 = 0x80;

/// Fetches the `.mcc` file of a chunk.
pub type External<'e> = dyn Fn(ChunkPos) -> Option<Vec<u8>> + 'e;

/// Why a chunk cannot be used as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "fault")]
pub enum Fault {
    /// The header points inside the header itself.
    PointsIntoHeader,
    /// The header points past the end of the file.
    PastEnd,
    /// Nothing but zeros where the chunk should be.
    Blank,
    /// The chunk claims to be longer than the room it was given.
    TooLong,
    /// The compression type is wrong: the data itself is in another one.
    BadCompression { id: u8 },
    /// The `.mcc` file is gone.
    ExternalMissing,
    /// The compressed data is cut or garbled.
    Garbled,
    /// It reads to the end, but the checksum says that something has changed.
    /// Java checks it too, and refuses the chunk.
    BadChecksum,
    /// It decompresses, but what comes out is not a chunk.
    NotAChunk,
    /// A valid chunk, stored in another chunk's place.
    Misplaced { belongs: ChunkPos },
}

impl Fault {
    /// Whether the header is to blame, rather than the chunk itself.
    pub fn in_header(&self) -> bool {
        matches!(self, Self::PointsIntoHeader | Self::PastEnd | Self::Misplaced { .. })
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PointsIntoHeader => f.write_str("its address points into the file header"),
            Self::PastEnd => f.write_str("its address points past the end of the file"),
            Self::Blank => f.write_str("its data is all zeros"),
            Self::TooLong => f.write_str("its length does not fit the space it was given"),
            Self::BadCompression { id } => write!(f, "its compression type, {id}, is wrong"),
            Self::ExternalMissing => f.write_str("its .mcc file is missing"),
            Self::Garbled => f.write_str("its compressed data is damaged"),
            Self::BadChecksum => f.write_str("its checksum is wrong"),
            Self::NotAChunk => f.write_str("its content is not a valid chunk"),
            Self::Misplaced { belongs } => {
                write!(f, "the chunk stored here belongs at {}, {}", belongs.x, belongs.z)
            }
        }
    }
}

/// A chunk as stored: the compression byte, then the compressed data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored<'a> {
    pub scheme: u8,
    pub data: Cow<'a, [u8]>,
    /// Lives in a `.mcc` file.
    pub external: bool,
}

/// The result of looking at one chunk.
#[derive(Clone, Debug)]
pub enum Look<'a> {
    Fine {
        stored: Stored<'a>,
        facts: Facts,
    },
    /// Compressed in a way we do not know, or too big for us. Left alone.
    Unknown {
        stored: Stored<'a>,
    },
    Broken {
        fault: Fault,
    },
}

/// A complete chunk that the header does not mention, or mentions wrongly.
#[derive(Clone, Debug)]
pub struct Stray<'a> {
    pub pos: ChunkPos,
    pub sector: usize,
    pub stored: Stored<'a>,
    pub last_update: Option<i64>,
}

/// What lies outside the addresses that work.
#[derive(Default)]
pub struct Strays<'a> {
    pub complete: Vec<Stray<'a>>,
    /// Damaged chunks that still say where they belong, with their sector.
    pub damaged: Vec<(ChunkPos, usize)>,
    /// What looks like chunks that a mod compressed in its own way: they cannot
    /// say where they belong.
    pub foreign: usize,
    /// Free sectors with nothing but zeros.
    pub blank: Vec<usize>,
}

#[derive(Clone, Copy)]
pub struct Region<'a> {
    pub bytes: &'a [u8],
    pub pos: RegionPos,
    pub kind: Kind,
}

impl<'a> Region<'a> {
    pub fn new(bytes: &'a [u8], pos: RegionPos, kind: Kind) -> Self {
        Self { bytes, pos, kind }
    }

    /// Minecraft creates empty files and is fine with them.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Too short to even hold the header.
    pub fn header_cut(&self) -> bool {
        !self.bytes.is_empty() && self.bytes.len() < HEADER
    }

    /// The list of addresses is blank although chunks follow it.
    pub fn header_wiped(&self) -> bool {
        // Emptying a chunk clears its address and dates it. The game does that when
        // the last animal leaves, so there a blank list alone proves nothing.
        let proof = if self.kind == Kind::Terrain { SECTOR } else { HEADER };
        self.bytes.len() > HEADER + 5 && self.bytes[..proof].iter().all(|b| *b == 0)
    }

    fn word(&self, at: usize) -> u32 {
        self.bytes.get(at..at + 4).map_or(0, |b| u32::from_be_bytes(b.try_into().expect("four bytes")))
    }

    pub fn timestamp(&self, index: usize) -> u32 {
        self.word(SECTOR + index * 4)
    }

    /// First sector and number of sectors. `None` when there is no such chunk.
    pub fn address(&self, index: usize) -> Option<(usize, usize)> {
        let word = self.word(index * 4);
        let (sector, mut count) = ((word >> 8) as usize, (word & 0xff) as usize);
        if word == 0 {
            return None;
        }
        if count == 255 {
            // Forge and Spigot used this to mean "255 or more" before `.mcc` files.
            let length = sector.checked_mul(SECTOR).map_or(0, |start| self.word(start) as usize);
            count = count.max(length.saturating_add(4).div_ceil(SECTOR));
        }
        Some((sector, count))
    }

    /// Whether the chunk lives in its own `.mcc` file.
    pub fn is_external(&self, index: usize) -> bool {
        let label =
            self.address(index).and_then(|(sector, _)| self.bytes.get(sector.checked_mul(SECTOR)? + 4));
        label.is_some_and(|scheme| scheme & EXTERNAL != 0)
    }

    pub(crate) fn stored(&self, index: usize, external: &External) -> Option<Result<Stored<'a>, Fault>> {
        let (sector, count) = self.address(index)?;
        Some(self.stored_at(sector, count, self.pos.chunk(index), external))
    }

    fn stored_at(
        &self,
        sector: usize,
        count: usize,
        pos: ChunkPos,
        external: &External,
    ) -> Result<Stored<'a>, Fault> {
        if sector < 2 {
            return Err(Fault::PointsIntoHeader);
        }
        let Some(room) = self.room(sector) else {
            return Err(Fault::PastEnd);
        };
        let length = u32::from_be_bytes(room[..4].try_into().expect("four bytes")) as usize;
        if length == 0 {
            return Err(Fault::Blank);
        }
        let scheme = room[4];
        if scheme & EXTERNAL != 0 {
            let data = external(pos).ok_or(Fault::ExternalMissing)?;
            return Ok(Stored { scheme: scheme & !EXTERNAL, data: Cow::Owned(data), external: true });
        }
        if length.saturating_add(4) > count.saturating_mul(SECTOR) {
            return Err(Fault::TooLong);
        }
        // The last chunk may lack its padding: that is harmless.
        let data = room.get(5..length + 4).ok_or(Fault::PastEnd)?;
        Ok(Stored { scheme, data: Cow::Borrowed(data), external: false })
    }

    /// Everything from a sector on, starting with a label of five bytes.
    pub(crate) fn room(&self, sector: usize) -> Option<&'a [u8]> {
        // Addresses reach further than 32 bits can count, as in a browser.
        self.bytes.get(sector.checked_mul(SECTOR)?..).filter(|room| room.len() >= 5)
    }

    /// Reads one chunk through and through. `None` when the slot is empty.
    pub fn look(&self, index: usize, external: &External) -> Option<Look<'a>> {
        let stored = match self.stored(index, external)? {
            Ok(stored) => stored,
            Err(fault) => return Some(Look::Broken { fault }),
        };
        let Some(decoded) = codec::decode(stored.scheme, &stored.data).filter(|d| !d.too_big) else {
            return Some(Look::Unknown { stored });
        };
        Some(match self.judge(&decoded, Some(self.pos.chunk(index))) {
            Ok(Some(facts)) => Look::Fine { stored, facts },
            Ok(None) => Look::Unknown { stored },
            Err(fault) => Look::Broken { fault },
        })
    }

    /// `None` when the data is sound but does not look like any chunk we know: a
    /// mod or a later version may well understand it.
    fn judge(&self, decoded: &Decoded, expected: Option<ChunkPos>) -> Result<Option<Facts>, Fault> {
        let facts = match Facts::read(&decoded.data, self.kind) {
            Ok(facts) => facts,
            Err(_) if decoded.clean => return Err(Fault::NotAChunk),
            Err(_) => return Err(Fault::Garbled),
        };
        if let (Some(actual), Some(expected)) = (facts.pos, expected)
            && actual != expected
        {
            return Err(Fault::Misplaced { belongs: actual });
        }
        let known = facts.has_content && (facts.pos.is_some() || self.kind == Kind::Poi);
        match (decoded.clean, known) {
            (true, _) => Ok(known.then_some(facts)),
            (false, true) => Err(Fault::BadChecksum),
            (false, false) => Err(Fault::Garbled),
        }
    }

    /// Looks for chunks in every sector that `used` does not cover.
    ///
    /// Region files are never compacted, so they keep old copies of chunks, and
    /// everything is still there when only the header is lost. Chunks from `poi`
    /// files do not say where they belong and cannot be found this way.
    pub fn strays(&self, used: &[(usize, usize)], external: &External) -> Strays<'a> {
        let sectors = self.bytes.len().div_ceil(SECTOR);
        let mut free = vec![true; sectors];
        for (start, count) in used {
            free[(*start).min(sectors)..start.saturating_add(*count).min(sectors)].fill(false);
        }
        let mut found = Strays::default();
        let mut sector = 2;
        while sector < sectors {
            let next = if free[sector] { self.stray_at(sector, external, &mut found) } else { None };
            let start = sector * SECTOR;
            let content = &self.bytes[start..self.bytes.len().min(start + SECTOR)];
            if free[sector] && content.iter().all(|byte| *byte == 0) {
                found.blank.push(sector);
            }
            sector += next.unwrap_or(1);
        }
        found
    }

    /// Gives the number of sectors to skip when there was a complete chunk.
    fn stray_at(&self, sector: usize, external: &External, found: &mut Strays<'a>) -> Option<usize> {
        let room = self.room(sector)?;
        if room[4] == codec::CUSTOM && names_a_mod(room) {
            found.foreign += 1;
            return None;
        }
        // Cheap test first: most free sectors hold the middle of something.
        let plausible = match *room.get(4)? {
            codec::GZIP => room.get(5..7)? == [0x1f, 0x8b],
            codec::ZLIB => {
                let header = u16::from_be_bytes(room.get(5..7)?.try_into().ok()?);
                room[5] & 0x0f == 8 && header % 31 == 0
            }
            codec::NONE => *room.get(5)? == crate::nbt::COMPOUND,
            codec::LZ4 => room.get(5..13)? == b"LZ4Block",
            _ => false,
        };
        if !plausible {
            return None;
        }
        // The position does not matter: `.mcc` stubs are ruled out just above.
        let stored = self.stored_at(sector, usize::MAX / SECTOR, ChunkPos::new(0, 0), external).ok();
        let data = stored.as_ref().map_or(&room[5..], |stored| &stored.data);
        let decoded = codec::decode(room[4], data).filter(|decoded| !decoded.too_big)?;
        match (stored, self.judge(&decoded, None)) {
            (_, Ok(None)) => None,
            (Some(stored), Ok(Some(facts))) => {
                let pos = facts.pos.filter(|pos| pos.region() == self.pos)?;
                let sectors = stored.sectors();
                found.complete.push(Stray { pos, sector, stored, last_update: facts.last_update });
                Some(sectors)
            }
            _ => {
                let pos = salvage::position(&decoded.data).filter(|pos| pos.region() == self.pos)?;
                found.damaged.push((pos, sector));
                None
            }
        }
    }
}

/// Whether a chunk of the custom type starts here: its data opens with the name of
/// the compression, such as `some_mod:zstd`.
fn names_a_mod(room: &[u8]) -> bool {
    let length = u32::from_be_bytes(room[..4].try_into().expect("four bytes")) as usize;
    let name =
        room.get(5..7).and_then(|len| room.get(7..)?.get(..u16::from_be_bytes([len[0], len[1]]).into()));
    length.saturating_add(4) <= room.len()
        && name.is_some_and(|name| {
            name.contains(&b':') && name.iter().all(|b| b.is_ascii_alphanumeric() || b"_-./:".contains(b))
        })
}

/// Assembles a new region file, compact and in order.
pub struct Builder<'a> {
    pos: RegionPos,
    slots: Vec<Option<(Stored<'a>, u32)>>,
    loose: Vec<Stored<'a>>,
}

/// A finished region file.
pub struct Built {
    /// Empty when there is no chunk left.
    pub bytes: Vec<u8>,
    /// `.mcc` files that must exist next to it, with their content.
    pub external: Vec<(ChunkPos, Vec<u8>)>,
}

impl<'a> Builder<'a> {
    pub fn new(pos: RegionPos) -> Self {
        Self { pos, slots: vec![None; CHUNKS], loose: Vec::new() }
    }

    pub fn set(&mut self, index: usize, stored: Stored<'a>, timestamp: u32) {
        self.slots[index] = Some((stored, timestamp));
    }

    /// Keeps a chunk in the file without listing it, as it was. The game ignores
    /// it, and will write over it one day.
    pub fn set_loose(&mut self, stored: Stored<'a>) {
        // A `.mcc` file stays where it is without any help.
        if !stored.external {
            self.loose.push(stored);
        }
    }

    pub fn build(self) -> Built {
        let mut external = Vec::new();
        if self.slots.iter().all(Option::is_none) && self.loose.is_empty() {
            return Built { bytes: Vec::new(), external };
        }
        let mut bytes = vec![0; HEADER];
        for (index, slot) in self.slots.into_iter().enumerate() {
            let Some((stored, timestamp)) = slot else {
                continue;
            };
            let sector = bytes.len() / SECTOR;
            // Chunks over 1 MiB go to their own file, except in worlds from the
            // days when they stayed inline.
            let outside = stored.external;
            stored.write(&mut bytes);
            let count = (bytes.len() / SECTOR - sector).min(255);
            let address = (sector as u32) << 8 | count as u32;
            bytes[index * 4..][..4].copy_from_slice(&address.to_be_bytes());
            bytes[SECTOR + index * 4..][..4].copy_from_slice(&timestamp.to_be_bytes());
            if outside {
                external.push((self.pos.chunk(index), stored.data.into_owned()));
            }
        }
        self.loose.iter().for_each(|stored| stored.write(&mut bytes));
        Built { bytes, external }
    }
}

impl Stored<'_> {
    fn write(&self, bytes: &mut Vec<u8>) {
        let (scheme, body): (u8, &[u8]) =
            if self.external { (self.scheme | EXTERNAL, &[]) } else { (self.scheme, &self.data) };
        bytes.extend((body.len() as u32 + 1).to_be_bytes());
        bytes.push(scheme);
        bytes.extend_from_slice(body);
        bytes.resize(bytes.len().next_multiple_of(SECTOR), 0);
    }

    /// Room it takes in a region file. The header may say otherwise.
    pub fn sectors(&self) -> usize {
        if self.external { 1 } else { (self.data.len() + 5).div_ceil(SECTOR) }
    }

    pub fn into_owned(self) -> Stored<'static> {
        Stored { scheme: self.scheme, data: Cow::Owned(self.data.into_owned()), external: self.external }
    }

    /// Freshly compressed chunk data.
    pub fn compress(nbt: &[u8]) -> Stored<'static> {
        let data = codec::deflate(nbt);
        let external = data.len() + 5 > 255 * SECTOR;
        Stored { scheme: codec::ZLIB, data: Cow::Owned(data), external }
    }
}
