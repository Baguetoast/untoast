//! The ways Minecraft compresses a chunk.

use std::io::{Read, Write};

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};

pub const GZIP: u8 = 1;
pub const ZLIB: u8 = 2;
pub const NONE: u8 = 3;
pub const LZ4: u8 = 4;
/// A mod or a server brings its own compression. Not ours to judge.
pub const CUSTOM: u8 = 127;

/// Far above what Minecraft writes. Stops decompression bombs.
const MAX_OUTPUT: usize = 64 << 20;

/// What came out of the decompressor.
pub struct Decoded {
    pub data: Vec<u8>,
    /// False when the stream was cut, garbled, or failed its checksum. `data`
    /// then holds whatever came out before that.
    pub clean: bool,
    /// We gave up because of its size. Says nothing about its health.
    pub too_big: bool,
}

impl Decoded {
    /// `data` came out until something stopped it, unless `clean`.
    fn new(data: Vec<u8>, clean: bool) -> Self {
        Self { too_big: !clean && data.len() > MAX_OUTPUT, data, clean }
    }
}

/// Decompresses as much as possible. `None` for a scheme we do not know.
pub fn decode(scheme: u8, data: &[u8]) -> Option<Decoded> {
    Some(match scheme {
        GZIP => gunzip(data),
        ZLIB => inflate(data),
        NONE if data.len() > MAX_OUTPUT => Decoded { data: Vec::new(), clean: false, too_big: true },
        NONE => Decoded::new(data.to_vec(), true),
        LZ4 => lz4_blocks(data),
        _ => return None,
    })
}

/// Compresses a chunk the way the game does by default.
pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::with_capacity(data.len() / 6), Compression::default());
    encoder.write_all(data).expect("writing to memory");
    encoder.finish().expect("writing to memory")
}

fn inflate(data: &[u8]) -> Decoded {
    let fast = inflate_in_steps(data, 64 << 10);
    if fast.clean || fast.too_big {
        return fast;
    }
    // How much a failing step gives back is up to the library, so go again in
    // small ones to get every byte that precedes the damage.
    inflate_in_steps(data, 32)
}

fn inflate_in_steps(data: &[u8], step: usize) -> Decoded {
    let mut stream = Decompress::new(true);
    let mut out = Vec::with_capacity((data.len() * 8).clamp(4 << 10, 1 << 20));
    let mut chunk = vec![0; step];
    loop {
        let (read, written) = (stream.total_in(), stream.total_out());
        let input = &data[read as usize..];
        let status = stream.decompress(input, &mut chunk, FlushDecompress::None);
        // Even a failing step may have produced something first.
        let produced = (stream.total_out() - written) as usize;
        out.extend_from_slice(&chunk[..produced]);
        let Ok(status) = status else {
            return Decoded::new(out, false);
        };
        if status == Status::StreamEnd {
            return Decoded::new(out, true);
        }
        let stuck = produced == 0 && stream.total_in() == read;
        if stuck || out.len() > MAX_OUTPUT {
            return Decoded::new(out, false);
        }
    }
}

/// Region chunks and `.dat` files both use gzip, the first only in old worlds.
pub fn gunzip(data: &[u8]) -> Decoded {
    let mut decoder = flate2::bufread::GzDecoder::new(data);
    let mut out = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => return Decoded::new(out, true),
            Ok(n) if out.len() <= MAX_OUTPUT => out.extend_from_slice(&chunk[..n]),
            _ => return Decoded::new(out, false),
        }
    }
}

const LZ4_MAGIC: &[u8] = b"LZ4Block";
const LZ4_SEED: u32 = 0x9747_b28c;

/// The framing of lz4-java's `LZ4BlockOutputStream`, which is not the standard
/// LZ4 frame.
fn lz4_blocks(mut data: &[u8]) -> Decoded {
    let mut out = Vec::new();
    loop {
        match lz4_block(data, &mut out) {
            Some((_, true)) => return Decoded::new(out, true),
            Some((rest, false)) if out.len() <= MAX_OUTPUT => data = rest,
            _ => return Decoded::new(out, false),
        }
    }
}

