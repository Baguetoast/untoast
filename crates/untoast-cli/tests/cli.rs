//! Runs the real program on worlds broken on purpose.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;
use untoast_core::region::Region;
use untoast_core::testkit::{Chunk, NO_EXTERNAL, entities, file, level, terrain};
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

fn json(args: &[&str], code: i32) -> Value {
    serde_json::from_str(&run(args, code)).unwrap()
}

fn chunks() -> Vec<Chunk> {
    (0..6).map(|x| Chunk::new(x, 0).inhabited(100)).collect()
}

/// Spoils the stored bytes of a chunk, a third of the way in.
fn spoil(bytes: &mut [u8], x: usize) {
    let sector = u32::from_be_bytes([0, bytes[x * 4], bytes[x * 4 + 1], bytes[x * 4 + 2]]) as usize;
    let start = sector * 4096;
    let length = u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap()) as usize;
    bytes[start + 5 + length / 3..][..32].fill(0xAA);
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
    spoil(&mut bytes, 2);
    let world = World::new(&[(OLD, bytes)]);
    let before = world.snapshot();
    let path = world.root.to_str().unwrap();
    let text = run(&["check", path], 1);
    assert!(text.contains("1 damaged chunk") && text.contains("--backup"), "{text}");
    run(&["repair", path], 1);
    run(&["slim", path], 0);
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
    spoil(&mut bytes, 1);
    spoil(&mut bytes, 4);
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
    assert!(
        problems.iter().all(|p| p["remedy"]["how"] == "backup" || p["remedy"].to_string().contains("ackup"))
    );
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
