//! Breaks region files in every way seen in the wild, then repairs them.

use untoast_core::chunk::{Facts, Kind};
use untoast_core::codec;
use untoast_core::region::{Fault, Region, SECTOR, Stored};
use untoast_core::repair::{Backup, Diagnosis, FileFault, Options, Remedy, Report, diagnose};
use untoast_core::testkit::{self, Chunk, NO_EXTERNAL};
use untoast_core::{ChunkPos, RegionPos};

const ORIGIN: RegionPos = RegionPos::new(0, 0);

fn look(bytes: &[u8]) -> Diagnosis<'_> {
    diagnose(Region::new(bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[], Options::default())
}

fn report(bytes: &[u8]) -> Report {
    look(bytes).report
}

fn repair(bytes: &[u8]) -> Vec<u8> {
    look(bytes).repair().expect("something to repair").bytes
}

fn chunks(n: i32) -> Vec<Chunk> {
    (0..n).map(|i| Chunk::new(i % 32, i / 32).inhabited(50)).collect()
}

/// Where the data of a chunk starts in the file.
fn offset(bytes: &[u8], index: usize) -> usize {
    Region::new(bytes, ORIGIN, Kind::Terrain).address(index).unwrap().0 * SECTOR
}

fn compressed(bytes: &[u8], index: usize) -> Vec<u8> {
    let start = offset(bytes, index);
    let len = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
    bytes[start + 4..start + 4 + len].to_vec()
}

#[test]
fn a_healthy_file_is_left_alone() {
    let bytes = testkit::terrain(&chunks(40));
    let diagnosis = look(&bytes);
    assert_eq!(diagnosis.report, Report { healthy: 40, ..Report::default() });
    assert!(diagnosis.repair().is_none());
    assert_eq!(report(&[]), Report::default());
}

#[test]
fn every_format_since_1_13_and_every_compression_is_understood() {
    for version in [1519, 2230, 2730, 2860, 3465, 4774] {
        for scheme in [codec::GZIP, codec::ZLIB, codec::NONE, codec::LZ4] {
            let bytes = testkit::terrain(&[Chunk::new(3, 4).version(version).scheme(scheme).inhabited(7)]);
            let diagnosis = look(&bytes);
            assert_eq!(diagnosis.report.healthy, 1, "version {version}, scheme {scheme}");
            assert_eq!(diagnosis.facts[&(3 + 4 * 32)].inhabited, Some(7));
        }
    }
}

#[test]
fn a_wiped_header_loses_nothing() {
    let original = testkit::terrain(&chunks(40));
    let mut bytes = original.clone();
    bytes[..SECTOR].fill(0);

    let found = report(&bytes);
    assert_eq!(found.fault, Some(FileFault::HeaderWiped));
    assert_eq!(found.problems.len(), 40);
    assert!(found.problems.iter().all(|p| p.remedy == Remedy::Found && p.fault.is_none()));

    assert_eq!(repair(&bytes), original);
}

#[test]
fn the_latest_copy_wins() {
    // Region files keep old copies of chunks around. Put a stale one last.
    let new = Chunk::new(0, 0).updated(900).inhabited(1);
    let old = Chunk::new(0, 0).updated(100).inhabited(1);
    let mut bytes = testkit::terrain(std::slice::from_ref(&new));
    bytes.extend_from_slice(&testkit::terrain(&[old])[2 * SECTOR..]);
    bytes[..SECTOR].fill(0);
    assert_eq!(repair(&bytes), testkit::terrain(&[new]));
}

#[test]
fn bad_addresses_are_put_right() {
    let original = testkit::terrain(&chunks(5));
    let mut bytes = original.clone();
    bytes[4..8].copy_from_slice(&[0xff, 0xff, 0xff, 1]);
    bytes[8..12].copy_from_slice(&[0, 0, 1, 1]);
    let (a, b): ([u8; 4], [u8; 4]) = (bytes[12..16].try_into().unwrap(), bytes[16..20].try_into().unwrap());
    bytes[12..16].copy_from_slice(&b);
    bytes[16..20].copy_from_slice(&a);

    let found = report(&bytes);
    assert_eq!(found.healthy, 1);
    let faults: Vec<_> = found.problems.iter().map(|p| p.fault.clone().unwrap()).collect();
    assert_eq!(
        faults,
        [
            Fault::PastEnd,
            Fault::PointsIntoHeader,
            Fault::Misplaced { belongs: ChunkPos::new(4, 0) },
            Fault::Misplaced { belongs: ChunkPos::new(3, 0) },
        ]
    );
    assert!(found.problems.iter().all(|p| p.remedy == Remedy::Found));
    assert_eq!(repair(&bytes), original);
}

