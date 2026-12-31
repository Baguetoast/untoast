//! Region files (`.mca`): 1024 chunks behind an 8 KiB header.

use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::chunk::{Facts, Kind};
use crate::codec;
use crate::pos::{CHUNKS, ChunkPos, RegionPos};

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
    /// A compression type nobody uses.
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
            Self::BadCompression { id } => write!(f, "compression type {id} does not exist"),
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
    /// Compressed by a mod in a way we cannot read. Left alone.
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
        self.bytes.len() > HEADER + 5 && self.bytes[..SECTOR].iter().all(|b| *b == 0)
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
            count = count.max((self.word(sector * SECTOR) as usize).saturating_add(4).div_ceil(SECTOR));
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
        let start = sector * SECTOR;
        let Some(room) = self.bytes.get(start..).filter(|rest| rest.len() >= 5) else {
            return Err(Fault::PastEnd);
        };
        let length = self.word(start) as usize;
        if length == 0 {
            return Err(Fault::Blank);
        }
        let scheme = room[4];
        if scheme & EXTERNAL != 0 {
            let data = external(pos).ok_or(Fault::ExternalMissing)?;
            return Ok(Stored { scheme: scheme & !EXTERNAL, data: Cow::Owned(data), external: true });
        }
        if length.saturating_add(4) > count * SECTOR {
            return Err(Fault::TooLong);
        }
        // The last chunk may lack its padding: that is harmless.
        let data = room.get(5..length + 4).ok_or(Fault::PastEnd)?;
        Ok(Stored { scheme, data: Cow::Borrowed(data), external: false })
    }

    /// Reads one chunk through and through. `None` when the slot is empty.
    pub fn look(&self, index: usize, external: &External) -> Option<Look<'a>> {
        let stored = match self.stored(index, external)? {
            Ok(stored) => stored,
            Err(fault) => return Some(Look::Broken { fault }),
        };
        if stored.scheme == codec::CUSTOM {
            return Some(Look::Unknown { stored });
        }
        Some(match self.judge(&stored, Some(self.pos.chunk(index))) {
            Ok(facts) => Look::Fine { stored, facts },
            Err(fault) => Look::Broken { fault },
        })
    }

    fn judge(&self, stored: &Stored, expected: Option<ChunkPos>) -> Result<Facts, Fault> {
        let id = stored.scheme;
        let decoded = codec::decode(id, &stored.data).ok_or(Fault::BadCompression { id })?;
        let facts = match Facts::read(&decoded.data, self.kind) {
            Ok(facts) => facts,
            Err(_) if decoded.clean => return Err(Fault::NotAChunk),
            Err(_) => return Err(Fault::Garbled),
        };
        match (facts.pos, expected) {
            (Some(actual), Some(expected)) if actual != expected => Err(Fault::Misplaced { belongs: actual }),
            (None, _) if self.kind != Kind::Poi => Err(Fault::NotAChunk),
            _ if !facts.has_content => Err(Fault::NotAChunk),
            _ if !decoded.clean => Err(Fault::BadChecksum),
            _ => Ok(facts),
        }
    }

    /// Looks for complete chunks in every sector that `used` does not cover.
    ///
    /// Region files are never compacted, so they keep old copies of chunks, and
    /// everything is still there when only the header is lost. Chunks from `poi`
    /// files do not say where they belong and cannot be found this way.
    pub fn strays(&self, used: &[(usize, usize)], external: &External) -> Vec<Stray<'a>> {
        let sectors = self.bytes.len().div_ceil(SECTOR);
        let mut free = vec![true; sectors];
        for (start, count) in used {
            free[(*start).min(sectors)..start.saturating_add(*count).min(sectors)].fill(false);
        }
        let mut found = Vec::new();
        let mut sector = 2;
        while sector < sectors {
            let stray = if free[sector] { self.stray_at(sector, external) } else { None };
            sector += match stray {
                Some(stray) => {
                    let sectors = stray.stored.sectors();
                    found.push(stray);
                    sectors
                }
                None => 1,
            };
        }
        found
    }

    fn stray_at(&self, sector: usize, external: &External) -> Option<Stray<'a>> {
        let room = self.bytes.get(sector * SECTOR..)?;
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
        let stored = self.stored_at(sector, usize::MAX / SECTOR, ChunkPos::new(0, 0), external).ok()?;
        let facts = self.judge(&stored, None).ok()?;
        let pos = facts.pos.filter(|pos| pos.region() == self.pos)?;
        Some(Stray { pos, sector, stored, last_update: facts.last_update })
    }
}

/// Assembles a new region file, compact and in order.
pub struct Builder<'a> {
    pos: RegionPos,
    slots: Vec<Option<(Stored<'a>, u32)>>,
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
        Self { pos, slots: vec![None; CHUNKS] }
    }

    pub fn set(&mut self, index: usize, stored: Stored<'a>, timestamp: u32) {
        self.slots[index] = Some((stored, timestamp));
    }

    pub fn clear(&mut self, index: usize) {
        self.slots[index] = None;
    }

    pub fn build(self) -> Built {
        let mut external = Vec::new();
        if self.slots.iter().all(Option::is_none) {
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
            let (scheme, body): (u8, &[u8]) =
                if outside { (stored.scheme | EXTERNAL, &[]) } else { (stored.scheme, &stored.data) };
            bytes.extend((body.len() as u32 + 1).to_be_bytes());
            bytes.push(scheme);
            bytes.extend_from_slice(body);
            bytes.resize(bytes.len().next_multiple_of(SECTOR), 0);

            let count = (bytes.len() / SECTOR - sector).min(255);
            let address = (sector as u32) << 8 | count as u32;
            bytes[index * 4..][..4].copy_from_slice(&address.to_be_bytes());
            bytes[SECTOR + index * 4..][..4].copy_from_slice(&timestamp.to_be_bytes());
            if outside {
                external.push((self.pos.chunk(index), stored.data.into_owned()));
            }
        }
        Built { bytes, external }
    }
}

impl Stored<'_> {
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
