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

/// The file that holds the seed since 26.1. Before, it was in `level.dat`.
pub const SEED: &str = "data/minecraft/world_gen_settings.dat";

/// Where the structures of a dimension may be listed. Up to 1.12.2 the game kept
/// them out of the chunks, and next to the Overworld for all dimensions; Forge
/// gave each its own folder.
pub fn old_structure_paths(dimension: &str) -> Vec<String> {
    let names: &[&str] = match dimension {
        "" => &["Village", "Mineshaft", "Stronghold", "Temple", "Monument", "Mansion"],
        "DIM-1" => &["Fortress"],
        "DIM1" => &["EndCity"],
        _ => &[],
    };
    let folders = [Some("data".to_owned()), (!dimension.is_empty()).then(|| format!("{dimension}/data"))];
    folders
        .iter()
        .flatten()
        .flat_map(|folder| names.iter().map(move |n| format!("{folder}/{n}.dat")))
        .collect()
}

/// Whether the game itself made this dimension, and could make it again.
pub fn is_vanilla(dimension: &str) -> bool {
    matches!(dimension, "" | "DIM-1" | "DIM1")
        || matches!(
            dimension.strip_prefix("dimensions/minecraft/"),
            Some("overworld" | "the_nether" | "the_end")
        )
}

/// What the game calls a dimension.
pub fn dimension_id(dimension: &str) -> String {
    match dimension {
        "" => "minecraft:overworld".into(),
        "DIM-1" => "minecraft:the_nether".into(),
        "DIM1" => "minecraft:the_end".into(),
        _ => match dimension.strip_prefix("dimensions/").and_then(|rest| rest.split_once('/')) {
            Some((namespace, name)) => format!("{namespace}:{name}"),
            None => dimension.to_owned(),
        },
    }
}

pub fn is_overworld(dimension: &str) -> bool {
    matches!(dimension, "" | "dimensions/minecraft/overworld")
}

/// A name people recognise.
pub fn dimension_name(dimension: &str) -> String {
    let id = dimension_id(dimension);
    match id.as_str() {
        "minecraft:overworld" => "Overworld".into(),
        "minecraft:the_nether" => "Nether".into(),
        "minecraft:the_end" => "End".into(),
        _ => id,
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
    fn tells_the_dimensions_of_the_game_from_the_others() {
        for path in ["", "DIM1", "dimensions/minecraft/the_nether"] {
            assert!(is_vanilla(path), "{path}");
        }
        for path in ["DIM7", "dimensions/ae2/spatial_storage", "dimensions/minecraft/mine"] {
            assert!(!is_vanilla(path), "{path}");
        }
        assert_eq!(old_structure_paths("DIM1"), ["data/EndCity.dat", "DIM1/data/EndCity.dat"]);
        assert!(old_structure_paths("dimensions/minecraft/the_end").is_empty());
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