#[test]
fn a_damaged_label_does_not_lose_the_chunk() {
    let original = testkit::terrain(&chunks(3));
    for (at, value) in [(0, 0x7f), (3, 0x01), (4, 0x09)] {
        let mut bytes = original.clone();
        let start = offset(&bytes, 1);
        bytes[start + at] = value;
        let found = report(&bytes);
        assert_eq!(found.problems.len(), 1, "byte {at}");
        assert_eq!(found.problems[0].remedy, Remedy::Found, "byte {at}: {:?}", found.problems[0]);
        let fixed = repair(&bytes);
        assert_eq!(report(&fixed).healthy, 3);
        assert_eq!(content(&fixed, 1), content(&original, 1));
    }
}

fn content(bytes: &[u8], index: usize) -> Vec<u8> {
    let raw = compressed(bytes, index);
    codec::decode(raw[0], &raw[1..]).unwrap().data
}

#[test]
fn half_a_chunk_is_better_than_none() {
    for version in [2230, 2730, 4774] {
        let all: Vec<_> = chunks(3).into_iter().map(|c| c.version(version)).collect();
        let original = testkit::terrain(&all);
        let mut bytes = original.clone();
        let start = offset(&bytes, 1);
        let middle = start + compressed(&bytes, 1).len() / 2;
        bytes[middle..start + compressed(&original, 1).len()].fill(0xff);

        let found = report(&bytes);
        assert_eq!(found.healthy, 2);
        assert_eq!(found.problems[0].fault, Some(Fault::Garbled));
        let Remedy::Partial { kept, out_of } = found.problems[0].remedy else {
            panic!("version {version}: {:?}", found.problems[0]);
        };
        assert_eq!(out_of, 24);
        assert!((8..20).contains(&kept), "version {version}: kept {kept}");

        let fixed = repair(&bytes);
        assert!(!report(&fixed).is_damaged());
        assert_eq!(compressed(&fixed, 0), compressed(&original, 0));
        let facts = Facts::read(&content(&fixed, 1), Kind::Terrain).unwrap();
        assert_eq!(facts.data_version, Some(version));
        assert_eq!(facts.inhabited, Some(50));

        // Every section kept is one that was really there.
        let (before, after) = (content(&original, 1), content(&fixed, 1));
        for section in
            after.windows(2048 + 7).filter(|w| w.starts_with(&[0, 0, 1, 0]) && w[4..7] == [0, 0, 0])
        {
            assert!(before.windows(section.len()).any(|w| w == section));
        }
    }
}

#[test]
fn without_salvage_a_garbled_chunk_is_lost() {
    let mut bytes = testkit::terrain(&chunks(2));
    let start = offset(&bytes, 1);
    let middle = start + compressed(&bytes, 1).len() / 2;
    bytes[middle..middle + 64].fill(0xaa);
    let options = Options { salvage: false, ..Options::default() };
    let diagnosis = diagnose(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[], options);
    assert_eq!(diagnosis.report.problems[0].remedy, Remedy::Lost);
    let fixed = diagnosis.repair().unwrap().bytes;
    assert_eq!(report(&fixed), Report { healthy: 1, ..Report::default() });
}

#[test]
fn a_blank_chunk_is_taken_from_the_first_backup_that_has_it() {
    let original = testkit::terrain(&chunks(3));
    let mut bytes = original.clone();
    let start = offset(&bytes, 1);
    let end = offset(&bytes, 2);
    bytes[start..end].fill(0);
    assert_eq!(report(&bytes).problems[0].fault, Some(Fault::Blank));
    assert_eq!(report(&bytes).problems[0].remedy, Remedy::Lost);

    let useless = testkit::terrain(&[Chunk::new(0, 0)]);
    let backups = [&useless, &bytes, &original]
        .map(|b| Backup { region: Region::new(b, ORIGIN, Kind::Terrain), external: NO_EXTERNAL });
    let diagnosis =
        diagnose(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &backups, Options::default());
    assert_eq!(diagnosis.report.problems[0].remedy, Remedy::Backup { number: 2 });
    assert_eq!(diagnosis.repair().unwrap().bytes, original);
}

