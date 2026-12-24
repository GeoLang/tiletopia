use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tiletopia_terrain::global_dem::TerrainTileCoord;
use uuid::Uuid;

use crate::asset_failure::AssetFailure;
use crate::db::Database;
use crate::global_terrain::GlobalGround;
use crate::quantized_mesh_extensions::{VERTEX_NORMALS, WATER_MASK_SIDE, WaterMask};
use crate::source_options::{BaseTerrain, SourceOptions};
use crate::terrain_bundle::{LAYER_JSON, MAX_BUNDLE_LEVEL, tile_path};
use crate::tilings::{LiveTiling, live_tiling};

#[derive(Clone)]
pub(crate) struct TerrainAccess {
    pub(crate) base_tiling: Option<LiveTiling>,
    pub(crate) global_ground: Option<GlobalGround>,
}

impl TerrainAccess {
    pub(crate) async fn of(
        db: &Database,
        data_dir: &Path,
        global_ground: Option<GlobalGround>,
        options: &SourceOptions,
    ) -> Result<Self, String> {
        let base_tiling = match options.base_terrain {
            Some(BaseTerrain::Asset(asset_id)) => {
                live_tiling(db, data_dir, asset_id).await.map_err(|error| {
                    format!("reading the tiling of asset {asset_id} failed: {error}")
                })?
            }
            Some(BaseTerrain::Global) | None => None,
        };
        Ok(Self {
            base_tiling,
            global_ground,
        })
    }
}

pub(crate) enum TerrainSurface {
    Global(GlobalGround),
    Bundle(TerrainBundle),
}

pub(crate) const NO_GLOBAL_TERRAIN: &str = "this server has no global terrain configured";

impl TerrainSurface {
    pub(crate) fn open(
        base_terrain: &BaseTerrain,
        access: &TerrainAccess,
    ) -> Result<Self, AssetFailure> {
        match base_terrain {
            BaseTerrain::Global => access
                .global_ground
                .clone()
                .map(Self::Global)
                .ok_or_else(|| AssetFailure::Server(NO_GLOBAL_TERRAIN.to_string())),
            BaseTerrain::Asset(asset_id) => access
                .base_tiling
                .as_ref()
                .ok_or_else(|| no_tiles_to_read(*asset_id))
                .and_then(TerrainBundle::open)
                .map(Self::Bundle)
                .map_err(AssetFailure::UploadedData),
        }
    }

    pub(crate) fn heights_at_level(
        &self,
        longitude_latitude_points: &[[f64; 2]],
        level: u32,
    ) -> Result<Vec<f64>, AssetFailure> {
        match self {
            Self::Global(ground) => ground
                .heights_at_level(longitude_latitude_points, level)
                .map_err(|(_, reason)| unreadable(&reason)),
            Self::Bundle(bundle) => longitude_latitude_points
                .iter()
                .map(|point| bundle.height(*point, level))
                .collect(),
        }
    }

    pub(crate) fn finest_heights(
        &self,
        longitude_latitude_points: &[[f64; 2]],
    ) -> Result<Vec<f64>, AssetFailure> {
        self.heights_at_level(longitude_latitude_points, MAX_BUNDLE_LEVEL)
    }

    pub(crate) fn water_mask(
        &self,
        coord: &TerrainTileCoord,
    ) -> Result<Option<WaterMask>, AssetFailure> {
        match self {
            Self::Global(ground) => ground
                .water_mask_of_tile(coord)
                .map_err(|(_, reason)| unreadable(&reason)),
            Self::Bundle(bundle) => bundle.water_mask(coord),
        }
    }

    pub(crate) fn credit(&self) -> String {
        match self {
            Self::Global(ground) => ground.credits().join(", "),
            Self::Bundle(bundle) => bundle.credit.clone(),
        }
    }
}

pub(crate) fn no_tiles_to_read(asset_id: Uuid) -> String {
    format!("the base terrain {asset_id}: it has no tiles to read heights from")
}

fn unreadable(reason: &str) -> AssetFailure {
    AssetFailure::Server(format!("the base terrain could not be read: {reason}"))
}

