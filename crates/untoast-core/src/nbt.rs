//! Just enough NBT: a reader that walks the data without building a tree, and a
//! small writer. Names are compared as raw bytes, so Java's odd UTF-8 is fine.

use std::fmt;

pub const END: u8 = 0;
pub const BYTE: u8 = 1;
pub const SHORT: u8 = 2;
pub const INT: u8 = 3;
pub const LONG: u8 = 4;
pub const FLOAT: u8 = 5;
pub const DOUBLE: u8 = 6;
pub const BYTE_ARRAY: u8 = 7;
pub const STRING: u8 = 8;
pub const LIST: u8 = 9;
pub const COMPOUND: u8 = 10;
pub const INT_ARRAY: u8 = 11;
pub const LONG_ARRAY: u8 = 12;

/// Minecraft refuses anything deeper.
const MAX_DEPTH: u16 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NbtError {
    /// The data stops in the middle of a value.
    Ends,
    /// A tag type that does not exist.
    BadTag(u8),
    /// A negative or absurd length.
    BadLength,
    TooDeep,
    /// The file does not start with a compound.
    NotCompound,
}

impl fmt::Display for NbtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ends => f.write_str("the data stops too early"),
            Self::BadTag(tag) => write!(f, "tag type {tag} does not exist"),
            Self::BadLength => f.write_str("impossible length"),
            Self::TooDeep => f.write_str("nested too deeply"),
            Self::NotCompound => f.write_str("does not start with a compound"),
        }
    }
}

impl std::error::Error for NbtError {}

type Result<T> = std::result::Result<T, NbtError>;

#[derive(Clone)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    depth: u16,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0, depth: 0 }
    }

    /// Opens the root compound, ready for [`Reader::entries`].
    pub fn root(buf: &'a [u8]) -> Result<Self> {
        let mut reader = Self::new(buf);
        if reader.u8()? != COMPOUND {
            return Err(NbtError::NotCompound);
        }
        reader.string()?;
        Ok(reader)
    }

    pub fn position(&self) -> usize {
        self.pos
    }

    pub fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or(NbtError::BadLength)?;
        let slice = self.buf.get(self.pos..end).ok_or(NbtError::Ends)?;
        self.pos = end;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.bytes(N)?.try_into().expect("length was just checked"))
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    pub fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.array()?))
    }

    pub fn string(&mut self) -> Result<&'a [u8]> {
        let len = u16::from_be_bytes(self.array()?);
        self.bytes(len as usize)
    }

    fn length(&mut self) -> Result<usize> {
        usize::try_from(self.i32()?).map_err(|_| NbtError::BadLength)
    }

    /// Any whole number, whatever its width. Other tags are skipped.
    pub fn integer(&mut self, tag: u8) -> Result<Option<i64>> {
        Ok(Some(match tag {
            BYTE => self.u8()? as i8 as i64,
            SHORT => i16::from_be_bytes(self.array()?) as i64,
            INT => self.i32()? as i64,
            LONG => self.i64()?,
            _ => {
                self.skip(tag)?;
                return Ok(None);
            }
        }))
    }

    /// An int array, as an iterator. Other tags are skipped and give nothing.
    pub fn int_array(&mut self, tag: u8) -> Result<impl ExactSizeIterator<Item = i32> + use<'a>> {
        let raw = if tag == INT_ARRAY {
            let len = self.length()?;
            self.bytes(len.checked_mul(4).ok_or(NbtError::BadLength)?)?
        } else {
            self.skip(tag)?;
            &[]
        };
        Ok(raw.as_chunks().0.iter().map(|four| i32::from_be_bytes(*four)))
    }

    /// A long array, as an iterator. Other tags are skipped and give nothing.
    pub fn long_array(&mut self, tag: u8) -> Result<impl ExactSizeIterator<Item = i64> + use<'a>> {
        let raw = if tag == LONG_ARRAY {
            let len = self.length()?;
            self.bytes(len.checked_mul(8).ok_or(NbtError::BadLength)?)?
        } else {
            self.skip(tag)?;
            &[]
        };
        Ok(raw.as_chunks().0.iter().map(|eight| i64::from_be_bytes(*eight)))
    }

    /// Element type and count of a list whose tag was just read.
    pub fn list(&mut self) -> Result<(u8, usize)> {
        let tag = self.u8()?;
        let len = self.length()?;
        if tag > LONG_ARRAY || (tag == END && len > 0) {
            return Err(NbtError::BadTag(tag));
        }
        Ok((tag, len))
    }

    /// Next entry of the current compound: its name and tag, or `None` at the end.
    pub fn entry(&mut self) -> Result<Option<(&'a [u8], u8)>> {
        let tag = self.u8()?;
        if tag == END {
            return Ok(None);
        }
        if tag > LONG_ARRAY {
            return Err(NbtError::BadTag(tag));
        }
        Ok(Some((self.string()?, tag)))
    }

    /// Runs `f` on every entry of the current compound. `f` must consume the value.
    pub fn entries(&mut self, mut f: impl FnMut(&'a [u8], u8, &mut Self) -> Result<()>) -> Result<()> {
        self.deeper(|reader| {
            while let Some((name, tag)) = reader.entry()? {
                f(name, tag, reader)?;
            }
            Ok(())
        })
    }

    /// Runs `f` on every compound of a list. Lists of anything else are skipped.
    pub fn compounds(&mut self, tag: u8, mut f: impl FnMut(&mut Self) -> Result<()>) -> Result<()> {
        if tag != LIST {
            return self.skip(tag);
        }
        let (inner, len) = self.list()?;
        self.deeper(|reader| {
            for _ in 0..len {
                if inner == COMPOUND { f(reader)? } else { reader.skip(inner)? }
            }
            Ok(())
        })
    }

    fn deeper(&mut self, f: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        if self.depth == MAX_DEPTH {
            return Err(NbtError::TooDeep);
        }
        self.depth += 1;
        f(self)?;
        self.depth -= 1;
        Ok(())
    }

    /// Walks over a value, checking it on the way.
    pub fn skip(&mut self, tag: u8) -> Result<()> {
        let width = match tag {
            BYTE => 1,
            SHORT => 2,
            INT | FLOAT => 4,
            LONG | DOUBLE => 8,
            STRING => return self.string().map(drop),
            BYTE_ARRAY | INT_ARRAY | LONG_ARRAY => {
                let len = self.length()?;
                let width = match tag {
                    BYTE_ARRAY => 1,
                    INT_ARRAY => 4,
                    _ => 8,
                };
                return self.bytes(len.checked_mul(width).ok_or(NbtError::BadLength)?).map(drop);
            }
            LIST => {
                let (inner, len) = self.list()?;
                return self.deeper(|reader| (0..len).try_for_each(|_| reader.skip(inner)));
            }
            COMPOUND => return self.entries(|_, tag, reader| reader.skip(tag)),
            _ => return Err(NbtError::BadTag(tag)),
        };
        self.bytes(width).map(drop)
    }
}

