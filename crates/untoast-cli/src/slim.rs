//! `slim`: takes out the chunks nobody has ever visited.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use anstream::println;
use anyhow::{Result, bail};
use rayon::prelude::*;
use serde::Serialize;
use untoast_core::chunk::Kind;
use untoast_core::pos::{ChunkSet, external_file_name};
use untoast_core::region::Region;
use untoast_core::repair::{self, diagnose};
use untoast_core::slim::{self, Options, Plan, Summary, Tally, cared_for, plan};
use untoast_core::world::{dimension_name, region_path};
use untoast_core::{ChunkPos, RegionPos};

use crate::changes::Changes;
use crate::files::{Lock, RegionFile, Spot, World, spawn_chunks};
use crate::heal::{quote, write_region};
use crate::ui::{self, BOLD, DIM, GOOD, Progress, WARN, paint, plural};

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
}

enum Seen {
    Terrain(Box<Summary>),
    Pets(Vec<ChunkPos>),
    Damaged,
}

pub fn run(root: Spot, settings: &Settings) -> Result<Outcome> {
    let lock = Lock::take(&root.dir);
    if lock.is_err() && !settings.force {
        bail!("{} is open in Minecraft. Stop the server or leave the world first.", root.path.display());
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
    for (file, seen) in files.iter().zip(seen) {
        match seen {
            Some(Seen::Terrain(summary)) => {
                if summary.frozen {
                    skipped.push(file.path.clone());
                }
                terrain.entry(&file.dimension).or_default().push(*summary);
            }
            Some(Seen::Pets(chunks)) => pets.entry(&file.dimension).or_default().extend(chunks),
            Some(Seen::Damaged) => skipped.push(file.path.clone()),
            None => {}
        }
    }

    let mut dimensions = Vec::new();
    let mut plans: HashMap<&str, HashMap<RegionPos, ChunkSet>> = HashMap::new();
    for (dimension, summaries) in &terrain {
        let mut protected = world.forced_chunks(dimension);
        protected.extend(spawn_chunks(&level, dimension));
        protected.extend(pets.remove(dimension).unwrap_or_default());
        let Plan { remove, tally } = plan(summaries, &protected, &settings.options);
        dimensions.push(Dimension { path: (*dimension).to_owned(), tally });
        plans.insert(dimension, remove);
    }

    let changes = if settings.apply { Some(Changes::begin(&world.root, settings.undo)?) } else { None };
    let (after, written) = (AtomicU64::new(0), AtomicUsize::new(0));
    let progress = Progress::new("Trimming region files", files.len(), settings.json);
    let nothing = ChunkSet::default();
    files.par_iter().try_for_each(|file| {
        let remove =
            plans.get(file.dimension.as_str()).and_then(|plan| plan.get(&file.pos)).unwrap_or(&nothing);
        let (size, changed) = if skipped.contains(&file.path) {
            (file.size, false)
        } else {
            trim(&world, file, remove, changes.as_ref())?
        };
        after.fetch_add(size, Ordering::Relaxed);
        written.fetch_add(changed as usize, Ordering::Relaxed);
        progress.tick();
        anyhow::Ok(())
    })?;
    drop(progress);

    Ok(Outcome {
        name: level.name,
        version: level.version,
        before: files.iter().map(|file| file.size).sum(),
        after: after.into_inner(),
        dimensions,
        skipped,
        links: world.links,
        applied: settings.apply && written.into_inner() > 0,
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
    let external = world.external(file);
    let region = Region::new(&bytes, file.pos, file.kind);
    let diagnosis = diagnose(region, &external, &[], repair::Options::default());
    let summary = Summary::new(&diagnosis, file.pos);
    Ok(Some(match file.kind {
        Kind::Terrain => Seen::Terrain(Box::new(summary)),
        _ if summary.frozen => Seen::Damaged,
        _ => Seen::Pets(cared_for(&diagnosis, file.pos)),
    }))
}

/// Gives the new size, and whether the file changes.
fn trim(
    world: &World,
    file: &RegionFile,
    remove: &ChunkSet,
    changes: Option<&Changes>,
) -> Result<(u64, bool)> {
    let bytes = world.read(&file.path)?;
    if bytes.is_empty() {
        return Ok((0, false));
    }
    let external = world.external(file);
    let region = Region::new(&bytes, file.pos, file.kind);
    if region.header_cut() {
        return Ok((file.size, false));
    }
    let gone: Vec<ChunkPos> =
        remove.iter().filter(|index| region.is_external(*index)).map(|index| file.pos.chunk(index)).collect();
    let built = slim::trim(region, &external, remove);
    let size = built.bytes.len() as u64;
    if size >= file.size {
        return Ok((file.size, false));
    }
    if let Some(changes) = changes {
        write_region(world, file, built, changes)?;
        for pos in gone {
            changes.delete(&region_path(&file.dimension, file.kind, &external_file_name(pos)))?;
        }
    }
    Ok((size, true))
}

pub fn print(outcome: &Outcome, settings: &Settings) {
    let title = ui::title(outcome.name.as_deref(), outcome.version.as_deref());
    println!("{title}  {}", paint(DIM, outcome.world.display()));
    ui::links(&outcome.links);
    println!();

    for Dimension { path, tally } in &outcome.dimensions {
        println!(
            "  {}  {}, {} never visited",
            paint(BOLD, dimension_name(path)),
            plural(tally.chunks, "chunk"),
            ui::count(tally.removed)
        );
        let kept = [
            (tally.visited, "visited"),
            (tally.margin, "around them"),
            (tally.structures, "in structures partly visited"),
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
                format!(
                    "{} damaged and left alone. Run untoast repair first.",
                    plural(outcome.skipped.len(), "file")
                )
            )
        );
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
    } else if !settings.apply && saved > 0 {
        println!(
            "  Nothing was changed. To do it: {}",
            paint(BOLD, format!("untoast slim {} --apply", quote(&outcome.world)))
        );
    }
}
