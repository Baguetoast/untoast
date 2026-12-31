//! Runs the real program on worlds broken on purpose.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;
use untoast_core::nbt::Writer;
use untoast_core::region::Region;
use untoast_core::testkit::{Chunk, NO_EXTERNAL, entities, file, gzip, level, terrain};
use untoast_core::{ChunkPos, RegionPos, chunk::Kind, repair};

struct World {
    _dir: TempDir,
    root: PathBuf,
}

const OLD: &str = "region/r.0.0.mca";
const NEW: &str = "dimensions/minecraft/overworld/region/r.0.0.mca";

impl World {
    fn new(files: &[(&str, Vec<u8>)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("world");
        fs::create_dir(&root).unwrap();
        let world = Self { _dir: dir, root };
        world.put("level.dat", &level("Home"));
        files.iter().for_each(|(path, bytes)| world.put(path, bytes));
        world
    }

    fn put(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn get(&self, path: &str) -> Vec<u8> {
        fs::read(self.root.join(path)).unwrap()
    }

    /// Every file of the world, to compare before and after.
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(folder: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out)
                } else {
                    out.push((path.clone(), fs::read(&path).unwrap()))
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut out);
        out.sort();
        out
    }

    fn undo_folder(&self) -> Option<PathBuf> {
        fs::read_dir(self.root.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.to_string_lossy().contains(".untoast-"))
    }
}

fn untoast(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_untoast")).args(args).output().unwrap()
}

/// Runs, checks the exit code and gives what was printed.
fn run(args: &[&str], code: i32) -> String {
    let output = untoast(args);
    let text =
        format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.status.code(), Some(code), "untoast {}\n{text}", args.join(" "));
    text
}

/// Only what goes to the standard output: a script reads nothing else.
fn json(args: &[&str], code: i32) -> Value {
    let output = untoast(args);
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "untoast {}\n{text}{errors}", args.join(" "));
    serde_json::from_str(&text).unwrap()
}

fn chunks() -> Vec<Chunk> {
    (0..6).map(|x| Chunk::new(x, 0).inhabited(100)).collect()
}

/// Where the stored bytes of a chunk are.
fn stored(bytes: &[u8], x: usize) -> std::ops::Range<usize> {
    let sector = u32::from_be_bytes([0, bytes[x * 4], bytes[x * 4 + 1], bytes[x * 4 + 2]]) as usize;
    let start = sector * 4096;
    let length = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
    start + 5..start + 4 + length
}

/// Changes a few bytes of a chunk, a third of the way in.
fn spoil(bytes: &mut [u8], x: usize) {
    let at = stored(bytes, x);
    bytes[at.start + at.len() / 3..][..32].fill(0xAA);
}

/// Wipes the second half of a chunk.
fn halve(bytes: &mut [u8], x: usize) {
    let at = stored(bytes, x);
    bytes[at.start + at.len() / 2..at.end].fill(0xFF);
}

fn level_with_seed(name: &str, seed: i64) -> Vec<u8> {
    let mut w = Writer::root();
    w.compound("Data");
    w.string("LevelName", name);
    w.long("RandomSeed", seed);
    w.end();
    gzip(&w.finish())
}

/// Forbids everything on a file. Gives false when that does not stop us, as for
/// the superuser.
#[cfg(unix)]
fn forbid(path: &Path, mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let stopped = match path.is_dir() {
        true => fs::write(path.join("probe"), "").is_err(),
        false => fs::read(path).is_err() || mode & 0o400 != 0,
    };
    if !stopped {
        eprintln!("skipped: nothing is forbidden to this user");
    }
    stopped
}

fn healthy(bytes: &[u8]) -> usize {
    let diagnosis = repair::diagnose(
        Region::new(bytes, RegionPos::new(0, 0), Kind::Terrain),
        NO_EXTERNAL,
        &[],
        Default::default(),
    );
    assert!(!diagnosis.report.is_damaged(), "{:?}", diagnosis.report);
    diagnosis.report.healthy
}

