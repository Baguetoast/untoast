//! Where Minecraft keeps things. Paths are relative to the world folder and use `/`.

use crate::chunk::Kind;
use crate::pos::{ChunkPos, RegionPos};

/// A file untoast knows how to look at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Region {
        dimension: String,
        kind: Kind,
        pos: RegionPos,
    },
    /// A chunk too big for its region file.
    External {
        dimension: String,
        kind: Kind,
        pos: ChunkPos,
    },
    Level,
    Player,
    Data,
}

/// Says what a file is, or `None` when it is not ours to judge.
///
/// Before 26.1 the Overworld sat at the root and the others in `DIM-1`, `DIM1`
/// or `dimensions/<mod>/<name>`. Since 26.1 all of them are in `dimensions/`.
pub fn classify(path: &str) -> Option<Item> {
    let (folder, file) = path.rsplit_once('/').unwrap_or(("", path));
    if let Some((dimension, kind)) = region_folder(folder) {
        if let Some(pos) = RegionPos::from_file_name(file) {
            return Some(Item::Region { dimension, kind, pos });
        }
        let (x, z) = file.strip_prefix("c.")?.strip_suffix(".mcc")?.split_once('.')?;
        let pos = ChunkPos::new(x.parse().ok()?, z.parse().ok()?);
        return Some(Item::External { dimension, kind, pos });
    }
    let stem = file.strip_suffix(".dat")?;
    match folder {
        "" if stem == "level" => Some(Item::Level),
        "playerdata" | "players" | "players/data" => Some(Item::Player),
        _ if folder.split('/').any(|part| part == "data") && known_root(folder) => Some(Item::Data),
        _ => None,
    }
}

fn known_root(folder: &str) -> bool {
    let first = folder.split('/').next().unwrap_or_default();
    first == "data" || first == "dimensions" || first.starts_with("DIM")
}

fn region_folder(folder: &str) -> Option<(String, Kind)> {
    let (dimension, last) = folder.rsplit_once('/').unwrap_or(("", folder));
    let kind = Kind::from_folder(last)?;
    let mut parts = dimension.split('/');
    let known = match parts.next() {
        Some("") => parts.next().is_none(),
        Some("dimensions") => parts.clone().count() >= 2,
        Some(first) => first.starts_with("DIM") && parts.next().is_none(),
        None => false,
    };
    known.then(|| (dimension.to_owned(), kind))
}

/// Where the region files of a dimension are.
pub fn region_path(dimension: &str, kind: Kind, file: &str) -> String {
    let folder = kind.folder();
    if dimension.is_empty() { format!("{folder}/{file}") } else { format!("{dimension}/{folder}/{file}") }
}

/// Where the list of force-loaded chunks may be.
pub fn forced_chunk_paths(dimension: &str) -> [String; 2] {
    let root = if dimension.is_empty() { String::new() } else { format!("{dimension}/") };
    [format!("{root}data/minecraft/chunk_tickets.dat"), format!("{root}data/chunks.dat")]
}

pub fn is_overworld(dimension: &str) -> bool {
    matches!(dimension, "" | "dimensions/minecraft/overworld")
}

/// A name people recognise.
pub fn dimension_name(dimension: &str) -> String {
    match dimension {
        "" | "dimensions/minecraft/overworld" => "Overworld".into(),
        "DIM-1" | "dimensions/minecraft/the_nether" => "Nether".into(),
        "DIM1" | "dimensions/minecraft/the_end" => "End".into(),
        _ => match dimension.strip_prefix("dimensions/").and_then(|rest| rest.split_once('/')) {
            Some((namespace, name)) => format!("{namespace}:{name}"),
            None => dimension.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(path: &str) -> Option<(String, Kind)> {
        match classify(path)? {
            Item::Region { dimension, kind, .. } => Some((dimension_name(&dimension), kind)),
            _ => None,
        }
    }

    #[test]
    fn finds_every_dimension() {
        for (path, name, kind) in [
            ("region/r.0.0.mca", "Overworld", Kind::Terrain),
            ("poi/r.0.-1.mca", "Overworld", Kind::Poi),
            ("DIM-1/entities/r.0.0.mca", "Nether", Kind::Entities),
            ("DIM1/region/r.0.0.mca", "End", Kind::Terrain),
            ("DIM7/region/r.0.0.mca", "DIM7", Kind::Terrain),
            ("dimensions/aether/the_aether/region/r.0.0.mca", "aether:the_aether", Kind::Terrain),
            ("dimensions/minecraft/overworld/region/r.0.0.mca", "Overworld", Kind::Terrain),
            ("dimensions/minecraft/the_nether/poi/r.0.0.mca", "Nether", Kind::Poi),
        ] {
            assert_eq!(region(path), Some((name.into(), kind)), "{path}");
        }
    }

    #[test]
    fn ignores_what_is_not_part_of_the_world() {
        for path in [
            "backups/monday/region/r.0.0.mca",
            "region/r.0.0.mca.bak",
            "region/notes.txt",
            "datapacks/thing/data/x.json",
            "backup/level.dat",
            "level.dat_old",
            "dimensions/region/r.0.0.mca",
        ] {
            assert_eq!(classify(path), None, "{path}");
        }
    }

    #[test]
    fn finds_dat_files() {
        assert_eq!(classify("level.dat"), Some(Item::Level));
        assert_eq!(classify("playerdata/0f.dat"), Some(Item::Player));
        assert_eq!(classify("players/data/0f.dat"), Some(Item::Player));
        assert_eq!(classify("data/map_3.dat"), Some(Item::Data));
        assert_eq!(classify("DIM-1/data/raids.dat"), Some(Item::Data));
        assert_eq!(classify("dimensions/minecraft/the_end/data/minecraft/raids.dat"), Some(Item::Data));
        assert_eq!(
            classify("DIM1/region/c.-4.9.mcc"),
            Some(Item::External { dimension: "DIM1".into(), kind: Kind::Terrain, pos: ChunkPos::new(-4, 9) })
        );
    }
}
