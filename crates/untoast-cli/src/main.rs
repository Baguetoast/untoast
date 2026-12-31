//! Your Minecraft world is toast? Untoast it.

mod changes;
mod disk;
mod files;
mod heal;
mod slim;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use anstream::{eprintln, println};
use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand};
use untoast_core::chunk::Area;
use untoast_core::{ChunkPos, repair, slim as core_slim};

/// Check, repair and slim Minecraft Java worlds.
///
/// Nothing is written unless you add --apply, and what is written can be undone.
#[derive(Parser)]
#[command(version, max_term_width = 100)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Look for damage. Changes nothing.
    Check {
        #[command(flatten)]
        target: Target,
        /// An older copy of the world, to see what it could bring back.
        #[arg(long, value_name = "FOLDER")]
        backup: Vec<PathBuf>,
        /// List every damaged chunk.
        #[arg(long, short)]
        verbose: bool,
    },
    /// Put damaged chunks, players and level.dat right.
    Repair {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        writing: Writing,
        /// An older copy of the world to take healthy chunks from. Can be given
        /// several times, the preferred one first.
        #[arg(long, value_name = "FOLDER")]
        backup: Vec<PathBuf>,
        /// Do not keep the readable part of a chunk that has no complete copy:
        /// let the game generate the whole chunk again.
        #[arg(long)]
        no_partial: bool,
        /// Also bring back chunks that a healthy file no longer lists.
        #[arg(long)]
        resurrect: bool,
        /// List every damaged chunk.
        #[arg(long, short)]
        verbose: bool,
    },
    /// Remove the chunks nobody has ever visited.
    ///
    /// The game generates them again if someone goes there. Structures that were
    /// partly visited are kept whole. A world pre-generated on purpose, with
    /// Chunky for example, loses that head start: use --keep for that area.
    Slim {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        writing: Writing,
        /// Untouched chunks to keep around the visited ones.
        #[arg(long, default_value_t = 2, value_name = "CHUNKS", value_parser = clap::value_parser!(u8).range(0..=32))]
        margin: u8,
        /// Also remove chunks where players spent no more than this.
        #[arg(long, default_value_t = 0, value_name = "SECONDS")]
        visited_under: u32,
        /// Keep everything between two corners, in blocks. Can be repeated.
        #[arg(long, value_name = "X1,Z1,X2,Z2", allow_hyphen_values = true, value_parser = parse_area)]
        keep: Vec<Area>,
        /// Only this dimension: Overworld, Nether, End, or mod:name. Can be repeated.
        #[arg(long, value_name = "NAME")]
        dimension: Vec<String>,
    },
    /// Put back everything a repair or a slim changed.
    Undo {
        /// The folder that untoast named at the end of its work.
        folder: PathBuf,
        /// Go back even if the world was played since.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args)]
struct Target {
    /// The folder with level.dat in it, or a server folder with several worlds.
    world: PathBuf,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct Writing {
    /// Really do it. Without this, only say what would be done.
    #[arg(long)]
    apply: bool,
    /// Keep no copy of the original files. Only with a backup of your own.
    #[arg(long, requires = "apply")]
    no_undo: bool,
    /// Go on even if Minecraft seems to have the world open.
    #[arg(long)]
    force: bool,
}

fn parse_area(text: &str) -> Result<Area, String> {
    let numbers: Vec<i32> = text
        .split(',')
        .map(|part| part.trim().parse())
        .collect::<Result<_, _>>()
        .map_err(|_| "expected four whole numbers, like -500,-500,500,500")?;
    let [x1, z1, x2, z2] = numbers[..] else {
        return Err("expected four numbers: x1,z1,x2,z2".into());
    };
    Ok(Area {
        min: ChunkPos::new(x1.min(x2) >> 4, z1.min(z2) >> 4),
        max: ChunkPos::new(x1.max(x2) >> 4, z1.max(z2) >> 4),
    })
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("{} {error:#}", ui::paint(ui::BAD, "error:"));
            ExitCode::from(2)
        }
    }
}

/// Gives false when damage remains.
fn run(command: Command) -> Result<bool> {
    match command {
        Command::Check { target, backup, verbose } => heal(
            &target,
            &heal::Settings {
                options: repair::Options::default(),
                backups: backup,
                apply: false,
                undo: true,
                force: false,
                json: target.json,
                verbose,
            },
        ),
        Command::Repair { target, writing, backup, no_partial, resurrect, verbose } => heal(
            &target,
            &heal::Settings {
                options: repair::Options { salvage: !no_partial, resurrect },
                backups: backup,
                apply: writing.apply,
                undo: !writing.no_undo,
                force: writing.force,
                json: target.json,
                verbose,
            },
        ),
        Command::Slim { target, writing, margin, visited_under, keep, dimension } => {
            let settings = slim::Settings {
                options: core_slim::Options { max_ticks: visited_under as i64 * 20, margin, keep },
                dimensions: dimension,
                apply: writing.apply,
                undo: !writing.no_undo,
                force: writing.force,
                json: target.json,
            };
            each_world(
                &target,
                |world| slim::run(world, &settings),
                |outcome| slim::print(outcome, &settings),
            )?;
            Ok(true)
        }
        Command::Undo { folder, force } => {
            let undo = changes::Undo::open(&folder)?;
            let world = undo.world.path.clone();
            let Ok(_lock) = files::Lock::take(&undo.world.dir) else {
                bail!("{} is open in Minecraft. Stop the server or leave the world first.", world.display());
            };
            let played = undo.played_since()?;
            if played > 0 && !force {
                bail!(
                    "{} changed since: the world was played. Going back would lose that.\nAdd --force if this is what you want.",
                    ui::plural(played, "file")
                );
            }
            let count = undo.go()?;
            println!("{} put back in {}", ui::plural(count, "file"), world.display());
            Ok(true)
        }
    }
}

fn heal(target: &Target, settings: &heal::Settings) -> Result<bool> {
    let outcomes =
        each_world(target, |world| heal::run(world, settings), |outcome| heal::print(outcome, settings))?;
    Ok(outcomes.iter().all(|outcome| !outcome.damaged() || outcome.fixed()))
}

fn each_world<T: serde::Serialize>(
    target: &Target,
    run: impl Fn(files::Spot) -> Result<T>,
    print: impl Fn(&T),
) -> Result<Vec<T>> {
    let mut outcomes = Vec::new();
    for (i, world) in files::find_worlds(&target.world)?.into_iter().enumerate() {
        let outcome = run(world)?;
        if !target.json {
            if i > 0 {
                println!();
            }
            print(&outcome);
        }
        outcomes.push(outcome);
    }
    if target.json {
        println!("{}", serde_json::to_string_pretty(&outcomes)?);
    }
    Ok(outcomes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_command_line_holds_together() {
        Cli::command().debug_assert();
    }

    #[test]
    fn areas_are_given_in_blocks_in_any_order() {
        let area = parse_area("100, -1,-17,40").unwrap();
        assert_eq!((area.min, area.max), (ChunkPos::new(-2, -1), ChunkPos::new(6, 2)));
        assert!(parse_area("1,2,3").is_err());
        assert!(parse_area("a,b,c,d").is_err());
    }
}