#[test]
fn a_healthy_world_is_left_alone() {
    let world = World::new(&[(OLD, terrain(&chunks()))]);
    let before = world.snapshot();
    let path = world.root.to_str().unwrap();
    let text = run(&["check", path], 0);
    assert!(text.contains("Home") && text.contains("26.1") && text.contains("Nothing is damaged"), "{text}");
    run(&["repair", path, "--apply"], 0);
    assert_eq!(world.snapshot(), before);
    assert_eq!(world.undo_folder(), None);
}

#[test]
fn check_and_dry_runs_write_nothing() {
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 2);
    let world = World::new(&[(OLD, bytes)]);
    let before = world.snapshot();
    let path = world.root.to_str().unwrap();
    let text = run(&["check", path], 1);
    assert!(text.contains("1 damaged chunk") && text.contains("--backup"), "{text}");
    run(&["repair", path], 1);
    // The damaged file would be left alone, and a script must know.
    assert!(run(&["slim", path], 1).contains("left alone: region"));
    assert_eq!(world.snapshot(), before);
    assert_eq!(world.undo_folder(), None);
}

#[test]
fn repair_then_undo() {
    let mut bytes = terrain(&chunks());
    spoil(&mut bytes, 2);
    let world = World::new(&[(OLD, bytes)]);
    let before = world.snapshot();
    let path = world.root.to_str().unwrap();

    let report = json(&["repair", path, "--apply", "--json"], 0);
    assert_eq!(report[0]["damaged"], 1);
    assert_eq!(report[0]["applied"], true);
    let undo = world.undo_folder().unwrap();
    assert_eq!(Path::new(report[0]["undo"].as_str().unwrap()).file_name(), undo.file_name());
    assert!(healthy(&world.get(OLD)) >= 5);
    run(&["check", path], 0);

    let text = run(&["undo", undo.to_str().unwrap()], 0);
    assert!(text.contains("1 file put back"), "{text}");
    assert_eq!(world.snapshot(), before);
    assert_eq!(world.undo_folder(), None);
}

