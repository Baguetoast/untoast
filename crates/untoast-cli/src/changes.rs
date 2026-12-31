//! Changes files so that everything can be put back.
//!
//! Originals are moved, not copied, to a folder next to the world. A journal is
//! written before each step, so an interrupted run can be undone too.

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::disk;

const JOURNAL: &str = "journal.txt";
const FILES: &str = "files";
const HEADER: &str = "untoast undo folder, version 1";

pub struct Changes {
    world: PathBuf,
    keep: bool,
    /// Created with the first change, so that a healthy world gets no folder.
    vault: OnceLock<Vault>,
    creating: Mutex<()>,
}

struct Vault {
    path: PathBuf,
    journal: Mutex<File>,
}

impl Changes {
    /// `keep` is false when the user has a backup and wants the room.
    pub fn begin(world: &Path, keep: bool) -> Result<Self> {
        let world = plain(world.canonicalize()?);
        Ok(Self { world, keep, vault: OnceLock::new(), creating: Mutex::new(()) })
    }

    pub fn undo_folder(&self) -> Option<&Path> {
        self.vault.get().map(|vault| vault.path.as_path())
    }

    fn vault(&self) -> Result<Option<&Vault>> {
        if !self.keep {
            return Ok(None);
        }
        let _one_at_a_time = self.creating.lock().expect("no thread panics while creating");
        if self.vault.get().is_none() {
            let _ = self.vault.set(Vault::create(&self.world)?);
        }
        Ok(self.vault.get())
    }

    /// Replaces a file, or creates it. An empty region file becomes no file.
    pub fn write(&self, path: &str, bytes: &[u8]) -> Result<()> {
        self.change(path, Some(bytes)).with_context(|| format!("cannot write {path}"))
    }

    pub fn delete(&self, path: &str) -> Result<()> {
        self.change(path, None).with_context(|| format!("cannot delete {path}"))
    }

    fn change(&self, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        let target = disk::resolve(&self.world, path)?;
        let old = match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_file() => Some(meta),
            Ok(_) => bail!("it is not a plain file"),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(bytes) = bytes {
            let like = old.clone().map_or_else(|| fs::metadata(&self.world), Ok)?;
            disk::prepare(&target, bytes, &like)?;
        }
        if let Some(vault) = self.vault()? {
            let files = vault.path.join(FILES);
            // Changed twice: the first version is the one to keep.
            if !files.join(path).exists() {
                vault.note(if old.is_some() { "changed" } else { "created" }, path)?;
                if old.is_some() {
                    disk::create_folders(&files, path, &fs::metadata(&self.world)?)?;
                    disk::move_file(&target, &files.join(path))?;
                }
            }
        }
        match bytes {
            Some(_) => disk::commit(&target)?,
            None if target.exists() => fs::remove_file(&target)?,
            None => {}
        }
        Ok(())
    }
}

impl Vault {
    fn create(world: &Path) -> Result<Self> {
        let name = world.file_name().map_or("world".into(), |name| name.to_string_lossy());
        let stamp = timestamp(SystemTime::now());
        // Next to the world, unless that is another disk: in a container, the
        // world is often mounted alone and the rest vanishes with it.
        let beside = world.parent().filter(|parent| same_disk(parent, world));
        let spots = [beside, Some(world)];
        let mut error = None;
        for spot in spots.into_iter().flatten() {
            for attempt in 0..100 {
                let suffix = if attempt == 0 { String::new() } else { format!("-{attempt}") };
                let path = spot.join(format!("{name}.untoast-{stamp}{suffix}"));
                match fs::create_dir(&path) {
                    Ok(()) => return Self::fill(path, world),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        error = Some(e);
                        break;
                    }
                }
            }
        }
        match error {
            Some(e) => Err(e).context("cannot create the undo folder"),
            None => bail!("cannot create the undo folder"),
        }
    }

    fn fill(path: PathBuf, world: &Path) -> Result<Self> {
        disk::own(&path, &fs::metadata(world)?);
        let mut journal = File::create_new(path.join(JOURNAL))?;
        writeln!(journal, "{HEADER}\nworld\t{}", world.display())?;
        journal.sync_all()?;
        Ok(Self { path, journal: Mutex::new(journal) })
    }

    fn note(&self, what: &str, path: &str) -> Result<()> {
        let mut journal = self.journal.lock().expect("no thread panics while writing");
        writeln!(journal, "{what}\t{path}")?;
        Ok(journal.sync_data()?)
    }
}

/// The world an undo folder belongs to: the one it sits next to, or in.
///
/// The journal names it too, but anyone who can write there could point it at the
/// world of somebody else.
pub fn world_of(vault: &Path) -> Result<PathBuf> {
    let journal = read_journal(vault)?;
    let vault = plain(vault.canonicalize()?);
    let folder = vault.parent().context("an undo folder cannot be a whole disk")?;
    let stem = vault.file_name().and_then(|name| name.to_str()).and_then(|name| name.split_once(".untoast-"));
    let beside = stem.map(|(name, _)| folder.join(name));
    if let Some(world) = beside.filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())) {
        return Ok(world);
    }
    if folder.join("level.dat").exists() || folder.join("region").exists() {
        return Ok(folder.to_owned());
    }
    let recorded = journal.lines().nth(1).and_then(|line| line.strip_prefix("world\t")).unwrap_or("its world");
    bail!("the world of this undo folder is not next to it. Put it back beside {recorded:?} first.")
}

