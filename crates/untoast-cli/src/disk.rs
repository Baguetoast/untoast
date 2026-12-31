//! Careful access to the disk.
//!
//! A host may run untoast as root on a world that a stranger sent, and that the
//! stranger can still change meanwhile. So a world is held open as a `Dir`: every
//! path is looked up from there, no link can lead out of it, and none is followed
//! inside either.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, Metadata, OpenOptions};
use untoast_core::world;

/// Far above any real one: 1,024 chunks of 1 MB, twice.
const MAX_FILE: u64 = 2 << 30;

/// Whether a path, relative to a world, names a file that untoast may change.
pub fn ordinary(path: &str) -> bool {
    world::classify(path).is_some()
        && !path.contains(|c: char| c.is_control() || c == '\\' || c == ':')
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// Opens a folder that the user named.
pub fn folder(path: &Path) -> io::Result<Dir> {
    Dir::open_ambient_dir(path, ambient_authority())
}

pub fn parent(dir: &Dir) -> io::Result<Dir> {
    dir.open_parent_dir(ambient_authority())
}

/// Opens an existing file for real: not a pipe, which would never end, and not
/// something that a link leads to.
pub fn open(dir: &Dir, path: &str, write: bool) -> io::Result<File> {
    let steps = path.match_indices('/').map(|(end, _)| end).chain([path.len()]);
    for end in steps {
        if dir.symlink_metadata(&path[..end])?.is_symlink() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "it is behind a link"));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = dir.open_with(path, &options)?.into_std();
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "it is not a plain file"));
    }
    Ok(file)
}

