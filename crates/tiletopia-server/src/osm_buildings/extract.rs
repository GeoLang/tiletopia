use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use osmpbf::{Element, ElementReader, RelMemberType};
use serde::{Deserialize, Serialize};

use super::LEAF_LEVEL;
use super::elements::{
    Building, OsmRelation, OsmWay, Tags, WayMember, area_elements, buildings, is_building_area,
};
use super::level_geometric_error;
use super::mesh::largest_extent;
use super::tile_at;
use crate::tile_cache::TileAddress;

const INDEX_FILE_NAME: &str = "buildings.index";

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
struct ExtractVersion {
    index_format: u32,
    path: PathBuf,
    bytes: u64,
    modified_seconds: u64,
}

impl ExtractVersion {
    fn of(extract: &Path) -> Result<Self, String> {
        let unreadable = |error: std::io::Error| format!("{}: {error}", extract.display());
        let metadata = std::fs::metadata(extract).map_err(unreadable)?;
        let modified = metadata.modified().map_err(unreadable)?;
        Ok(ExtractVersion {
            index_format: 1,
            path: extract.to_path_buf(),
            bytes: metadata.len(),
            modified_seconds: modified
                .duration_since(UNIX_EPOCH)
                .map_err(|error| format!("{}: {error}", extract.display()))?
                .as_secs(),
        })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct TileRecord {
    level: u32,
    x: u32,
    y: u32,
    offset: u64,
    bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct Directory {
    version: ExtractVersion,
    tiles: Vec<TileRecord>,
}

pub(super) struct ExtractIndex {
    file: Mutex<File>,
    path: PathBuf,
    records: HashMap<(u32, u32, u32), TileRecord>,
    at_or_above_buildings: HashSet<(u32, u32, u32)>,
    pub modified_seconds: u64,
}

impl ExtractIndex {
    pub(super) fn open_or_build(extract: &Path, directory: &Path) -> Result<Self, String> {
        let version = ExtractVersion::of(extract)?;
        let path = directory.join(INDEX_FILE_NAME);
        if path.exists() {
            let index = Self::open(&path)?;
            if index.1 == version {
                return Ok(index.0);
            }
            tracing::info!(
                "{} changed, its buildings are read again",
                extract.display()
            );
        }
        let failed = |error: std::io::Error| format!("{}: {error}", directory.display());
        if directory.exists() {
            std::fs::remove_dir_all(directory).map_err(failed)?;
        }
        std::fs::create_dir_all(directory).map_err(failed)?;
        let started = std::time::Instant::now();
        tracing::info!("reading the buildings of {}", extract.display());
        let read = read_buildings(extract)
            .map_err(|error| format!("{} could not be read: {error}", extract.display()))?;
        tracing::info!(
            "{}: {} buildings, {} left out because the extract lacks some of their nodes or ways, read in {:.1} s",
            extract.display(),
            read.buildings.len(),
            read.missing_references,
            started.elapsed().as_secs_f64()
        );
        if read.buildings.is_empty() {
            return Err(format!("{} has no buildings", extract.display()));
        }
        write_index(&path, version, read.buildings)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(Self::open(&path)?.0)
    }

    fn open(path: &Path) -> Result<(Self, ExtractVersion), String> {
        let failed = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
        let mut file = File::open(path).map_err(|error| failed(&error))?;
        file.seek(SeekFrom::End(-8))
            .map_err(|error| failed(&error))?;
        let mut offset = [0u8; 8];
        file.read_exact(&mut offset)
            .map_err(|error| failed(&error))?;
        file.seek(SeekFrom::Start(u64::from_le_bytes(offset)))
            .map_err(|error| failed(&error))?;
        let directory: Directory = serde_json::from_reader(ZlibDecoder::new(BufReader::new(&file)))
            .map_err(|error| failed(&error))?;
        let records: HashMap<_, _> = directory
            .tiles
            .iter()
            .map(|record| ((record.level, record.x, record.y), *record))
            .collect();
        let mut at_or_above_buildings = HashSet::new();
        for &(level, x, y) in records.keys() {
            for up in 0..=level {
                if !at_or_above_buildings.insert((level - up, x >> up, y >> up)) {
                    break;
                }
            }
        }
        let index = ExtractIndex {
            file: Mutex::new(file),
            path: path.to_path_buf(),
            records,
            at_or_above_buildings,
            modified_seconds: directory.version.modified_seconds,
        };
        Ok((index, directory.version))
    }

    pub(super) fn has_buildings(&self, tile: TileAddress) -> bool {
        self.records.contains_key(&(tile.level, tile.x, tile.y))
    }

    pub(super) fn is_available(&self, tile: TileAddress) -> bool {
        self.at_or_above_buildings
            .contains(&(tile.level, tile.x, tile.y))
    }

    pub(super) fn buildings(&self, tile: TileAddress) -> Result<Vec<Building>, String> {
        let record = self.records[&(tile.level, tile.x, tile.y)];
        let failed = |error: &dyn std::fmt::Display| format!("{}: {error}", self.path.display());
        let mut packed = vec![0u8; record.bytes as usize];
        {
            let mut file = self
                .file
                .lock()
                .expect("no reader panics holding the index file");
            file.seek(SeekFrom::Start(record.offset))
                .map_err(|error| failed(&error))?;
            file.read_exact(&mut packed)
                .map_err(|error| failed(&error))?;
        }
        serde_json::from_reader(BufReader::new(ZlibDecoder::new(packed.as_slice())))
            .map_err(|error| failed(&error))
    }
}

fn building_level(building: &Building) -> u32 {
    // a tile's geometric error is the size of what it leaves out
    let extent = largest_extent(building);
    (0..LEAF_LEVEL)
        .find(|&level| extent > level_geometric_error(level))
        .unwrap_or(LEAF_LEVEL)
}

fn write_index(
    path: &Path,
    version: ExtractVersion,
    buildings: Vec<Building>,
) -> std::io::Result<()> {
    let mut by_tile = BTreeMap::<(u32, u32, u32), Vec<Building>>::new();
    for building in buildings {
        let level = building_level(&building);
        let tile = tile_at(level, building.centre());
        by_tile
            .entry((level, tile.x, tile.y))
            .or_default()
            .push(building);
    }
    let staging = path.with_extension("partial");
    let mut file = BufWriter::new(File::create(&staging)?);
    let mut tiles = Vec::with_capacity(by_tile.len());
    let mut offset = 0;
    for ((level, x, y), buildings) in by_tile {
        let packed = packed_json(&buildings)?;
        file.write_all(&packed)?;
        let bytes = packed.len() as u64;
        tiles.push(TileRecord {
            level,
            x,
            y,
            offset,
            bytes,
        });
        offset += bytes;
    }
    file.write_all(&packed_json(&Directory { version, tiles })?)?;
    file.write_all(&u64::to_le_bytes(offset))?;
    file.into_inner()?.sync_all()?;
    std::fs::rename(&staging, path)
}

fn packed_json(value: &impl Serialize) -> std::io::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    serde_json::to_writer(&mut encoder, value)?;
    encoder.finish()
}

struct ReadBuildings {
    buildings: Vec<Building>,
    missing_references: usize,
}

fn owned_tags<'a>(tags: impl Iterator<Item = (&'a str, &'a str)>) -> Tags {
    tags.map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

fn read_buildings(extract: &Path) -> Result<ReadBuildings, osmpbf::Error> {
    // pbf files list nodes before ways and ways before relations, so the ids a relation refers to are known only after a whole pass
    let relations = read_relations(extract)?;
    let member_ways: HashSet<i64> = relations
        .iter()
        .flat_map(|relation| relation.members.iter().map(|member| member.way_id))
        .collect();
    let ways = read_ways(extract, &member_ways)?;
    let nodes = read_nodes(extract, &ways)?;
    let read = area_elements(&ways, &relations, |id| {
        let index = nodes.binary_search_by_key(&id, |node| node.id).ok()?;
        nodes[index]
            .position
            .map(|decimicro| decimicro.map(|value| f64::from(value) / 1e7))
    });
    Ok(ReadBuildings {
        buildings: buildings(read.elements),
        missing_references: read.missing_references,
    })
}

fn joined<T>(mut left: Vec<T>, mut right: Vec<T>) -> Vec<T> {
    if left.len() < right.len() {
        std::mem::swap(&mut left, &mut right);
    }
    left.append(&mut right);
    left
}

fn read_relations(extract: &Path) -> Result<Vec<OsmRelation>, osmpbf::Error> {
    let mut relations = ElementReader::from_path(extract)?.par_map_reduce(
        |element| {
            let Element::Relation(relation) = element else {
                return Vec::new();
            };
            let tags = owned_tags(relation.tags());
            let is_multipolygon = tags.get("type").is_some_and(|kind| kind == "multipolygon");
            if !is_multipolygon || !is_building_area(&tags) {
                return Vec::new();
            }
            let members = relation
                .members()
                .filter(|member| member.member_type == RelMemberType::Way)
                .map(|member| WayMember {
                    way_id: member.member_id,
                    is_inner: member.role().is_ok_and(|role| role == "inner"),
                })
                .collect();
            vec![OsmRelation {
                id: relation.id(),
                members,
                tags,
            }]
        },
        Vec::new,
        joined,
    )?;
    relations.sort_unstable_by_key(|relation| relation.id);
    Ok(relations)
}

fn read_ways(
    extract: &Path,
    member_ways: &HashSet<i64>,
) -> Result<HashMap<i64, OsmWay>, osmpbf::Error> {
    let ways = ElementReader::from_path(extract)?.par_map_reduce(
        |element| {
            let Element::Way(way) = element else {
                return Vec::new();
            };
            let names_a_building = way
                .tags()
                .any(|(key, _)| key == "building" || key == "building:part");
            if !names_a_building && !member_ways.contains(&way.id()) {
                return Vec::new();
            }
            vec![(
                way.id(),
                OsmWay {
                    nodes: way.refs().collect(),
                    tags: owned_tags(way.tags()),
                },
            )]
        },
        Vec::new,
        joined,
    )?;
    Ok(ways.into_iter().collect())
}

struct NodePosition {
    id: i64,
    // longitude and latitude in units of 1e-7 degrees
    position: Option<[i32; 2]>,
}

fn read_nodes(
    extract: &Path,
    ways: &HashMap<i64, OsmWay>,
) -> Result<Vec<NodePosition>, osmpbf::Error> {
    let mut wanted: Vec<i64> = ways
        .values()
        .flat_map(|way| way.nodes.iter().copied())
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let found = ElementReader::from_path(extract)?.par_map_reduce(
        |element| {
            let (id, position) = match element {
                Element::Node(node) => (node.id(), [node.decimicro_lon(), node.decimicro_lat()]),
                Element::DenseNode(node) => {
                    (node.id(), [node.decimicro_lon(), node.decimicro_lat()])
                }
                Element::Way(_) | Element::Relation(_) => return Vec::new(),
            };
            match wanted.binary_search(&id) {
                Ok(index) => vec![(index, position)],
                Err(_) => Vec::new(),
            }
        },
        Vec::new,
        joined,
    )?;
    let mut nodes: Vec<NodePosition> = wanted
        .into_iter()
        .map(|id| NodePosition { id, position: None })
        .collect();
    for (index, position) in found {
        nodes[index].position = Some(position);
    }
    Ok(nodes)
}
