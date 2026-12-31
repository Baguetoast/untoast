//! What goes, what stays, and what must never be touched.

use untoast_core::chunk::{Area, Kind};
use untoast_core::region::Region;
use untoast_core::repair::{self, diagnose};
use untoast_core::slim::{self, Doubt, Options, Plan, Summary, cared_for, plan, trim};
use untoast_core::testkit::{self, Chunk, NO_EXTERNAL};
use untoast_core::{ChunkPos, RegionPos};

const ORIGIN: RegionPos = RegionPos::new(0, 0);

fn summary(bytes: &[u8], pos: RegionPos) -> Summary {
    let region = Region::new(bytes, pos, Kind::Terrain);
    Summary::new(&diagnose(region, NO_EXTERNAL, &[], repair::Options::default()), pos)
}

/// A full region where only the given chunks were visited.
fn region(visited: &[(i32, i32)], edit: impl Fn(Chunk) -> Chunk) -> Vec<u8> {
    let chunks: Vec<_> = (0..1024)
        .map(|i| {
            let (x, z) = (i % 32, i / 32);
            let seen = visited.contains(&(x, z));
            edit(Chunk { sections: 1, ..Chunk::new(x, z).inhabited(if seen { 100 } else { 0 }) })
        })
        .collect();
    testkit::terrain(&chunks)
}

fn removed(plan: &Plan, x: i32, z: i32) -> bool {
    let pos = ChunkPos::new(x, z);
    plan.remove.get(&pos.region()).is_some_and(|set| set.contains(pos.index()))
}

fn options(margin: u8) -> Options {
    Options { margin, ..Options::default() }
}

#[test]
fn keeps_visited_chunks_and_a_margin() {
    let bytes = region(&[(10, 10)], |c| c);
    let summaries = [summary(&bytes, ORIGIN)];
    for margin in 0..4 {
        let plan = plan(&summaries, &[], &options(margin));
        let side = 2 * margin as usize + 1;
        assert_eq!(plan.tally.visited, 1);
        assert_eq!(plan.tally.margin, side * side - 1);
        assert_eq!(plan.tally.removed, 1024 - side * side);
        let m = margin as i32;
        assert!(!removed(&plan, 10 + m, 10 - m));
        assert!(removed(&plan, 11 + m, 10));
    }
}

#[test]
fn the_margin_crosses_region_borders() {
    let here = region(&[(0, 5)], |c| c);
    let neighbour: Vec<_> =
        (0..1024).map(|i| Chunk { sections: 1, ..Chunk::new(i % 32 - 32, i / 32) }).collect();
    let there = testkit::terrain(&neighbour);
    let summaries = [summary(&here, ORIGIN), summary(&there, RegionPos::new(-1, 0))];
    let plan = plan(&summaries, &[], &options(2));
    assert!(!removed(&plan, -2, 5));
    assert!(removed(&plan, -3, 5));
    assert_eq!(plan.tally.removed, 2048 - 25);
}

#[test]
fn a_structure_is_kept_whole_or_not_at_all() {
    // One from chunk 4 to 9 that somebody entered, one that nobody saw.
    let bytes = region(&[(9, 4)], |c| match (c.pos.x, c.pos.z) {
        (4, 4) => c.structure([4 * 16, 60, 4 * 16, 9 * 16 + 3, 90, 5 * 16 + 1]),
        (20, 20) => c.structure([20 * 16, 60, 20 * 16, 23 * 16, 90, 23 * 16]),
        _ => c,
    });
    let plan = plan(&[summary(&bytes, ORIGIN)], &[], &options(0));
    assert_eq!(plan.tally.structures, 11);
    assert!(!removed(&plan, 4, 5));
    assert!(removed(&plan, 20, 20));
    assert_eq!(plan.tally.removed, 1024 - 12);
}

#[test]
fn the_margin_does_not_cut_a_structure_either() {
    // Nobody entered it, but the margin around the visited chunk reaches it. And it
    // touches another one.
    let bytes = region(&[(5, 5)], |c| match (c.pos.x, c.pos.z) {
        (7, 5) => c.structure([7 * 16, 60, 5 * 16, 14 * 16, 90, 12 * 16]),
        (14, 12) => c.structure([14 * 16, 60, 12 * 16, 16 * 16, 90, 12 * 16]),
        (25, 25) => c.structure([25 * 16, 60, 25 * 16, 26 * 16, 90, 25 * 16]),
        _ => c,
    });
    let plan = plan(&[summary(&bytes, ORIGIN)], &[], &options(2));
    assert!((7..=14).all(|x| (5..=12).all(|z| !removed(&plan, x, z))));
    assert!(!removed(&plan, 16, 12));
    assert!(removed(&plan, 25, 25));
    assert_eq!((plan.tally.margin, plan.tally.structures), (24, 64 - 3 + 2));
}

