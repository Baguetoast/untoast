//! `slim`: takes out the chunks nobody has ever visited.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use anstream::println;
use anyhow::{Result, bail};
use rayon::prelude::*;
use serde::Serialize;
use untoast_core::chunk::Kind;
use untoast_core::pos::{ChunkSet, external_file_name};
use untoast_core::region::Region;
use untoast_core::repair::{self, diagnose};
use untoast_core::slim::{self, Doubt, Options, Plan, Summary, Tally, cared_for, plan};
use untoast_core::world::{dimension_name, region_path};
use untoast_core::{ChunkPos, RegionPos};

use crate::changes::Changes;
use crate::files::{Lock, RegionFile, Spot, Unreadable, World};
use crate::heal::write_region;
use crate::ui::{self, BOLD, DIM, GOOD, Progress, WARN, paint, plural, quote};

pub struct Settings {
    pub options: Options,
    pub dimensions: Vec<String>,
    pub apply: bool,
    pub undo: bool,
    pub force: bool,
    pub json: bool,
}

#[derive(Serialize)]
pub struct Outcome {
    world: PathBuf,
    name: Option<String>,
    version: Option<String>,
    /// Region files, before and after.
    before: u64,
    after: u64,
    dimensions: Vec<Dimension>,
    /// Files left alone because they are damaged.
    skipped: Vec<String>,
    /// Chunks that their file no longer lists, but still holds.
    unlisted: usize,
    /// Links that were not followed.
    links: Vec<String>,
    applied: bool,
    undo: Option<PathBuf>,
}

#[derive(Serialize)]
struct Dimension {
    path: String,
    #[serde(flatten)]
    tally: Tally,
    /// Why nothing was removed here.
    #[serde(skip_serializing_if = "Option::is_none")]
    left_alone: Option<Reason>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    /// Only until somebody names the dimension.
    Doubt(Doubt),
    /// This file says what to keep, and cannot be read.
    Unreadable(String),
}

struct Seen {
    /// Damaged or renamed, so it must not be rewritten.
    frozen: bool,
    /// Listed nowhere, but must stay in the file.
    loose: Vec<ChunkPos>,
    what: What,
}

enum What {
    Terrain(Box<Summary>),
    /// Chunks to keep for the animals in them.
    Pets(Vec<ChunkPos>),
}

impl Outcome {
    /// Whether everything could be looked at.
    pub fn complete(&self) -> bool {
        let unreadable = |d: &Dimension| {
            matches!(d.left_alone, Some(Reason::Unreadable(_) | Reason::Doubt(Doubt::NoSpawn)))
        };
        self.skipped.is_empty() && !self.dimensions.iter().any(unreadable)
    }
}

