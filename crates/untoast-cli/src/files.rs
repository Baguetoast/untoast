//! Finds worlds on disk and lists what is in them.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cap_std::fs::Dir;
use untoast_core::chunk::Kind;
use untoast_core::pos::{RegionPos, external_file_name};
use untoast_core::world::{self, Item, is_overworld};
use untoast_core::{ChunkPos, dat};

use crate::disk;

/// A world on disk, held open.
pub struct Spot {
    /// Only to show, and to find what sits next to it.
    pub path: PathBuf,
    pub dir: Dir,
}

impl Spot {
    pub fn named(path: &Path) -> Result<Self> {
        let dir = disk::folder(path).with_context(|| format!("cannot open {}", path.display()))?;
        Ok(Self { path: path.to_owned(), dir })
    }
}

pub struct RegionFile {
    /// Relative to the world, with `/`.
    pub path: String,
    pub dimension: String,
    pub kind: Kind,
    pub pos: RegionPos,
    pub size: u64,
}

pub struct World {
    pub root: Spot,
    pub regions: Vec<RegionFile>,
    pub players: Vec<String>,
    pub data: Vec<String>,
    pub size: u64,
    /// Links to region files, or to folders that may hold some. Not followed.
    pub links: Vec<String>,
}

impl World {
    pub fn open(root: Spot) -> Result<Self> {
        let mut world = Self {
            root,
            regions: Vec::new(),
            players: Vec::new(),
            data: Vec::new(),
            size: 0,
            links: Vec::new(),
        };
        world.walk("").with_context(|| format!("cannot read {}", world.root.path.display()))?;
        world.regions.sort_by_key(|file| std::cmp::Reverse(file.size));
        world.players.sort();
        world.data.sort();
        world.links.sort();
        Ok(world)
    }