#[test]
fn a_file_cut_short_keeps_what_it_can() {
    let original = testkit::terrain(&chunks(6));
    let cut = offset(&original, 4) + compressed(&original, 4).len() / 2;
    let found = report(&original[..cut]);
    assert_eq!(found.healthy, 4);
    assert!(matches!(found.problems[0].remedy, Remedy::Partial { .. }), "{:?}", found.problems[0]);
    assert_eq!(found.problems[1].remedy, Remedy::Lost);
    assert_eq!(report(&repair(&original[..cut])).healthy, 5);
}

#[test]
fn a_file_without_its_header_comes_back_from_the_backup() {
    let original = testkit::terrain(&chunks(3));
    let cut = &original[..5000];
    assert_eq!(report(cut).fault, Some(FileFault::HeaderCut));
    let backup = Backup { region: Region::new(&original, ORIGIN, Kind::Terrain), external: NO_EXTERNAL };
    let diagnosis =
        diagnose(Region::new(cut, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[backup], Options::default());
    assert_eq!(content(&diagnosis.repair().unwrap().bytes, 2), content(&original, 2));
}

#[test]
fn missing_padding_is_not_a_problem() {
    // Some world downloaders do not pad the last chunk, and the game accepts it.
    let mut bytes = testkit::terrain(&chunks(3));
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    assert!(!report(&bytes).is_damaged());
}

#[test]
fn a_renamed_file_is_not_damage() {
    let bytes = testkit::terrain(&chunks(12));
    let elsewhere = Region::new(&bytes, RegionPos::new(5, -2), Kind::Terrain);
    let diagnosis = diagnose(elsewhere, NO_EXTERNAL, &[], Options::default());
    assert_eq!(diagnosis.report.fault, Some(FileFault::Renamed { from: ORIGIN }));
    assert!(diagnosis.report.problems.is_empty());
    assert!(diagnosis.repair().is_none());
}

#[test]
fn deleted_chunks_stay_deleted_unless_asked() {
    let original = testkit::terrain(&chunks(4));
    let mut bytes = original.clone();
    bytes[8..12].fill(0);
    let found = report(&bytes);
    assert!(!found.is_damaged());
    assert_eq!(found.unlisted, [ChunkPos::new(2, 0)]);

    let options = Options { resurrect: true, ..Options::default() };
    let diagnosis = diagnose(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[], options);
    assert_eq!(diagnosis.repair().unwrap().bytes, original);
}

#[test]
fn a_wrong_checksum_costs_nothing_that_can_be_read() {
    let original = testkit::terrain(&chunks(2));
    let mut bytes = original.clone();
    let last = offset(&bytes, 1) + 4 + compressed(&bytes, 1).len() - 1;
    bytes[last] ^= 0xff;
    let found = report(&bytes);
    assert_eq!(found.problems[0].fault, Some(Fault::BadChecksum));
    assert_eq!(found.problems[0].remedy, Remedy::Partial { kept: 24, out_of: 24 });
    let fixed = repair(&bytes);
    assert_eq!(report(&fixed).healthy, 2);
    assert!(content(&fixed, 1).len() > content(&original, 1).len() - 100);
}

#[test]
fn a_neighbour_with_a_wrong_size_hides_nothing() {
    let original = testkit::terrain(&chunks(4));
    let mut bytes = original.clone();
    bytes[3] = 200; // chunk 0 claims 200 sectors
    bytes[4..8].fill(0xff); // chunk 1 lost its address
    assert_eq!(report(&bytes).problems[0].remedy, Remedy::Found);
    assert_eq!(repair(&bytes), original);
}

#[test]
fn chunks_in_their_own_file() {
    let chunk = Chunk::new(7, 0);
    let stored = Stored { external: true, ..chunk.stored() };
    let bytes = testkit::file(ORIGIN, [(chunk.pos, stored.clone())]);
    assert_eq!(bytes.len(), 3 * SECTOR);
    let data = stored.data.into_owned();
    let external = |pos: ChunkPos| (pos == ChunkPos::new(7, 0)).then(|| data.clone());

    let region = Region::new(&bytes, ORIGIN, Kind::Terrain);
    let diagnosis = diagnose(region, &external, &[], Options::default());
    assert_eq!(diagnosis.report.healthy, 1);
    assert_eq!(report(&bytes).problems[0].fault, Some(Fault::ExternalMissing));

    // It must survive the repair of its neighbour.
    let mut two = testkit::file(
        ORIGIN,
        [
            (chunk.pos, Stored { external: true, ..chunk.stored() }),
            (ChunkPos::new(8, 0), Chunk::new(8, 0).stored()),
        ],
    );
    let start = offset(&two, 8);
    two[start..].fill(0);
    let region = Region::new(&two, ORIGIN, Kind::Terrain);
    let built = diagnose(region, &external, &[], Options::default()).repair().unwrap();
    assert_eq!(built.external, [(chunk.pos, data.clone())]);
    assert_eq!(built.bytes, bytes);
}

#[test]
fn points_of_interest_are_left_to_the_game() {
    let mut bytes =
        testkit::file(ORIGIN, [(ChunkPos::new(0, 0), testkit::poi()), (ChunkPos::new(1, 0), testkit::poi())]);
    let region = Region::new(&bytes, ORIGIN, Kind::Poi);
    assert_eq!(diagnose(region, NO_EXTERNAL, &[], Options::default()).report.healthy, 2);
    let start = 2 * SECTOR;
    bytes[start + 5..start + 40].fill(0x11);
    let region = Region::new(&bytes, ORIGIN, Kind::Poi);
    let diagnosis = diagnose(region, NO_EXTERNAL, &[], Options::default());
    assert_eq!(diagnosis.report.problems[0].remedy, Remedy::Rebuilt);
}

#[test]
fn chunks_compressed_by_a_mod_are_left_alone() {
    let stored = Stored { scheme: codec::CUSTOM, data: vec![1, 2, 3].into(), external: false };
    let mut bytes = testkit::file(
        ORIGIN,
        [(ChunkPos::new(0, 0), stored), (ChunkPos::new(1, 0), Chunk::new(1, 0).stored())],
    );
    assert_eq!((report(&bytes).unknown, report(&bytes).is_damaged()), (1, false));
    let start = offset(&bytes, 1);
    bytes[start..].fill(0);
    let fixed = repair(&bytes);
    assert_eq!(compressed(&fixed, 0), [codec::CUSTOM, 1, 2, 3]);
}

/// A small generator, so that a failure can be replayed from its seed.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, below: usize) -> usize {
        self.0 = self.0.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
        ((self.0 >> 33) as usize) % below
    }
}

