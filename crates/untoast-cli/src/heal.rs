//! `check` and `repair`: the same work, the second one writes.

use std::collections::BTreeMap;
use std::io::ErrorKind;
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
use crate::files::{BackupIndex, Busy, Lock, RegionFile, Spot, World};
use crate::ui::{self, BAD, BOLD, DIM, GOOD, Progress, WARN, paint, plural, quote};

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
    /// New versions of files that an earlier run had no time to put in place.
    unfinished: Vec<String>,
    /// Backups that hold other worlds, but not this one.
    without_it: Vec<PathBuf>,
    /// Backups that were used, although nothing proves that they are of this world.
    unverified: Vec<PathBuf>,
    /// Files too big to be opened. They may be fine.
    unchecked: Vec<String>,
    applied: bool,
    /// How many times a file was written.
    written: usize,
    undo: Option<PathBuf>,
}

#[derive(Serialize)]
struct RegionOutcome {
    path: String,
    dimension: String,
    kind: Kind,
    #[serde(flatten)]
    report: Report,
    /// Something could not be read, so the file was left alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct DatOutcome {
    path: String,
    fault: Option<DatFault>,
    /// Where a healthy copy was found.
    copy: Option<String>,
    /// The file, or a copy of it, could not be read, so it was left alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Outcome {
    pub fn damaged(&self) -> bool {
        !self.files.is_empty() || self.regions.iter().any(|r| r.report.is_damaged() || r.error.is_some())
    }

    /// Whether nothing is wrong any more.
    pub fn fixed(&self) -> bool {
        self.applied
            && self.files.iter().all(|f| f.copy.is_some())
            && self.regions.iter().all(|r| r.error.is_none() && !r.report.stays)
    }
}

/// `alone` is false when the user gave a folder with several worlds.
pub fn run(root: Spot, alone: bool, settings: &Settings) -> Result<Outcome> {
    let mut lock = Lock::take(&root.dir);
    let in_use = matches!(lock, Err(Busy::Open));
    if settings.apply {
        if let Err(busy) = &lock
            && !settings.force
        {
            bail!("{} {busy}", root.path.display());
        }
    } else {
        // Only looking: a server must be able to start meanwhile.
        lock = Ok(Lock::none());
    }
    let world = World::open(root)?;
    let (mut backups, mut without_it) = (Vec::new(), Vec::new());
    for path in &settings.backups {
        match BackupIndex::open(path, &world, alone)? {
            Some(backup) => backups.push(backup),
            None => without_it.push(path.clone()),
        }
    }

    let mut unchecked = Vec::new();
    let changes = if settings.apply { Some(Changes::begin(&world.root, settings.undo)?) } else { None };
    let healed = heal(&world, &backups, settings, changes.as_ref(), &mut unchecked);
    let (regions, files) = match (healed, &changes) {
        (Err(error), Some(changes)) => return Err(changes.explain(error)),
        (healed, _) => healed?,
    };
    if let Some(changes) = &changes {
        changes.sweep(&world.unfinished);
    }
    drop(lock);
    let level = world.level().unwrap_or_default();
    Ok(Outcome {
        name: level.name,
        version: level.version,
        size: world.size,
        in_use,
        chunks: regions
            .iter()
            .filter(|r| r.kind == Kind::Terrain)
            .map(|r| r.report.healthy + r.report.unknown)
            .sum(),
        damaged: regions.iter().map(|r| r.report.problems.len()).sum(),
        regions,
        files,
        links: world.links,
        unfinished: world.unfinished,
        without_it,
        unverified: backups.iter().filter(|b| !b.verified).map(|b| b.world.root.path.clone()).collect(),
        unchecked,
        applied: settings.apply,
        written: changes.as_ref().map_or(0, Changes::written),
        undo: changes.and_then(|changes| changes.undo_folder().map(ToOwned::to_owned)),
        world: world.root.path,
    })
}

