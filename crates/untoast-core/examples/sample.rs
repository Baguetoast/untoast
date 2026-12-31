//! Bakes the damaged world that the web page offers to try.
//!
//! cargo run --release --example sample -- <folder>

use std::fs;
use std::path::Path;

use untoast_core::pos::CHUNKS;
use untoast_core::region::Builder;
use untoast_core::testkit::{Chunk, entities, file, level};
use untoast_core::{ChunkPos, RegionPos};

const SECOND: i64 = 20;

/// Where players went: from, to, minutes spent along the way.
const WALKS: [(f64, f64, f64, f64, i64); 9] = [
    (0., 0., 0., 0., 2400),
    (0., 0., 22., -9., 35),
    (22., -9., 34., -22., 12),
    (22., -9., 30., 6., 300),
    (0., 0., -18., 12., 25),
    (-18., 12., -33., 9., 8),
    (-18., 12., -20., 30., 90),
    (0., 0., -7., -26., 15),
    (-7., -26., 8., -36., 5),
];

fn minutes(x: i32, z: i32) -> i64 {
    let (x, z) = (x as f64, z as f64);
    let one = |(ax, az, bx, bz, minutes): (f64, f64, f64, f64, i64)| {
        let (dx, dz) = (bx - ax, bz - az);
        let length = dx * dx + dz * dz;
        let t = if length == 0. { 1. } else { (((x - ax) * dx + (z - az) * dz) / length).clamp(0., 1.) };
        let off = (x - ax - t * dx).hypot(z - az - t * dz);
        // The end of a walk is where people settle.
        let here = off / (1.5 + 4. * t * t);
        if here > 1.6 { 0. } else { minutes as f64 * (0.03 + t * t) * (-2.2 * here * here).exp() }
    };
    WALKS.into_iter().map(one).fold(0., f64::max).ceil() as i64
}

/// The game generates well beyond what players see.
fn generated(x: i32, z: i32) -> bool {
    let near =
        |r: i32| (-r..=r).step_by(3).any(|dz| (-r..=r).step_by(3).any(|dx| minutes(x + dx, z + dz) > 0));
    let chance = (x.wrapping_mul(73_856_093) ^ z.wrapping_mul(19_349_663)).wrapping_mul(83_492_791) >> 16;
    near(9) && (near(6) || chance.rem_euclid(8) > 1)
}

fn main() {
    let folder = std::env::args().nth(1).expect("give a folder");
    let world = Path::new(&folder).join("Toasted World");
    let overworld = world.join("dimensions/minecraft/overworld");
    fs::create_dir_all(overworld.join("region")).unwrap();
    fs::create_dir_all(overworld.join("entities")).unwrap();
    fs::write(world.join("level.dat"), level("Toasted World")).unwrap();

    for (rx, rz) in (-2..2).flat_map(|z| (-2..2).map(move |x| (x, z))) {
        let pos = RegionPos::new(rx, rz);
        let mut builder = Builder::new(pos);
        for index in 0..CHUNKS {
            let ChunkPos { x, z } = pos.chunk(index);
            if !generated(x, z) {
                continue;
            }
            // Home and the big base are built up, so that something can be lost there.
            let built = minutes(x, z) > 60;
            let chunk = Chunk { sections: if built { 5 } else { 1 }, plain: !built, ..Chunk::new(x, z) };
            builder.set(index, chunk.inhabited(minutes(x, z) * 60 * SECOND).stored(), 1_790_000_000);
        }
        let mut bytes = builder.build().bytes;
        if bytes.is_empty() {
            continue;
        }
        toast(&mut bytes, pos);
        fs::write(overworld.join("region").join(pos.file_name()), bytes).unwrap();
    }
    let cow = ChunkPos::new(-31, -14);
    let bytes = file(cow.region(), [(cow, entities(cow, Some("Lost but loved")))]);
    fs::write(overworld.join("entities").join(cow.region().file_name()), bytes).unwrap();
}

/// What a crash and a tired disk do to a file.
fn toast(bytes: &mut Vec<u8>, region: RegionPos) {
    let place = |bytes: &[u8], x: i32, z: i32| {
        let at = ChunkPos::new(x, z).index() * 4;
        (at, u32::from_be_bytes([0, bytes[at], bytes[at + 1], bytes[at + 2]]) as usize * 4096)
    };
    let inside = |(x, z): &(i32, i32)| ChunkPos::new(*x, *z).region() == region;
    // Saved again in another place, then the new copy was never finished.
    for (x, z) in [(1, 1), (2, 1), (28, 4), (-19, 27)].into_iter().filter(inside) {
        let (at, old) = place(bytes, x, z);
        let new = bytes.len();
        let sectors = bytes[at + 3] as usize;
        bytes.extend(vec![0; sectors * 4096]);
        let copy: Vec<u8> = bytes[old..old + 1000].to_vec();
        bytes[new..new + 1000].copy_from_slice(&copy);
        bytes[at..at + 3].copy_from_slice(&((new / 4096) as u32).to_be_bytes()[1..]);
    }
    // A bad sector in the middle of the data.
    for (x, z) in [(-1, 2), (30, 5), (29, 6)].into_iter().filter(inside) {
        let (_, start) = place(bytes, x, z);
        bytes[start + 8000..start + 8600].fill(0xA5);
    }
    // Written over from the very start.
    for (x, z) in [(3, -2), (4, -2)].into_iter().filter(inside) {
        let (at, start) = place(bytes, x, z);
        let end = start + bytes[at + 3] as usize * 4096;
        bytes[start..end].fill(0);
    }
}
