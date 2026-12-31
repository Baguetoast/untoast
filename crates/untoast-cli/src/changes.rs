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
        let target = self.world.join(path);
        let old = match fs::metadata(&target) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let fresh = target.with_extension("untoast-tmp");
        if let Some(bytes) = bytes {
            let mut file = File::create(&fresh)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            same_owner(&fresh, old.as_ref().unwrap_or(&fs::metadata(&self.world)?), old.is_some())?;
        }
        if let Some(vault) = self.vault()? {
            let kept = vault.path.join(FILES).join(path);
            // Changed twice: the first version is the one to keep.
            if !kept.exists() {
                vault.note(if old.is_some() { "changed" } else { "created" }, path)?;
            }
            if old.is_some() && !kept.exists() {
                fs::create_dir_all(kept.parent().expect("inside the vault"))?;
                move_file(&target, &kept)?;
            }
        }
        match bytes {
            Some(_) => fs::rename(&fresh, &target)?,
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
        let mut journal = File::create(path.join(JOURNAL))?;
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

/// The world an undo folder belongs to.
pub fn world_of(vault: &Path) -> Result<PathBuf> {
    let journal = fs::read_to_string(vault.join(JOURNAL))
        .with_context(|| format!("{} is not an untoast undo folder", vault.display()))?;
    let mut lines = journal.lines();
    if lines.next() != Some(HEADER) {
        bail!("{} was not written by this version of untoast", vault.display());
    }
    let world = lines.next().and_then(|line| line.strip_prefix("world\t")).map(PathBuf::from);
    // Folders move, containers mount them elsewhere: trust the neighbour first.
    let stem = vault.file_name().and_then(|name| name.to_str()).and_then(|name| name.split_once(".untoast-"));
    let inside =
        vault.parent().filter(|parent| parent.join("level.dat").exists() || parent.join("region").exists());
    let beside = stem.and_then(|(name, _)| Some(vault.parent()?.join(name)));
    [inside.map(Path::to_owned), beside, world]
        .into_iter()
        .flatten()
        .find(|path| path.is_dir())
        .context("the world this folder belongs to is gone")
}

/// Files the game has written since. Going back would lose what they gained.
pub fn played_since(vault: &Path, world: &Path) -> Result<usize> {
    let journal = vault.join(JOURNAL);
    // Every file was written just before its line in the journal. Some disks
    // only count in steps of two seconds.
    let end = fs::metadata(&journal)?.modified()? + Duration::from_secs(2);
    let written = |path: &str| fs::metadata(world.join(path)).and_then(|meta| meta.modified());
    Ok(fs::read_to_string(&journal)?
        .lines()
        .skip(2)
        .filter_map(|line| Some(line.split_once('\t')?.1))
        .filter(|path| written(path).is_ok_and(|time| time > end))
        .count())
}

/// Puts everything back and removes the undo folder. Gives the number of files.
pub fn undo(vault: &Path, world: &Path) -> Result<usize> {
    let journal = fs::read_to_string(vault.join(JOURNAL))?;
    let mut count = 0;
    for line in journal.lines().skip(2).collect::<Vec<_>>().into_iter().rev() {
        let Some((what, path)) = line.split_once('\t') else {
            continue;
        };
        let target = world.join(path);
        match what {
            "changed" => {
                let kept = vault.join(FILES).join(path);
                // Absent when the run stopped just before moving it.
                if kept.exists() {
                    move_file(&kept, &target).with_context(|| format!("cannot restore {path}"))?;
                    count += 1;
                }
            }
            "created" if target.exists() => {
                fs::remove_file(&target).with_context(|| format!("cannot remove {path}"))?;
                count += 1;
            }
            _ => {}
        }
        let _ = fs::remove_file(target.with_extension("untoast-tmp"));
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

fn move_file(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
            fs::copy(from, to)?;
            File::open(to)?.sync_all()?;
            Ok(fs::remove_file(from)?)
        }
        other => Ok(other?),
    }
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

/// Run as root on a server, a file must still belong to the game afterwards.
#[cfg(unix)]
fn same_owner(path: &Path, like: &fs::Metadata, is_file: bool) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    let current = fs::metadata(path)?;
    if (current.uid(), current.gid()) != (like.uid(), like.gid()) {
        // Only root may do this. Without it the owner is already the right one,
        // or there is nothing we can do.
        let _ = chown(path, Some(like.uid()), Some(like.gid()));
    }
    if is_file {
        fs::set_permissions(path, fs::Permissions::from_mode(like.mode()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn same_owner(_: &Path, _: &fs::Metadata, _: bool) -> Result<()> {
    Ok(())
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
        for (name, text) in [("level.dat", "level"), ("region/a", "one"), ("region/b", "two")] {
            fs::write(world.join(name), text).unwrap();
        }
        let changes = Changes::begin(&world, true).unwrap();
        changes.write("region/a", b"new").unwrap();
        changes.write("region/a", b"newer").unwrap();
        changes.delete("region/b").unwrap();
        changes.write("region/c", b"created").unwrap();
        let vault = changes.undo_folder().unwrap().to_owned();
        drop(changes);
        assert_eq!(fs::read(world.join("region/a")).unwrap(), b"newer");
        assert!(!world.join("region/b").exists());

        assert_eq!(world_of(&vault).unwrap().canonicalize().unwrap(), world.canonicalize().unwrap());
        undo(&vault, &world).unwrap();
        assert_eq!(fs::read(world.join("region/a")).unwrap(), b"one");
        assert_eq!(fs::read(world.join("region/b")).unwrap(), b"two");
        assert!(!world.join("region/c").exists());
        assert!(!vault.exists());
    }

    #[test]
    fn a_world_played_since_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let world = dir.path().join("world");
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("a"), "one").unwrap();
        fs::write(world.join("b"), "two").unwrap();
        let changes = Changes::begin(&world, true).unwrap();
        assert!(changes.undo_folder().is_none(), "nothing was changed yet");
        changes.write("a", b"new").unwrap();
        changes.delete("b").unwrap();
        let vault = changes.undo_folder().unwrap();
        assert_eq!(played_since(vault, &world).unwrap(), 0);

        let later = SystemTime::now() + Duration::from_secs(60);
        File::create(world.join("b")).unwrap().set_modified(later).unwrap();
        assert_eq!(played_since(vault, &world).unwrap(), 1);
    }

    #[test]
    fn a_stranger_is_not_an_undo_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(world_of(dir.path()).is_err());
        fs::write(dir.path().join(JOURNAL), "something else").unwrap();
        assert!(world_of(dir.path()).is_err());
    }
}