// none for a tile the bundle does not have
type MeshOfTile = HashMap<(u32, u32, u32), Option<Arc<TileMesh>>>;

pub(crate) struct TerrainBundle {
    asset_id: Uuid,
    dir: PathBuf,
    deepest_level: u32,
    credit: String,
    pub(crate) has_vertex_normals: bool,
    meshes: Mutex<MeshOfTile>,
}

// tiles of 65 by 65 vertices take about 250 KB decoded
const MOST_MESHES_HELD: usize = 128;
pub(crate) const BYTES_HELD_BY_A_BASE_TERRAIN: u64 = 64 * 1024 * 1024;
const MOST_COPIED_TILES: usize = 100_000;

impl TerrainBundle {
    pub(crate) fn open(tiling: &LiveTiling) -> Result<Self, String> {
        let LiveTiling {
            asset_id,
            directory: dir,
            ..
        } = tiling;
        let refused = |reason: String| format!("the base terrain {asset_id}: {reason}");
        let layer = std::fs::read(dir.join(LAYER_JSON)).map_err(|_| no_tiles_to_read(*asset_id))?;
        let layer: serde_json::Value = serde_json::from_slice(&layer)
            .map_err(|error| refused(format!("its {LAYER_JSON} is not JSON: {error}")))?;
        for (field, expected) in [("projection", "EPSG:4326"), ("scheme", "tms")] {
            let stated = layer[field].as_str().unwrap_or(expected);
            if stated != expected {
                return Err(refused(format!(
                    "its {field} is {stated}, and a base terrain has {expected}"
                )));
            }
        }
        let deepest_level = (0..=MAX_BUNDLE_LEVEL)
            .rev()
            .find(|level| dir.join(level.to_string()).is_dir())
            .ok_or_else(|| refused("it has no tiles".to_string()))?;
        let has_vertex_normals = layer["extensions"]
            .as_array()
            .is_some_and(|names| names.iter().any(|name| name == VERTEX_NORMALS));
        Ok(Self {
            asset_id: *asset_id,
            dir: dir.clone(),
            deepest_level,
            credit: layer["attribution"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            has_vertex_normals,
            meshes: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn tiles(&self) -> Result<Vec<TerrainTileCoord>, AssetFailure> {
        let mut tiles = Vec::new();
        for zoom in 0..=self.deepest_level {
            for (x, column) in numbered_entries(&self.dir.join(zoom.to_string()), "")? {
                for (y, _) in numbered_entries(&column, ".terrain")? {
                    tiles.push(TerrainTileCoord { zoom, x, y });
                    if tiles.len() > MOST_COPIED_TILES {
                        return Err(AssetFailure::UploadedData(format!(
                            "the base terrain {} has over {MOST_COPIED_TILES} tiles, the most that are copied into a terrain made on top of one",
                            self.asset_id
                        )));
                    }
                }
            }
        }
        Ok(tiles)
    }

    pub(crate) fn link_tile(
        &self,
        coord: &TerrainTileCoord,
        output_dir: &Path,
    ) -> Result<(), AssetFailure> {
        let linked = tile_path(output_dir, coord.zoom, coord.x, coord.y);
        std::fs::create_dir_all(
            linked
                .parent()
                .expect("a tile is in its column's directory"),
        )?;
        let tile = tile_path(&self.dir, coord.zoom, coord.x, coord.y);
        std::fs::hard_link(&tile, &linked)
            .map_err(|error| unreadable(&format!("linking {}: {error}", tile.display())))
    }

    fn mesh(&self, coord: &TerrainTileCoord) -> Result<Option<Arc<TileMesh>>, AssetFailure> {
        let key = (coord.zoom, coord.x, coord.y);
        if let Some(mesh) = self.held_meshes().get(&key) {
            return Ok(mesh.clone());
        }
        let mesh = match encoded_tile(&self.dir, coord)? {
            None => None,
            Some(tile) => Some(Arc::new(TileMesh::decode(&tile).ok_or_else(|| {
                unreadable(&format!(
                    "tile {}/{}/{} of {} is damaged",
                    coord.zoom, coord.x, coord.y, self.asset_id
                ))
            })?)),
        };
        let mut held = self.held_meshes();
        if held.len() >= MOST_MESHES_HELD {
            held.clear();
        }
        held.insert(key, mesh.clone());
        Ok(mesh)
    }

    fn held_meshes(&self) -> MutexGuard<'_, MeshOfTile> {
        self.meshes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn height(&self, [longitude, latitude]: [f64; 2], level: u32) -> Result<f64, AssetFailure> {
        let longitude = (longitude + 180.0).rem_euclid(360.0) - 180.0;
        for zoom in (0..=level.min(self.deepest_level)).rev() {
            let span = 180.0 / 2f64.powi(zoom as i32);
            let (x_tiles, y_tiles) = TerrainTileCoord::grid_at_zoom(zoom);
            let across = (longitude + 180.0) / span;
            let up = (latitude + 90.0) / span;
            let coord = TerrainTileCoord {
                zoom,
                x: (across as u32).min(x_tiles - 1),
                y: (up as u32).min(y_tiles - 1),
            };
            let Some(mesh) = self.mesh(&coord)? else {
                continue;
            };
            return mesh
                .height(across - f64::from(coord.x), up - f64::from(coord.y))
                .ok_or_else(|| {
                    unreadable(&format!(
                        "tile {zoom}/{}/{} of {} has a hole at {longitude}, {latitude}",
                        coord.x, coord.y, self.asset_id
                    ))
                });
        }
        Err(unreadable(&format!(
            "{} has no tile at {longitude}, {latitude}",
            self.asset_id
        )))
    }

    fn water_mask(&self, coord: &TerrainTileCoord) -> Result<Option<WaterMask>, AssetFailure> {
        for levels_up in 0..=coord.zoom {
            let ancestor = TerrainTileCoord {
                zoom: coord.zoom - levels_up,
                x: coord.x >> levels_up,
                y: coord.y >> levels_up,
            };
            if ancestor.zoom > self.deepest_level {
                continue;
            }
            let Some(mask) = encoded_tile(&self.dir, &ancestor)?
                .and_then(|tile| WaterMask::of_encoded_tile(&tile))
            else {
                continue;
            };
            if levels_up == 0 {
                return Ok(Some(mask));
            }
            let side = WATER_MASK_SIDE as u64;
            let tiles_across = 1u64 << levels_up;
            let first_column = (u64::from(coord.x) % tiles_across) * side;
            // mask rows run from the north and tile rows from the south
            let first_row = (tiles_across - 1 - u64::from(coord.y) % tiles_across) * side;
            let texels = (0..side)
                .flat_map(|row| (0..side).map(move |column| (row, column)))
                .map(|(row, column)| {
                    mask.texel(
                        ((first_row + row) >> levels_up) as usize,
                        ((first_column + column) >> levels_up) as usize,
                    )
                })
                .collect();
            return Ok(Some(WaterMask::from_texels(texels)));
        }
        Ok(None)
    }
}

fn numbered_entries(dir: &Path, suffix: &str) -> Result<Vec<(u32, PathBuf)>, AssetFailure> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut numbered = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let number = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(suffix))
            .and_then(|name| name.parse().ok());
        if let Some(number) = number {
            numbered.push((number, path));
        }
    }
    Ok(numbered)
}

fn encoded_tile(dir: &Path, coord: &TerrainTileCoord) -> Result<Option<Vec<u8>>, AssetFailure> {
    const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
    // 65536 vertices with normals, a mask and four byte indices take under 3 MB
    const MOST_TILE_BYTES: u64 = 16 * 1024 * 1024;
    let bytes = match std::fs::read(tile_path(dir, coord.zoom, coord.x, coord.y)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !bytes.starts_with(&GZIP_MAGIC) {
        return Ok(Some(bytes));
    }
    let mut unpacked = Vec::new();
    flate2::read::GzDecoder::new(bytes.as_slice())
        .take(MOST_TILE_BYTES)
        .read_to_end(&mut unpacked)
        .map_err(|error| unreadable(&error.to_string()))?;
    Ok(Some(unpacked))
}

const HIGHEST_QUANTIZED: f64 = 32767.0;
const BUCKETS_PER_SIDE: usize = 32;

struct TileMesh {
    // east and north as fractions of the tile, and the ellipsoid height
    vertices: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
    triangles_of_bucket: Vec<Vec<u32>>,
}

struct TileBytes<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl TileBytes<'_> {
    fn next<const COUNT: usize>(&mut self) -> Option<[u8; COUNT]> {
        let value = self.bytes.get(self.at..)?.first_chunk::<COUNT>()?;
        self.at += COUNT;
        Some(*value)
    }

    fn unsigned_short(&mut self) -> Option<u16> {
        self.next().map(u16::from_le_bytes)
    }

    fn unsigned_int(&mut self) -> Option<u32> {
        self.next().map(u32::from_le_bytes)
    }
}

impl TileMesh {
    // https://github.com/CesiumGS/quantized-mesh
    fn decode(tile: &[u8]) -> Option<Self> {
        const HEIGHT_RANGE_OFFSET: usize = 24;
        const VERTEX_COUNT_OFFSET: usize = 88;
        const MOST_SHORT_INDEXED_VERTICES: usize = 65536;
        let mut reader = TileBytes {
            bytes: tile,
            at: HEIGHT_RANGE_OFFSET,
        };
        let lowest = f64::from(f32::from_le_bytes(reader.next()?));
        let highest = f64::from(f32::from_le_bytes(reader.next()?));
        reader.at = VERTEX_COUNT_OFFSET;
        let vertex_count = reader.unsigned_int()? as usize;
        if vertex_count > tile.len() / 6 {
            return None;
        }
        let mut vertices = vec![[0.0; 3]; vertex_count];
        for axis in 0..3 {
            let mut value = 0i32;
            for vertex in &mut vertices {
                let step = i32::from(reader.unsigned_short()?);
                value = value.wrapping_add((step >> 1) ^ -(step & 1));
                vertex[axis] = f64::from(value) / HIGHEST_QUANTIZED;
            }
        }
        for vertex in &mut vertices {
            vertex[2] = lowest + vertex[2] * (highest - lowest);
        }

        let has_long_indices = vertex_count > MOST_SHORT_INDEXED_VERTICES;
        if has_long_indices {
            reader.at = reader.at.next_multiple_of(4);
        }
        let triangle_count = reader.unsigned_int()? as usize;
        if triangle_count > tile.len() / 6 {
            return None;
        }
        let mut next_unused = 0u32;
        let mut triangles = Vec::with_capacity(triangle_count);
        for _ in 0..triangle_count {
            let mut corners = [0; 3];
            for corner in &mut corners {
                let below_the_next = if has_long_indices {
                    reader.unsigned_int()?
                } else {
                    u32::from(reader.unsigned_short()?)
                };
                *corner = next_unused.checked_sub(below_the_next)?;
                if *corner as usize >= vertex_count {
                    return None;
                }
                next_unused += u32::from(below_the_next == 0);
            }
            triangles.push(corners);
        }

        let mut triangles_of_bucket = vec![Vec::new(); BUCKETS_PER_SIDE * BUCKETS_PER_SIDE];
        for (index, corners) in triangles.iter().enumerate() {
            let [columns, rows] = [0, 1].map(|axis| {
                let along = corners.map(|corner| vertices[corner as usize][axis]);
                let first = along.into_iter().fold(f64::INFINITY, f64::min);
                let last = along.into_iter().fold(f64::NEG_INFINITY, f64::max);
                bucket_of(first)..=bucket_of(last)
            });
            for row in rows {
                for column in columns.clone() {
                    triangles_of_bucket[row * BUCKETS_PER_SIDE + column].push(index as u32);
                }
            }
        }
        Some(Self {
            vertices,
            triangles,
            triangles_of_bucket,
        })
    }