#[test]
fn a_backup_from_before_the_new_folders_still_helps() {
    let good = terrain(&chunks());
    let mut bytes = good.clone();
    halve(&mut bytes, 1);
    halve(&mut bytes, 4);
    let player = "0f1e2d3c-0000-4000-8000-000000000000.dat";
    let world = World::new(&[(NEW, bytes), (&format!("players/data/{player}"), b"broken".to_vec())]);
    let backup = World::new(&[(OLD, good.clone()), (&format!("playerdata/{player}"), level("a player"))]);
    let args = [
        "repair",
        world.root.to_str().unwrap(),
        "--backup",
        backup.root.to_str().unwrap(),
        "--apply",
        "--json",
    ];
    let report = json(&args, 0);
    let problems = report[0]["regions"][0]["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 2, "{report:#}");
    assert!(problems.iter().all(|p| p["remedy"].to_string().contains("backup")), "{report:#}");
    assert_eq!(healthy(&world.get(NEW)), 6);
    assert_eq!(world.get(&format!("players/data/{player}")), level("a player"));
    assert!(!world.root.join("region").exists());
}

#[test]
fn level_dat_comes_back_from_its_old_copy() {
    for broken in [Some(Vec::new()), None] {
        let world = World::new(&[(OLD, terrain(&chunks())), ("level.dat_old", level("Yesterday"))]);
        match &broken {
            Some(bytes) => world.put("level.dat", bytes),
            None => fs::remove_file(world.root.join("level.dat")).unwrap(),
        }
        let path = world.root.to_str().unwrap();
        let text = run(&["check", path], 1);
        assert!(text.contains("level.dat_old") && text.contains("Yesterday"), "{text}");
        run(&["repair", path, "--apply"], 0);
        assert_eq!(world.get("level.dat"), level("Yesterday"));
        run(&["undo", world.undo_folder().unwrap().to_str().unwrap()], 0);
        assert_eq!(fs::read(world.root.join("level.dat")).ok(), broken);
    }
}

#[test]
fn what_cannot_be_fixed_is_said() {
    let world = World::new(&[(OLD, terrain(&chunks()))]);
    world.put("level.dat", b"not a level");
    let path = world.root.to_str().unwrap();
    let text = run(&["repair", path, "--apply"], 1);
    assert!(text.contains("no good copy"), "{text}");
    assert_eq!(world.get("level.dat"), b"not a level");
}

/// One visited chunk in the middle of a pre-explored region.
fn mostly_empty() -> World {
    let all: Vec<_> = (0..32)
        .flat_map(|z| (0..32).map(move |x| (x, z)))
        .map(|(x, z)| Chunk {
            sections: 2,
            ..Chunk::new(x, z).inhabited(if (x, z) == (20, 20) { 500 } else { 0 })
        })
        .collect();
    let pos = RegionPos::new(0, 0);
    let animals = [(5, 28, Some("Bessie")), (28, 5, None)]
        .map(|(x, z, name)| (ChunkPos::new(x, z), entities(ChunkPos::new(x, z), name)));
    World::new(&[(OLD, terrain(&all)), ("entities/r.0.0.mca", file(pos, animals))])
}

#[test]
fn slim_keeps_what_matters_and_can_be_undone() {
    let world = mostly_empty();
    let before = world.snapshot();
    let path = world.root.to_str().unwrap();
    let report = json(&["slim", path, "--apply", "--json"], 0);
    // The visited chunk, the spawn and the named cow, each with two chunks around.
    assert_eq!(healthy(&world.get(OLD)), 25 + 36 + 25, "{report:#}");
    assert!(report[0]["after"].as_u64() < report[0]["before"].as_u64());
    let cows = world.get("entities/r.0.0.mca");
    let cows = repair::diagnose(
        Region::new(&cows, RegionPos::new(0, 0), Kind::Entities),
        NO_EXTERNAL,
        &[],
        Default::default(),
    );
    assert_eq!(cows.report.healthy, 1, "only the named cow stays");

    // Nothing left to remove: no second undo folder.
    let undo = world.undo_folder().unwrap();
    let text = run(&["slim", path, "--apply"], 0);
    assert!(!text.contains("untoast undo"), "{text}");
    run(&["undo", undo.to_str().unwrap()], 0);
    assert_eq!(world.snapshot(), before);
    assert_eq!(world.undo_folder(), None);
}

#[test]
fn slim_options() {
    let world = mostly_empty();
    let path = world.root.to_str().unwrap();
    let removed = |args: &[&str]| {
        let report = json(&[&["slim", path, "--json"], args].concat(), 0);
        report[0]["dimensions"][0]["removed"].as_u64().unwrap()
    };
    let usual = 1024 - 86;
    assert_eq!(removed(&[]), usual);
    assert_eq!(removed(&["--margin", "0"]), 1024 - 1 - 16 - 1);
    // Eight chunks on a side and two around, six of which the spawn already keeps.
    assert_eq!(removed(&["--keep", "-100,-100,127,127"]), usual - (100 - 36));
    assert_eq!(removed(&["--visited-under", "60", "--margin", "0"]), 1024 - 16 - 1);
    assert_eq!(removed(&["--dimension", "overworld"]), usual);
    assert!(run(&["slim", path, "--dimension", "aether"], 2).contains("This world has: Overworld"));
}

#[test]
fn undo_refuses_to_throw_away_what_was_played_since() {
    let world = mostly_empty();
    let path = world.root.to_str().unwrap();
    run(&["slim", path, "--apply"], 0);
    let undo = world.undo_folder().unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    fs::File::options().write(true).open(world.root.join(OLD)).unwrap().set_modified(later).unwrap();
    let text = run(&["undo", undo.to_str().unwrap()], 2);
    assert!(text.contains("--force"), "{text}");
    assert!(undo.exists());
    run(&["undo", undo.to_str().unwrap(), "--force"], 0);
}

#[test]
fn a_server_folder_with_several_worlds() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["world", "world_nether"] {
        let sub = if name == "world" { "region" } else { "DIM-1/region" };
        fs::create_dir_all(dir.path().join(name).join(sub)).unwrap();
        fs::write(dir.path().join(name).join(sub).join("r.0.0.mca"), terrain(&chunks())).unwrap();
        fs::write(dir.path().join(name).join("level.dat"), level(name)).unwrap();
    }
    fs::create_dir(dir.path().join("plugins")).unwrap();
    let report = json(&["check", dir.path().to_str().unwrap(), "--json"], 0);
    let names: Vec<_> =
        report.as_array().unwrap().iter().map(|world| world["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["world", "world_nether"]);
}

#[test]
fn mistakes_get_an_explanation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    assert!(run(&["check", path], 2).contains("level.dat"));
    assert!(run(&["check", "/nowhere/at/all"], 2).contains("not a folder"));
    assert!(run(&["undo", path], 2).contains("not an untoast undo folder"));
    assert!(run(&["repair", path, "--no-undo"], 2).contains("--apply"));
}

#[test]
#[cfg(unix)]
fn a_world_in_use_is_not_touched() {
    use std::process::Stdio;
    let mut bytes = terrain(&chunks());
    spoil(&mut bytes, 2);
    let world = World::new(&[(OLD, bytes), ("session.lock", vec![0xe2, 0x98, 0x83])]);
    let path = world.root.to_str().unwrap();
    // Another process holds the lock, the way Java does.
    let script = "import fcntl,sys,time; f=open(sys.argv[1],'r+b'); fcntl.lockf(f,fcntl.LOCK_EX); print('ok',flush=True); time.sleep(60)";
    let lock = world.root.join("session.lock");
    let Ok(mut game) = Command::new("python3").args(["-c", script]).arg(lock).stdout(Stdio::piped()).spawn()
    else {
        return eprintln!("skipped: no python3 here");
    };
    use std::io::Read;
    game.stdout.as_mut().unwrap().read_exact(&mut [0; 3]).unwrap();

    let before = world.snapshot();
    assert!(run(&["check", path], 1).contains("open in Minecraft"));
    assert!(run(&["repair", path, "--apply"], 2).contains("Stop the server"));
    assert!(run(&["slim", path, "--apply"], 2).contains("Stop the server"));
    assert_eq!(world.snapshot(), before);
    game.kill().unwrap();
    game.wait().unwrap();
    run(&["repair", path, "--apply"], 0);
}

#[cfg(unix)]
#[test]
fn links_lead_nowhere_and_it_is_said() {
    use std::os::unix::fs::symlink;
    let mut bytes = terrain(&chunks());
    spoil(&mut bytes, 3);
    let world = World::new(&[("DIM1/region/r.0.0.mca", terrain(&chunks()))]);
    let outside = world.root.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("r.0.0.mca"), &bytes).unwrap();
    symlink(&outside, world.root.join("region")).unwrap();
    symlink(outside.join("r.0.0.mca"), world.root.join("DIM1/region/r.1.0.mca")).unwrap();

    let text = run(&["repair", world.root.to_str().unwrap(), "--apply"], 0);
    assert!(text.contains("region is a link"), "{text}");
    assert!(text.contains("DIM1/region/r.1.0.mca is a link"), "{text}");
    assert_eq!(fs::read(outside.join("r.0.0.mca")).unwrap(), bytes);

    // In a server folder a linked world is left alone. Named, it is fine.
    let server = world.root.parent().unwrap().join("server");
    fs::create_dir(&server).unwrap();
    symlink(&world.root, server.join("world")).unwrap();
    assert!(run(&["check", server.to_str().unwrap()], 2).contains("no Minecraft Java world"));
    run(&["check", server.join("world").to_str().unwrap()], 0);
}

#[test]
fn the_backup_of_another_world_is_refused() {
    let good = terrain(&chunks());
    let mut bytes = good.clone();
    halve(&mut bytes, 1);
    let world = World::new(&[(OLD, bytes), ("level.dat", level_with_seed("Home", 1))]);
    let other = World::new(&[(OLD, good.clone()), ("level.dat", level_with_seed("Away", 2))]);
    let same = World::new(&[(OLD, good), ("level.dat", level_with_seed("Home", 1))]);
    let before = world.snapshot();
    let repair = |backup: &World, code| {
        let (path, backup) = (world.root.to_str().unwrap(), backup.root.to_str().unwrap());
        run(&["repair", path, "--backup", backup, "--apply"], code)
    };
    assert!(repair(&other, 2).contains("another world"));
    assert_eq!(world.snapshot(), before);
    assert!(repair(&same, 0).contains("from an older copy"));
    assert_eq!(healthy(&world.get(OLD)), 6);
}

#[test]
fn several_worlds_each_get_their_own_backup() {
    let dir = tempfile::tempdir().unwrap();
    let put = |folder: &str, bytes: &[u8]| {
        let folder = dir.path().join(folder);
        fs::create_dir_all(folder.join("region")).unwrap();
        fs::write(folder.join(OLD), bytes).unwrap();
        fs::write(folder.join("level.dat"), level("Same name")).unwrap();
    };
    let updated = |time| terrain(&chunks().into_iter().map(|c| c.updated(time)).collect::<Vec<_>>());
    let (one, two) = (updated(1000), updated(2000));
    for (name, good) in [("server/one", &one), ("server/two", &two), ("server/new", &two)] {
        let mut bytes = good.clone();
        halve(&mut bytes, 1);
        put(name, &bytes);
    }
    put("backup/one", &one);
    put("backup/two", &two);
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    let (server, backup) = (path("server"), path("backup"));

    let single = run(&["repair", &server, "--backup", &path("backup/one"), "--apply"], 2);
    assert!(single.contains("backup of a single world"), "{single}");
    let text = run(&["repair", &server, "--backup", &backup, "--apply"], 0);
    assert!(text.contains("has no copy of this world"), "{text}");
    let content = |bytes: &[u8]| bytes[stored(bytes, 1)].to_vec();
    for (name, good) in [("server/one", &one), ("server/two", &two)] {
        assert_eq!(content(&fs::read(dir.path().join(name).join(OLD)).unwrap()), content(good), "{name}");
    }
}

#[test]
fn a_blank_region_file_is_neither_deleted_nor_forgotten() {
    let good = terrain(&chunks());
    let zeros = vec![0; good.len()];
    let world = World::new(&[(OLD, zeros.clone())]);
    let path = world.root.to_str().unwrap();
    let text = run(&["repair", path, "--apply"], 1);
    assert!(text.contains("the file header is blank") && !text.contains("Repaired"), "{text}");
    assert_eq!(world.get(OLD), zeros);
    let backup = World::new(&[(OLD, good)]);
    run(&["repair", path, "--backup", backup.root.to_str().unwrap(), "--apply"], 0);
    assert_eq!(healthy(&world.get(OLD)), 6);
}

#[test]
fn a_player_left_with_only_the_old_copy_comes_back() {
    let old = "playerdata/0f1e2d3c-0000-4000-8000-000000000000.dat_old";
    let new = old.trim_end_matches("_old");
    let world = World::new(&[(OLD, terrain(&chunks())), (old, level("a player"))]);
    let path = world.root.to_str().unwrap();
    assert!(run(&["check", path], 1).contains("the file is missing"));
    run(&["repair", path, "--apply"], 0);
    assert_eq!(world.get(new), level("a player"));
    run(&["undo", world.undo_folder().unwrap().to_str().unwrap()], 0);
    assert!(!world.root.join(new).exists());
}

#[test]
fn what_a_stopped_run_left_is_told_then_swept() {
    let world = World::new(&[(OLD, terrain(&chunks())), ("region/r.0.0.mca.untoast-tmp", vec![1; 100])]);
    let path = world.root.to_str().unwrap();
    assert!(run(&["check", path], 0).contains(".untoast-tmp"));
    run(&["repair", path, "--apply"], 0);
    assert_eq!(fs::read_dir(world.root.join("region")).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn what_cannot_be_read_is_not_taken_for_damage() {
    // Chunk 0, 0 is in a file of its own, which belongs to somebody else.
    let big = untoast_core::region::Stored { external: true, ..Chunk::new(0, 0).stored() };
    let mut builder = untoast_core::region::Builder::new(RegionPos::new(0, 0));
    builder.set(0, big, 1);
    builder.set(1, Chunk::new(1, 0).stored(), 1);
    let built = builder.build();
    let world = World::new(&[(OLD, built.bytes)]);
    for (pos, data) in &built.external {
        world.put(&format!("region/c.{}.{}.mcc", pos.x, pos.z), data);
    }
    let path = world.root.to_str().unwrap();
    run(&["check", path], 0);
    if !forbid(&world.root.join("region/c.0.0.mcc"), 0) {
        return;
    }
    let before = world.get(OLD);
    let text = run(&["repair", path, "--apply"], 1);
    assert!(text.contains("c.0.0.mcc") && text.contains("left as it is"), "{text}");
    assert_eq!(world.get(OLD), before);
    assert_eq!(world.undo_folder(), None);
    assert!(run(&["slim", path, "--apply"], 2).contains("c.0.0.mcc"));

    // The same goes for a backup: better to stop than to use less than it has.
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 1);
    let world = World::new(&[(OLD, bytes)]);
    let backup = World::new(&[(OLD, terrain(&chunks()))]);
    forbid(&backup.root.join(OLD), 0);
    let before = world.snapshot();
    let args = ["repair", world.root.to_str().unwrap(), "--backup", backup.root.to_str().unwrap(), "--apply"];
    assert!(run(&args, 1).contains("in the backup"));
    assert_eq!(world.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn a_lock_that_cannot_be_read_stops_everything_but_a_check() {
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 1);
    let world = World::new(&[(OLD, bytes), ("session.lock", vec![0xe2, 0x98, 0x83])]);
    let path = world.root.to_str().unwrap();
    if !forbid(&world.root.join("session.lock"), 0) {
        return;
    }
    run(&["check", path], 1);
    assert!(run(&["repair", path, "--apply"], 2).contains("--force"));
    // Readable is enough to see that nobody holds it.
    forbid(&world.root.join("session.lock"), 0o444);
    run(&["repair", path, "--apply"], 0);
}

#[cfg(unix)]
#[test]
fn an_error_on_the_way_tells_how_to_go_back() {
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 1);
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "b"] {
        fs::create_dir_all(dir.path().join(name).join("region")).unwrap();
        fs::create_dir_all(dir.path().join(name).join("DIM1/region")).unwrap();
        fs::write(dir.path().join(name).join(OLD), &bytes).unwrap();
        fs::write(dir.path().join(name).join("DIM1").join(OLD), &bytes).unwrap();
        fs::write(dir.path().join(name).join("level.dat"), level(name)).unwrap();
    }
    if !forbid(&dir.path().join("a/DIM1/region"), 0o500) {
        return;
    }
    let output = untoast(&["repair", dir.path().to_str().unwrap(), "--apply", "--json"]);
    forbid(&dir.path().join("a/DIM1/region"), 0o700);
    assert_eq!(output.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report[0]["error"].is_string(), "{report:#}");
    // The other world was repaired all the same.
    assert_eq!(report[1]["name"], "b");
    assert_eq!(healthy(&fs::read(dir.path().join("b").join(OLD)).unwrap()), 6);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(errors.contains("a.untoast-") && errors.contains("Keeping the original files"), "{errors}");
}

#[cfg(unix)]
#[test]
fn a_backup_with_links_is_refused() {
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 1);
    let world = World::new(&[(OLD, bytes)]);
    let backup = World::new(&[]);
    let outside = backup.root.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, backup.root.join("region")).unwrap();
    let args = ["repair", world.root.to_str().unwrap(), "--backup", backup.root.to_str().unwrap()];
    assert!(run(&args, 2).contains("links are not followed"));
}