pub fn read(dir: &Dir, path: &str) -> io::Result<Vec<u8>> {
    let file = open(dir, path, false)?;
    let size = file.metadata()?.len();
    if size > MAX_FILE {
        return Err(io::Error::new(ErrorKind::FileTooLarge, "it is too large for a Minecraft file"));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_FILE).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn fresh(path: &str) -> String {
    format!("{path}.untoast-tmp")
}

/// The file that `path` would have replaced, if a run had not been stopped.
pub fn unfinished(path: &str) -> Option<&str> {
    path.strip_suffix(".untoast-tmp").filter(|path| ordinary(path))
}

/// Writes the new version next to a file; `commit` then puts it in place. A power
/// cut leaves the old one or the new one. `like` gives the owner, and the mode
/// when it is a file.
pub fn prepare(dir: &Dir, path: &str, bytes: &[u8], like: &Metadata) -> io::Result<()> {
    clear(dir, path)?;
    let mut file = dir.open_with(fresh(path), OpenOptions::new().write(true).create_new(true))?.into_std();
    let written = file.write_all(bytes).and_then(|()| same_owner(&file, like)).and_then(|()| file.sync_all());
    if written.is_err() {
        // The disk is full: do not make it worse.
        drop(file);
        let _ = clear(dir, path);
    }
    written
}

pub fn commit(dir: &Dir, path: &str) -> io::Result<()> {
    dir.rename(fresh(path), dir, path)
}

/// Removes what an interrupted run left.
pub fn clear(dir: &Dir, path: &str) -> io::Result<()> {
    match dir.remove_file(fresh(path)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Creates the folders above `path`, for the owner of `like`.
pub fn create_folders(dir: &Dir, path: &str, like: &Metadata) -> io::Result<()> {
    for (end, _) in path.match_indices('/') {
        let folder = &path[..end];
        match dir.create_dir(folder) {
            Ok(()) => own(&dir.open_dir(folder)?, like),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Keeps a file at the same place under another folder, without taking it away:
/// at no moment is the world without it.
pub fn keep(from: &Dir, path: &str, to: &Dir) -> io::Result<()> {
    // A second name for the same data costs nothing. Some disks cannot do that.
    if from.hard_link(path, to, path).is_ok() {
        return Ok(());
    }
    prepare(to, path, &read(from, path)?, &from.symlink_metadata(path)?)?;
    commit(to, path)
}

/// Moves a file to the same place under another folder.
pub fn move_file(from: &Dir, path: &str, to: &Dir) -> io::Result<()> {
    match from.rename(path, to, path) {
        Err(e) if e.kind() == ErrorKind::CrossesDevices => {
            prepare(to, path, &read(from, path)?, &from.symlink_metadata(path)?)?;
            commit(to, path)?;
            from.remove_file(path)
        }
        other => other,
    }
}

/// Gives a folder to the owner of `like`. Only root can, and only root needs to.
#[cfg(unix)]
pub fn own(dir: &Dir, like: &Metadata) {
    let _ = give(dir, like);
}

#[cfg(not(unix))]
pub fn own(_: &Dir, _: &Metadata) {}

#[cfg(unix)]
fn give(what: impl std::os::fd::AsFd, like: &Metadata) -> io::Result<()> {
    use cap_std::fs::MetadataExt;
    std::os::unix::fs::fchown(what, Some(like.uid()), Some(like.gid()))
}

/// Run as root on a server, a file must still belong to the game afterwards.
#[cfg(unix)]
fn same_owner(file: &File, like: &Metadata) -> io::Result<()> {
    use cap_std::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;
    // Fails without root, when the owner is already the right one.
    let _ = give(file, like);
    if like.is_file() {
        file.set_permissions(std::fs::Permissions::from_mode(like.mode() & 0o777))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn same_owner(_: &File, _: &Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn same_disk(a: &Dir, b: &Dir) -> bool {
    use cap_std::fs::MetadataExt;
    matches!((a.dir_metadata(), b.dir_metadata()), (Ok(a), Ok(b)) if a.dev() == b.dev())
}

#[cfg(not(unix))]
pub fn same_disk(_: &Dir, _: &Dir) -> bool {
    true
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
    fn no_link_leads_out() {
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};
        let top = tempfile::tempdir().unwrap();
        let (root, outside) = (top.path().join("world"), top.path().join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("r.0.0.mca"), "theirs").unwrap();
        symlink(&outside, root.join("region")).unwrap();
        symlink("../outside/r.0.0.mca", root.join("level.dat")).unwrap();
        fs::create_dir_all(root.join("real")).unwrap();
        fs::write(root.join("real/chunks.dat"), "mine").unwrap();
        symlink("real", root.join("data")).unwrap();
        let dir = folder(&root).unwrap();
        assert!(read(&dir, "data/chunks.dat").is_err(), "not even inside the world");
        assert_eq!(read(&dir, "data/missing.dat").unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(read(&dir, "missing/chunks.dat").unwrap_err().kind(), ErrorKind::NotFound);
        let like = dir.dir_metadata().unwrap();
        assert!(read(&dir, "region/r.0.0.mca").is_err());
        assert!(read(&dir, "level.dat").is_err());
        assert!(prepare(&dir, "region/r.0.0.mca", b"new", &like).is_err());
        assert!(create_folders(&dir, "region/a/b", &like).is_err());
        assert!(dir.remove_file("region/r.0.0.mca").is_err());

        // The temporary name is taken by a link: it goes, not what it points to.
        fs::remove_file(root.join("level.dat")).unwrap();
        fs::write(root.join("level.dat"), "old").unwrap();
        fs::set_permissions(root.join("level.dat"), fs::Permissions::from_mode(0o4640)).unwrap();
        symlink(outside.join("r.0.0.mca"), root.join(fresh("level.dat"))).unwrap();
        prepare(&dir, "level.dat", b"new", &dir.symlink_metadata("level.dat").unwrap()).unwrap();
        commit(&dir, "level.dat").unwrap();
        assert_eq!(read(&dir, "level.dat").unwrap(), b"new");
        assert_eq!(fs::metadata(root.join("level.dat")).unwrap().permissions().mode() & 0o7777, 0o640);
        assert_eq!(fs::read(outside.join("r.0.0.mca")).unwrap(), b"theirs");
    }
}