/// Reads one block. Gives what follows it, and whether it was the last.
fn lz4_block<'a>(data: &'a [u8], out: &mut Vec<u8>) -> Option<(&'a [u8], bool)> {
    let rest = data.strip_prefix(LZ4_MAGIC)?;
    let (token, rest) = rest.split_first()?;
    let number = |at: usize| Some(u32::from_le_bytes(rest.get(at..at + 4)?.try_into().ok()?));
    let (packed, unpacked, checksum) = (number(0)? as usize, number(4)? as usize, number(8)?);
    let rest = &rest[12..];
    if unpacked == 0 {
        return Some((rest, true));
    }
    // lz4-java never writes blocks above 32 MiB.
    let body = rest.get(..packed).filter(|_| unpacked <= 32 << 20)?;
    let block = match token & 0xf0 {
        0x10 => body.to_vec(),
        0x20 => lz4_flex::block::decompress(body, unpacked).ok()?,
        _ => return None,
    };
    // lz4-java drops the top four bits of the checksum.
    let actual = twox_hash::XxHash32::oneshot(LZ4_SEED, &block) & 0x0fff_ffff;
    if block.len() != unpacked || actual != checksum {
        return None;
    }
    out.extend_from_slice(&block);
    Some((&rest[packed..], false))
}

/// Compresses like lz4-java does. Only the tests need it.
#[doc(hidden)]
pub fn lz4_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for block in data.chunks(64 << 10) {
        let packed = lz4_flex::block::compress(block);
        out.extend(LZ4_MAGIC);
        out.push(0x26);
        out.extend((packed.len() as u32).to_le_bytes());
        out.extend((block.len() as u32).to_le_bytes());
        out.extend((twox_hash::XxHash32::oneshot(LZ4_SEED, block) & 0x0fff_ffff).to_le_bytes());
        out.extend(packed);
    }
    out.extend(LZ4_MAGIC);
    out.push(0x16);
    out.extend([0; 12]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text() -> Vec<u8> {
        (0..200_000u32).flat_map(|i| (i.wrapping_mul(i) / 7).to_be_bytes()).collect()
    }

    #[test]
    fn every_scheme_round_trips() {
        let data = text();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&data).unwrap();
        for (scheme, packed) in [
            (GZIP, gz.finish().unwrap()),
            (ZLIB, deflate(&data)),
            (NONE, data.clone()),
            (LZ4, lz4_encode(&data)),
        ] {
            let decoded = decode(scheme, &packed).unwrap();
            assert!(decoded.clean, "scheme {scheme}");
            assert!(decoded.data == data, "scheme {scheme}");
        }
        assert!(decode(CUSTOM, &[]).is_none());
        assert!(decode(0, &[]).is_none());
    }

    #[test]
    fn a_cut_stream_still_gives_its_beginning() {
        let data = text();
        let packed = deflate(&data);
        let decoded = decode(ZLIB, &packed[..packed.len() / 2]).unwrap();
        assert!(!decoded.clean);
        assert!(decoded.data.len() > data.len() / 4, "only {} bytes", decoded.data.len());
        assert!(data.starts_with(&decoded.data));
    }

    #[test]
    fn a_wrong_checksum_is_noticed_and_loses_nothing() {
        let data = text();
        let mut packed = deflate(&data);
        *packed.last_mut().unwrap() ^= 0xff;
        let decoded = decode(ZLIB, &packed).unwrap();
        assert!(!decoded.clean);
        assert!(decoded.data == data, "{} of {}", decoded.data.len(), data.len());
    }

    #[test]
    fn too_big_is_not_the_same_as_damaged() {
        let data = vec![7; MAX_OUTPUT + (1 << 20)];
        for (scheme, packed) in [
            (ZLIB, deflate(&data)),
            (GZIP, crate::testkit::gzip(&data)),
            (LZ4, lz4_encode(&data)),
            (NONE, data),
        ] {
            let decoded = decode(scheme, &packed).unwrap();
            assert!(decoded.too_big && !decoded.clean, "scheme {scheme}");
        }
        assert!(!decode(ZLIB, &deflate(&text())[..900]).unwrap().too_big);
    }

    #[test]
    fn a_broken_lz4_block_is_noticed() {
        let mut packed = lz4_encode(&text());
        let middle = packed.len() / 2;
        packed[middle] ^= 0x55;
        assert!(!decode(LZ4, &packed).unwrap().clean);
    }
}