fn removed(world: &World, args: &[&str], code: i32) -> Value {
    let path = world.root.to_str().unwrap();
    json(&[&["slim", path, "--json"], args].concat(), code)[0]["dimensions"].clone()
}

#[test]
fn slim_leaves_alone_what_the_game_could_not_make_again() {
    let plain = |x: i32, visited| {
        let all: Vec<_> = (0..16).map(|z| Chunk { sections: 2, ..Chunk::new(x, z) }).collect();
        let first = all[0].clone().inhabited(if visited { 500 } else { 0 });
        terrain(&[&[first], &all[1..]].concat())
    };
    let world = World::new(&[
        (OLD, plain(20, true)),
        ("DIM1/region/r.0.0.mca", plain(20, false)),
        ("dimensions/ae2/spatial_storage/region/r.0.0.mca", plain(20, true)),
    ]);
    let found = removed(&world, &[], 0);
    assert!(found[0]["removed"].as_u64() > Some(0) && found[0]["left_alone"].is_null(), "{found:#}");
    assert_eq!(found[1]["left_alone"]["doubt"], "unvisited");
    assert_eq!(found[2]["left_alone"]["doubt"], "modded");
    let named = removed(&world, &["--dimension", "ae2:spatial_storage"], 0);
    assert_eq!(named[0]["removed"], 13);
    let text = run(&["slim", world.root.to_str().unwrap()], 0);
    assert!(text.contains("--dimension ae2:spatial_storage") && text.contains("--dimension End"), "{text}");
}

