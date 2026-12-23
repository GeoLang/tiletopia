mod elements;
mod extract;
mod mesh;
mod overpass;
mod volume;

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::AppState;
use crate::global_terrain::GlobalTerrain;
use crate::http_cache::CachePolicy;
use crate::ion_compat::ion_asset_id_setting;
use crate::terrain_bundle::cache_headers;
use crate::tile_cache::{TileAddress, TileCache, cache_bytes_setting, setting_text};
use elements::Building;
use extract::ExtractIndex;
use mesh::tile_glb;
use overpass::Overpass;

pub const OVERPASS_URL_VAR: &str = "TILETOPIA_OSM_BUILDINGS_OVERPASS_URL";
pub const EXTRACT_VAR: &str = "TILETOPIA_OSM_BUILDINGS_EXTRACT";
pub const CACHE_DIR_VAR: &str = "TILETOPIA_OSM_BUILDINGS_CACHE_DIR";
pub const CACHE_MEGABYTES_VAR: &str = "TILETOPIA_OSM_BUILDINGS_CACHE_MB";
pub const ION_ASSET_ID_VAR: &str = "TILETOPIA_OSM_BUILDINGS_ION_ASSET_ID";

pub const TILESET_PATH: &str = "/api/v1/buildings/osm/tileset.json";
pub const COPYRIGHT: &str = "© OpenStreetMap contributors";

// a level 15 tile is 0.011 by 0.0055 degrees, 1.2 by 0.6 km at the equator
const LEAF_LEVEL: u32 = 15;
const SUBTREE_LEVELS: u32 = 4;
// cesium refines a level 14 tile of 50 m error within 2.7 km on a 1000 pixel tall view at screen space error 16
const ROOT_GEOMETRIC_ERROR: f64 = 50.0 * (1 << 14) as f64;
// the dead sea shore is near -430 m and the highest towns near 5100 m, plus the tallest tower
const LOWEST_HEIGHT: f64 = -500.0;
const HIGHEST_HEIGHT: f64 = 6000.0;

type TileFailure = (StatusCode, String);

fn unavailable(message: impl Into<String>) -> TileFailure {
    (StatusCode::SERVICE_UNAVAILABLE, message.into())
}

fn not_found(message: impl Into<String>) -> TileFailure {
    (StatusCode::NOT_FOUND, message.into())
}

pub struct OsmBuildingsSettings {
    pub overpass_url: Option<String>,
    pub extract: Option<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub cache_bytes: u64,
    pub ion_asset_id: Option<i64>,
}

