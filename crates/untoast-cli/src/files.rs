//! Finds worlds on disk and lists what is in them.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use cap_std::fs::Dir;
use untoast_core::chunk::{Area, Kind};
use untoast_core::nbt::NbtError;
use untoast_core::pos::{RegionPos, external_file_name};
use untoast_core::world::{self, Item};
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
    /// New versions that a run did not have the time to put in place.
    pub unfinished: Vec<String>,
    /// The `.mcc` files. Nearly every chunk has none, and asking the disk each time
    /// would be slow.
    big: HashSet<String>,
}

/// A file that is there, but cannot be read or makes no sense.
pub struct Unreadable {
    pub path: String,
    pub why: String,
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
            unfinished: Vec::new(),
            big: HashSet::new(),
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
            if matches!(world::classify(&path), Some(Item::External { .. })) {
                self.big.insert(path.clone());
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
            if disk::unfinished(&path).is_some() {
                self.unfinished.push(path);
                continue;
            }
            // The game writes a player to a new file, then swaps. Stopped between the
            // two, only the old one is left.
            if let Some(player) = path.strip_suffix("_old").filter(|path| disk::ordinary(path))
                && world::classify(player) == Some(Item::Player)
                && !self.exists(player)
            {
                self.players.push(player.to_owned());
            }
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

    /// Whether something has this name, be it out of reach.
    pub fn exists(&self, path: &str) -> bool {
        !matches!(self.root.dir.symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound)
    }

    /// `None` when neither `level.dat` nor its old copy can be read.
    pub fn level(&self) -> Option<dat::Level> {
        let nbt = |name| dat::read(&disk::read(&self.root.dir, name).ok()?).ok();
        let mut level = ["level.dat", "level.dat_old"]
            .iter()
            .filter_map(|name| nbt(name))
            .find_map(|nbt| dat::Level::read(&nbt).ok())?;
        level.seed = level.seed.or_else(|| dat::seed(&nbt(world::SEED)?).ok()?);
        Some(level)
    }

    /// Reads the `.mcc` files that sit next to a region file.
    pub fn externals<'a>(&'a self, region: &'a RegionFile) -> Externals<'a> {
        Externals { world: self, region, error: RefCell::new(None) }
    }

    pub fn forced_chunks(&self, dimension: &str) -> Result<Vec<ChunkPos>, Unreadable> {
        self.gather(&world::forced_chunk_paths(dimension), dat::forced_chunks)
    }

    /// The structures that worlds from before 1.13 keep out of the chunks.
    pub fn old_structures(&self, dimension: &str) -> Result<Vec<Area>, Unreadable> {
        self.gather(&world::old_structure_paths(dimension), dat::old_structures)
    }

    /// Reads one thing in all these files. Those that do not exist are fine, but
    /// the others count.
    fn gather<T>(
        &self,
        paths: &[String],
        read: fn(&[u8]) -> Result<Vec<T>, NbtError>,
    ) -> Result<Vec<T>, Unreadable> {
        let mut all = Vec::new();
        for path in paths {
            let failed = |why: String| Unreadable { path: path.clone(), why };
            let bytes = match disk::read(&self.root.dir, path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(failed(e.to_string())),
            };
            let nbt = dat::read(&bytes).map_err(|fault| failed(fault.to_string()))?;
            all.extend(read(&nbt).map_err(|e| failed(e.to_string()))?);
        }
        Ok(all)
    }
}

/// The `.mcc` files of a region. One that is there but cannot be read is not a
/// missing one: `error` remembers it.
pub struct Externals<'a> {
    world: &'a World,
    region: &'a RegionFile,
    error: RefCell<Option<String>>,
}

impl Externals<'_> {
    pub fn get(&self, pos: ChunkPos) -> Option<Vec<u8>> {
        let path = world::region_path(&self.region.dimension, self.region.kind, &external_file_name(pos));
        if !self.world.big.contains(&path) {
            return None;
        }
        match disk::read(&self.world.root.dir, &path) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    *self.error.borrow_mut() = Some(format!("{path}: {e}"));
                }
                None
            }
        }
    }

    pub fn error(&self) -> Option<String> {
        self.error.borrow().clone()
    }
}

/// The region files of a backup, whatever layout it uses: a world saved before
/// 26.1 can still repair one that has moved to the new folders.
pub struct BackupIndex {
    pub world: World,
    /// Whether both worlds told their seed, and it is the same.
    pub verified: bool,
    /// When this copy was last played.
    pub played: Option<i64>,
    regions: HashMap<(String, Kind, RegionPos), usize>,
}

