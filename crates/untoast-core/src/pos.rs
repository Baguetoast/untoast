//! Chunk and region coordinates.

use serde::{Deserialize, Serialize};

/// Chunks in a region file: 32 by 32.
pub const CHUNKS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ChunkPos {
    pub x: i32,
    pub z: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RegionPos {
    pub x: i32,
    pub z: i32,
}

impl ChunkPos {
    pub const fn new(x: i32, z: i32) -> Self {
        Self { x, z }
    }

    pub const fn region(self) -> RegionPos {
        RegionPos { x: self.x >> 5, z: self.z >> 5 }
    }

    /// Position of this chunk in the header of its region file.
    pub const fn index(self) -> usize {
        ((self.x & 31) + (self.z & 31) * 32) as usize
    }
}

impl RegionPos {
    pub const fn new(x: i32, z: i32) -> Self {
        Self { x, z }
    }

    pub const fn chunk(self, index: usize) -> ChunkPos {
        ChunkPos {
            x: self.x.wrapping_mul(32).wrapping_add((index % 32) as i32),
            z: self.z.wrapping_mul(32).wrapping_add((index / 32) as i32),
        }
    }

    /// Reads `r.<x>.<z>.mca`.
    pub fn from_file_name(name: &str) -> Option<Self> {
        let (x, z) = name.strip_prefix("r.")?.strip_suffix(".mca")?.split_once('.')?;
        Some(Self { x: x.parse().ok()?, z: z.parse().ok()? })
    }

    pub fn file_name(self) -> String {
        format!("r.{}.{}.mca", self.x, self.z)
    }
}

/// Name of the file that holds a chunk too big for its region file.
pub fn external_file_name(pos: ChunkPos) -> String {
    format!("c.{}.{}.mcc", pos.x, pos.z)
}

/// A set of chunks inside one region. In JSON it is a string of 256 hexadecimal
/// digits, two for each group of eight chunks, the first chunk being the lowest
/// bit: JavaScript has no whole numbers of 64 bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct ChunkSet([u64; 16]);

impl From<ChunkSet> for String {
    fn from(set: ChunkSet) -> Self {
        set.0.iter().flat_map(|word| word.to_le_bytes()).map(|byte| format!("{byte:02x}")).collect()
    }
}

impl TryFrom<String> for ChunkSet {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        const WRONG: &str = "a set of chunks is 256 hexadecimal digits";
        if text.len() != CHUNKS / 4 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(WRONG);
        }
        let mut set = Self::default();
        for (i, pair) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let pair = std::str::from_utf8(pair).map_err(|_| WRONG)?;
            let byte = u8::from_str_radix(pair, 16).map_err(|_| WRONG)?;
            set.0[i / 8] |= u64::from(byte) << (i % 8 * 8);
        }
        Ok(set)
    }
}

impl ChunkSet {
    pub fn insert(&mut self, index: usize) {
        self.0[index / 64] |= 1 << (index % 64);
    }

    pub fn contains(&self, index: usize) -> bool {
        self.0[index / 64] >> (index % 64) & 1 == 1
    }

    pub fn len(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..CHUNKS).filter(|i| self.contains(*i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_go_through_text() {
        let mut set = ChunkSet::default();
        for index in [0, 9, 63, 64, 1023] {
            set.insert(index);
        }
        let text = String::from(set);
        assert!(text.starts_with("0102") && text.ends_with("80") && text.len() == 256, "{text}");
        assert_eq!(ChunkSet::try_from(text), Ok(set));
        assert!(ChunkSet::try_from("+1".repeat(128)).is_err());
        assert!(ChunkSet::try_from("ff".to_owned()).is_err());
    }

    #[test]
    fn negative_chunks_land_in_the_right_region() {
        let pos = ChunkPos::new(-1, -33);
        assert_eq!(pos.region(), RegionPos::new(-1, -2));
        assert_eq!(pos.region().chunk(pos.index()), pos);
    }

    #[test]
    fn file_names() {
        assert_eq!(RegionPos::from_file_name("r.-12.3.mca"), Some(RegionPos::new(-12, 3)));
        for bad in ["r.1.mca", "r.a.2.mca", "r.1.2.mcr", "r.1.2.mca.bak", "1.2.mca"] {
            assert_eq!(RegionPos::from_file_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn sets() {
        let mut set = ChunkSet::default();
        assert!(set.is_empty());
        set.insert(0);
        set.insert(1023);
        assert_eq!(set.iter().collect::<Vec<_>>(), [0, 1023]);
        assert_eq!(set.len(), 2);
    }
}