#[test]
fn slim_stops_where_it_cannot_tell_what_to_keep() {
    let world = mostly_empty();
    let before = world.snapshot();
    world.put("data/chunks.dat", b"not a list of forced chunks");
    let path = world.root.to_str().unwrap();
    let text = run(&["slim", path, "--apply"], 1);
    assert!(text.contains("data/chunks.dat") && text.contains("left alone"), "{text}");
    fs::remove_file(world.root.join("data/chunks.dat")).unwrap();
    assert_eq!(world.snapshot(), before);

    // The animals cannot all be read: the land under them stays.
    let mut animals = world.get("entities/r.0.0.mca");
    let at = stored(&animals, 5 * 32 + 28);
    animals[at].fill(0);
    world.put("entities/r.0.0.mca", &animals);
    let before = world.snapshot();
    let text = run(&["slim", path, "--apply"], 1);
    assert!(text.contains("entities/r.0.0.mca"), "{text}");
    assert_eq!(world.snapshot(), before);
}

#[test]
fn slim_reads_the_villages_of_1_12() {
    let world = mostly_empty();
    let usual = removed(&world, &["--margin", "0"], 0)[0]["removed"].as_u64().unwrap();
    let mut w = Writer::root();
    w.compound("data");
    w.compound("Features");
    w.compound("[20,20]");
    w.string("id", "Village");
    w.int_array("BB", &[20 * 16, 60, 20 * 16, 25 * 16, 90, 22 * 16]);
    w.end();
    w.end();
    w.end();
    world.put("data/Village.dat", &gzip(&w.finish()));
    assert_eq!(removed(&world, &["--margin", "0"], 0)[0]["removed"].as_u64(), Some(usual - (6 * 3 - 1)));
}