fn read_journal(vault: &Path) -> Result<String> {
    let journal = disk::read(&vault.join(JOURNAL))
        .with_context(|| format!("{} is not an untoast undo folder", vault.display()))?;
    let journal = String::from_utf8_lossy(&journal).into_owned();
    if journal.lines().next() != Some(HEADER) {
        bail!("{} was not written by this version of untoast", vault.display());
    }
    Ok(journal)
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Changed,
    Created,
}

/// What was done, in order.
fn steps(vault: &Path) -> Result<Vec<(Step, String)>> {
    let journal = read_journal(vault)?;
    // A line cut by a power failure announces something that was never done.
    let complete = journal.rfind('\n').map_or("", |end| &journal[..end]);
    complete
        .lines()
        .skip(2)
        .map(|line| {
            let (step, path) = match line.split_once('\t') {
                Some(("changed", path)) => (Step::Changed, path),
                Some(("created", path)) => (Step::Created, path),
                _ => bail!("the journal of {} makes no sense: {line:?}", vault.display()),
            };
            if !disk::ordinary(path) {
                bail!("the journal of {} names {path:?}, which is no file of a world", vault.display());
            }
            Ok((step, path.to_owned()))
        })
        .collect()
}

/// Files the game has written since. Going back would lose what they gained.
pub fn played_since(vault: &Path, world: &Path) -> Result<usize> {
    // Every file was written just before its line in the journal. Some disks
    // only count in steps of two seconds.
    let end = fs::metadata(vault.join(JOURNAL))?.modified()? + Duration::from_secs(2);
    let written = |path: &str| fs::symlink_metadata(world.join(path)).and_then(|meta| meta.modified());
    Ok(steps(vault)?.iter().filter(|(_, path)| written(path).is_ok_and(|time| time > end)).count())
}