impl OsmBuildingsSettings {
    pub fn from_env() -> Result<Self, String> {
        Ok(OsmBuildingsSettings {
            overpass_url: setting_text(OVERPASS_URL_VAR),
            extract: setting_text(EXTRACT_VAR).map(PathBuf::from),
            cache_dir: setting_text(CACHE_DIR_VAR).map(PathBuf::from),
            cache_bytes: cache_bytes_setting(CACHE_MEGABYTES_VAR)?,
            ion_asset_id: ion_asset_id_setting(ION_ASSET_ID_VAR)?,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BuildingGround {
    GlobalTerrain,
    Ellipsoid,
}

impl BuildingGround {
    fn cache_directory_name(self) -> &'static str {
        match self {
            BuildingGround::GlobalTerrain => "global-terrain",
            BuildingGround::Ellipsoid => "ellipsoid",
        }
    }

    fn description(self) -> &'static str {
        match self {
            BuildingGround::GlobalTerrain => {
                "Each building stands on the lowest global terrain height under its corners"
            }
            BuildingGround::Ellipsoid => {
                "Global terrain is not configured, so each building stands on the WGS84 ellipsoid"
            }
        }
    }
}

enum Origin {
    Overpass(Overpass),
    Extract(ExtractIndex),
}

impl Origin {
    fn has_content(&self, tile: TileAddress) -> bool {
        match self {
            Origin::Overpass(_) => tile.level == LEAF_LEVEL,
            Origin::Extract(index) => index.has_buildings(tile),
        }
    }

    fn is_available(&self, tile: TileAddress) -> bool {
        match self {
            Origin::Overpass(_) => tile.level <= LEAF_LEVEL,
            Origin::Extract(index) => index.is_available(tile),
        }
    }

    fn content_uri(&self) -> String {
        // browsers cache a tile for a day, and a newer extract changes it
        let uri = "content/{level}/{x}/{y}.glb";
        match self {
            Origin::Overpass(_) => uri.to_string(),
            Origin::Extract(index) => format!("{uri}?v={}", index.modified_seconds),
        }
    }
}

struct BuildingSource {
    origin: Origin,
    cache: TileCache,
    ground: BuildingGround,
}

pub struct OsmBuildings {
    source: Result<Arc<BuildingSource>, String>,
    ion_asset_id: Option<i64>,
}

impl OsmBuildings {
    pub fn new(
        settings: OsmBuildingsSettings,
        global_terrain: &GlobalTerrain,
    ) -> Result<Self, String> {
        let ground = if global_terrain.missing_configuration().is_none() {
            BuildingGround::GlobalTerrain
        } else {
            BuildingGround::Ellipsoid
        };
        if settings.overpass_url.is_some() && settings.extract.is_some() {
            return Err(format!(
                "{OVERPASS_URL_VAR} and {EXTRACT_VAR} are both set, and global buildings read one of them"
            ));
        }
        let origin_missing = settings.overpass_url.is_none() && settings.extract.is_none();
        let source = match settings.cache_dir {
            Some(cache_dir) if !origin_missing => {
                let (origin, directory) = if let Some(extract) = &settings.extract {
                    let directory = cache_dir.join("extract");
                    let index = ExtractIndex::open_or_build(extract, &directory)?;
                    (Origin::Extract(index), directory)
                } else {
                    let url = settings
                        .overpass_url
                        .expect("one of the two origins is set");
                    (
                        Origin::Overpass(Overpass::new(url)),
                        cache_dir.join("overpass"),
                    )
                };
                Ok(Arc::new(BuildingSource {
                    origin,
                    cache: TileCache::new(
                        directory.join(ground.cache_directory_name()),
                        settings.cache_bytes,
                        "glb",
                    ),
                    ground,
                }))
            }
            cache_dir => {
                let origins = format!("{OVERPASS_URL_VAR} or {EXTRACT_VAR}");
                let missing: Vec<&str> = [
                    (origin_missing, origins.as_str()),
                    (cache_dir.is_none(), CACHE_DIR_VAR),
                ]
                .into_iter()
                .filter_map(|(is_missing, name)| is_missing.then_some(name))
                .collect();
                Err(format!(
                    "global buildings are not configured, set {}",
                    missing.join(" and ")
                ))
            }
        };
        Ok(OsmBuildings {
            source,
            ion_asset_id: settings.ion_asset_id,
        })
    }

    pub fn ion_asset_id(&self) -> Option<i64> {
        self.ion_asset_id
    }

    pub(crate) fn is_named_by_ion_id(&self, ion_id: &str) -> bool {
        self.ion_asset_id
            .is_some_and(|configured| ion_id.parse::<i64>() == Ok(configured))
    }

    pub(crate) fn missing_configuration(&self) -> Option<&str> {
        self.source.as_ref().err().map(String::as_str)
    }

    fn source(&self) -> Result<Arc<BuildingSource>, TileFailure> {
        self.source
            .as_ref()
            .map(Arc::clone)
            .map_err(|missing| unavailable(missing.clone()))
    }
}

pub fn osm_buildings_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(TILESET_PATH, get(tileset))
        .route(
            "/api/v1/buildings/osm/subtrees/{level}/{x}/{y}",
            get(subtree),
        )
        .route(
            "/api/v1/buildings/osm/content/{level}/{x}/{y}",
            get(content),
        )
}

async fn tileset(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, TileFailure> {
    let source = state.osm_buildings.source().inspect_err(warn_unavailable)?;
    Ok((
        cache_headers(CachePolicy::metadata()),
        Json(tileset_json(&source)),
    ))
}

fn tileset_json(source: &BuildingSource) -> Value {
    json!({
        "asset": { "version": "1.1" },
        "geometricError": ROOT_GEOMETRIC_ERROR,
        "extras": { "copyright": COPYRIGHT, "ground": source.ground.description() },
        "root": {
            "boundingVolume": {
                "region": [
                    -std::f64::consts::PI,
                    -std::f64::consts::FRAC_PI_2,
                    std::f64::consts::PI,
                    std::f64::consts::FRAC_PI_2,
                    LOWEST_HEIGHT,
                    HIGHEST_HEIGHT,
                ],
            },
            "geometricError": ROOT_GEOMETRIC_ERROR,
            "refine": "ADD",
            "content": { "uri": source.origin.content_uri() },
            "implicitTiling": {
                "subdivisionScheme": "QUADTREE",
                "subtreeLevels": SUBTREE_LEVELS,
                "availableLevels": LEAF_LEVEL + 1,
                "subtrees": { "uri": "subtrees/{level}/{x}/{y}.subtree" },
            },
        },
    })
}

async fn subtree(
    State(state): State<Arc<AppState>>,
    UrlPath((level, x, y_segment)): UrlPath<(u32, u32, String)>,
) -> Result<impl IntoResponse, TileFailure> {
    let source = state.osm_buildings.source().inspect_err(warn_unavailable)?;
    let y = tile_row(&y_segment, ".subtree")?;
    let is_subtree_root = level % SUBTREE_LEVELS == 0 && level + SUBTREE_LEVELS - 1 <= LEAF_LEVEL;
    if !is_subtree_root || !is_on_grid(level, x, y) {
        return Err(not_found(format!(
            "{level}/{x}/{y_segment} is not a subtree of the global buildings"
        )));
    }
    let mut headers = cache_headers(CachePolicy::tile());
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    Ok((
        headers,
        subtree_bytes(TileAddress { level, x, y }, &source.origin),
    ))
}

fn tile_row(segment: &str, extension: &str) -> Result<u32, TileFailure> {
    segment
        .strip_suffix(extension)
        .and_then(|row| row.parse().ok())
        .ok_or_else(|| not_found(format!("{segment} is not a tile row ending in {extension}")))
}

fn is_on_grid(level: u32, x: u32, y: u32) -> bool {
    let tiles = 1u64 << level;
    u64::from(x) < tiles && u64::from(y) < tiles
}

fn subtree_bytes(root: TileAddress, origin: &Origin) -> Vec<u8> {
    // 3d tiles 1.1 binary subtree: magic, version, json length and binary length as u64, then both chunks padded to 8 bytes
    let mut binary = Vec::new();
    let mut buffer_views = Vec::new();
    let mut availability = |bits: Vec<bool>| {
        let available = bits.iter().filter(|&&bit| bit).count();
        if available == 0 || available == bits.len() {
            return json!({ "constant": u8::from(available > 0) });
        }
        let mut bytes = vec![0u8; bits.len().div_ceil(8)];
        for index in (0..bits.len()).filter(|&index| bits[index]) {
            bytes[index / 8] |= 1 << (index % 8);
        }
        buffer_views.push(json!({
            "buffer": 0,
            "byteOffset": binary.len(),
            "byteLength": bytes.len(),
        }));
        binary.extend(bytes);
        binary.resize(binary.len().next_multiple_of(8), 0);
        json!({ "bitstream": buffer_views.len() - 1, "availableCount": available })
    };
    let tiles: Vec<TileAddress> = (0..SUBTREE_LEVELS)
        .flat_map(|depth| tiles_below(root, depth))
        .collect();
    let mut json = json!({
        "tileAvailability":
            availability(tiles.iter().map(|&tile| origin.is_available(tile)).collect()),
        "contentAvailability":
            [availability(tiles.iter().map(|&tile| origin.has_content(tile)).collect())],
        "childSubtreeAvailability": availability(
            tiles_below(root, SUBTREE_LEVELS)
                .map(|tile| origin.is_available(tile))
                .collect(),
        ),
    });
    if !binary.is_empty() {
        json["buffers"] = json!([{ "byteLength": binary.len() }]);
        json["bufferViews"] = json!(buffer_views);
    }
    let mut json = serde_json::to_vec(&json).expect("subtree json serializes");
    json.resize(json.len().next_multiple_of(8), b' ');
    let mut bytes = Vec::with_capacity(24 + json.len() + binary.len());
    bytes.extend_from_slice(b"subt");
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&(json.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&(binary.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&json);
    bytes.extend_from_slice(&binary);
    bytes
}

fn tiles_below(root: TileAddress, depth: u32) -> impl Iterator<Item = TileAddress> {
    // 3d tiles subtrees list each level in morton order, where x has the even bits
    (0..1u32 << (2 * depth)).map(move |index| {
        let axis = |first_bit: u32| {
            (0..depth)
                .map(|bit| ((index >> (2 * bit + first_bit)) & 1) << bit)
                .sum::<u32>()
        };
        TileAddress {
            level: root.level + depth,
            x: (root.x << depth) + axis(0),
            y: (root.y << depth) + axis(1),
        }
    })
}

async fn content(
    State(state): State<Arc<AppState>>,
    UrlPath((level, x, y_segment)): UrlPath<(u32, u32, String)>,
) -> Result<impl IntoResponse, TileFailure> {
    let source = state.osm_buildings.source().inspect_err(warn_unavailable)?;
    let y = tile_row(&y_segment, ".glb")?;
    let tile = TileAddress { level, x, y };
    if level > LEAF_LEVEL || !is_on_grid(level, x, y) || !source.origin.has_content(tile) {
        return Err(not_found(format!(
            "{level}/{x}/{y_segment} is not a tile with buildings"
        )));
    }
    let bytes = match source.cache.read(tile).await? {
        Some(bytes) => bytes,
        None => build_content(&state, &source, tile)
            .await
            .inspect_err(warn_unavailable)?,
    };
    let mut headers = cache_headers(CachePolicy::tile());
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("model/gltf-binary"),
    );
    Ok((headers, bytes))
}

fn warn_unavailable(failure: &TileFailure) {
    if failure.0 == StatusCode::SERVICE_UNAVAILABLE {
        tracing::warn!("global buildings: {}", failure.1);
    }
}

async fn build_content(
    state: &Arc<AppState>,
    source: &Arc<BuildingSource>,
    tile: TileAddress,
) -> Result<Vec<u8>, TileFailure> {
    let bounds = tile_bounds(tile);
    let overpass_buildings = match &source.origin {
        Origin::Overpass(overpass) => overpass.buildings(bounds).await?,
        Origin::Extract(_) => Vec::new(),
    };
    let _build_slot = state.elevation_store.build_slot().await;
    let state = Arc::clone(state);
    let source = Arc::clone(source);
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>, TileFailure> {
        let mut buildings = match &source.origin {
            Origin::Overpass(_) => overpass_buildings,
            Origin::Extract(index) => index
                .buildings(tile)
                .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?,
        };
        // overpass also answers buildings around the tile
        buildings.retain(|building| tile_at(tile.level, building.centre()) == tile);
        let bases = match source.ground {
            BuildingGround::GlobalTerrain => terrain_bases(&state.global_terrain, &buildings)?,
            BuildingGround::Ellipsoid => vec![0.0; buildings.len()],
        };
        let bytes = tile_glb(&buildings, &bases, bounds);
        source.cache.store(tile, &bytes)?;
        Ok(bytes)
    })
    .await
    .expect("global buildings tile build panicked")
}

fn level_geometric_error(level: u32) -> f64 {
    ROOT_GEOMETRIC_ERROR / f64::from(1u32 << level)
}

fn tile_at(level: u32, [longitude, latitude]: [f64; 2]) -> TileAddress {
    let tiles = f64::from(1u32 << level);
    let index = |share: f64| (share * tiles).floor().clamp(0.0, tiles - 1.0) as u32;
    TileAddress {
        level,
        x: index((longitude + 180.0) / 360.0),
        y: index((latitude + 90.0) / 180.0),
    }
}

fn tile_bounds(tile: TileAddress) -> [f64; 4] {
    // 3d tiles implicit quadtrees count x from the west and y from the south
    let tiles = f64::from(1u32 << tile.level);
    let width = 360.0 / tiles;
    let height = 180.0 / tiles;
    let west = -180.0 + f64::from(tile.x) * width;
    let south = -90.0 + f64::from(tile.y) * height;
    [west, south, west + width, south + height]
}

fn terrain_bases(
    global_terrain: &GlobalTerrain,
    buildings: &[Building],
) -> Result<Vec<f64>, TileFailure> {
    if buildings.is_empty() {
        return Ok(Vec::new());
    }
    let corners: Vec<[f64; 2]> = buildings.iter().flat_map(Building::outer_corners).collect();
    let heights = global_terrain.ellipsoid_heights(&corners)?;
    let mut remaining = heights.as_slice();
    Ok(buildings
        .iter()
        .map(|building| {
            let (own, rest) = remaining.split_at(building.outer_corners().count());
            remaining = rest;
            own.iter().copied().fold(f64::INFINITY, f64::min)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overpass() -> Origin {
        Origin::Overpass(Overpass::new("http://127.0.0.1:9/".to_string()))
    }

    #[test]
    fn the_leaf_subtree_marks_content_on_its_last_level_only() {
        let root = TileAddress {
            level: LEAF_LEVEL + 1 - SUBTREE_LEVELS,
            x: 0,
            y: 0,
        };
        let bytes = subtree_bytes(root, &overpass());
        assert_eq!(&bytes[..4], b"subt");
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 1);
        let json_length = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let binary_length = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        assert_eq!(json_length % 8, 0);
        assert_eq!(binary_length % 8, 0);
        assert_eq!(bytes.len(), 24 + json_length + binary_length);
        let json: Value = serde_json::from_slice(&bytes[24..24 + json_length]).unwrap();
        assert_eq!(json["tileAvailability"]["constant"], 1);
        assert_eq!(json["contentAvailability"][0]["availableCount"], 64);
        assert_eq!(json["childSubtreeAvailability"]["constant"], 0);

        let bits = &bytes[24 + json_length..];
        let bit = |index: usize| bits[index / 8] >> (index % 8) & 1;
        // levels of 1, 4 and 16 tiles come before the 64 leaves
        assert!((0..21).all(|index| bit(index) == 0));
        assert!((21..85).all(|index| bit(index) == 1));
    }

    #[test]
    fn subtrees_above_the_leaves_have_no_content_and_every_child_subtree() {
        let root = TileAddress {
            level: 0,
            x: 0,
            y: 0,
        };
        let bytes = subtree_bytes(root, &overpass());
        let json_length = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let json: Value = serde_json::from_slice(&bytes[24..24 + json_length]).unwrap();
        assert_eq!(json["contentAvailability"][0]["constant"], 0);
        assert_eq!(json["childSubtreeAvailability"]["constant"], 1);
        assert_eq!(u64::from_le_bytes(bytes[16..24].try_into().unwrap()), 0);
    }

    #[test]
    fn subtree_tiles_run_in_morton_order() {
        let root = TileAddress {
            level: 4,
            x: 3,
            y: 5,
        };
        let tiles: Vec<(u32, u32)> = tiles_below(root, 2).map(|tile| (tile.x, tile.y)).collect();
        assert_eq!(
            tiles[..6],
            [(12, 20), (13, 20), (12, 21), (13, 21), (14, 20), (15, 20)]
        );
        assert_eq!(tiles[15], (15, 23));
    }
}