#[test]
fn slim_without_an_undo_folder_says_so_only_when_it_wrote() {
    let world = mostly_empty();
    let path = world.root.to_str().unwrap();
    let args = ["slim", path, "--apply", "--no-undo"];
    assert!(run(&args, 0).contains("without an undo folder"));
    assert_eq!(world.undo_folder(), None);
    let before = world.snapshot();
    let text = run(&args, 0);
    assert!(text.contains("Nothing to remove") && !text.contains("Done"), "{text}");
    assert_eq!(world.snapshot(), before);
}

#[test]
fn a_file_too_big_to_open_is_never_replaced() {
    let mut big = Writer::root();
    big.long_array("everything", &vec![7; 9 << 20]);
    let big = gzip(&big.finish());
    let world = World::new(&[(OLD, terrain(&chunks())), ("data/mod.dat", big)]);
    let backup = World::new(&[(OLD, terrain(&chunks())), ("data/mod.dat", level("old"))]);
    let before = world.snapshot();
    let (path, backup) = (world.root.to_str().unwrap(), backup.root.to_str().unwrap());
    let text = run(&["repair", path, "--backup", backup, "--apply"], 0);
    assert!(text.contains("Too big to be checked") && text.contains("data/mod.dat"), "{text}");
    assert_eq!(world.snapshot(), before);
}