/// Checks that `buf` holds one complete compound. Bytes after it are ignored, as
/// Minecraft does.
pub fn validate(buf: &[u8]) -> Result<()> {
    length(buf).map(drop)
}

/// Bytes taken by the complete compound that `buf` starts with.
pub fn length(buf: &[u8]) -> Result<usize> {
    let mut reader = Reader::root(buf)?;
    reader.skip(COMPOUND)?;
    Ok(reader.position())
}

/// Writes NBT. The caller keeps track of what is open.
#[derive(Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Starts a file: an unnamed root compound.
    pub fn root() -> Self {
        Self { buf: vec![COMPOUND, 0, 0] }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.end();
        self.buf
    }

    fn text(&mut self, text: &[u8]) {
        self.buf.extend((text.len() as u16).to_be_bytes());
        self.buf.extend(text);
    }

    fn name(&mut self, tag: u8, name: &str) {
        self.buf.push(tag);
        self.text(name.as_bytes());
    }

    pub fn raw(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes);
    }

    pub fn end(&mut self) {
        self.buf.push(END);
    }

    pub fn byte(&mut self, name: &str, value: i8) {
        self.name(BYTE, name);
        self.buf.push(value as u8);
    }

    pub fn int(&mut self, name: &str, value: i32) {
        self.name(INT, name);
        self.buf.extend(value.to_be_bytes());
    }

    pub fn long(&mut self, name: &str, value: i64) {
        self.name(LONG, name);
        self.buf.extend(value.to_be_bytes());
    }

    pub fn string(&mut self, name: &str, value: &str) {
        self.name(STRING, name);
        self.text(value.as_bytes());
    }

    pub fn int_array(&mut self, name: &str, values: &[i32]) {
        self.name(INT_ARRAY, name);
        self.buf.extend((values.len() as i32).to_be_bytes());
        values.iter().for_each(|v| self.buf.extend(v.to_be_bytes()));
    }

    pub fn long_array(&mut self, name: &str, values: &[i64]) {
        self.name(LONG_ARRAY, name);
        self.buf.extend((values.len() as i32).to_be_bytes());
        values.iter().for_each(|v| self.buf.extend(v.to_be_bytes()));
    }

    /// Opens a compound; close it with [`Writer::end`].
    pub fn compound(&mut self, name: &str) {
        self.name(COMPOUND, name);
    }

    /// Starts a list of compounds; write `len` bodies, each closed with [`Writer::end`].
    pub fn compounds(&mut self, name: &str, len: usize) {
        self.name(LIST, name);
        self.buf.push(if len == 0 { END } else { COMPOUND });
        self.buf.extend((len as i32).to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let mut w = Writer::root();
        w.int("a", -5);
        w.compounds("list", 2);
        w.string("s", "hello");
        w.end();
        w.long_array("l", &[1, -2]);
        w.end();
        w.byte("b", 1);
        w.finish()
    }

    #[test]
    fn reads_what_it_writes() {
        let data = sample();
        validate(&data).unwrap();
        let mut seen = Vec::new();
        let mut reader = Reader::root(&data).unwrap();
        reader
            .entries(|name, tag, r| {
                seen.push((String::from_utf8_lossy(name).into_owned(), tag));
                r.skip(tag)
            })
            .unwrap();
        assert_eq!(seen, [("a".into(), INT), ("list".into(), LIST), ("b".into(), BYTE)]);
        assert_eq!(reader.position(), data.len());
    }

    #[test]
    fn every_cut_is_an_error_and_never_a_panic() {
        let data = sample();
        for cut in 0..data.len() {
            assert!(validate(&data[..cut]).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn refuses_absurd_input() {
        let mut deep = vec![COMPOUND, 0, 0];
        for _ in 0..600 {
            deep.extend([COMPOUND, 0, 0]);
        }
        assert_eq!(validate(&deep), Err(NbtError::TooDeep));

        let mut huge = vec![COMPOUND, 0, 0, LONG_ARRAY, 0, 0];
        huge.extend(i32::MAX.to_be_bytes());
        assert_eq!(validate(&huge), Err(NbtError::Ends));

        let mut negative = vec![COMPOUND, 0, 0, LIST, 0, 0, INT];
        negative.extend((-1i32).to_be_bytes());
        assert_eq!(validate(&negative), Err(NbtError::BadLength));
    }
}