#[test]
fn chunks_that_nothing_lists_stay_in_the_file() {
    let mut bytes = region(&[(3, 7)], |c| c);
    bytes[..40 * 4].fill(0);
    let diagnosis =
        diagnose(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[], repair::Options::default());
    let loose = diagnosis.loose().to_vec();
    assert_eq!(loose.len(), 40);
    let plan = plan(&[Summary::new(&diagnosis, ORIGIN)], &[], &options(0));
    let trimmed =
        trim(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &plan.remove[&ORIGIN], &loose).bytes;
    let after =
        diagnose(Region::new(&trimmed, ORIGIN, Kind::Terrain), NO_EXTERNAL, &[], repair::Options::default());
    assert_eq!((after.report.healthy, after.report.unlisted), (1, loose));

    // Animals come and go: only a list with nothing left in it is suspicious.
    let cow = |x| (ChunkPos::new(x, 0), testkit::entities(ChunkPos::new(x, 0), None));
    let mut bytes = testkit::file(ORIGIN, [cow(0), cow(1)]);
    for (blank, expected) in [(4, 0), (8, 2)] {
        bytes[..blank].fill(0);
        let region = Region::new(&bytes, ORIGIN, Kind::Entities);
        let diagnosis = diagnose(region, NO_EXTERNAL, &[], repair::Options::default());
        assert_eq!(diagnosis.loose().len(), expected);
    }
}

#[test]
fn a_file_full_of_structures_is_planned_quickly() {
    // Each one touches the next, and is as wide as they get.
    let structures = (0..200_000).map(|i| {
        let min = ChunkPos::new(i % 512, i / 512);
        Area { min, max: ChunkPos::new(min.x + 127, min.z + 127) }
    });
    let summaries: Vec<_> = (0..4)
        .map(|x| {
            let visited = if x == 0 { &[(31, 31)][..] } else { &[] };
            let all = region(visited, |c| Chunk { pos: ChunkPos::new(c.pos.x + x * 32, c.pos.z), ..c });
            summary(&all, RegionPos::new(x, 0))
        })
        .collect();
    let options = Options { structures: structures.collect(), ..options(0) };
    let start = std::time::Instant::now();
    assert_eq!(plan(&summaries, &[], &options).tally.removed, 0);
    assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
}

#[test]
fn a_structure_as_wide_as_the_world_is_planned_quickly() {
    let far =
        |shift: i32| Area { min: ChunkPos::new(-134_000_000 + shift, 5), max: ChunkPos::new(134_000_000, 9) };
    let bytes = region(&[(3, 7)], |c| c);
    let options = Options { structures: (0..1000).map(far).collect(), ..options(0) };
    let start = std::time::Instant::now();
    let plan = plan(&[summary(&bytes, ORIGIN)], &[], &options);
    // Everything it covers stays, nothing else.
    assert!(!removed(&plan, 31, 9) && removed(&plan, 31, 10));
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
}

#[test]
fn structures_from_old_worlds_count_too() {
    let bytes = region(&[(9, 4)], |c| c);
    let village = Area { min: ChunkPos::new(4, 4), max: ChunkPos::new(9, 5) };
    let options = Options { structures: vec![village], ..options(0) };
    assert_eq!(plan(&[summary(&bytes, ORIGIN)], &[], &options).tally.structures, 11);
}

#[test]
fn some_dimensions_are_better_left_alone() {
    let visited = [summary(&region(&[(1, 1)], |c| c), ORIGIN)];
    let not = [summary(&region(&[], |c| c), ORIGIN)];
    assert_eq!(Doubt::about("", &visited, true), None);
    assert_eq!(Doubt::about("DIM1", &not, true), Some(Doubt::Unvisited));
    assert_eq!(Doubt::about("", &visited, false), Some(Doubt::NoSpawn));
    assert_eq!(Doubt::about("DIM1", &visited, false), None, "the spawn is not there");
    assert_eq!(Doubt::about("dimensions/ae2/spatial_storage", &visited, true), Some(Doubt::Modded));
}