#[cfg(unix)]
#[test]
fn undo_finds_its_world_whatever_the_names() {
    // As in a container: the undo folder has to go into the world, which has a
    // folder of the same name.
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 1);
    let dir = tempfile::tempdir().unwrap();
    for name in ["data", "a.untoast-b"] {
        let above = dir.path().join(format!("above {name}"));
        let root = above.join(name);
        fs::create_dir_all(root.join("region")).unwrap();
        fs::create_dir_all(root.join(name)).unwrap();
        fs::write(root.join(OLD), &bytes).unwrap();
        fs::write(root.join("level.dat"), []).unwrap();
        fs::write(root.join("level.dat_old"), level("Home")).unwrap();
        let inside = name == "data";
        if inside && !forbid(&above, 0o500) {
            continue;
        }
        run(&["repair", root.to_str().unwrap(), "--apply"], 0);
        forbid(&above, 0o700);
        assert_eq!(healthy(&fs::read(root.join(OLD)).unwrap()), 6);
        let folder = if inside { &root } else { &above };
        let is_undo =
            |path: &PathBuf| path.to_string_lossy().rsplit('/').next().unwrap().contains(".untoast-2");
        let undo = fs::read_dir(folder).unwrap().map(|e| e.unwrap().path()).find(is_undo).unwrap();
        run(&["undo", undo.to_str().unwrap()], 0);
        assert_eq!(fs::read(root.join(OLD)).unwrap(), bytes, "{name}");
        assert_eq!(fs::read(root.join("level.dat")).unwrap(), b"", "{name}");
        assert!(!undo.exists() && !root.join(name).join("level.dat").exists());
    }
}

