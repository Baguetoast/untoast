//! `check` and `repair`: the same work, the second one writes.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anstream::println;
use anyhow::{Result, bail};
use rayon::prelude::*;
use serde::Serialize;
use untoast_core::chunk::Kind;
use untoast_core::dat::{self, DatFault};
use untoast_core::pos::external_file_name;
use untoast_core::region::{Built, External, Region};
use untoast_core::repair::{self, Backup, FileFault, Problem, Remedy, Report, diagnose};
use untoast_core::world::{dimension_name, region_path};

use crate::changes::Changes;
use crate::disk;
use crate::files::{BackupIndex, Lock, RegionFile, Spot, World};
use crate::ui::{self, BAD, BOLD, DIM, GOOD, Progress, WARN, paint, plural};

pub struct Settings {
    pub options: repair::Options,
    pub backups: Vec<PathBuf>,
    /// Write, rather than only tell.
    pub apply: bool,
    pub undo: bool,
    pub force: bool,
    pub json: bool,
    pub verbose: bool,
}

#[derive(Serialize)]
pub struct Outcome {
    world: PathBuf,
    name: Option<String>,
    version: Option<String>,
    size: u64,
    /// A game has the world open, so some files may have been read half-written.
    in_use: bool,
    chunks: usize,
    damaged: usize,
    regions: Vec<RegionOutcome>,
    files: Vec<DatOutcome>,
    /// Links that were not followed, so what is behind them was not checked.
    links: Vec<String>,
    applied: bool,
    undo: Option<PathBuf>,
}

#[derive(Serialize)]
struct RegionOutcome {
    path: String,
    dimension: String,
    kind: Kind,
    #[serde(flatten)]
    report: Report,
    /// The file could not be read at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct DatOutcome {
    path: String,
    fault: Option<DatFault>,
    /// Where a healthy copy was found.
    copy: Option<String>,
}

impl Outcome {
    pub fn damaged(&self) -> bool {
        !self.files.is_empty() || self.regions.iter().any(|r| r.report.is_damaged() || r.error.is_some())
    }

    pub fn fixed(&self) -> bool {
        self.applied
            && self.files.iter().all(|f| f.copy.is_some())
            && self.regions.iter().all(|r| r.error.is_none())
    }
}

pub fn run(root: Spot, settings: &Settings) -> Result<Outcome> {
    let lock = Lock::take(&root.dir);
    if settings.apply && !settings.force && lock.is_err() {
        bail!("{} is open in Minecraft. Stop the server or leave the world first.", root.path.display());
    }
    let world = World::open(root)?;
    let backups = settings.backups.iter().map(|path| BackupIndex::open(path)).collect::<Result<Vec<_>>>()?;
    let level = world.level();

    let progress = Progress::new("Reading region files", world.regions.len(), settings.json);
    let changes = if settings.apply { Some(Changes::begin(&world.root, settings.undo)?) } else { None };
    let mut regions: Vec<RegionOutcome> = world
        .regions
        .par_iter()
        .map(|file| {
            let outcome = heal_region(&world, file, &backups, settings, changes.as_ref());
            progress.tick();
            outcome
        })
        .collect::<Result<_>>()?;
    drop(progress);
    regions.sort_by(|a, b| a.path.cmp(&b.path));

    let files = heal_dats(&world, &backups, changes.as_ref())?;
    let undo = changes.and_then(|changes| changes.undo_folder().map(ToOwned::to_owned));
    Ok(Outcome {
        name: level.name,
        version: level.version,
        size: world.size,
        in_use: lock.is_err(),
        chunks: regions
            .iter()
            .filter(|r| r.kind == Kind::Terrain)
            .map(|r| r.report.healthy + r.report.unknown)
            .sum(),
        damaged: regions.iter().map(|r| r.report.problems.len()).sum(),
        regions,
        files,
        links: world.links,
        applied: settings.apply,
        undo,
        world: world.root.path,
    })
}

fn heal_region(
    world: &World,
    file: &RegionFile,
    backups: &[BackupIndex],
    settings: &Settings,
    changes: Option<&Changes>,
) -> Result<RegionOutcome> {
    let mut outcome = RegionOutcome {
        path: file.path.clone(),
        dimension: file.dimension.clone(),
        kind: file.kind,
        report: Report::default(),
        error: None,
    };
    let bytes = match world.read(&file.path) {
        Ok(bytes) => bytes,
        // A bad disk must not stop the rest.
        Err(e) => {
            outcome.error = Some(format!("{:#}", e.root_cause()));
            return Ok(outcome);
        }
    };
    let external = world.external(file);
    let region = Region::new(&bytes, file.pos, file.kind);

    // Most files are fine: only read the backups of those that are not.
    let first = diagnose(region, &external, &[], settings.options);
    if !first.report.is_damaged() || backups.is_empty() {
        outcome.report = first.report.clone();
        if let (Some(changes), Some(built)) = (changes, first.repair()) {
            write_region(world, file, built, changes)?;
        }
        return Ok(outcome);
    }
    drop(first);
    let copies: Vec<_> = backups
        .iter()
        .enumerate()
        .filter_map(|(number, backup)| {
            let copy = backup.region(file)?;
            Some((number, backup, copy, backup.world.read(&copy.path).ok()?))
        })
        .collect();
    let externals: Vec<Box<External>> = copies
        .iter()
        .map(|(_, backup, copy, _)| Box::new(backup.world.external(copy)) as Box<External>)
        .collect();
    let candidates: Vec<_> = copies
        .iter()
        .zip(&externals)
        .map(|((_, _, copy, bytes), external)| Backup {
            region: Region::new(bytes, copy.pos, copy.kind),
            external: external.as_ref(),
        })
        .collect();
    let mut diagnosis = diagnose(region, &external, &candidates, settings.options);
    for problem in &mut diagnosis.report.problems {
        if let Remedy::Backup { number } = &mut problem.remedy {
            *number = copies[*number].0;
        }
    }
    outcome.report = diagnosis.report.clone();
    if let (Some(changes), Some(built)) = (changes, diagnosis.repair()) {
        write_region(world, file, built, changes)?;
    }
    Ok(outcome)
}