impl BackupIndex {
    /// Finds the copy of `of` in a backup. `alone` is false when the user gave a
    /// folder with several worlds: `None` then means that the backup has others.
    pub fn open(path: &Path, of: &World, alone: bool) -> Result<Option<Self>> {
        let mut worlds = find_worlds(path)?;
        let name = |spot: &Spot| spot.path.canonicalize().ok()?.file_name().map(ToOwned::to_owned);
        let several = worlds.len() > 1;
        if several || !alone {
            let wanted = name(&of.root);
            worlds.retain(|spot| name(spot) == wanted);
        }
        if worlds.is_empty() {
            return match (several, alone) {
                (true, true) => bail!("{} holds several worlds, name one of them", path.display()),
                (true, false) => Ok(None),
                (false, _) => bail!(
                    "{} is the backup of a single world. Name the world to repair, not the folder with all of them.",
                    path.display()
                ),
            };
        }
        let world = World::open(worlds.remove(0))?;
        // The same place in another world holds something else.
        let (ours, theirs) = (of.level().unwrap_or_default(), world.level().unwrap_or_default());
        let verified = ours.seed.is_some() && ours.seed == theirs.seed;
        if !verified && ours.seed.is_some() && theirs.seed.is_some() {
            bail!(
                "{} is a backup of another world: it was not made from the same seed as {}",
                world.root.path.display(),
                of.root.path.display()
            );
        }
        if let Some(link) = world.links.first() {
            bail!(
                "{} is a link in the backup {}, and links are not followed. Give a backup without it.",
                link,
                world.root.path.display()
            );
        }
        let regions = world
            .regions
            .iter()
            .enumerate()
            .map(|(i, file)| ((world::dimension_name(&file.dimension), file.kind, file.pos), i))
            .collect();
        Ok(Some(Self { world, verified, played: theirs.played, regions }))
    }

    pub fn region(&self, like: &RegionFile) -> Option<&RegionFile> {
        let key = (world::dimension_name(&like.dimension), like.kind, like.pos);
        self.regions.get(&key).map(|i| &self.world.regions[*i])
    }

    /// The same `.dat` file. Players moved from `playerdata/` to `players/data/`.
    pub fn dat(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        let file = path.rsplit('/').next().unwrap_or(path);
        let twins = match world::classify(path) {
            Some(Item::Player) => {
                ["players/data/", "playerdata/"].map(|folder| format!("{folder}{file}")).to_vec()
            }
            _ => vec![path.to_owned()],
        };
        for twin in twins {
            match disk::read(&self.world.root.dir, &twin) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                other => return other.map(Some),
            }
        }
        Ok(None)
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

pub fn is_world(dir: &Dir) -> bool {
    ["level.dat", "level.dat_old", "region", "dimensions/minecraft/overworld/region"]
        .iter()
        .any(|name| dir.symlink_metadata(name).is_ok())
}

/// Proof that no game has this world open. Minecraft locks `session.lock`; while
/// we hold it, the game cannot start on this world either.
pub struct Lock {
    _file: Option<File>,
}

#[derive(Debug)]
pub enum Busy {
    Open,
    /// Nobody can tell.
    Unsure(io::Error),
}

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open => f.write_str("is open in Minecraft. Stop the server or leave the world first."),
            Self::Unsure(e) => write!(
                f,
                "may be open in Minecraft: its session.lock cannot be read ({e}).\nRun untoast as the owner of the world, or stop the server and add --force."
            ),
        }
    }
}

impl Lock {
    pub fn none() -> Self {
        Self { _file: None }
    }

    pub fn take(world: &Dir) -> Result<Self, Busy> {
        const NAME: &str = "session.lock";
        let (file, write) = match disk::open(world, NAME, true) {
            Ok(file) => (file, true),
            // Some copies have none.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::none()),
            // Not ours to write, but a lock can still be seen.
            Err(_) => (disk::open(world, NAME, false).map_err(Busy::Unsure)?, false),
        };
        if try_lock(&file, write) { Ok(Self { _file: Some(file) }) } else { Err(Busy::Open) }
    }
}

/// Java uses record locks on Unix, which `File::try_lock` would not see.
#[cfg(unix)]
fn try_lock(file: &File, write: bool) -> bool {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use rustix::io::Errno;
    let how =
        if write { FlockOperation::NonBlockingLockExclusive } else { FlockOperation::NonBlockingLockShared };
    !matches!(fcntl_lock(file, how), Err(Errno::ACCESS | Errno::AGAIN))
}

#[cfg(not(unix))]
fn try_lock(file: &File, write: bool) -> bool {
    let lock = if write { file.try_lock() } else { file.try_lock_shared() };
    !matches!(lock, Err(std::fs::TryLockError::WouldBlock))
}