#[test]
fn undo_sweeps_what_a_stopped_run_did_not_announce() {
    let mut bytes = terrain(&chunks());
    halve(&mut bytes, 1);
    let world = World::new(&[(OLD, bytes)]);
    let before = world.snapshot();
    run(&["repair", world.root.to_str().unwrap(), "--apply"], 0);
    world.put("region/r.5.5.mca.untoast-tmp", &[1; 100]);
    run(&["undo", world.undo_folder().unwrap().to_str().unwrap()], 0);
    assert_eq!(world.snapshot(), before);
}

#[test]
fn chunks_that_no_list_names_survive_a_repair_and_a_slim() {
    let mut bytes = terrain(&chunks());
    let good = bytes.clone();
    bytes[..3 * 4].fill(0);
    halve(&mut bytes, 4);
    let world = World::new(&[(OLD, bytes)]);
    let path = world.root.to_str().unwrap();
    assert!(run(&["repair", path, "--apply", "--no-undo"], 0).contains("3 chunks no longer listed"));
    assert!(run(&["slim", path, "--apply", "--no-undo"], 0).contains("3 chunks no longer listed"));
    run(&["repair", path, "--resurrect", "--apply", "--no-undo"], 0);
    let now = world.get(OLD);
    assert!((0..4).all(|x| now[stored(&now, x)] == good[stored(&good, x)]));
}

#[test]
fn slim_leaves_the_overworld_alone_without_a_spawn() {
    let world = mostly_empty();
    world.put("level.dat", &[0; 500]);
    let before = world.snapshot();
    let path = world.root.to_str().unwrap();
    let text = run(&["slim", path, "--apply"], 1);
    assert!(text.contains("it says where the spawn is"), "{text}");
    assert_eq!(world.snapshot(), before);
    assert!(removed(&world, &["--dimension", "Overworld"], 0)[0]["removed"].as_u64() > Some(0));
}

#[test]
fn a_backup_that_proves_nothing_is_used_with_a_word() {
    let good = terrain(&chunks());
    let mut bytes = good.clone();
    halve(&mut bytes, 1);
    let world = World::new(&[(OLD, bytes), ("level.dat", level_with_seed("Home", 1))]);
    let path = world.root.to_str().unwrap();
    for (seed, told) in [(level("Home"), true), (level_with_seed("Home", 1), false)] {
        let backup = World::new(&[(OLD, good.clone()), ("level.dat", seed)]);
        let args = ["repair", path, "--backup", backup.root.to_str().unwrap()];
        let text = run(&args, 1);
        assert_eq!(text.contains("Nothing proves"), told, "{text}");
        #[cfg(unix)]
        assert!(text.contains(&format!("untoast {} --apply", args.join(" "))), "{text}");
    }
}

#[test]
fn a_player_comes_from_the_last_backup() {
    let player = "playerdata/0f1e2d3c-0000-4000-8000-000000000000.dat";
    let played = |time: i64| {
        let mut w = Writer::root();
        w.compound("Data");
        w.long("LastPlayed", time);
        w.end();
        gzip(&w.finish())
    };
    let backup = |time, name| World::new(&[("level.dat", played(time)), (player, level(name))]);
    let (old, recent) = (backup(1000, "old"), backup(2000, "recent"));
    for order in [[&old, &recent], [&recent, &old]] {
        let world = World::new(&[(OLD, terrain(&chunks())), (player, vec![0; 900])]);
        let [a, b] = order.map(|backup| backup.root.to_str().unwrap());
        run(&["repair", world.root.to_str().unwrap(), "--backup", a, "--backup", b, "--apply"], 0);
        assert_eq!(world.get(player), level("recent"));
    }
}