    fn height(&self, east: f64, north: f64) -> Option<f64> {
        // tilers round vertices to a 32767th of the tile, so a point can be that far outside every triangle
        const LEAST_WEIGHT: f64 = -0.01;
        let bucket = bucket_of(north) * BUCKETS_PER_SIDE + bucket_of(east);
        self.triangles_of_bucket[bucket]
            .iter()
            .filter_map(|&triangle| {
                let [a, b, c] =
                    self.triangles[triangle as usize].map(|corner| self.vertices[corner as usize]);
                let twice_area = (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1]);
                if twice_area == 0.0 {
                    return None;
                }
                let weight_of_b =
                    ((east - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (north - a[1])) / twice_area;
                let weight_of_c =
                    ((b[0] - a[0]) * (north - a[1]) - (east - a[0]) * (b[1] - a[1])) / twice_area;
                let weight_of_a = 1.0 - weight_of_b - weight_of_c;
                let height = weight_of_a * a[2] + weight_of_b * b[2] + weight_of_c * c[2];
                Some((weight_of_a.min(weight_of_b).min(weight_of_c), height))
            })
            .max_by(|(least, _), (other_least, _)| least.total_cmp(other_least))
            .filter(|(least_weight, _)| *least_weight >= LEAST_WEIGHT)
            .map(|(_, height)| height)
    }
}

fn bucket_of(fraction: f64) -> usize {
    ((fraction * BUCKETS_PER_SIDE as f64).max(0.0) as usize).min(BUCKETS_PER_SIDE - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain_api::{TERRAIN_GRID_SIZE, encode_quantized_mesh};
    use tiletopia_terrain::vertex_normals::terrain_tile_with_normals;

    fn slope(latitude: f64, longitude: f64) -> f64 {
        300.0 + 20.0 * longitude - 7.0 * latitude
    }

    fn write_bundle(dir: &Path, coords: &[TerrainTileCoord]) {
        for coord in coords {
            let mesh = terrain_tile_with_normals(coord, TERRAIN_GRID_SIZE, slope);
            let path = tile_path(dir, coord.zoom, coord.x, coord.y);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, encode_quantized_mesh(&mesh, coord)).unwrap();
        }
        std::fs::write(dir.join(LAYER_JSON), r#"{"format":"quantized-mesh-1.0"}"#).unwrap();
    }

    #[test]
    fn heights_come_from_the_triangles_of_the_deepest_tile_up_to_the_level() {
        let dir = tempfile::tempdir().unwrap();
        let deep = || TerrainTileCoord {
            zoom: 5,
            x: 34,
            y: 24,
        };
        let root = |x| TerrainTileCoord { zoom: 0, x, y: 0 };
        write_bundle(dir.path(), &[root(0), root(1), deep()]);
        let bundle = TerrainBundle::open(&crate::tilings::seeded::tiling_in(dir.path())).unwrap();
        assert_eq!(bundle.tiles().unwrap().len(), 3);

        let [west, south, east, north] = deep().bounds();
        // the quantized heights of a level 0 tile step by a tenth of a metre
        for (longitude, latitude) in [
            (west, south),
            (east, north),
            (west + 1.234, south + 3.21),
            (-179.5, -89.0),
            (190.0, 12.0),
        ] {
            let on_earth = if longitude > 180.0 {
                longitude - 360.0
            } else {
                longitude
            };
            for level in [0, 5, 23] {
                let height = bundle.height([longitude, latitude], level).unwrap();
                let expected = slope(latitude, on_earth);
                assert!(
                    (height - expected).abs() < 0.5,
                    "{height} is not {expected}"
                );
            }
        }
    }

    #[test]
    fn a_damaged_tile_is_refused_at_every_length() {
        let coord = TerrainTileCoord {
            zoom: 2,
            x: 1,
            y: 1,
        };
        let mesh = terrain_tile_with_normals(&coord, 5, slope);
        let tile = encode_quantized_mesh(&mesh, &coord);
        assert!(TileMesh::decode(&tile).is_some());
        let end_of_triangles = 92 + 25 * 6 + 4 + 32 * 6;
        for length in 0..end_of_triangles {
            assert!(TileMesh::decode(&tile[..length]).is_none(), "{length}");
        }
        let mut wrong_index = tile.clone();
        wrong_index[92 + 25 * 6 + 4] = 9;
        assert!(TileMesh::decode(&wrong_index).is_none());
        let mut endless = tile;
        endless[88..92].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(TileMesh::decode(&endless).is_none());
    }
}
