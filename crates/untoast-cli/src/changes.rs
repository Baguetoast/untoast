//! Changes files so that everything can be put back.
//!
//! The original first gets a second name in a folder next to the world, then the
//! new version takes its place in one go: whenever the run stops, each file of the
//! world is there, old or new. A journal is written before each step, so an
//! interrupted run can be undone too.

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anstream::eprintln;
use anyhow::{Context, Error, Result, anyhow, bail};
use cap_std::fs::{Dir, OpenOptions};

use crate::disk;
use crate::files::{Spot, World, is_world};
use crate::ui::{plural, quote};

const JOURNAL: &str = "journal.txt";
const FILES: &str = "files";
const HEADER: &str = "untoast undo folder, version 1";
const MARK: &str = ".untoast-";
/// Where the undo folder is, seen from the world. A world may well hold a folder
/// that bears its own name, so nobody could tell later.
const BESIDE: &str = "beside";
const INSIDE: &str = "inside";

pub struct Changes {
    world: Spot,
    keep: bool,
    /// Created with the first change, so that a healthy world gets no folder.
    vault: OnceLock<Vault>,
    creating: Mutex<()>,
    written: AtomicUsize,
}

struct Vault {
    path: PathBuf,
    files: Dir,
    journal: Mutex<File>,
}

impl Changes {
    /// `keep` is false when the user has a backup and wants the room.
    pub fn begin(world: &Spot, keep: bool) -> Result<Self> {
        let world = Spot { path: plain(world.path.canonicalize()?), dir: world.dir.try_clone()? };
        Ok(Self {
            world,
            keep,
            vault: OnceLock::new(),
            creating: Mutex::new(()),
            written: AtomicUsize::new(0),
        })
    }

    /// How many times a file was written or deleted.
    pub fn written(&self) -> usize {
        self.written.load(Ordering::Relaxed)
    }