/// Puts everything back and removes the undo folder. Gives the number of files.
pub fn undo(vault: &Path, world: &Path) -> Result<usize> {
    let files = vault.join(FILES);
    // Everything is looked at before anything is touched.
    let steps = steps(vault)?
        .into_iter()
        .map(|(step, path)| {
            let target = disk::resolve(world, &path)?;
            let kept = disk::resolve(&files, &path)?;
            match fs::symlink_metadata(&kept) {
                Ok(meta) if !meta.is_file() => bail!("{} is not a plain file", kept.display()),
                // Absent when the run stopped just before moving it.
                found => Ok((step, found.is_ok(), kept, target)),
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let mut count = 0;
    for (step, is_kept, kept, target) in steps.iter().rev() {
        if *step == Step::Changed && *is_kept {
            disk::move_file(kept, target).with_context(|| format!("cannot restore {}", target.display()))?;
            count += 1;
        } else if *step == Step::Created && fs::symlink_metadata(target).is_ok() {
            fs::remove_file(target).with_context(|| format!("cannot remove {}", target.display()))?;
            count += 1;
        }
        let _ = disk::clear(target);
    }
    fs::remove_dir_all(vault)?;
    Ok(count)
}

/// Without the `\\\\?\\` that Windows puts in front of a resolved path.
fn plain(path: PathBuf) -> PathBuf {
    let short =
        path.to_str().and_then(|text| text.strip_prefix(r"\\?\")).filter(|text| !text.starts_with("UNC"));
    short.map(PathBuf::from).unwrap_or(path)
}

#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!((fs::metadata(a), fs::metadata(b)), (Ok(a), Ok(b)) if a.dev() == b.dev())
}

#[cfg(not(unix))]
fn same_disk(_: &Path, _: &Path) -> bool {
    true
}

/// `20261231-021500`, in UTC.
fn timestamp(now: SystemTime) -> String {
    let seconds = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, time) = (seconds / 86_400, seconds % 86_400);
    // Days to date, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}-{:02}{:02}{:02}", time / 3600, time / 60 % 60, time % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const A: &str = "region/r.0.0.mca";
    const B: &str = "region/r.0.1.mca";
    const C: &str = "region/c.40.2.mcc";

    #[test]
    fn dates() {
        let at = |seconds| timestamp(UNIX_EPOCH + Duration::from_secs(seconds));
        assert_eq!(at(0), "19700101-000000");
        assert_eq!(at(951_782_399), "20000228-235959");
        assert_eq!(at(951_782_400), "20000229-000000");
        assert_eq!(at(1_798_683_300), "20261231-021500");
    }

    #[test]
    fn everything_comes_back() {
        let dir = tempfile::tempdir().unwrap();
        let world = dir.path().join("world");
        fs::create_dir_all(world.join("region")).unwrap();
        for (name, text) in [("level.dat", "level"), (A, "one"), (B, "two")] {
            fs::write(world.join(name), text).unwrap();
        }
        let changes = Changes::begin(&world, true).unwrap();
        changes.write(A, b"new").unwrap();
        changes.write(A, b"newer").unwrap();
        changes.delete(B).unwrap();
        changes.write(C, b"created").unwrap();
        let vault = changes.undo_folder().unwrap().to_owned();
        drop(changes);
        assert_eq!(fs::read(world.join(A)).unwrap(), b"newer");
        assert!(!world.join(B).exists());

        assert_eq!(world_of(&vault).unwrap().canonicalize().unwrap(), world.canonicalize().unwrap());
        undo(&vault, &world).unwrap();
        assert_eq!(fs::read(world.join(A)).unwrap(), b"one");
        assert_eq!(fs::read(world.join(B)).unwrap(), b"two");
        assert!(!world.join(C).exists());
        assert!(!vault.exists());
    }

    #[test]
    fn a_world_played_since_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let world = dir.path().join("world");
        fs::create_dir_all(world.join("region")).unwrap();
        fs::write(world.join(A), "one").unwrap();
        fs::write(world.join(B), "two").unwrap();
        let changes = Changes::begin(&world, true).unwrap();
        assert!(changes.undo_folder().is_none(), "nothing was changed yet");
        changes.write(A, b"new").unwrap();
        changes.delete(B).unwrap();
        let vault = changes.undo_folder().unwrap();
        assert_eq!(played_since(vault, &world).unwrap(), 0);

        let later = SystemTime::now() + Duration::from_secs(60);
        File::create(world.join(B)).unwrap().set_modified(later).unwrap();
        assert_eq!(played_since(vault, &world).unwrap(), 1);
    }

    #[test]
    fn a_stranger_is_not_an_undo_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(world_of(dir.path()).is_err());
        fs::write(dir.path().join(JOURNAL), "something else").unwrap();
        assert!(world_of(dir.path()).is_err());
    }

    /// A world with an undo folder that a stranger wrote.
    fn forged(journal: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (world, vault) = (dir.path().join("world"), dir.path().join("world.untoast-1"));
        fs::create_dir_all(world.join("region")).unwrap();
        fs::create_dir_all(vault.join("files/region")).unwrap();
        fs::write(dir.path().join("server.properties"), "mine").unwrap();
        fs::write(vault.join(JOURNAL), format!("{HEADER}\nworld\t/etc\n{journal}")).unwrap();
        (dir, world, vault)
    }

    #[test]
    fn a_forged_journal_reaches_nothing_outside_the_world() {
        for line in [
            "created\t../server.properties",
            "created\tregion/../../server.properties",
            "created\t/etc/hosts",
            "changed\tserver.properties",
            "nonsense\tregion/r.0.0.mca",
        ] {
            // The first line is fine, and must not be carried out either.
            let (dir, world, vault) = forged(&format!("changed\t{A}\n{line}\n"));
            fs::write(vault.join("files").join(A), "kept").unwrap();
            assert!(undo(&vault, &world).is_err(), "{line:?}");
            assert!(played_since(&vault, &world).is_err(), "{line:?}");
            assert!(dir.path().join("server.properties").exists());
            assert!(!world.join(A).exists());
        }
    }

    #[test]
    fn the_journal_does_not_choose_the_world() {
        let (dir, world, vault) = forged("");
        assert_eq!(world_of(&vault).unwrap(), world.canonicalize().unwrap());
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::rename(&vault, elsewhere.join("world.untoast-1")).unwrap();
        let error = world_of(&elsewhere.join("world.untoast-1")).unwrap_err().to_string();
        assert!(error.contains("/etc"), "it still says where it came from: {error}");
    }

    #[test]
    fn a_journal_cut_by_a_power_failure_still_works() {
        let (_dir, world, vault) = forged(&format!("changed\t{A}\nchanged\tregion/r.0"));
        fs::write(vault.join("files").join(A), "kept").unwrap();
        assert_eq!(undo(&vault, &world).unwrap(), 1);
        assert_eq!(fs::read(world.join(A)).unwrap(), b"kept");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        use std::os::unix::fs::symlink;
        let (dir, world, vault) = forged(&format!("changed\t{A}\n"));
        symlink(dir.path().join("server.properties"), vault.join("files").join(A)).unwrap();
        assert!(undo(&vault, &world).is_err(), "a link in the undo folder");

        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("r.0.0.mca"), "theirs").unwrap();
        fs::remove_dir_all(world.join("region")).unwrap();
        symlink(&outside, world.join("region")).unwrap();
        let changes = Changes::begin(&world, true).unwrap();
        assert!(changes.write(A, b"new").is_err());
        assert!(changes.delete(A).is_err());
        assert_eq!(fs::read(outside.join("r.0.0.mca")).unwrap(), b"theirs");
    }
}