/// Writes a region file and the `.mcc` files that go with it.
pub fn write_region(world: &World, file: &RegionFile, built: Built, changes: &Changes) -> Result<()> {
    for (pos, data) in &built.external {
        let path = region_path(&file.dimension, file.kind, &external_file_name(*pos));
        if world.read(&path).ok().as_ref() != Some(data) {
            changes.write(&path, data)?;
        }
    }
    if built.bytes.is_empty() { changes.delete(&file.path) } else { changes.write(&file.path, &built.bytes) }
}

fn heal_dats(world: &World, backups: &[BackupIndex], changes: Option<&Changes>) -> Result<Vec<DatOutcome>> {
    let mut broken = Vec::new();
    let mut look = |path: &str, strict: bool| -> Result<()> {
        let fault = match disk::read(&world.root.dir, path) {
            Ok(bytes) if strict => dat::read(&bytes).err(),
            Ok(bytes) => dat::check_loosely(&bytes).err(),
            Err(_) if path == "level.dat" => None,
            Err(_) => return Ok(()),
        };
        let missing = path == "level.dat" && !world.root.dir.exists(path);
        if fault.is_none() && !missing {
            return Ok(());
        }
        let twin = format!("{path}_old");
        let own = disk::read(&world.root.dir, &twin).ok().map(|bytes| (twin, bytes));
        let others = backups
            .iter()
            .filter_map(|backup| Some((backup.world.root.path.display().to_string(), backup.dat(path)?)));
        let copy = own.into_iter().chain(others).find(|(_, bytes)| dat::read(bytes).is_ok());
        if missing && copy.is_none() && !world.root.dir.exists("region") && world.regions.is_empty() {
            return Ok(());
        }
        if let (Some(changes), Some((_, bytes))) = (changes, &copy) {
            changes.write(path, bytes)?;
        }
        broken.push(DatOutcome { path: path.to_owned(), fault, copy: copy.map(|(from, _)| from) });
        Ok(())
    };
    look("level.dat", true)?;
    world.players.iter().try_for_each(|path| look(path, true))?;
    world.data.iter().try_for_each(|path| look(path, false))?;
    Ok(broken)
}

/// How many problems to spell out before summing up.
const DETAILS: usize = 12;

pub fn print(outcome: &Outcome, settings: &Settings) {
    let title = ui::title(outcome.name.as_deref(), outcome.version.as_deref());
    println!("{title}  {}", paint(DIM, format!("{} · {}", ui::size(outcome.size), outcome.world.display())));
    if outcome.in_use {
        println!(
            "{}",
            paint(
                WARN,
                "This world is open in Minecraft: files being saved can look damaged. Stop it and check again."
            )
        );
    }
    ui::links(&outcome.links);
    println!();

    let mut dimensions: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for region in &outcome.regions {
        let entry = dimensions.entry(&region.dimension).or_default();
        if region.kind == Kind::Terrain {
            entry.0 += region.report.healthy + region.report.unknown;
        }
        entry.1 += region.report.problems.len();
    }
    for (dimension, (healthy, damaged)) in &dimensions {
        let state = if *damaged == 0 {
            paint(GOOD, "healthy")
        } else {
            paint(BAD, format!("{} damaged", ui::count(*damaged)))
        };
        println!("  {:<22} {:>12} chunks  {state}", dimension_name(dimension), ui::count(*healthy));
    }
    println!();

    print_problems(outcome, settings);
    print_notes(outcome);
    print_summary(outcome, settings);
}