pub fn run(root: Spot, settings: &Settings) -> Result<Outcome> {
    let lock = Lock::take(&root.dir);
    if let Err(busy) = &lock
        && !settings.force
    {
        bail!("{} {busy}", root.path.display());
    }
    let world = World::open(root)?;
    let level = world.level();
    let files: Vec<&RegionFile> =
        world.regions.iter().filter(|file| wanted(file, &settings.dimensions)).collect();
    if files.is_empty() && !settings.dimensions.is_empty() {
        let mut names: Vec<_> = world.regions.iter().map(|file| dimension_name(&file.dimension)).collect();
        names.sort();
        names.dedup();
        bail!("no such dimension. This world has: {}", names.join(", "));
    }

    let progress = Progress::new("Reading region files", files.len(), settings.json);
    let seen: Vec<Option<Seen>> = files
        .par_iter()
        .map(|file| {
            let seen = look(&world, file);
            progress.tick();
            seen
        })
        .collect::<Result<_>>()?;
    drop(progress);

    let mut terrain: BTreeMap<&str, Vec<Summary>> = BTreeMap::new();
    let mut pets: HashMap<&str, Vec<ChunkPos>> = HashMap::new();
    let mut skipped = Vec::new();
    let mut loose: HashMap<&str, Vec<ChunkPos>> = HashMap::new();
    for (file, seen) in files.iter().zip(seen) {
        let Some(Seen { frozen, loose: stay, what }) = seen else {
            continue;
        };
        if !stay.is_empty() {
            loose.insert(&file.path, stay);
        }
        if frozen {
            skipped.push(file.path.clone());
        }
        match what {
            What::Terrain(summary) => terrain.entry(&file.dimension).or_default().push(*summary),
            What::Pets(chunks) => pets.entry(&file.dimension).or_default().extend(chunks),
        }
    }

    let named = !settings.dimensions.is_empty();
    let mut dimensions = Vec::new();
    let mut plans: HashMap<&str, HashMap<RegionPos, ChunkSet>> = HashMap::new();
    for (dimension, summaries) in &terrain {
        let mut leave = |reason| {
            let tally = Tally { chunks: summaries.iter().map(|s| s.present.len()).sum(), ..Tally::default() };
            dimensions.push(Dimension { path: (*dimension).to_owned(), tally, left_alone: Some(reason) });
        };
        if let Some(doubt) = Doubt::about(dimension, summaries, level.is_some()).filter(|_| !named) {
            leave(Reason::Doubt(doubt));
            continue;
        }
        // Without these, nobody knows what must stay.
        let listed = world.forced_chunks(dimension).and_then(|forced| {
            let structures = world.old_structures(dimension)?;
            Ok((forced, structures))
        });
        let (mut protected, structures) = match listed {
            Ok(listed) => listed,
            Err(Unreadable { path, why }) => {
                leave(Reason::Unreadable(format!("{path}: {why}")));
                continue;
            }
        };
        protected.extend(level.iter().flat_map(|level| level.spawn_chunks(dimension)));
        protected.extend(pets.remove(dimension).unwrap_or_default());
        let options = Options { structures, ..settings.options.clone() };
        let Plan { remove, tally } = plan(summaries, &protected, &options);
        dimensions.push(Dimension { path: (*dimension).to_owned(), tally, left_alone: None });
        plans.insert(dimension, remove);
    }

    let changes = if settings.apply { Some(Changes::begin(&world.root, settings.undo)?) } else { None };
    let after = AtomicU64::new(0);
    let progress = Progress::new("Trimming region files", files.len(), settings.json);
    let nothing = ChunkSet::default();
    let trimmed = files.par_iter().try_for_each(|file| {
        let size = match plans.get(file.dimension.as_str()) {
            Some(plan) if !skipped.contains(&file.path) => {
                let loose = loose.get(file.path.as_str()).map_or(&[][..], Vec::as_slice);
                trim(&world, file, plan.get(&file.pos).unwrap_or(&nothing), loose, changes.as_ref())?
            }
            _ => file.size,
        };
        after.fetch_add(size, Ordering::Relaxed);
        progress.tick();
        anyhow::Ok(())
    });
    drop(progress);
    if let Some(changes) = &changes {
        trimmed.map_err(|error| changes.explain(error))?;
        changes.sweep(&world.unfinished);
    } else {
        trimmed?;
    }
    drop(lock);

    let level = level.unwrap_or_default();
    Ok(Outcome {
        name: level.name,
        version: level.version,
        before: files.iter().map(|file| file.size).sum(),
        after: after.into_inner(),
        dimensions,
        skipped,
        unlisted: loose.values().map(Vec::len).sum(),
        links: world.links,
        applied: changes.as_ref().is_some_and(|changes| changes.written() > 0),
        undo: changes.and_then(|changes| changes.undo_folder().map(ToOwned::to_owned)),
        world: world.root.path,
    })
}

fn wanted(file: &RegionFile, names: &[String]) -> bool {
    let name = dimension_name(&file.dimension);
    names.is_empty() || names.iter().any(|n| n.eq_ignore_ascii_case(&name) || *n == file.dimension)
}

fn look(world: &World, file: &RegionFile) -> Result<Option<Seen>> {
    if file.kind == Kind::Poi {
        return Ok(None);
    }
    let bytes = world.read(&file.path)?;
    let externals = world.externals(file);
    let external = |pos| externals.get(pos);
    let region = Region::new(&bytes, file.pos, file.kind);
    let diagnosis = diagnose(region, &external, &[], repair::Options::default());
    if let Some(error) = externals.error() {
        bail!("cannot read {error}");
    }
    let summary = Summary::new(&diagnosis, file.pos);
    Ok(Some(Seen {
        frozen: summary.frozen,
        loose: diagnosis.loose().to_vec(),
        what: match file.kind {
            Kind::Terrain => What::Terrain(Box::new(summary)),
            _ => What::Pets(cared_for(&diagnosis, file.pos)),
        },
    }))
}

