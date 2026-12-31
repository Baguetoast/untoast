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

fn with_backups(bytes: &[u8], kind: Kind, backups: &[&[u8]]) -> (Report, Option<Vec<u8>>) {
    let backups: Vec<_> = backups
        .iter()
        .map(|bytes| Backup { region: Region::new(bytes, ORIGIN, kind), external: NO_EXTERNAL })
        .collect();
    let diagnosis = diagnose(Region::new(bytes, ORIGIN, kind), NO_EXTERNAL, &backups, Options::default());
    (diagnosis.report.clone(), diagnosis.repair().map(|built| built.bytes))
}

fn partial(remedy: &Remedy) -> (usize, usize, bool) {
    match remedy {
        Remedy::Partial { kept, out_of, whole, .. } => (*kept, *out_of, *whole),
        other => panic!("{other:?}"),
    }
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
        let (kept, out_of, whole) = partial(&found.problems[0].remedy);
        assert_eq!((out_of, whole), (24, false));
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
fn a_blank_chunk_is_taken_from_a_backup_that_has_it() {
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
    assert_eq!(found.problems[0].remedy, Remedy::Partial { kept: 24, out_of: 24, chests: true, whole: true });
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

#[test]
fn a_renamed_file_is_recognised_whatever_else_happened_to_it() {
    // Copied over from another region, then one chunk saved in its new place.
    let there = RegionPos::new(5, 5);
    let mut bytes = testkit::terrain(&chunks(12));
    let new = Chunk::new(5 * 32 + 20, 5 * 32);
    let added = testkit::file(there, [(new.pos, new.stored())]);
    let sector = (bytes.len() / SECTOR) as u32;
    let count = u32::from(added[20 * 4 + 3]);
    bytes[20 * 4..][..4].copy_from_slice(&(sector << 8 | count).to_be_bytes());
    bytes.extend_from_slice(&added[2 * SECTOR..]);
    let diagnosis = diagnose(Region::new(&bytes, there, Kind::Terrain), NO_EXTERNAL, &[], Options::default());
    assert_eq!(diagnosis.report.fault, Some(FileFault::Renamed { from: ORIGIN }));
    assert_eq!((diagnosis.report.healthy, diagnosis.report.is_damaged()), (1, false));
    assert!(diagnosis.repair().is_none());

    // Damage in such a file is told, and left alone.
    let start = offset(&bytes, 3);
    bytes[start..start + 4000].fill(0);
    let diagnosis = diagnose(Region::new(&bytes, there, Kind::Terrain), NO_EXTERNAL, &[], Options::default());
    assert_eq!(diagnosis.report.problems.len(), 1);
    assert_eq!(diagnosis.report.problems[0].remedy, Remedy::Left);
    assert!(diagnosis.report.stays && diagnosis.repair().is_none());
}

#[test]
fn a_chunk_from_elsewhere_is_left_where_it_is() {
    // A tool pasted two chunks of another region here, among ten healthy ones.
    let mut bytes = testkit::terrain(&chunks(10));
    for x in [20, 21] {
        let other = testkit::terrain(&[Chunk::new(9 * 32 + x, 0)]);
        let sector = (bytes.len() / SECTOR) as u32;
        let count = u32::from(other[x as usize * 4 + 3]);
        bytes[x as usize * 4..][..4].copy_from_slice(&(sector << 8 | count).to_be_bytes());
        bytes.extend_from_slice(&other[2 * SECTOR..]);
    }
    let found = report(&bytes);
    assert_eq!(found.healthy, 10);
    assert!(found.stays && found.problems.iter().all(|p| p.remedy == Remedy::Left), "{found:?}");
    assert!(look(&bytes).repair().is_none(), "nothing to change");

    // And it survives the repair of a neighbour.
    let start = offset(&bytes, 4);
    bytes[start..start + 4000].fill(0);
    let fixed = repair(&bytes);
    assert_eq!(content(&fixed, 20), content(&bytes, 20));
    assert_eq!(content(&fixed, 21), content(&bytes, 21));
}

#[test]
fn a_chunk_goes_back_to_its_own_place() {
    // Its address moved to an empty slot of the same file.
    let original = testkit::terrain(&chunks(10));
    let mut bytes = original.clone();
    bytes.copy_within(4 * 4..5 * 4, 500 * 4);
    bytes[4 * 4..5 * 4].fill(0);
    let found = report(&bytes);
    let told: Vec<_> = found.problems.iter().map(|p| (p.chunk, &p.remedy)).collect();
    assert_eq!(told, [(ChunkPos::new(4, 0), &Remedy::Found)], "there never was a chunk at 500");
    assert!(found.unlisted.is_empty() && !found.stays);
    let fixed = repair(&bytes);
    assert_eq!(report(&fixed).healthy, 10);
    assert!((0..10).all(|index| compressed(&fixed, index) == compressed(&original, index)));
}

#[test]
fn chunks_that_took_the_place_of_one_another_all_go_back() {
    // 4 is where 5 should be, 5 where 500 should be, and nothing is left at 4.
    let all = [&chunks(6)[..], &[Chunk::new(20, 15)]].concat();
    let original = testkit::terrain(&all);
    let mut bytes = original.clone();
    let slot = |index: usize| index * 4..index * 4 + 4;
    bytes.copy_within(slot(5), 4 * 4);
    bytes.copy_within(slot(500), 5 * 4);
    bytes[slot(500)].fill(0);
    let fixed = repair(&bytes);
    assert_eq!(compressed(&fixed, 5), compressed(&original, 5));
    assert_eq!(compressed(&fixed, 500), compressed(&original, 500));
    assert_eq!(compressed(&fixed, 4), compressed(&original, 4), "it was still in the file");
    assert_eq!(report(&fixed).healthy, 7);
}

#[test]
fn a_chunk_that_another_one_replaced_is_told_lost() {
    // The address of 2 leads to 5, and its own data is gone.
    let original = testkit::terrain(&chunks(10));
    let mut bytes = original.clone();
    let (start, end) = (offset(&bytes, 2), offset(&bytes, 3));
    bytes[start..end].fill(0);
    bytes.copy_within(5 * 4..6 * 4, 2 * 4);
    let found = report(&bytes);
    let told: Vec<_> = found.problems.iter().map(|p| (p.chunk, &p.remedy)).collect();
    assert_eq!(told, [(ChunkPos::new(2, 0), &Remedy::Lost)]);
    let fixed = repair(&bytes);
    assert_eq!(report(&fixed).healthy, 9);
    assert_eq!(compressed(&fixed, 5), compressed(&original, 5));

    // Same address at a slot that never had a chunk: nothing is lost.
    let mut bytes = original.clone();
    bytes.copy_within(5 * 4..6 * 4, 700 * 4);
    let found = report(&bytes);
    assert_eq!((found.problems.len(), &found.problems[0].remedy), (1, &Remedy::Moved));
    assert_eq!(repair(&bytes), original);
}

#[test]
fn of_two_saves_in_the_wrong_places_the_last_one_goes_home() {
    // 0 has an old save of itself, 1 the last one, and its own chunk is elsewhere.
    let (old, new) = (Chunk::new(0, 0).updated(100), Chunk::new(0, 0).updated(900));
    let mut bytes = testkit::terrain(&[old, Chunk::new(1, 0)]);
    let sector = (bytes.len() / SECTOR) as u32;
    let count = u32::from(bytes[3]);
    let last = testkit::terrain(std::slice::from_ref(&new));
    bytes.extend_from_slice(&last[2 * SECTOR..]);
    bytes[4..8].copy_from_slice(&(sector << 8 | count).to_be_bytes());
    assert_eq!(repair(&bytes), testkit::terrain(&[new.clone(), Chunk::new(1, 0)]));

    // Two slots hold a save of a third one. Whatever their order, the last one wins.
    for saves in [[100, 900], [900, 100]] {
        let mut bytes = testkit::terrain(&chunks(2));
        for (slot, updated) in saves.into_iter().enumerate() {
            let save = testkit::terrain(&[Chunk::new(9, 0).updated(updated)]);
            let sector = (bytes.len() / SECTOR) as u32;
            bytes[slot * 4..][..4].copy_from_slice(&(sector << 8 | u32::from(save[9 * 4 + 3])).to_be_bytes());
            bytes.extend_from_slice(&save[2 * SECTOR..]);
        }
        let fixed = repair(&bytes);
        let facts = Facts::read(&content(&fixed, 9), Kind::Terrain).unwrap();
        assert_eq!(facts.last_update, Some(900), "{saves:?}");
        assert_eq!((report(&fixed).healthy, report(&fixed).is_damaged()), (3, false));
        let all = Region::new(&fixed, ORIGIN, Kind::Terrain).strays(&[], NO_EXTERNAL).complete;
        assert_eq!(all.len(), 4, "the old one stays in the file, without an address");
    }
}

#[test]
fn a_copy_that_may_be_old_is_not_called_the_last_one() {
    // The last save was at the end of the file, which was cut.
    let mut bytes = testkit::terrain(&chunks(3));
    let old = testkit::terrain(&[Chunk::new(1, 0).updated(1)]);
    let (start, end) = (offset(&bytes, 1), offset(&bytes, 2));
    let sector = (bytes.len() / SECTOR) as u32;
    let new = bytes[start..end].to_vec();
    bytes[start..end].copy_from_slice(&old[2 * SECTOR..]);
    let whole = bytes.clone();
    bytes[4..7].copy_from_slice(&sector.to_be_bytes()[1..]);
    let found = report(&bytes);
    assert_eq!(
        (&found.problems[0].fault, &found.problems[0].remedy),
        (&Some(Fault::PastEnd), &Remedy::Earlier)
    );

    // No list of addresses, and what is left of the last save can still say its name.
    let mut bytes = whole;
    bytes.extend_from_slice(&new);
    let at = bytes.len() - 3 * SECTOR;
    bytes[at..].fill(0xff);
    bytes[..SECTOR].fill(0);
    let found = report(&bytes);
    assert_eq!(found.problems[1].remedy, Remedy::Earlier, "{:?}", found.problems[1]);
    assert!([0, 2].iter().all(|i| found.problems[*i].remedy == Remedy::Found));

    // Two copies that nothing dates.
    let cow = |name| {
        testkit::file(ORIGIN, [(ChunkPos::new(0, 0), testkit::entities(ChunkPos::new(0, 0), Some(name)))])
    };
    let mut bytes = cow("one");
    bytes.extend_from_slice(&cow("two")[2 * SECTOR..]);
    bytes[..2 * SECTOR].fill(0);
    let (found, _) = with_backups(&bytes, Kind::Entities, &[]);
    assert_eq!(found.problems[0].remedy, Remedy::Earlier);
}

#[test]
fn a_blank_sector_that_nobody_owns_casts_a_doubt() {
    // The last save of 1 was blanked and its address taken by another one. An old
    // save is further in the file, and only the hole tells that it is old.
    let old = testkit::terrain(&[Chunk::new(1, 0).updated(1)]);
    let mut bytes = testkit::terrain(&chunks(4));
    bytes.extend_from_slice(&old[2 * SECTOR..]);
    let mut lost_address = bytes.clone();
    lost_address[4..8].copy_from_slice(&[0, 0, 0, 0xff]);
    assert_eq!(report(&lost_address).problems[0].remedy, Remedy::Found, "the last of the two is there");

    let (start, end) = (offset(&bytes, 1), offset(&bytes, 2));
    bytes[start..end].fill(0);
    bytes.copy_within(2 * 4..3 * 4, 4);
    let found = report(&bytes);
    assert_eq!((found.problems.len(), &found.problems[0].remedy), (1, &Remedy::Earlier));
    assert!(found.problems[0].maybe_older());

    // The hole of a chunk that still has its address is its own business.
    let mut bytes = testkit::terrain(&chunks(4));
    let (start, end) = (offset(&bytes, 1), offset(&bytes, 2));
    bytes[start..end].fill(0);
    bytes[2 * 4..3 * 4].copy_from_slice(&[0, 0, 0, 0xff]);
    let found = report(&bytes);
    let told: Vec<_> = found.problems.iter().map(|p| &p.remedy).collect();
    assert_eq!(told, [&Remedy::Lost, &Remedy::Found]);
}

#[test]
fn a_chunk_in_its_own_file_is_found_by_its_name() {
    let big = Chunk::new(7, 0);
    let stored = Stored { external: true, ..big.stored() };
    let bytes =
        testkit::file(ORIGIN, [(big.pos, stored.clone()), (ChunkPos::new(8, 0), Chunk::new(8, 0).stored())]);
    let data = stored.data.into_owned();
    let external = |pos: ChunkPos| (pos == ChunkPos::new(7, 0)).then(|| data.clone());

    let mut wiped = bytes.clone();
    wiped[..2 * SECTOR].fill(0);
    let mut address = bytes.clone();
    address[7 * 4..][..4].copy_from_slice(&[0xff, 0xff, 0xff, 1]);
    let mut label = bytes.clone();
    label[2 * SECTOR..3 * SECTOR].fill(0);
    for damaged in [wiped, address, label] {
        let region = Region::new(&damaged, ORIGIN, Kind::Terrain);
        let diagnosis = diagnose(region, &external, &[], Options::default());
        assert_eq!(diagnosis.report.problems[0].remedy, Remedy::Found);
        let built = diagnosis.repair().unwrap();
        assert_eq!(built.bytes[..SECTOR], bytes[..SECTOR]);
        assert_eq!(built.external, [(big.pos, data.clone())]);
    }

    // The game deletes the file with the chunk, so this is worth a word.
    let mut unlisted = bytes.clone();
    unlisted[7 * 4..][..4].fill(0);
    let region = Region::new(&unlisted, ORIGIN, Kind::Terrain);
    let found = diagnose(region, &external, &[], Options::default()).report;
    assert_eq!((found.unlisted, found.problems), (vec![big.pos], vec![]));
}

#[test]
fn a_repair_keeps_the_chunks_that_nothing_lists() {
    let original = testkit::terrain(&chunks(20));
    let mut bytes = original.clone();
    bytes[..10 * 4].fill(0);
    let (start, end) = (offset(&original, 15), offset(&original, 16));
    bytes[start..end].fill(0);
    assert_eq!(report(&bytes).unlisted.len(), 10);

    let fixed = repair(&bytes);
    let found = report(&fixed);
    assert_eq!((found.healthy, found.unlisted.len(), found.is_damaged()), (9, 10, false));
    let options = Options { resurrect: true, ..Options::default() };
    let region = Region::new(&fixed, ORIGIN, Kind::Terrain);
    let back = diagnose(region, NO_EXTERNAL, &[], options).repair().unwrap().bytes;
    assert!((0..10).all(|index| compressed(&back, index) == compressed(&original, index)));
}

#[test]
fn a_chunk_with_all_its_blocks_and_chests_beats_an_older_one() {
    let new = Chunk::new(0, 0).updated(90_000);
    let nbt = new.nbt();
    // Only the very end is missing.
    let data = codec::deflate(&nbt[..nbt.len() - 1]);
    let stored = Stored { scheme: codec::ZLIB, data: data.into(), external: false };
    let mut bytes = testkit::file(ORIGIN, [(new.pos, stored)]);
    let old = testkit::terrain(&[Chunk::new(0, 0).updated(1)]);
    bytes.extend_from_slice(&old[2 * SECTOR..]);
    for backups in [&[][..], &[&old[..]][..]] {
        let (found, _) = with_backups(&bytes, Kind::Terrain, backups);
        let remedy = &found.problems[0].remedy;
        assert!(matches!(remedy, Remedy::Partial { chests: true, whole: false, .. }), "{remedy:?}");
    }
}

#[test]
fn what_only_a_mod_can_read_stays_without_its_header() {
    let mut data = vec![0, 8];
    data.extend(b"mod:zstd");
    data.resize(9000, 0x55);
    let foreign = Stored { scheme: codec::CUSTOM, data: data.into(), external: false };
    let all = (0..6).map(|x| {
        let pos = ChunkPos::new(x, 0);
        (pos, if x == 3 { Chunk::new(3, 0).stored() } else { foreign.clone() })
    });
    let mut bytes = testkit::file(ORIGIN, all);
    assert!(!report(&bytes).is_damaged());
    bytes[..SECTOR].fill(0);
    let found = report(&bytes);
    assert!(found.is_damaged() && found.stays && look(&bytes).repair().is_none());
}

#[test]
fn an_old_copy_never_replaces_a_complete_chunk() {
    let new = Chunk::new(0, 0).updated(90_000);
    let old = testkit::terrain(&[Chunk { sections: 3, ..Chunk::new(0, 0).updated(18_000) }]);
    let mut bytes = testkit::terrain(std::slice::from_ref(&new));
    let end = 2 * SECTOR + 4 + compressed(&bytes, 0).len();
    bytes.extend_from_slice(&old[2 * SECTOR..]);

    // Its length is wrong, or its checksum: all of it can still be read.
    let mut length = bytes.clone();
    length[2 * SECTOR + 1] = 0x7f;
    let mut checksum = bytes.clone();
    checksum[end - 1] ^= 0xff;
    for (damaged, remedy) in [
        (length, Remedy::Found),
        (checksum, Remedy::Partial { kept: 24, out_of: 24, chests: true, whole: true }),
    ] {
        let (found, fixed) = with_backups(&damaged, Kind::Terrain, &[&old]);
        assert_eq!(found.problems[0].remedy, remedy);
        assert_eq!(found.problems[0].older, None);
        let facts = Facts::read(&content(&fixed.unwrap(), 0), Kind::Terrain).unwrap();
        assert_eq!(facts.last_update, Some(90_000));
    }

    // Half of it is gone: the old copy is worth more, and its age is told.
    let mut half = bytes.clone();
    half[2 * SECTOR + 3000..end].fill(0xff);
    let found = report(&half);
    assert_eq!(found.problems[0].remedy, Remedy::Earlier);
    assert_eq!(found.problems[0].older, Some((90_000 - 18_000) / 20));
}

#[test]
fn the_most_recent_backup_wins_whatever_their_order() {
    let dated =
        |bytes: &mut Vec<u8>, seconds: u32| bytes[SECTOR..][..4].copy_from_slice(&seconds.to_be_bytes());
    let mut now = testkit::terrain(&[Chunk::new(0, 0).updated(5000)]);
    let old = testkit::terrain(&[Chunk::new(0, 0).updated(1000)]);
    let recent = testkit::terrain(&[Chunk::new(0, 0).updated(4000)]);
    now[2 * SECTOR..].fill(0);
    for (backups, number) in [([&old[..], &recent[..]], 1), ([&recent[..], &old[..]], 0)] {
        let (found, fixed) = with_backups(&now, Kind::Terrain, &backups);
        assert_eq!(found.problems[0].remedy, Remedy::Backup { number });
        assert_eq!(content(&fixed.unwrap(), 0), content(&recent, 0));
    }

    // Animals do not say when they were saved, but the file does.
    let cow = |name| {
        testkit::file(ORIGIN, [(ChunkPos::new(0, 0), testkit::entities(ChunkPos::new(0, 0), Some(name)))])
    };
    let (mut now, mut old, mut recent) = (cow("now"), cow("old"), cow("recent"));
    dated(&mut now, 1_790_000_000);
    dated(&mut old, 1_760_000_000);
    dated(&mut recent, 1_789_999_000);
    now[2 * SECTOR..].fill(0);
    // An undated copy left in the file could be older still.
    now.extend_from_slice(&cow("forgotten")[2 * SECTOR..]);
    for (backups, number) in [([&old[..], &recent[..]], 1), ([&recent[..], &old[..]], 0)] {
        let (found, _) = with_backups(&now, Kind::Entities, &backups);
        assert_eq!(found.problems[0].remedy, Remedy::Backup { number });
        assert_eq!(found.problems[0].older, Some(1000));
    }
}

#[test]
fn an_unknown_compression_is_not_damage() {
    let all: Vec<_> = (0..6)
        .map(|x| {
            (ChunkPos::new(x, 0), Stored { scheme: 5, data: vec![x as u8; 9000].into(), external: false })
        })
        .collect();
    let mut bytes = testkit::file(ORIGIN, all.clone());
    assert_eq!((report(&bytes).unknown, report(&bytes).is_damaged()), (6, false));
    let start = offset(&bytes, 2);
    bytes[start..start + 4].fill(0);
    let fixed = repair(&bytes);
    assert_eq!(report(&fixed).unknown, 5);
    assert_eq!(compressed(&fixed, 5), compressed(&bytes, 5));
}

#[test]
fn what_is_sound_but_not_understood_stays() {
    // What a later version could write: complete, but without anything we know.
    let mut w = untoast_core::nbt::Writer::root();
    w.int("DataVersion", 9999);
    w.string("everything", "is new");
    let data = codec::deflate(&w.finish());
    let stored = Stored { scheme: codec::ZLIB, data: data.into(), external: false };
    let bytes = testkit::file(ORIGIN, [(ChunkPos::new(0, 0), stored)]);
    assert_eq!((report(&bytes).unknown, report(&bytes).is_damaged()), (1, false));
}

#[test]
fn a_chunk_too_big_to_look_at_is_left_alone() {
    let mut w = untoast_core::nbt::Writer::root();
    w.long_array("sections", &vec![0; 9 << 20]);
    let data = codec::deflate(&w.finish());
    let big = Stored { scheme: codec::ZLIB, data: data.into(), external: false };
    let mut bytes =
        testkit::file(ORIGIN, [(ChunkPos::new(0, 0), big), (ChunkPos::new(1, 0), Chunk::new(1, 0).stored())]);
    assert_eq!((report(&bytes).unknown, report(&bytes).is_damaged()), (1, false));
    let start = offset(&bytes, 1);
    bytes[start..].fill(0);
    assert_eq!(compressed(&repair(&bytes), 0), compressed(&bytes, 0));
}

#[test]
fn a_blank_file_comes_back_from_the_backup_or_stays() {
    let original = testkit::terrain(&chunks(40));
    let zeros = vec![0; original.len()];
    for (bytes, fault) in [(&zeros[..], FileFault::HeaderWiped), (&[][..], FileFault::Emptied)] {
        let (found, fixed) = with_backups(bytes, Kind::Terrain, &[&original]);
        assert_eq!((found.fault, found.problems.len(), found.stays), (Some(fault), 40, false));
        let fixed = fixed.unwrap();
        assert!((0..40).all(|index| compressed(&fixed, index) == compressed(&original, index)));
    }
    let (found, fixed) = with_backups(&zeros, Kind::Terrain, &[]);
    assert!(found.is_damaged() && found.stays && fixed.is_none(), "nobody knows what was there");
    assert!(!report(&[]).is_damaged(), "the game creates such files");
    let cut = report(&original[..5000]);
    assert!(cut.is_damaged() && cut.stays && look(&original[..5000]).repair().is_none());
}

#[test]
fn no_chunk_vanishes_with_the_header() {
    let original = testkit::terrain(&chunks(40));
    let mut bytes = original.clone();
    bytes[..SECTOR].fill(0);
    let (start, end) = (offset(&original, 7), offset(&original, 8));

    // Damaged too, but part of it can be read.
    let mut half = bytes.clone();
    half[(start + end) / 2..end].fill(0xff);
    let found = report(&half);
    assert_eq!(found.problems.len(), 40);
    let (kept, _, whole) = partial(&found.problems[7].remedy);
    assert!(kept > 4 && !whole);

    // Nothing of it is left, but the header still says when it was saved.
    bytes[start..end].fill(0);
    let found = report(&bytes);
    assert_eq!((found.problems.len(), &found.problems[7].remedy), (40, &Remedy::Lost));
    let (found, fixed) = with_backups(&bytes, Kind::Terrain, &[&original]);
    assert_eq!(found.problems[7].remedy, Remedy::Backup { number: 0 });
    assert_eq!(report(&fixed.unwrap()).healthy, 40);
}

#[test]
fn whole_means_down_to_the_last_chest() {
    // Every section is before the damage, the chests are after it.
    for version in [2230, 4774] {
        let chunk = Chunk::new(0, 0).version(version);
        let nbt = chunk.nbt();
        let chests = nbt.windows(15).position(|w| w == b"minecraft:chest").unwrap();
        let stored =
            Stored { scheme: codec::ZLIB, data: codec::deflate(&nbt[..chests]).into(), external: false };
        let bytes = testkit::file(ORIGIN, [(chunk.pos, stored)]);
        assert_eq!(partial(&report(&bytes).problems[0].remedy), (24, 24, false), "version {version}");
    }
}

#[test]
fn an_uncompressed_chunk_is_found_again() {
    let original = testkit::terrain(&[Chunk::new(0, 0).scheme(codec::NONE), Chunk::new(1, 0)]);
    let mut bytes = original.clone();
    bytes[2 * SECTOR + 1] = 0x7f;
    assert_eq!(report(&bytes).problems[0].remedy, Remedy::Found);
    assert_eq!(content(&repair(&bytes), 0), content(&original, 0));
}

#[test]
fn animals_that_left_do_not_come_back() {
    // The game empties the only chunk of the file: no address, but a date.
    let pos = ChunkPos::new(3, 0);
    let mut bytes = testkit::file(ORIGIN, [(pos, testkit::entities(pos, Some("Rex")))]);
    bytes[..SECTOR].fill(0);
    let (found, fixed) = with_backups(&bytes, Kind::Entities, &[]);
    assert!(!found.is_damaged() && fixed.is_none());
    assert_eq!(found.unlisted, [pos], "still told");

    // A whole header of zeros is damage for sure.
    bytes[..2 * SECTOR].fill(0);
    let (found, _) = with_backups(&bytes, Kind::Entities, &[]);
    assert_eq!((found.fault, found.problems.len()), (Some(FileFault::HeaderWiped), 1));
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
        assert!(!after.is_damaged() || header_cut, "seed {seed}: still damaged: {:?}", after.problems);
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