#[test]
fn a_garbled_structure_box_cannot_keep_the_whole_world() {
    let bytes =
        region(&[(0, 0)], |c| if c.pos.x == 0 { c.structure([i32::MIN, 0, 0, i32::MAX, 0, 9]) } else { c });
    let plan = plan(&[summary(&bytes, ORIGIN)], &[], &options(0));
    assert_eq!(plan.tally.structures, 0);
}

#[test]
fn keeps_what_it_is_told_to() {
    let bytes = region(&[], |c| c);
    let area = Area { min: ChunkPos::new(1, 1), max: ChunkPos::new(2, 3) };
    let options = Options { keep: vec![area], margin: 0, ..Options::default() };
    let plan = plan(&[summary(&bytes, ORIGIN)], &[ChunkPos::new(30, 30), ChunkPos::new(900, 0)], &options);
    assert_eq!((plan.tally.protected, plan.tally.removed), (7, 1017));
    assert!(!removed(&plan, 30, 30));
}

#[test]
fn never_touches_a_damaged_file() {
    let mut bytes = region(&[], |c| c);
    bytes[3] = 0xff;
    bytes[0] = 0xff;
    let summary = summary(&bytes, ORIGIN);
    assert!(summary.frozen);
    assert_eq!(plan(&[summary], &[], &options(0)).tally.removed, 0);
}

#[test]
fn never_removes_a_chunk_that_does_not_say_how_long_it_was_lived_in() {
    let mut summary = summary(&region(&[], |c| c), ORIGIN);
    summary.inhabited[5] = -1;
    summary.protected.insert(5);
    assert!(!removed(&plan(&[summary], &[], &options(0)), 5, 0));
}

#[test]
fn trimming_keeps_the_rest_byte_for_byte() {
    let bytes = region(&[(3, 3), (4, 3)], |c| c);
    let plan = plan(&[summary(&bytes, ORIGIN)], &[], &options(0));
    let region = Region::new(&bytes, ORIGIN, Kind::Terrain);
    let trimmed = trim(region, NO_EXTERNAL, &plan.remove[&ORIGIN], &[]).bytes;
    let seen = |x| Chunk { sections: 1, ..Chunk::new(x, 3).inhabited(100) };
    assert_eq!(trimmed, testkit::terrain(&[seen(3), seen(4)]));
}

#[test]
fn entities_leave_with_their_chunk_but_pets_keep_theirs() {
    let (wild, pet) = (ChunkPos::new(1, 1), ChunkPos::new(8, 8));
    let bytes = testkit::file(
        ORIGIN,
        [(wild, testkit::entities(wild, None)), (pet, testkit::entities(pet, Some("Rex")))],
    );
    let entities = Region::new(&bytes, ORIGIN, Kind::Entities);
    let diagnosis = diagnose(entities, NO_EXTERNAL, &[], repair::Options::default());
    let pets = cared_for(&diagnosis, ORIGIN);
    assert_eq!(pets, [pet]);

    // One damaged animal, and nobody knows what else was there.
    let mut damaged = bytes.clone();
    damaged[2 * 4096 + 20..2 * 4096 + 40].fill(0);
    let damaged = Region::new(&damaged, ORIGIN, Kind::Entities);
    let diagnosis = diagnose(damaged, NO_EXTERNAL, &[], repair::Options::default());
    assert_eq!(cared_for(&diagnosis, ORIGIN).len(), 1024);

    let plan = plan(&[summary(&region(&[], |c| c), ORIGIN)], &pets, &options(0));
    assert!(!removed(&plan, 8, 8));
    let trimmed = trim(entities, NO_EXTERNAL, &plan.remove[&ORIGIN], &[]).bytes;
    assert_eq!(trimmed, testkit::file(ORIGIN, [(pet, testkit::entities(pet, Some("Rex")))]));
}

#[test]
fn an_emptied_region_becomes_an_empty_file() {
    let bytes = region(&[], |c| c);
    let plan = slim::plan(&[summary(&bytes, ORIGIN)], &[], &options(2));
    assert!(
        trim(Region::new(&bytes, ORIGIN, Kind::Terrain), NO_EXTERNAL, &plan.remove[&ORIGIN], &[])
            .bytes
            .is_empty()
    );
}