/// Gives the new size.
fn trim(
    world: &World,
    file: &RegionFile,
    remove: &ChunkSet,
    loose: &[ChunkPos],
    changes: Option<&Changes>,
) -> Result<u64> {
    let bytes = world.read(&file.path)?;
    let externals = world.externals(file);
    let external = |pos| externals.get(pos);
    let region = Region::new(&bytes, file.pos, file.kind);
    if bytes.is_empty() || region.header_cut() {
        return Ok(file.size);
    }
    let gone: Vec<ChunkPos> =
        remove.iter().filter(|index| region.is_external(*index)).map(|index| file.pos.chunk(index)).collect();
    let built = slim::trim(region, &external, remove, loose);
    if let Some(error) = externals.error() {
        bail!("cannot read {error}");
    }
    let size = built.bytes.len() as u64;
    if size >= file.size {
        return Ok(file.size);
    }
    if let Some(changes) = changes {
        write_region(world, file, built, changes)?;
        for pos in gone {
            changes.delete(&region_path(&file.dimension, file.kind, &external_file_name(pos)))?;
        }
    }
    Ok(size)
}

pub fn print(outcome: &Outcome, settings: &Settings) {
    let title = ui::title(outcome.name.as_deref(), outcome.version.as_deref());
    println!("{title}  {}", paint(DIM, outcome.world.display()));
    ui::links(&outcome.links);
    println!();

    for Dimension { path, tally, left_alone } in &outcome.dimensions {
        let (name, chunks) = (dimension_name(path), plural(tally.chunks, "chunk"));
        if let Some(reason) = left_alone {
            println!("  {}  {chunks}, left alone", paint(BOLD, &name));
            let why = match reason {
                Reason::Unreadable(file) => {
                    println!("    {}", paint(WARN, format!("{file}. It says what to keep.")));
                    continue;
                }
                Reason::Doubt(Doubt::Modded) => {
                    "A mod made it, and may keep things there that no game can make again."
                }
                Reason::Doubt(Doubt::Unvisited) => {
                    "Nobody ever went there: it may be a map made in an editor."
                }
                Reason::Doubt(Doubt::NoSpawn) => {
                    "level.dat cannot be read, and it says where the spawn is. Run untoast repair first."
                }
            };
            println!(
                "    {}",
                paint(DIM, format!("{why} To slim it too: --dimension {}", quote(name.as_ref())))
            );
            continue;
        }
        println!("  {}  {chunks}, {} never visited", paint(BOLD, name), ui::count(tally.removed));
        let kept = [
            (tally.visited, "visited"),
            (tally.margin, "around them"),
            (tally.structures, "in structures partly kept"),
            (tally.protected, "protected"),
        ];
        let kept: Vec<_> =
            kept.iter().filter(|(n, _)| *n > 0).map(|(n, why)| format!("{} {why}", ui::count(*n))).collect();
        if !kept.is_empty() {
            println!("    {}", paint(DIM, format!("kept: {}", kept.join(", "))));
        }
    }
    if !outcome.skipped.is_empty() {
        println!(
            "\n  {}",
            paint(
                WARN,
                format!("Damaged and left alone: {}. Run untoast repair first.", ui::some(&outcome.skipped))
            )
        );
    }

    if outcome.unlisted > 0 {
        let text = format!(
            "{} no longer listed by their file can still be read, and stay in it. To see them again: untoast repair --resurrect.",
            plural(outcome.unlisted, "chunk")
        );
        println!("\n  {}", paint(DIM, text));
    }

    let saved = outcome.before.saturating_sub(outcome.after);
    let percent = if outcome.before == 0 { 0.0 } else { saved as f64 * 100.0 / outcome.before as f64 };
    println!(
        "\n  Region files: {} → {}  {}",
        ui::size(outcome.before),
        paint(BOLD, ui::size(outcome.after)),
        paint(GOOD, format!("{percent:.0}% smaller"))
    );
    if let Some(undo) = outcome.undo.as_ref().filter(|_| outcome.applied) {
        println!("  The original files are in {}", undo.display());
        println!("  Check your world, then delete that folder to free the room.");
        println!("  To go back: untoast undo {}", quote(undo));
    } else if outcome.applied {
        println!("  {}", paint(GOOD, "Done, without an undo folder."));
    } else if saved == 0 {
        println!("  Nothing to remove.");
    } else if !settings.apply {
        println!("  The game makes these places again if somebody goes there. It cannot do that for a map");
        println!("  made in an editor such as WorldPainter: do not slim one.");
        println!("  Nothing was changed. To do it: {}", paint(BOLD, ui::for_real()));
    }
}
