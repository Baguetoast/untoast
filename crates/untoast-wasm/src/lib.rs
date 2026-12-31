//! The engine, for the web page. Structures cross the border as JSON, files as
//! bytes. Runs in web workers: see `web/worker.js`.

use std::collections::HashMap;

use serde::Serialize;
use untoast_core::chunk::Kind;
use untoast_core::pos::{CHUNKS, external_file_name};
use untoast_core::region::{Built, Region};
use untoast_core::repair::{Backup, Diagnosis, Options, Report, diagnose};
use untoast_core::slim::{self, Doubt, Summary, Tally, cared_for};
use untoast_core::world::{self, Item, dimension_name, is_overworld, region_path};
use untoast_core::{ChunkPos, RegionPos, dat, dat::DatFault, pos::ChunkSet};
use wasm_bindgen::prelude::*;

type Failure = String;

fn json(value: &impl Serialize) -> Result<String, Failure> {
    serde_json::to_string(value).map_err(|e| e.to_string())
}

fn parse<'a, T: serde::Deserialize<'a>>(text: &'a str) -> Result<T, Failure> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Known {
    Region { dimension: String, name: String, overworld: bool, kind: &'static str, x: i32, z: i32 },
    External { dimension: String, name: String, kind: &'static str, x: i32, z: i32 },
    Level,
    Player,
    Data,
}

/// What each path of a world is, `null` for the files untoast ignores.
#[wasm_bindgen]
pub fn classify(paths: Vec<String>) -> Result<String, Failure> {
    let known = |path: &String| {
        Some(match world::classify(path)? {
            Item::Region { dimension, kind, pos } => Known::Region {
                name: dimension_name(&dimension),
                overworld: is_overworld(&dimension),
                dimension,
                kind: kind.folder(),
                x: pos.x,
                z: pos.z,
            },
            Item::External { dimension, kind, pos } => {
                let region = pos.region();
                Known::External {
                    name: dimension_name(&dimension),
                    dimension,
                    kind: kind.folder(),
                    x: region.x,
                    z: region.z,
                }
            }
            Item::Level => Known::Level,
            Item::Player => Known::Player,
            Item::Data => Known::Data,
        })
    };
    json(&paths.iter().map(known).collect::<Vec<_>>())
}

fn read_level(bytes: &[u8]) -> Result<dat::Level, Failure> {
    let nbt = dat::read(bytes).map_err(|e| e.to_string())?;
    dat::Level::read(&nbt).map_err(|e| e.to_string())
}

/// Reads `level.dat`.
#[wasm_bindgen]
pub fn level(bytes: &[u8]) -> Result<String, Failure> {
    #[derive(Serialize)]
    struct Shown {
        name: Option<String>,
        version: Option<String>,
        /// As text: JavaScript would round it.
        seed: Option<String>,
        played: Option<i64>,
    }
    let dat::Level { name, version, seed, played, .. } = read_level(bytes)?;
    json(&Shown { name, version, seed: seed.map(|seed| seed.to_string()), played })
}

/// The seed, from the file that holds it since 26.1.
#[wasm_bindgen]
pub fn seed(bytes: &[u8]) -> Result<Option<String>, Failure> {
    let nbt = dat::read(bytes).map_err(|e| e.to_string())?;
    Ok(dat::seed(&nbt).map_err(|e| e.to_string())?.map(|seed| seed.to_string()))
}

#[wasm_bindgen]
pub fn seed_path() -> String {
    world::SEED.to_owned()
}

/// Chunks around the world spawn, from `level.dat`, when it is in this dimension.
#[wasm_bindgen]
pub fn spawn_chunks(bytes: &[u8], dimension: &str) -> Result<String, Failure> {
    json(&read_level(bytes)?.spawn_chunks(dimension))
}

/// Says what is wrong with a `.dat` file, or `null`.
#[wasm_bindgen]
pub fn dat_fault(bytes: &[u8], strict: bool) -> Result<String, Failure> {
    #[derive(Serialize)]
    struct Shown {
        text: String,
        /// It may be fine, but nobody looked.
        unchecked: bool,
    }
    let fault = if strict { dat::read(bytes).err() } else { dat::check_loosely(bytes).err() };
    json(&fault.map(|fault| Shown { text: fault.to_string(), unchecked: fault == DatFault::TooBig }))
}

/// Where a dimension keeps its list of force-loaded chunks.
#[wasm_bindgen]
pub fn forced_chunk_paths(dimension: &str) -> Vec<String> {
    world::forced_chunk_paths(dimension).to_vec()
}

#[wasm_bindgen]
pub fn forced_chunks(bytes: &[u8]) -> Result<String, Failure> {
    let nbt = dat::read(bytes).map_err(|e| e.to_string())?;
    json(&dat::forced_chunks(&nbt).map_err(|e| e.to_string())?)
}

/// Where the structures of a dimension were listed up to 1.12.2.
#[wasm_bindgen]
pub fn old_structure_paths(dimension: &str) -> Vec<String> {
    world::old_structure_paths(dimension)
}

#[wasm_bindgen]
pub fn old_structures(bytes: &[u8]) -> Result<String, Failure> {
    let nbt = dat::read(bytes).map_err(|e| e.to_string())?;
    json(&dat::old_structures(&nbt).map_err(|e| e.to_string())?)
}

/// Why a dimension is better left alone, or `null`. `level` tells whether there is a
/// `level.dat` that can be read.
#[wasm_bindgen]
pub fn doubt(dimension: &str, summaries: &str, level: bool) -> Result<String, Failure> {
    json(&Doubt::about(dimension, &parse::<Vec<Summary>>(summaries)?, level))
}

/// Decides what goes in one dimension.
#[wasm_bindgen]
pub fn plan(summaries: &str, protected: &str, options: &str) -> Result<String, Failure> {
    #[derive(Serialize)]
    struct Remove {
        pos: RegionPos,
        chunks: ChunkSet,
    }
    #[derive(Serialize)]
    struct Plan {
        tally: Tally,
        remove: Vec<Remove>,
    }
    let summaries: Vec<Summary> = parse(summaries)?;
    let protected: Vec<ChunkPos> = parse(protected)?;
    let slim::Plan { remove, tally } = slim::plan(&summaries, &protected, &parse(options)?);
    json(&Plan { tally, remove: remove.into_iter().map(|(pos, chunks)| Remove { pos, chunks }).collect() })
}

#[derive(Default)]
struct Copy {
    bytes: Vec<u8>,
    external: HashMap<ChunkPos, Vec<u8>>,
}

/// A region file, with everything needed to look at it.
#[wasm_bindgen]
pub struct Job {
    pos: RegionPos,
    kind: Kind,
    dimension: String,
    /// The file itself, then its backups.
    copies: Vec<Copy>,
}

#[derive(Serialize)]
struct Told {
    text: String,
    maybe_older: bool,
}

#[derive(Serialize)]
struct Looked<'a> {
    report: &'a Report,
    /// The problems of the report, in words.
    problems: Vec<Told>,
    damaged: bool,
    /// Terrain only: what `plan` wants.
    summary: Option<Summary>,
    /// Entities only: chunks where a named or tamed animal lives.
    cared_for: Vec<ChunkPos>,
    /// Listed nowhere, but `trim` must keep them.
    loose: &'a [ChunkPos],
    /// Room taken by each chunk, in sectors.
    sectors: Vec<u32>,
}

#[wasm_bindgen]
impl Job {
    #[wasm_bindgen(constructor)]
    pub fn new(kind: &str, dimension: String, x: i32, z: i32, bytes: Vec<u8>) -> Result<Job, Failure> {
        let kind = Kind::from_folder(kind).ok_or("unknown kind of region file")?;
        let copies = vec![Copy { bytes, ..Copy::default() }];
        Ok(Job { pos: RegionPos::new(x, z), kind, dimension, copies })
    }

    /// The same region, from a backup.
    pub fn add_backup(&mut self, bytes: Vec<u8>) {
        self.copies.push(Copy { bytes, ..Copy::default() });
    }

    /// A `.mcc` file that belongs to the last region file given.
    pub fn add_external(&mut self, name: &str, bytes: Vec<u8>) {
        let pos = match world::classify(&format!("region/{name}")) {
            Some(Item::External { pos, .. }) => pos,
            _ => return,
        };
        let last = self.copies.last_mut().expect("there is always one");
        last.external.insert(pos, bytes);
    }

    fn with<T>(&self, options: Options, then: impl FnOnce(Diagnosis) -> T) -> T {
        let externals: Vec<_> =
            self.copies.iter().map(|copy| move |pos: ChunkPos| copy.external.get(&pos).cloned()).collect();
        let region = |copy| Region::new(&(copy as &Copy).bytes, self.pos, self.kind);
        let backups: Vec<_> = self
            .copies
            .iter()
            .zip(&externals)
            .skip(1)
            .map(|(copy, external)| Backup { region: region(copy), external })
            .collect();
        then(diagnose(region(&self.copies[0]), &externals[0], &backups, options))
    }

    pub fn check(&self, options: &str) -> Result<String, Failure> {
        self.with(parse(options)?, |diagnosis| {
            let region = Region::new(&self.copies[0].bytes, self.pos, self.kind);
            json(&Looked {
                problems: diagnosis
                    .report
                    .problems
                    .iter()
                    .map(|p| Told { text: p.to_string(), maybe_older: p.maybe_older() })
                    .collect(),
                damaged: diagnosis.report.is_damaged(),
                summary: (self.kind == Kind::Terrain).then(|| Summary::new(&diagnosis, self.pos)),
                cared_for: if self.kind == Kind::Entities {
                    cared_for(&diagnosis, self.pos)
                } else {
                    Vec::new()
                },
                loose: diagnosis.loose(),
                sectors: (0..CHUNKS)
                    .map(|i| region.address(i).map_or(0, |(_, count)| count as u32))
                    .collect(),
                report: &diagnosis.report,
            })
        })
    }

    /// The repaired file, or nothing when it was fine.
    pub fn repair(&self, options: &str) -> Result<Option<Output>, Failure> {
        Ok(self.with(parse(options)?, |diagnosis| diagnosis.repair()).map(|built| self.output(built)))
    }

    /// The file without these chunks (`null` for none), and without holes. Nothing
    /// when that saves no room.
    pub fn trim(&self, remove: &str, loose: &str) -> Result<Option<Output>, Failure> {
        let copy = &self.copies[0];
        let external = |pos: ChunkPos| copy.external.get(&pos).cloned();
        let region = Region::new(&copy.bytes, self.pos, self.kind);
        if copy.bytes.is_empty() || region.header_cut() {
            return Ok(None);
        }
        let remove = parse::<Option<ChunkSet>>(remove)?.unwrap_or_default();
        let loose: Vec<ChunkPos> = parse(loose)?;
        let gone = remove.iter().filter(|index| region.is_external(*index)).map(|index| self.path(index));
        let gone = gone.collect();
        let built = slim::trim(region, &external, &remove, &loose);
        let smaller = built.bytes.len() < copy.bytes.len();
        Ok(smaller.then(|| Output { gone, ..self.output(built) }))
    }

    /// Where the `.mcc` file of a chunk goes.
    fn path(&self, index: usize) -> String {
        region_path(&self.dimension, self.kind, &external_file_name(self.pos.chunk(index)))
    }

    fn output(&self, built: Built) -> Output {
        let external = built.external.into_iter();
        Output {
            bytes: built.bytes,
            external: external.map(|(pos, bytes)| (self.path(pos.index()), bytes)).collect(),
            gone: Vec::new(),
        }
    }
}

#[wasm_bindgen]
pub struct Output {
    bytes: Vec<u8>,
    external: Vec<(String, Vec<u8>)>,
    gone: Vec<String>,
}

#[wasm_bindgen]
impl Output {
    /// Empty when no chunk is left. The game is fine with an empty file.
    pub fn bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    /// `.mcc` files that nothing needs any more.
    pub fn gone(&self) -> Vec<String> {
        self.gone.clone()
    }

    pub fn external_paths(&self) -> Vec<String> {
        self.external.iter().map(|(path, _)| path.clone()).collect()
    }

    pub fn external_bytes(&mut self, index: usize) -> Vec<u8> {
        self.external.get_mut(index).map(|(_, bytes)| std::mem::take(bytes)).unwrap_or_default()
    }
}
