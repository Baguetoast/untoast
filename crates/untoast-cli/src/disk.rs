//! Careful access to the disk.
//!
//! A host may run untoast as root on a world that a stranger sent. So no link is
//! followed, no path leaves the world, and only files that Minecraft could have
//! written are touched.

use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use untoast_core::world;

/// Far above any real one: 1,024 chunks of 1 MB, twice.
const MAX_FILE: u64 = 2 << 30;
const FRESH: &str = "untoast-tmp";

/// Whether a path, relative to a world, names a file that untoast may touch.
pub fn ordinary(path: &str) -> bool {
    world::classify(path).is_some()
        && !path.contains(|c: char| c.is_control() || c == '\\' || c == ':')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Where that file is. Refuses to go through a link.
pub fn resolve(root: &Path, path: &str) -> Result<PathBuf> {
    if !ordinary(path) {
        bail!("{path:?} is not a file of a Minecraft world");
    }
    let mut folder = root.to_owned();
    for part in path.split('/') {
        if fs::symlink_metadata(&folder).is_ok_and(|meta| !meta.is_dir()) {
            bail!("{} is not a plain folder", folder.display());
        }
        folder.push(part);
    }
    Ok(folder)
}

/// Opens an existing file for real: never a link, a pipe or a device.
pub fn open(path: &Path, write: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(not(unix))]
    if fs::symlink_metadata(path)?.is_symlink() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "it is a link"));
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "it is not a plain file"));
    }
    Ok(file)
}

pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let file = open(path, false)?;
    let size = file.metadata()?.len();
    if size > MAX_FILE {
        return Err(io::Error::new(ErrorKind::FileTooLarge, "it is too large for a Minecraft file"));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_FILE).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Writes the new version next to a file; `commit` then puts it in place. A power
/// cut leaves the old one or the new one. `like` gives the owner, and the mode
/// when it is a file.
pub fn prepare(path: &Path, bytes: &[u8], like: &Metadata) -> io::Result<()> {
    clear(path)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path.with_extension(FRESH))?;
    file.write_all(bytes)?;
    same_owner(&file, like)?;
    file.sync_all()
}

pub fn commit(path: &Path) -> io::Result<()> {
    fs::rename(path.with_extension(FRESH), path)
}

/// Removes what an interrupted run left.
pub fn clear(path: &Path) -> io::Result<()> {
    match fs::remove_file(path.with_extension(FRESH)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Creates the folders above `path`, for the owner of `like`.
pub fn create_folders(root: &Path, path: &str, like: &Metadata) -> Result<()> {
    let mut folder = root.to_owned();
    for part in path.split('/') {
        match fs::create_dir(&folder) {
            Ok(()) => own(&folder, like),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("cannot create {}", folder.display())),
        }
        folder.push(part);
    }
    Ok(())
}

pub fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
            let like = fs::symlink_metadata(from)?;
            prepare(to, &read(from)?, &like)?;
            commit(to)?;
            fs::remove_file(from)
        }
        other => other,
    }
}

/// Gives a folder to the owner of `like`. Only root can, and only root needs to.
#[cfg(unix)]
pub fn own(folder: &Path, like: &Metadata) {
    if let Ok(folder) = File::open(folder) {
        let _ = give(&folder, like);
    }
}

#[cfg(not(unix))]
pub fn own(_: &Path, _: &Metadata) {}

#[cfg(unix)]
fn give(file: &File, like: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let current = file.metadata()?;
    if (current.uid(), current.gid()) == (like.uid(), like.gid()) {
        return Ok(());
    }
    fchown(file, Some(like.uid()), Some(like.gid()))
}

/// Run as root on a server, a file must still belong to the game afterwards.
#[cfg(unix)]
fn same_owner(file: &File, like: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let _ = give(file, like);
    if like.is_file() {
        file.set_permissions(fs::Permissions::from_mode(like.mode() & 0o777))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn same_owner(_: &File, _: &Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_files_of_a_world_are_ordinary() {
        for good in ["level.dat", "region/r.0.-1.mca", "DIM-1/poi/r.0.0.mca", "players/data/a.dat"] {
            assert!(ordinary(good), "{good}");
        }
        for bad in [
            "",
            "server.properties",
            "../level.dat",
            "/region/r.0.0.mca",
            "region//r.0.0.mca",
            "data/../../../etc/x.dat",
            "data/./x.dat",
            "data/a\nb.dat",
            "data/\x1b[31m.dat",
            "data/..\\..\\x.dat",
            "data/C:x.dat",
        ] {
            assert!(!ordinary(bad), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_and_pipes_are_refused() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (world, outside) = (dir.path().join("world"), dir.path().join("outside"));
        fs::create_dir_all(&world).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("r.0.0.mca"), "secret").unwrap();
        symlink(&outside, world.join("region")).unwrap();
        symlink(outside.join("r.0.0.mca"), world.join("level.dat")).unwrap();
        assert!(resolve(&world, "region/r.0.0.mca").is_err());
        assert!(read(&world.join("level.dat")).is_err());
        assert!(read(&outside).is_err(), "a folder");
        assert_eq!(read(&outside.join("r.0.0.mca")).unwrap(), b"secret");
    }

    #[cfg(unix)]
    #[test]
    fn writing_never_goes_through_a_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let (file, outside) = (dir.path().join("level.dat"), dir.path().join("outside"));
        fs::write(&outside, "safe").unwrap();
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o4640)).unwrap();
        symlink(&outside, dir.path().join("level.untoast-tmp")).unwrap();
        prepare(&file, b"new", &fs::metadata(&file).unwrap()).unwrap();
        commit(&file).unwrap();
        assert_eq!(fs::read(&outside).unwrap(), b"safe");
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o7777, 0o640);
    }
}