fn heal(
    world: &World,
    backups: &[BackupIndex],
    settings: &Settings,
    changes: Option<&Changes>,
    unchecked: &mut Vec<String>,
) -> Result<(Vec<RegionOutcome>, Vec<DatOutcome>)> {
    let progress = Progress::new("Reading region files", world.regions.len(), settings.json);
    let mut regions: Vec<RegionOutcome> = world
        .regions
        .par_iter()
        .map(|file| {
            let outcome = heal_region(world, file, backups, settings, changes);
            progress.tick();
            outcome
        })
        .collect::<Result<_>>()?;
    drop(progress);
    regions.sort_by(|a, b| a.path.cmp(&b.path));
    let mut files = Vec::new();
    for (path, strict) in dats(world) {
        let outcome = heal_dat(world, path, strict, backups, changes)?;
        // Nothing says that it is damaged, so no copy may replace it.
        if matches!(outcome, Some(DatOutcome { fault: Some(DatFault::TooBig), .. })) {
            unchecked.push(path.to_owned());
            continue;
        }
        files.extend(outcome);
    }
    Ok((regions, files))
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
    let externals = world.externals(file);
    let external = |pos| externals.get(pos);
    let region = Region::new(&bytes, file.pos, file.kind);

    // Most files are fine: only read the backups of those that are not.
    let first = diagnose(region, &external, &[], settings.options);
    let suspect = first.report.is_damaged() || bytes.is_empty();
    if let Some(error) = externals.error() {
        // What cannot be read may be fine: this is no time to repair around it.
        outcome.report.healthy = first.report.healthy;
        outcome.error = Some(error);
        return Ok(outcome);
    }
    if !suspect || backups.is_empty() {
        outcome.report = first.report.clone();
        if let (Some(changes), Some(built)) = (changes, first.repair()) {
            write_region(world, file, built, changes)?;
        }
        return Ok(outcome);
    }
    drop(first);
    let mut copies = Vec::new();
    for (number, backup) in backups.iter().enumerate() {
        let Some(copy) = backup.region(file) else {
            continue;
        };
        match backup.world.read(&copy.path) {
            Ok(bytes) => copies.push((number, copy, bytes, backup.world.externals(copy))),
            Err(e) => {
                let root = backup.world.root.path.display();
                outcome.error = Some(format!("{} in the backup {root}: {:#}", copy.path, e.root_cause()));
                return Ok(outcome);
            }
        }
    }
    let externals: Vec<Box<External>> = copies
        .iter()
        .map(|(_, _, _, externals)| Box::new(|pos| externals.get(pos)) as Box<External>)
        .collect();
    let candidates: Vec<_> = copies
        .iter()
        .zip(&externals)
        .map(|((_, copy, bytes, _), external)| Backup {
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
    if let Some((number, error)) =
        copies.iter().find_map(|(number, _, _, externals)| Some((number, externals.error()?)))
    {
        let root = backups[*number].world.root.path.display();
        outcome.report.healthy = diagnosis.report.healthy;
        outcome.error = Some(format!("in the backup {root}, {error}"));
        return Ok(outcome);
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
        if disk::read(&world.root.dir, &path).ok().as_ref() != Some(data) {
            changes.write(&path, data)?;
        }
    }
    if built.bytes.is_empty() { changes.delete(&file.path) } else { changes.write(&file.path, &built.bytes) }
}

/// The `.dat` files to look at, and whether they must be what the game writes.
fn dats(world: &World) -> impl Iterator<Item = (&str, bool)> {
    let players = world.players.iter().map(|path| (path.as_str(), true));
    let data = world.data.iter().map(|path| (path.as_str(), false));
    [("level.dat", true)].into_iter().chain(players).chain(data)
}

fn heal_dat(
    world: &World,
    path: &str,
    strict: bool,
    backups: &[BackupIndex],
    changes: Option<&Changes>,
) -> Result<Option<DatOutcome>> {
    let unreadable = |error: String| {
        Ok(Some(DatOutcome { path: path.to_owned(), fault: None, copy: None, error: Some(error) }))
    };
    let fault = match disk::read(&world.root.dir, path) {
        Ok(bytes) if strict => dat::read(&bytes).err(),
        Ok(bytes) => dat::check_loosely(&bytes).err(),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return unreadable(e.to_string()),
    };
    let missing = !world.exists(path);
    if fault.is_none() && !missing {
        return Ok(None);
    }
    if fault == Some(DatFault::TooBig) {
        return Ok(Some(DatOutcome { path: path.to_owned(), fault, copy: None, error: None }));
    }
    let mut copies = Vec::new();
    let twin = format!("{path}_old");
    match disk::read(&world.root.dir, &twin) {
        Ok(bytes) => copies.push((twin, bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return unreadable(format!("{twin}: {e}")),
    }
    // These files do not say when they were saved, but their world does.
    let mut backups: Vec<_> = backups.iter().collect();
    backups.sort_by_key(|backup| std::cmp::Reverse(backup.played));
    for backup in backups {
        let root = backup.world.root.path.display().to_string();
        match backup.dat(path) {
            Ok(bytes) => copies.extend(bytes.map(|bytes| (root, bytes))),
            Err(e) => return unreadable(format!("in the backup {root}: {e}")),
        }
    }
    let copy = copies.into_iter().find(|(_, bytes)| dat::read(bytes).is_ok());
    // A folder with nothing but, say, a `region` folder in it: some tools make those.
    if missing && copy.is_none() && !world.exists("region") && world.regions.is_empty() {
        return Ok(None);
    }
    if let (Some(changes), Some((_, bytes))) = (changes, &copy) {
        changes.write(path, bytes)?;
    }
    Ok(Some(DatOutcome { path: path.to_owned(), fault, copy: copy.map(|(from, _)| from), error: None }))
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
    for path in &outcome.without_it {
        let text = format!("{} has no copy of this world, so it was not used here.", path.display());
        println!("{}", paint(WARN, text));
    }
    for path in &outcome.unverified {
        let text = format!(
            "Nothing proves that {} is a backup of this world: one of the two has no level.dat with a seed.",
            path.display()
        );
        println!("{}", paint(WARN, text));
    }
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
        let unit = if *healthy == 1 { "chunk " } else { "chunks" };
        println!("  {:<22} {:>12} {unit}  {state}", dimension_name(dimension), ui::count(*healthy));
    }
    println!();

    print_problems(outcome, settings);
    print_notes(outcome);
    print_summary(outcome, settings);
}

fn print_problems(outcome: &Outcome, settings: &Settings) {
    for file in &outcome.files {
        println!("  {}: {}", paint(BOLD, &file.path), file.what());
        match (&file.copy, &file.error) {
            (_, Some(_)) => println!("    {}", paint(BAD, "→ left as it is")),
            (Some(copy), _) => println!("    {}", paint(GOOD, format!("→ a good copy is in {copy}"))),
            (None, _) => println!("    {}", paint(BAD, "→ no good copy, left as it is")),
        }
    }
    for RegionOutcome { path, kind, report, error, .. } in &outcome.regions {
        if let Some(error) = error {
            println!("  {}: {}", paint(BOLD, path), paint(BAD, format!("cannot be read, {error}")));
            println!("    {}", paint(BAD, "→ left as it is"));
        }
        if !report.is_damaged() {
            continue;
        }
        println!("  {}", paint(BOLD, path));
        let whole_file = match report.fault {
            Some(FileFault::HeaderWiped) => Some("the file header is blank"),
            Some(FileFault::HeaderCut) => Some("the file is cut before the end of its header"),
            Some(FileFault::Emptied) => Some("the file is empty, but it had chunks"),
            Some(FileFault::Renamed { .. }) | None => None,
        };
        if let Some(what) = whole_file {
            println!("    {what}");
            if report.stays && report.problems.is_empty() {
                let text = "→ nothing in it can be read, left as it is. Nobody can tell what is lost.";
                println!("    {}", paint(BAD, text));
            }
        }
        let limit = if settings.verbose { usize::MAX } else { DETAILS };
        for problem in report.problems.iter().take(limit) {
            let (style, remedy) = describe(problem, *kind, settings);
            println!("    {problem}  {}", paint(style, format!("→ {remedy}")));
        }
        if report.problems.len() > limit {
            let more = ui::count(report.problems.len() - limit);
            println!("    {}", paint(DIM, format!("and {more} more, see them with --verbose")));
        }
    }
}

impl DatOutcome {
    fn what(&self) -> String {
        match (&self.error, self.fault) {
            (Some(error), _) => format!("cannot be read, {error}"),
            (None, Some(fault)) => fault.to_string(),
            (None, None) => "the file is missing".into(),
        }
    }
}

fn describe(problem: &Problem, kind: Kind, settings: &Settings) -> (anstyle::Style, String) {
    let older = problem.older.map_or(String::new(), |gap| format!(", {} older", ui::duration(gap)));
    match &problem.remedy {
        Remedy::Found => (GOOD, "complete copy found in this file".into()),
        Remedy::Earlier if problem.maybe_older() => {
            (WARN, "complete copy found in this file, maybe not the last one".into())
        }
        Remedy::Earlier => (GOOD, format!("an earlier save of it was still in this file{older}")),
        Remedy::Backup { number } => {
            (GOOD, format!("complete copy in {}{older}", settings.backups[*number].display()))
        }
        Remedy::Partial { whole: true, .. } => (GOOD, "readable, a few blocks may differ".into()),
        Remedy::Partial { kept, out_of, .. } if kind == Kind::Entities => {
            (WARN, format!("{kept} of its {} can be saved", plural(*out_of, "animal")))
        }
        Remedy::Partial { chests: true, .. } => {
            (WARN, "all its blocks and chests can be saved, but not everything else".into())
        }
        Remedy::Partial { kept, out_of, .. } if kept == out_of => {
            (WARN, "all its blocks can be saved, but not all its chests, signs and animals".into())
        }
        Remedy::Partial { kept, out_of, .. } => {
            (WARN, format!("{kept} of its {out_of} sections can be saved"))
        }
        Remedy::Rebuilt => (GOOD, "harmless, the game rebuilds it".into()),
        Remedy::Moved => (GOOD, "one address too many, taken out".into()),
        Remedy::Left => (WARN, "left as it is".into()),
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
    // The list of a whole file does not go blank every day.
    let blank = |r: &&RegionOutcome| {
        let Report { healthy, unknown, problems, unlisted, .. } = &r.report;
        healthy + unknown + problems.len() == 0 && unlisted.len() > 1
    };
    let names: Vec<_> = outcome.regions.iter().filter(blank).map(|r| r.path.clone()).collect();
    if !names.is_empty() {
        notes.push(format!("No chunk is listed any more in {}, but some are still there.", ui::some(&names)));
    }
    let unlisted: usize = outcome.regions.iter().map(|r| r.report.unlisted.len()).sum();
    if unlisted > 0 {
        notes.push(format!(
            "{} no longer listed by their file can still be read. Usually deleted on purpose; if not, use repair --resurrect.",
            plural(unlisted, "chunk")
        ));
    }
    if !outcome.unchecked.is_empty() {
        notes.push(format!("Too big to be checked, left alone: {}.", ui::some(&outcome.unchecked)));
    }
    let unknown: usize = outcome.regions.iter().map(|r| r.report.unknown).sum();
    if unknown > 0 {
        notes.push(format!(
            "{} in a format of a mod, of a later version, or too big: not checked, left as they are.",
            plural(unknown, "chunk")
        ));
    }
    if !outcome.unfinished.is_empty() {
        notes.push(format!(
            "An earlier run of untoast was stopped here. {} named .untoast-tmp can be deleted.",
            plural(outcome.unfinished.len(), "file")
        ));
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
    let tally = |f: fn(&Remedy) -> bool| {
        outcome.regions.iter().flat_map(|r| &r.report.problems).filter(|p| f(&p.remedy)).count()
    };
    let whole = tally(|r| {
        matches!(r, Remedy::Found | Remedy::Moved | Remedy::Rebuilt | Remedy::Partial { whole: true, .. })
    });
    let maybe = outcome.regions.iter().flat_map(|r| &r.report.problems).filter(|p| p.maybe_older()).count();
    let older = tally(|r| matches!(r, Remedy::Earlier | Remedy::Backup { .. })) - maybe;
    let partial = tally(|r| matches!(r, Remedy::Partial { whole: false, .. }));
    let left = tally(|r| *r == Remedy::Left);
    let lost = tally(|r| *r == Remedy::Lost);
    println!();
    if outcome.damaged > 0 {
        let files = outcome.regions.iter().filter(|r| !r.report.problems.is_empty()).count();
        let list = |counts: &[(usize, &str)]| {
            let some = counts.iter().filter(|(n, _)| *n > 0);
            let words: Vec<_> = some.map(|(n, what)| format!("{}{what}", ui::count(*n))).collect();
            if words.is_empty() { "none".into() } else { words.join(", ") }
        };
        println!(
            "  {} {} {}: {}. Lost: {}.{}",
            paint(BOLD, plural(outcome.damaged, "damaged chunk")),
            paint(DIM, format!("in {}.", plural(files, "file"))),
            if outcome.applied { "Saved" } else { "Can be saved" },
            list(&[
                (whole, " whole"),
                (maybe, " whole but maybe not as last saved"),
                (older, " from an older copy"),
                (partial, " in part")
            ]),
            list(&[(lost, "")]),
            if left > 0 { format!(" Left as they are: {}.", ui::count(left)) } else { String::new() }
        );
    }
    let unknown_loss = outcome.regions.iter().any(|r| r.report.stays && r.report.problems.is_empty());
    if settings.backups.is_empty() && (partial + lost > 0 || unknown_loss) {
        println!(
            "  {}",
            paint(DIM, "An old backup of this world may still hold them: add --backup <folder>.")
        );
    }
    if !outcome.applied {
        println!("  Nothing was changed. To repair: {}", paint(BOLD, ui::for_real()));
        return;
    }
    let copied = outcome.files.iter().any(|file| file.copy.is_some());
    match outcome.written {
        0 => println!("  {}", paint(WARN, "Nothing could be repaired, so nothing was changed.")),
        _ if !outcome.fixed() => println!("  {}", paint(WARN, "Repaired what could be. The rest is above.")),
        _ if whole + maybe + older + partial == 0 && !copied => {
            println!("  {}", paint(WARN, "Taken out. The game will generate these places again."));
        }
        _ => println!("  {}", paint(GOOD, "Repaired.")),
    }
    if let Some(undo) = &outcome.undo {
        println!("  The original files are in {}", undo.display());
        println!("  Check your world, then delete that folder. To go back: untoast undo {}", quote(undo));
    }
}