#[test]
fn random_damage_never_costs_a_healthy_chunk() {
    let original = testkit::terrain(&chunks(12));
    let extents: Vec<_> = (0..12)
        .map(|i| (i, offset(&original, i), offset(&original, i) + 4 + compressed(&original, i).len()))
        .collect();
    for seed in 0..400 {
        let mut dice = Dice(seed);
        let mut bytes = original.clone();
        let mut hits = Vec::new();
        for _ in 0..1 + dice.roll(4) {
            // Half of the blows land on the addresses and labels.
            let at = if dice.roll(2) == 0 { dice.roll(48) } else { dice.roll(bytes.len()) };
            let reach = [2, 60, 5000][dice.roll(3)];
            let len = 1 + dice.roll(reach);
            let end = (at + len).min(bytes.len());
            match dice.roll(3) {
                0 => bytes[at..end].fill(0),
                1 => bytes[at..end].iter_mut().for_each(|b| *b = dice.roll(256) as u8),
                _ => bytes[at..end].iter_mut().for_each(|b| *b = !*b),
            }
            hits.push((at, end));
        }
        if dice.roll(4) == 0 {
            let cut = dice.roll(bytes.len());
            bytes.truncate(cut);
            hits.push((cut, original.len()));
        }

        let options = Options { resurrect: true, ..Options::default() };
        let diagnosis = diagnose(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[], options);
        let header_cut = bytes.len() < 2 * SECTOR;
        let fixed = diagnosis.repair().map_or_else(|| bytes.clone(), |built| built.bytes);

        let after = report(&fixed);
        assert!(!after.is_damaged() || fixed.is_empty(), "seed {seed}: still damaged: {:?}", after.problems);
        for (index, start, end) in &extents {
            let untouched = hits.iter().all(|(a, b)| b <= start || a >= end);
            if untouched && !header_cut {
                let there = Region::new(&fixed, ORIGIN, Kind::Terrain).address(*index).is_some();
                assert!(there, "seed {seed}, chunk {index} is gone, hits {hits:?}, extents {extents:?}");
                assert_eq!(
                    compressed(&fixed, *index),
                    compressed(&original, *index),
                    "seed {seed}, chunk {index}"
                );
            }
        }
    }
}