fn print_problems(outcome: &Outcome, settings: &Settings) {
    for file in &outcome.files {
        let fault = file.fault.map_or("the file is missing".into(), |fault| fault.to_string());
        println!("  {}: {fault}", paint(BOLD, &file.path));
        match &file.copy {
            Some(copy) => println!("    {}", paint(GOOD, format!("→ a good copy is in {copy}"))),
            None => println!("    {}", paint(BAD, "→ no good copy, left as it is")),
        }
    }
    for region in &outcome.regions {
        if let Some(error) = &region.error {
            println!("  {}: {}", paint(BOLD, &region.path), paint(BAD, format!("cannot be read, {error}")));
        }
        if !region.report.is_damaged() {
            continue;
        }
        println!("  {}", paint(BOLD, &region.path));
        match region.report.fault {
            Some(FileFault::HeaderWiped) => println!("    the file header is blank"),
            Some(FileFault::HeaderCut) => {
                println!("    the file is cut before the end of its header")
            }
            _ => {}
        }
        let limit = if settings.verbose { usize::MAX } else { DETAILS };
        for problem in region.report.problems.iter().take(limit) {
            let (style, remedy) = describe(problem, settings);
            println!("    {problem}  {}", paint(style, format!("→ {remedy}")));
        }
        if region.report.problems.len() > limit {
            println!(
                "    {}",
                paint(
                    DIM,
                    format!(
                        "and {} more, see them with --verbose",
                        ui::count(region.report.problems.len() - limit)
                    )
                )
            );
        }
    }
}

fn describe(problem: &Problem, settings: &Settings) -> (anstyle::Style, String) {
    match &problem.remedy {
        Remedy::Found => (GOOD, "complete copy found in this file".into()),
        Remedy::Backup { number } => {
            (GOOD, format!("complete copy in {}", settings.backups[*number].display()))
        }
        Remedy::Partial { kept, out_of } if kept == out_of => {
            (GOOD, "readable, a few blocks may differ".into())
        }
        Remedy::Partial { kept, out_of } => (WARN, format!("{kept} of its {out_of} sections can be saved")),
        Remedy::Rebuilt => (GOOD, "harmless, the game rebuilds it".into()),
        Remedy::Lost => (BAD, "nothing left, the game will generate it again".into()),
    }
}

fn print_notes(outcome: &Outcome) {
    let mut notes = Vec::new();
    for region in &outcome.regions {
        if let Some(FileFault::Renamed { from }) = region.report.fault {
            notes.push(format!(
                "{} holds the chunks of {}. Somebody renamed it; left as it is.",
                region.path,
                from.file_name()
            ));
        }
    }
    let unlisted: usize = outcome.regions.iter().map(|r| r.report.unlisted.len()).sum();
    if unlisted > 0 {
        notes.push(format!(
            "{} no longer listed by their file can still be read. Usually deleted on purpose; if not, use repair --resurrect.",
            plural(unlisted, "chunk")
        ));
    }
    let unknown: usize = outcome.regions.iter().map(|r| r.report.unknown).sum();
    if unknown > 0 {
        notes.push(format!("{} compressed by a mod, not checked.", plural(unknown, "chunk")));
    }
    if !notes.is_empty() {
        println!();
        notes.iter().for_each(|note| println!("  {}", paint(DIM, note)));
    }
}

fn print_summary(outcome: &Outcome, settings: &Settings) {
    if !outcome.damaged() {
        println!("  {}", paint(GOOD, "Nothing is damaged."));
        return;
    }
    let problems = || outcome.regions.iter().flat_map(|r| &r.report.problems);
    let tally = |f: fn(&Remedy) -> bool| problems().filter(|p| f(&p.remedy)).count();
    let whole = tally(|r| matches!(r, Remedy::Found | Remedy::Backup { .. } | Remedy::Rebuilt))
        + tally(|r| matches!(r, Remedy::Partial { kept, out_of } if kept == out_of));
    let partial = tally(|r| matches!(r, Remedy::Partial { kept, out_of } if kept != out_of));
    let lost = tally(|r| *r == Remedy::Lost);
    println!();
    if outcome.damaged > 0 {
        let verb = if outcome.applied { "saved" } else { "can be saved" };
        println!(
            "  {} {}: {} {verb} whole, {} in part, {} lost.",
            paint(BOLD, plural(outcome.damaged, "damaged chunk")),
            paint(
                DIM,
                format!(
                    "in {}",
                    plural(outcome.regions.iter().filter(|r| r.report.is_damaged()).count(), "file")
                )
            ),
            ui::count(whole),
            ui::count(partial),
            ui::count(lost)
        );
    }
    if settings.backups.is_empty() && tally(|r| matches!(r, Remedy::Partial { .. } | Remedy::Lost)) > 0 {
        println!(
            "  {}",
            paint(DIM, "An old backup of this world may still hold them: add --backup <folder>.")
        );
    }
    match (&outcome.undo, outcome.applied) {
        (Some(undo), _) => {
            println!("  {}", paint(GOOD, "Repaired."));
            println!("  The original files are in {}", undo.display());
            println!("  Check your world, then delete that folder. To go back: untoast undo {}", quote(undo));
        }
        (None, true) => println!("  {}", paint(GOOD, "Done, without an undo folder.")),
        (None, false) => {
            println!(
                "  Nothing was changed. To repair: {}",
                paint(BOLD, format!("untoast repair {} --apply", quote(&outcome.world)))
            );
        }
    }
}

pub fn quote(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    let plain = text.chars().all(|c| c.is_alphanumeric() || "/\\._-:".contains(c));
    if plain { text } else { format!("\"{text}\"") }
}