    fn walk(&mut self, folder: &str) -> Result<()> {
        for entry in self.root.dir.read_dir(if folder.is_empty() { "." } else { folder })? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = if folder.is_empty() { name.clone() } else { format!("{folder}/{name}") };
            let meta = entry.metadata()?;
            if meta.is_dir() {
                if !name.contains(".untoast-") {
                    self.walk(&path)?;
                }
                continue;
            }
            if meta.is_symlink() {
                let holds_chunks = |path: &str| {
                    let region = |folder: &str| format!("{folder}/r.0.0.mca");
                    disk::ordinary(path)
                        || disk::ordinary(&region(path))
                        || disk::ordinary(&region(&format!("{path}/region")))
                        || path == "dimensions"
                };
                if holds_chunks(&path) {
                    self.links.push(path);
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            self.size += meta.len();
            if !disk::ordinary(&path) {
                continue;
            }
            match world::classify(&path) {
                Some(Item::Region { dimension, kind, pos }) => {
                    self.regions.push(RegionFile { path, dimension, kind, pos, size: meta.len() });
                }
                Some(Item::Player) => self.players.push(path),
                Some(Item::Data) => self.data.push(path),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn read(&self, path: &str) -> Result<Vec<u8>> {
        disk::read(&self.root.dir, path).with_context(|| format!("cannot read {path}"))
    }

    pub fn level(&self) -> dat::Level {
        ["level.dat", "level.dat_old"]
            .iter()
            .filter_map(|name| disk::read(&self.root.dir, name).ok())
            .filter_map(|bytes| dat::read(&bytes).ok())
            .find_map(|nbt| dat::Level::read(&nbt).ok())
            .unwrap_or_default()
    }

    /// Reads the `.mcc` files that sit next to a region file.
    pub fn external<'a>(&'a self, region: &'a RegionFile) -> impl Fn(ChunkPos) -> Option<Vec<u8>> + 'a {
        move |pos| {
            let path = world::region_path(&region.dimension, region.kind, &external_file_name(pos));
            disk::read(&self.root.dir, &path).ok()
        }
    }

    pub fn forced_chunks(&self, dimension: &str) -> Vec<ChunkPos> {
        world::forced_chunk_paths(dimension)
            .iter()
            .filter_map(|path| disk::read(&self.root.dir, path).ok())
            .filter_map(|bytes| dat::read(&bytes).ok())
            .flat_map(|nbt| dat::forced_chunks(&nbt).unwrap_or_default())
            .collect()
    }
}

/// The region files of a backup, whatever layout it uses: a world saved before
/// 26.1 can still repair one that has moved to the new folders.
pub struct BackupIndex {
    pub world: World,
    regions: HashMap<(String, Kind, RegionPos), usize>,
}

impl BackupIndex {
    pub fn open(path: &Path) -> Result<Self> {
        let mut worlds = find_worlds(path)?;
        if worlds.len() > 1 {
            bail!("{} holds several worlds, name one of them", path.display());
        }
        let world = World::open(worlds.remove(0))?;
        let regions = world
            .regions
            .iter()
            .enumerate()
            .map(|(i, file)| ((world::dimension_name(&file.dimension), file.kind, file.pos), i))
            .collect();
        Ok(Self { world, regions })
    }

    pub fn region(&self, like: &RegionFile) -> Option<&RegionFile> {
        let key = (world::dimension_name(&like.dimension), like.kind, like.pos);
        self.regions.get(&key).map(|i| &self.world.regions[*i])
    }

    /// The same `.dat` file. Players moved from `playerdata/` to `players/data/`.
    pub fn dat(&self, path: &str) -> Option<Vec<u8>> {
        let file = path.rsplit('/').next()?;
        let twin = match world::classify(path) {
            Some(Item::Player) => {
                ["players/data/", "playerdata/"].map(|folder| format!("{folder}{file}")).to_vec()
            }
            _ => vec![path.to_owned()],
        };
        twin.iter().find_map(|path| disk::read(&self.world.root.dir, path).ok())
    }
}

/// The world at `path`, or the ones inside it when it is a server folder.
pub fn find_worlds(path: &Path) -> Result<Vec<Spot>> {
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    let named = Spot::named(path)?;
    if is_world(&named.dir) {
        return Ok(vec![named]);
    }
    let mut worlds = Vec::new();
    for entry in named.dir.entries().with_context(|| format!("cannot read {}", path.display()))? {
        let entry = entry?;
        // A link could lead to the world of somebody else. Named, it is fine.
        if !entry.metadata().is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let text = name.to_string_lossy();
        if text.contains(".untoast-") || text.contains(char::is_control) {
            continue;
        }
        if let Ok(dir) = named.dir.open_dir(&name)
            && is_world(&dir)
        {
            worlds.push(Spot { path: path.join(&name), dir });
        }
    }
    worlds.sort_by(|a, b| a.path.cmp(&b.path));
    if worlds.is_empty() {
        bail!(
            "no Minecraft Java world in {}\nGive the folder that contains level.dat, or the server folder.",
            path.display()
        );
    }
    Ok(worlds)
}

fn is_world(dir: &Dir) -> bool {
    ["level.dat", "level.dat_old", "region", "dimensions/minecraft/overworld/region"]
        .iter()
        .any(|name| dir.symlink_metadata(name).is_ok())
}

/// Proof that no game has this world open. Minecraft locks `session.lock`; while
/// we hold it, the game cannot start on this world either.
pub struct Lock {
    _file: Option<File>,
}

impl Lock {
    pub fn take(world: &Dir) -> Result<Self, InUse> {
        // Absent in some copies, or on a read-only disk: nothing can be told.
        let Ok(file) = disk::open(world, "session.lock", true) else {
            return Ok(Self { _file: None });
        };
        if try_lock(&file) { Ok(Self { _file: Some(file) }) } else { Err(InUse) }
    }
}

#[derive(Debug)]
pub struct InUse;

/// Java uses record locks on Unix, which `File::try_lock` would not see.
#[cfg(unix)]
fn try_lock(file: &File) -> bool {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use rustix::io::Errno;
    !matches!(fcntl_lock(file, FlockOperation::NonBlockingLockExclusive), Err(Errno::ACCESS | Errno::AGAIN))
}

#[cfg(not(unix))]
fn try_lock(file: &File) -> bool {
    !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Chunks around the world spawn, which must not move.
pub fn spawn_chunks(level: &dat::Level, dimension: &str) -> Vec<ChunkPos> {
    let Some(spawn) = level.spawn.filter(|_| is_overworld(dimension)) else {
        return Vec::new();
    };
    (-3..=3).flat_map(|dz| (-3..=3).map(move |dx| ChunkPos::new(spawn.x + dx, spawn.z + dz))).collect()
}