    /// Adds to an error what had been done before it.
    pub fn explain(&self, error: Error) -> Error {
        match (self.undo_folder(), self.written()) {
            (Some(undo), _) => anyhow!(
                "{error:#}\nSome files were changed before that. To go back: untoast undo {}",
                quote(undo)
            ),
            (None, 0) => error,
            (None, count) => {
                anyhow!("{error:#}\n{} changed before that, without an undo folder.", plural(count, "file"))
            }
        }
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
            let vault = Vault::create(&self.world)?;
            // Said at once: a run that is stopped cannot say it at the end.
            eprintln!("Keeping the original files in {}", vault.path.display());
            let _ = self.vault.set(vault);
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
        if !disk::ordinary(path) {
            bail!("it is not a file of a Minecraft world");
        }
        let world = &self.world.dir;
        let old = match world.symlink_metadata(path) {
            Ok(meta) if meta.is_file() => Some(meta),
            Ok(_) => bail!("it is not a plain file"),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let owner = world.dir_metadata()?;
        if let Some(bytes) = bytes {
            disk::prepare(world, path, bytes, old.as_ref().unwrap_or(&owner))?;
        }
        if let Some(vault) = self.vault()? {
            // Changed twice: the first version is the one to keep.
            if !vault.files.exists(path) {
                vault.note(if old.is_some() { "changed" } else { "created" }, path)?;
                if old.is_some() {
                    disk::create_folders(&vault.files, path, &owner)?;
                    disk::keep(world, path, &vault.files)?;
                }
            }
        }
        match bytes {
            Some(_) => disk::commit(world, path)?,
            None if old.is_some() => world.remove_file(path)?,
            None => {}
        }
        self.written.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Removes the new version of a file that an interrupted run did not finish.
    pub fn sweep(&self, unfinished: &[String]) {
        for path in unfinished.iter().filter_map(|path| disk::unfinished(path)) {
            let _ = disk::clear(&self.world.dir, path);
        }
    }
}

impl Vault {
    fn create(world: &Spot) -> Result<Self> {
        let name = world.path.file_name().map_or("world".into(), |name| name.to_string_lossy());
        let stamp = timestamp(SystemTime::now());
        // Next to the world, unless that is another disk: in a container, the
        // world is often mounted alone and the rest vanishes with it.
        let beside = disk::parent(&world.dir).ok().filter(|parent| disk::same_disk(parent, &world.dir));
        let spots = [
            world.path.parent().zip(beside).map(|(path, dir)| (BESIDE, path, dir)),
            Some((INSIDE, &world.path, world.dir.try_clone()?)),
        ];
        let mut error = None;
        for (place, path, dir) in spots.into_iter().flatten() {
            for attempt in 0..100 {
                let suffix = if attempt == 0 { String::new() } else { format!("-{attempt}") };
                let name = format!("{name}{MARK}{stamp}{suffix}");
                match dir.create_dir(&name) {
                    Ok(()) => return Self::fill(path.join(&name), dir.open_dir(&name)?, world, place),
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

    fn fill(path: PathBuf, dir: Dir, world: &Spot, place: &str) -> Result<Self> {
        dir.create_dir(FILES)?;
        let files = dir.open_dir(FILES)?;
        // Before the folder changes hands, and never over a file that is there.
        let mut journal = dir.open_with(JOURNAL, OpenOptions::new().write(true).create_new(true))?.into_std();
        let owner = world.dir.dir_metadata()?;
        disk::own(&files, &owner);
        disk::own(&dir, &owner);
        writeln!(journal, "{HEADER}\n{place}\t{}", world.path.display())?;
        journal.sync_all()?;
        Ok(Self { path, files, journal: Mutex::new(journal) })
    }

    fn note(&self, what: &str, path: &str) -> Result<()> {
        let mut journal = self.journal.lock().expect("no thread panics while writing");
        writeln!(journal, "{what}\t{path}")?;
        Ok(journal.sync_data()?)
    }
}

/// An undo folder, opened to go back.
pub struct Undo {
    pub world: Spot,
    vault: Dir,
    /// To remove the folder once it is empty of use.
    parent: Dir,
    name: String,
    steps: Vec<(Step, String)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Changed,
    Created,
}

impl Undo {
    /// The world is the one that the folder sits next to, or in: the journal says
    /// which. It names the world too, but only to show: whoever can write there could
    /// name the world of somebody else.
    pub fn open(path: &Path) -> Result<Self> {
        let stranger = || format!("{} is not an untoast undo folder", path.display());
        let path = plain(path.canonicalize().with_context(stranger)?);
        // Everything is then looked up from the folder above: no link leads out of it.
        let name = path.file_name().and_then(|name| name.to_str()).with_context(stranger)?.to_owned();
        let above = path.parent().with_context(stranger)?;
        let parent = disk::folder(above)?;
        let vault = parent.open_dir(&name).with_context(stranger)?;
        let journal = disk::read(&vault, JOURNAL).with_context(stranger)?;
        let journal = String::from_utf8_lossy(&journal);
        if journal.lines().next() != Some(HEADER) {
            bail!("{} was not written by this version of untoast", path.display());
        }
        let (place, from) =
            journal.lines().nth(1).and_then(|line| line.split_once('\t')).with_context(stranger)?;
        let twin = name.rsplit_once(MARK).map(|(world, _)| world).filter(|w| !matches!(*w, "" | "." | ".."));
        let world = match (place, twin) {
            (BESIDE, Some(world)) if is_folder(&parent, world) => {
                Spot { path: above.join(world), dir: parent.open_dir(world)? }
            }
            (INSIDE, _) if is_world(&parent) => Spot { path: above.to_owned(), dir: parent.try_clone()? },
            (BESIDE | INSIDE, _) => {
                bail!(
                    "the world of this undo folder is not where it was. Put the folder back {place} {from:?} first."
                )
            }
            _ => bail!(stranger()),
        };
        Ok(Self { steps: steps(&journal)?, world, vault, parent, name })
    }

    /// Files the game has written since. Going back would lose what they gained.
    pub fn played_since(&self) -> Result<usize> {
        // Every file was written just before its line in the journal. Some disks
        // only count in steps of two seconds.
        let end = self.vault.symlink_metadata(JOURNAL)?.modified()?.into_std() + Duration::from_secs(2);
        let written = |path: &str| self.world.dir.symlink_metadata(path).and_then(|meta| meta.modified());
        let later = |path: &str| written(path).is_ok_and(|time| time.into_std() > end);
        Ok(self.steps.iter().filter(|(_, path)| later(path)).count())
    }

    /// Puts everything back and removes the undo folder. Gives the number of files.
    pub fn go(self) -> Result<usize> {
        let world = &self.world.dir;
        let files = self.vault.open_dir(FILES).context("this undo folder holds no files")?;
        let mut count = 0;
        for (step, path) in self.steps.iter().rev() {
            // Absent when the run stopped just before moving it.
            if *step == Step::Changed && files.symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
                disk::move_file(&files, path, world).with_context(|| format!("cannot restore {path}"))?;
                count += 1;
            } else if *step == Step::Created && world.symlink_metadata(path).is_ok() {
                world.remove_file(path).with_context(|| format!("cannot remove {path}"))?;
                count += 1;
            }
            let _ = disk::clear(world, path);
        }
        // New versions that the run had no time to announce.
        let again = Spot { path: self.world.path.clone(), dir: world.try_clone()? };
        for path in World::open(again).map(|world| world.unfinished).unwrap_or_default() {
            if let Some(path) = disk::unfinished(&path) {
                let _ = disk::clear(world, path);
            }
        }
        // Windows does not remove a folder that is open.
        drop((files, self.vault));
        self.parent.remove_dir_all(&self.name)?;
        Ok(count)
    }
}

fn is_folder(dir: &Dir, name: &str) -> bool {
    dir.symlink_metadata(name).is_ok_and(|meta| meta.is_dir())
}

/// What was done, in order. Refuses a journal that untoast cannot have written.
fn steps(journal: &str) -> Result<Vec<(Step, String)>> {
    // A line cut by a power failure announces something that was never done.
    let complete = journal.rfind('\n').map_or("", |end| &journal[..end]);
    complete
        .lines()
        .skip(2)
        .map(|line| {
            let (step, path) = match line.split_once('\t') {
                Some(("changed", path)) => (Step::Changed, path),
                Some(("created", path)) => (Step::Created, path),
                _ => bail!("the journal of this undo folder makes no sense: {line:?}"),
            };
            if !disk::ordinary(path) {
                bail!("the journal of this undo folder names {path:?}, which is no file of a world");
            }
            Ok((step, path.to_owned()))
        })
        .collect()
}

/// Without the `\\\\?\\` that Windows puts in front of a resolved path.
fn plain(path: PathBuf) -> PathBuf {
    let short =
        path.to_str().and_then(|text| text.strip_prefix(r"\\?\")).filter(|text| !text.starts_with("UNC"));
    short.map(PathBuf::from).unwrap_or(path)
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
    use std::fs;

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

    fn world(files: &[(&str, &str)]) -> (tempfile::TempDir, Spot) {
        let dir = tempfile::tempdir().unwrap();
        let path = plain(dir.path().canonicalize().unwrap()).join("world");
        fs::create_dir_all(path.join("region")).unwrap();
        for (name, text) in files {
            fs::write(path.join(name), text).unwrap();
        }
        (dir, Spot::named(&path).unwrap())
    }

    #[test]
    fn everything_comes_back() {
        let (_dir, world) = world(&[("level.dat", "level"), (A, "one"), (B, "two")]);
        let changes = Changes::begin(&world, true).unwrap();
        assert!(changes.undo_folder().is_none(), "nothing was changed yet");
        changes.write(A, b"new").unwrap();
        changes.write(A, b"newer").unwrap();
        changes.delete(B).unwrap();
        changes.write(C, b"created").unwrap();
        let vault = changes.undo_folder().unwrap().to_owned();
        drop(changes);
        assert_eq!(fs::read(world.path.join(A)).unwrap(), b"newer");
        assert!(!world.path.join(B).exists());

        let undo = Undo::open(&vault).unwrap();
        assert_eq!(undo.world.path, world.path);
        assert_eq!(undo.go().unwrap(), 3);
        assert_eq!(fs::read(world.path.join(A)).unwrap(), b"one");
        assert_eq!(fs::read(world.path.join(B)).unwrap(), b"two");
        assert!(!world.path.join(C).exists());
        assert!(!vault.exists());
    }

    #[test]
    fn no_file_is_ever_missing() {
        // Stopped between any two steps, the world still has the old version.
        let (_dir, world) = world(&[(A, "one")]);
        let like = world.dir.symlink_metadata(A).unwrap();
        disk::prepare(&world.dir, A, b"new", &like).unwrap();
        let vault = Vault::create(&world).unwrap();
        vault.note("changed", A).unwrap();
        disk::create_folders(&vault.files, A, &like).unwrap();
        disk::keep(&world.dir, A, &vault.files).unwrap();
        assert_eq!(fs::read(world.path.join(A)).unwrap(), b"one");
        let path = vault.path.clone();
        drop(vault);

        Undo::open(&path).unwrap().go().unwrap();
        assert_eq!(fs::read(world.path.join(A)).unwrap(), b"one");
        assert_eq!(fs::read_dir(world.path.join("region")).unwrap().count(), 1, "nothing is left over");
        assert!(!path.exists());
    }

    #[test]
    fn a_world_played_since_is_noticed() {
        let (_dir, world) = world(&[(A, "one"), (B, "two")]);
        let changes = Changes::begin(&world, true).unwrap();
        changes.write(A, b"new").unwrap();
        changes.delete(B).unwrap();
        let undo = Undo::open(changes.undo_folder().unwrap()).unwrap();
        assert_eq!(undo.played_since().unwrap(), 0);

        let later = SystemTime::now() + Duration::from_secs(60);
        File::create(world.path.join(B)).unwrap().set_modified(later).unwrap();
        assert_eq!(undo.played_since().unwrap(), 1);
    }

    #[test]
    fn a_stranger_is_not_an_undo_folder() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Undo::open(dir.path()).is_err());
        assert!(Undo::open(&dir.path().join("missing")).is_err());
        fs::write(dir.path().join(JOURNAL), "something else").unwrap();
        assert!(Undo::open(dir.path()).is_err());
    }

    /// An undo folder that a stranger wrote, next to a world.
    fn forged(journal: &str) -> (tempfile::TempDir, Spot, PathBuf) {
        let (dir, world) = world(&[]);
        let vault = world.path.with_file_name("world.untoast-1");
        fs::create_dir_all(vault.join("files/region")).unwrap();
        fs::write(vault.join("files").join(A), "kept").unwrap();
        fs::write(dir.path().join("server.properties"), "mine").unwrap();
        fs::write(vault.join(JOURNAL), format!("{HEADER}\nbeside\t/etc\n{journal}")).unwrap();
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
            assert!(Undo::open(&vault).is_err(), "{line:?}");
            assert!(dir.path().join("server.properties").exists());
            assert!(!world.path.join(A).exists());
        }
    }

    #[test]
    fn neither_the_journal_nor_the_name_choose_the_world() {
        let (dir, world, vault) = forged("");
        assert_eq!(Undo::open(&vault).unwrap().world.path, world.path);
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        for name in ["world.untoast-1", "...untoast-1", "..untoast-1", ".untoast-1"] {
            fs::create_dir_all(elsewhere.join(name)).unwrap();
            fs::copy(vault.join(JOURNAL), elsewhere.join(name).join(JOURNAL)).unwrap();
            let error = Undo::open(&elsewhere.join(name)).err().expect(name).to_string();
            assert!(error.contains("/etc"), "it still says where it came from: {error}");
        }
    }

    #[test]
    fn a_journal_cut_by_a_power_failure_still_works() {
        let (_dir, world, vault) = forged(&format!("changed\t{A}\nchanged\tregion/r.0"));
        assert_eq!(Undo::open(&vault).unwrap().go().unwrap(), 1);
        assert_eq!(fs::read(world.path.join(A)).unwrap(), b"kept");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_followed() {
        use std::os::unix::fs::symlink;
        let (dir, world, vault) = forged(&format!("changed\t{A}\n"));
        fs::remove_file(vault.join("files").join(A)).unwrap();
        symlink(dir.path().join("server.properties"), vault.join("files").join(A)).unwrap();
        assert_eq!(Undo::open(&vault).unwrap().go().unwrap(), 0, "a link is not a kept file");
        assert!(!world.path.join(A).exists());

        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("r.0.0.mca"), "theirs").unwrap();
        fs::remove_dir_all(world.path.join("region")).unwrap();
        symlink(&outside, world.path.join("region")).unwrap();
        let changes = Changes::begin(&world, true).unwrap();
        assert!(changes.write(A, b"new").is_err());
        assert!(changes.delete(A).is_err());
        assert_eq!(fs::read(outside.join("r.0.0.mca")).unwrap(), b"theirs");
    }
}
