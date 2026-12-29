use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use terrano_core::{CogReader, Error as TerranoError, RangeRead};
use tiletopia_ingest::dem_wgs84::Egm96Geoid;
use tiletopia_terrain::global_dem::{DemSource, TerrainTileCoord};
use tiletopia_terrain::vertex_normals::terrain_tile_with_normals;
use tower_http::compression::CompressionLayer;

use crate::AppState;
use crate::coarse_dem::{BUILD_COMMAND, CoarseBand, WATER_PERCENT_FULL};
use crate::http_cache::CachePolicy;
use crate::ion_compat::ion_asset_id_setting;
use crate::quantized_mesh_extensions::{
    ExtensionQuery, RequestedExtensions, VERTEX_NORMALS, WATER_MASK, WaterMask, water_mask_spacing,
};
use crate::terrain_api::{
    TERRAIN_GRID_SIZE, TERRAIN_TILE_VERSION, encode_quantized_mesh, full_availability,
};
use crate::terrain_bundle::cache_headers;
use crate::tile_cache::{TileAddress, TileCache, cache_bytes_setting, setting_text};

pub const DEM_URL_VAR: &str = "TILETOPIA_GLOBAL_TERRAIN_DEM_URL";
pub const GEOID_URL_VAR: &str = "TILETOPIA_GLOBAL_TERRAIN_GEOID_URL";
pub const COARSE_URL_VAR: &str = "TILETOPIA_GLOBAL_TERRAIN_COARSE_URL";
pub const CACHE_DIR_VAR: &str = "TILETOPIA_GLOBAL_TERRAIN_CACHE_DIR";
pub const CACHE_MEGABYTES_VAR: &str = "TILETOPIA_GLOBAL_TERRAIN_CACHE_MB";
pub const ION_ASSET_ID_VAR: &str = "TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID";
pub const BATHYMETRY_ION_ASSET_ID_VAR: &str = "TILETOPIA_GLOBAL_BATHYMETRY_ION_ASSET_ID";

pub const ROUTE_ROOT: &str = "/api/v1/terrain/global/";
pub const BATHYMETRY_ROUTE_ROOT: &str = "/api/v1/terrain/bathymetry/";

// gmrt, a source of the etopo sea floor, asks for this credit under cc by 4.0
pub const SEA_FLOOR_CREDIT: &str = "sea floor from ETOPO 2022, NOAA National Centers for Environmental Information, https://doi.org/10.25921/fd45-gt74, with the GEBCO 2022 Grid, the Global Multi-Resolution Topography Synthesis (GMRT, https://doi.org/10.1029/2008GC002332, CC BY 4.0) and lake outlines from HydroLAKES";

// the glo-30 licence asks for this notice wherever adapted or modified data is communicated to the public
pub const COPERNICUS_NOTICE: &str = "produced using Copernicus WorldDEM-30 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved";

// the coarse dem has its land from glo-90, whose licence asks for the same notice with its own name
pub const COPERNICUS_90_NOTICE: &str = "produced using Copernicus WorldDEM-90 © DLR e.V. 2010-2014 and © Airbus Defence and Space GmbH 2014-2018 provided under COPERNICUS by the European Union and ESA; all rights reserved";

pub(crate) const BATHYMETRY_CREDITS: [&str; 2] = [COPERNICUS_90_NOTICE, SEA_FLOOR_CREDIT];

// a level 7 tile spans 1.40625 degrees, so it touches at most three by three one-degree cells
const FIRST_DEM_LEVEL: u32 = 7;
const ONE_ARC_SECOND: f64 = 1.0 / 3600.0;
// level 14 is the first whose 65 samples per tile step finer than glo-30's one arc-second
pub(crate) const DEEPEST_LEVEL: u32 = 14;
// level 8 is the first whose 65 samples per tile step finer than etopo's 60 arc-seconds
const DEEPEST_BATHYMETRY_LEVEL: u32 = 8;

// copernicus glo-30 cells measured 1256 header bytes and the proj egm96 grid 1085
const HEADER_BYTES: u64 = 16 * 1024;
// gdal cogs leave 8 bytes between neighbouring tiles of one row
const MERGE_GAP_BYTES: u64 = 4096;
// about 38 full-resolution copernicus tiles of 2.5 MB each
const RANGE_CACHE_BYTES: usize = 96 * 1024 * 1024;
// egm96 at 15 minutes is 1440 by 721 samples
const MAX_GEOID_SAMPLES: usize = 2_000_000;
const MAX_COARSE_WINDOW_SAMPLES: usize = 2_000_000;
const GLOBE_TOLERANCE_DEGREES: f64 = 1e-6;
// sampled vertex positions land a few ulps past a tile edge that sits on a whole degree
const CELL_EDGE_TOLERANCE_DEGREES: f64 = 1e-9;

pub(crate) type TileFailure = (StatusCode, String);

fn unavailable(message: String) -> TileFailure {
    (StatusCode::SERVICE_UNAVAILABLE, message)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct GlobalTerrainSettings {
    pub dem_url: Option<String>,
    pub geoid_url: Option<String>,
    pub coarse_url: Option<String>,
    pub cache_dir: Option<PathBuf>,
    pub cache_bytes: u64,
    pub ion_asset_id: Option<i64>,
    pub bathymetry_ion_asset_id: Option<i64>,
}

impl GlobalTerrainSettings {
    pub fn from_env() -> Result<Self, String> {
        Ok(GlobalTerrainSettings {
            dem_url: setting_text(DEM_URL_VAR),
            geoid_url: setting_text(GEOID_URL_VAR),
            coarse_url: setting_text(COARSE_URL_VAR),
            cache_dir: setting_text(CACHE_DIR_VAR).map(PathBuf::from),
            cache_bytes: cache_bytes_setting(CACHE_MEGABYTES_VAR)?,
            ion_asset_id: ion_asset_id_setting(ION_ASSET_ID_VAR)?,
            bathymetry_ion_asset_id: ion_asset_id_setting(BATHYMETRY_ION_ASSET_ID_VAR)?,
        })
    }
}

pub struct GlobalTerrain {
    source: Result<Arc<TerrainSource>, String>,
    ion_asset_id: Option<i64>,
    bathymetry_ion_asset_id: Option<i64>,
}

#[derive(Clone)]
pub struct GlobalGround(Arc<TerrainSource>);

impl GlobalGround {
    pub(crate) fn water_mask_of_tile(
        &self,
        coord: &TerrainTileCoord,
    ) -> Result<Option<WaterMask>, TileFailure> {
        self.0.water_mask(coord)
    }

    pub(crate) fn heights_at_level(
        &self,
        longitude_latitude_points: &[[f64; 2]],
        level: u32,
    ) -> Result<Vec<f64>, TileFailure> {
        self.0.heights_at_level(longitude_latitude_points, level)
    }

    pub(crate) fn uses_coarse_dem(&self) -> bool {
        self.0.coarse_url.is_some()
    }

    pub(crate) fn credits(&self) -> &'static [&'static str] {
        if self.uses_coarse_dem() {
            &[COPERNICUS_NOTICE, COPERNICUS_90_NOTICE]
        } else {
            &[COPERNICUS_NOTICE]
        }
    }
}

impl Egm96Geoid for GlobalGround {
    fn undulations(&self, longitudes_and_latitudes: &[[f64; 2]]) -> Result<Vec<f64>, String> {
        let geoid = self
            .0
            .geoid()
            .map_err(|(_, reason)| format!("the geoid could not be read: {reason}"))?;
        Ok(longitudes_and_latitudes
            .iter()
            .map(|&[longitude, latitude]| geoid.undulation(latitude, longitude))
            .collect())
    }
}

pub fn search_proj_data_for_grids() {
    if setting_text("PROJ_DATA").is_some() {
        projicio_core::horizontal_shift_grid::search_proj_directories();
    }
}

impl GlobalTerrain {
    pub fn new(settings: GlobalTerrainSettings) -> Self {
        let source = match (settings.dem_url, settings.geoid_url, settings.cache_dir) {
            (Some(dem_url), Some(geoid_url), Some(cache_dir)) => {
                let dem_url = dem_url.trim_end_matches('/').to_string();
                let source_digest = Sha256::digest(format!(
                    "{TERRAIN_TILE_VERSION}\n{dem_url}\n{geoid_url}\n{:?}",
                    settings.coarse_url
                ));
                let source_name = crate::users::to_hex(&source_digest[..8]);
                let bathymetry_cache_dir = cache_dir.join(format!("{source_name}-bathymetry"));
                let cache_dir = cache_dir.join(source_name);
                Ok(Arc::new(TerrainSource {
                    dem_url,
                    geoid_url,
                    coarse_url: settings.coarse_url,
                    cache: TileCache::new(cache_dir, settings.cache_bytes, "terrain"),
                    bathymetry_cache: TileCache::new(
                        bathymetry_cache_dir,
                        settings.cache_bytes,
                        "terrain",
                    ),
                    ranges: Arc::new(Mutex::new(RangeCache::default())),
                    absent_cells: Mutex::new(HashSet::new()),
                    geoid: Mutex::new(None),
                }))
            }
            (dem_url, geoid_url, cache_dir) => {
                let missing: Vec<&str> = [
                    (dem_url.is_none(), DEM_URL_VAR),
                    (geoid_url.is_none(), GEOID_URL_VAR),
                    (cache_dir.is_none(), CACHE_DIR_VAR),
                ]
                .into_iter()
                .filter_map(|(is_missing, name)| is_missing.then_some(name))
                .collect();
                Err(format!(
                    "global terrain is not configured, set {}",
                    missing.join(", ")
                ))
            }
        };
        GlobalTerrain {
            source,
            ion_asset_id: settings.ion_asset_id,
            bathymetry_ion_asset_id: settings.bathymetry_ion_asset_id,
        }
    }

    pub fn ground(&self) -> Option<GlobalGround> {
        self.source.as_ref().ok().map(Arc::clone).map(GlobalGround)
    }

    pub(crate) fn is_named_by_ion_id(&self, ion_id: &str) -> bool {
        self.ion_asset_id
            .is_some_and(|configured| ion_id.parse::<i64>() == Ok(configured))
    }

    pub fn ion_asset_id(&self) -> Option<i64> {
        self.ion_asset_id
    }

    pub(crate) fn bathymetry_is_named_by_ion_id(&self, ion_id: &str) -> bool {
        self.bathymetry_ion_asset_id
            .is_some_and(|configured| ion_id.parse::<i64>() == Ok(configured))
    }

    pub fn bathymetry_ion_asset_id(&self) -> Option<i64> {
        self.bathymetry_ion_asset_id
    }

    pub(crate) fn missing_bathymetry_configuration(&self) -> Option<String> {
        self.bathymetry_source().err().map(|(_, missing)| missing)
    }

    fn bathymetry_source(&self) -> Result<Arc<TerrainSource>, TileFailure> {
        let source = self.source()?;
        if source.coarse_url.is_none() {
            return Err(unavailable(format!(
                "global bathymetry is not configured, set {COARSE_URL_VAR}"
            )));
        }
        Ok(source)
    }

    pub(crate) fn missing_configuration(&self) -> Option<&str> {
        self.source.as_ref().err().map(String::as_str)
    }

    pub(crate) fn terrain_credits(&self) -> &'static [&'static str] {
        self.ground().map_or(&[], |ground| ground.credits())
    }

    pub(crate) fn uses_coarse_dem(&self) -> bool {
        self.ground().is_some_and(|ground| ground.uses_coarse_dem())
    }

    pub(crate) fn ellipsoid_heights(
        &self,
        longitude_latitude_points: &[[f64; 2]],
    ) -> Result<Vec<f64>, TileFailure> {
        self.source()?.ellipsoid_heights(longitude_latitude_points)
    }

    fn source(&self) -> Result<Arc<TerrainSource>, TileFailure> {
        self.source
            .as_ref()
            .map(Arc::clone)
            .map_err(|missing| unavailable(missing.clone()))
    }
}

pub fn global_terrain_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/terrain/global/layer.json", get(global_layer_json))
        .route("/api/v1/terrain/global/{z}/{x}/{y}", get(global_tile))
        .route(
            "/api/v1/terrain/bathymetry/layer.json",
            get(bathymetry_layer_json),
        )
        .route(
            "/api/v1/terrain/bathymetry/{z}/{x}/{y}",
            get(bathymetry_tile),
        )
        .layer(CompressionLayer::new())
}

async fn global_layer_json(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, TileFailure> {
    state.global_terrain.source()?;
    let relief = if state.global_terrain.uses_coarse_dem() {
        "Levels below 7 read the configured coarse DEM"
    } else {
        "Levels below 7 carry the geoid alone"
    };
    Ok(layer_json(&LayerDescription {
        name: "TileTopia Global Terrain",
        description: format!(
            "Copernicus DEM GLO-30 as heights above the WGS84 ellipsoid through the configured geoid. {relief}"
        ),
        attribution: &state.global_terrain.terrain_credits().join(", "),
        deepest_level: DEEPEST_LEVEL,
        extensions: &[VERTEX_NORMALS, WATER_MASK],
    }))
}

async fn bathymetry_layer_json(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, TileFailure> {
    state.global_terrain.bathymetry_source()?;
    Ok(layer_json(&LayerDescription {
        name: "TileTopia Global Bathymetry",
        description: "Copernicus DEM GLO-90 land with the ETOPO 2022 sea floor and lake beds at 60 arc-seconds as heights above the WGS84 ellipsoid through the configured geoid".to_string(),
        attribution: &BATHYMETRY_CREDITS.join(", "),
        deepest_level: DEEPEST_BATHYMETRY_LEVEL,
        extensions: &[VERTEX_NORMALS],
    }))
}

struct LayerDescription<'a> {
    name: &'static str,
    description: String,
    attribution: &'a str,
    deepest_level: u32,
    extensions: &'static [&'static str],
}

fn layer_json(layer: &LayerDescription<'_>) -> impl IntoResponse + use<> {
    let document = json!({
        "tilejson": "2.1.0",
        "name": layer.name,
        "description": layer.description,
        "version": TERRAIN_TILE_VERSION,
        "format": "quantized-mesh-1.0",
        "attribution": layer.attribution,
        "scheme": "tms",
        "projection": "EPSG:4326",
        "tiles": ["{z}/{x}/{y}.terrain?v={version}"],
        "minzoom": 0,
        "maxzoom": layer.deepest_level,
        "bounds": [-180.0, -90.0, 180.0, 90.0],
        "available": full_availability(layer.deepest_level),
        "extensions": layer.extensions,
    });
    (cache_headers(CachePolicy::metadata()), Json(document))
}

async fn global_tile(
    State(state): State<Arc<AppState>>,
    UrlPath((z, x, y)): UrlPath<(u32, u32, String)>,
    Query(query): Query<ExtensionQuery>,
    request_headers: HeaderMap,
) -> Result<impl IntoResponse, TileFailure> {
    let bytes = serve_tile(&state, GlobalLayer::Terrain, z, x, &y).await?;
    let requested = RequestedExtensions::new(&request_headers, &query);
    Ok((tile_headers(), requested.drop_others(bytes)))
}

async fn bathymetry_tile(
    State(state): State<Arc<AppState>>,
    UrlPath((z, x, y)): UrlPath<(u32, u32, String)>,
    Query(query): Query<ExtensionQuery>,
    request_headers: HeaderMap,
) -> Result<impl IntoResponse, TileFailure> {
    let bytes = serve_tile(&state, GlobalLayer::Bathymetry, z, x, &y).await?;
    let requested = RequestedExtensions::new(&request_headers, &query);
    Ok((tile_headers(), requested.drop_others(bytes)))
}

fn tile_headers() -> HeaderMap {
    let mut headers = cache_headers(CachePolicy::tile());
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.quantized-mesh"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("accept"));
    headers
}

#[derive(Clone, Copy, Debug)]
enum GlobalLayer {
    Terrain,
    Bathymetry,
}

impl GlobalLayer {
    fn deepest_level(self) -> u32 {
        match self {
            GlobalLayer::Terrain => DEEPEST_LEVEL,
            GlobalLayer::Bathymetry => DEEPEST_BATHYMETRY_LEVEL,
        }
    }
}

async fn serve_tile(
    state: &AppState,
    layer: GlobalLayer,
    z: u32,
    x: u32,
    y_segment: &str,
) -> Result<Vec<u8>, TileFailure> {
    cached_or_built_tile(state, layer, z, x, y_segment)
        .await
        .inspect_err(|(status, message)| {
            if *status == StatusCode::SERVICE_UNAVAILABLE {
                tracing::warn!("global {layer:?} tile {z}/{x}/{y_segment} refused: {message}");
            }
        })
}

async fn cached_or_built_tile(
    state: &AppState,
    layer: GlobalLayer,
    z: u32,
    x: u32,
    y_segment: &str,
) -> Result<Vec<u8>, TileFailure> {
    let source = match layer {
        GlobalLayer::Terrain => state.global_terrain.source()?,
        GlobalLayer::Bathymetry => state.global_terrain.bathymetry_source()?,
    };
    let coord = tile_coord(z, x, y_segment, layer.deepest_level())?;
    if let Some(bytes) = source.cache_of(layer).read(tile_address(&coord)).await? {
        return Ok(bytes);
    }
    let _build_slot = state.elevation_store.build_slot().await;
    tokio::task::spawn_blocking(move || -> Result<Vec<u8>, TileFailure> {
        let bytes = match layer {
            GlobalLayer::Terrain => source.build_tile(&coord)?,
            GlobalLayer::Bathymetry => source.build_bathymetry_tile(&coord)?,
        };
        source.cache_of(layer).store(tile_address(&coord), &bytes)?;
        Ok(bytes)
    })
    .await
    .expect("global terrain tile build panicked")
}

fn tile_address(coord: &TerrainTileCoord) -> TileAddress {
    TileAddress {
        level: coord.zoom,
        x: coord.x,
        y: coord.y,
    }
}

fn tile_coord(
    z: u32,
    x: u32,
    y_segment: &str,
    deepest_level: u32,
) -> Result<TerrainTileCoord, TileFailure> {
    let not_a_tile = || {
        (
            StatusCode::BAD_REQUEST,
            format!("{z}/{x}/{y_segment} is not a terrain tile"),
        )
    };
    let y: u32 = y_segment
        .strip_suffix(".terrain")
        .unwrap_or(y_segment)
        .parse()
        .map_err(|_| not_a_tile())?;
    if z > deepest_level {
        return Err((
            StatusCode::NOT_FOUND,
            format!("level {z} is past level {deepest_level}, the deepest this layer serves"),
        ));
    }
    let (x_tiles, y_tiles) = TerrainTileCoord::grid_at_zoom(z);
    if x >= x_tiles || y >= y_tiles {
        return Err(not_a_tile());
    }
    Ok(TerrainTileCoord { zoom: z, x, y })
}

struct TerrainSource {
    dem_url: String,
    geoid_url: String,
    coarse_url: Option<String>,
    cache: TileCache,
    bathymetry_cache: TileCache,
    ranges: Arc<Mutex<RangeCache>>,
    absent_cells: Mutex<HashSet<(i32, i32)>>,
    geoid: Mutex<Option<Arc<Geoid>>>,
}

#[derive(Clone, Copy)]
enum CopernicusLayer {
    Height,
    Water,
}

impl CopernicusLayer {
    fn url(self, dem_url: &str, latitude: i32, longitude: i32) -> String {
        let name = DemSource::Copernicus30.tile_name(latitude, longitude);
        match self {
            CopernicusLayer::Height => format!("{dem_url}/{name}/{name}.tif"),
            CopernicusLayer::Water => water_body_mask_url(dem_url, &name),
        }
    }

    // the aws registry entry for copernicus dem says ocean has no cells and a height of zero
    fn value_without_cell(self) -> f64 {
        match self {
            CopernicusLayer::Height => 0.0,
            CopernicusLayer::Water => 1.0,
        }
    }

    fn value_of_sample(self, sample: f64) -> f64 {
        match self {
            CopernicusLayer::Height => sample,
            // copernicus water body masks have 0 for land, 1 for ocean, 2 for lake and 3 for river
            CopernicusLayer::Water => f64::from(u8::from(sample != 0.0)),
        }
    }

    fn coarse_band(self) -> CoarseBand {
        match self {
            CopernicusLayer::Height => CoarseBand::Surface,
            CopernicusLayer::Water => CoarseBand::Water,
        }
    }
}

pub(crate) fn water_body_mask_url(dem_url: &str, cell_name: &str) -> String {
    let stem = cell_name.trim_end_matches("_DEM");
    format!("{dem_url}/{cell_name}/AUXFILES/{stem}_WBM.tif")
}

fn within_one_step(bounds: [f64; 4], step: f64) -> [f64; 4] {
    let [west, south, east, north] = bounds;
    [
        west - step,
        (south - step).max(-90.0),
        east + step,
        (north + step).min(90.0),
    ]
}

fn bounds_of(points: &[[f64; 2]]) -> [f64; 4] {
    points.iter().fold(
        [f64::MAX, f64::MAX, f64::MIN, f64::MIN],
        |[west, south, east, north], &[longitude, latitude]| {
            [
                west.min(longitude),
                south.min(latitude),
                east.max(longitude),
                north.max(latitude),
            ]
        },
    )
}

fn vertex_spacing(coord: &TerrainTileCoord) -> f64 {
    let [_, south, _, north] = coord.bounds();
    (north - south) / f64::from(TERRAIN_GRID_SIZE - 1)
}

pub(crate) fn coarsest_level_as_fine_as(reader: &CogReader<RemoteCog>, spacing: f64) -> usize {
    let levels = reader.levels();
    (0..levels.len())
        .filter(|&level| levels[level].pixel_height <= spacing * (1.0 + 1e-9))
        .max_by(|&a, &b| levels[a].pixel_height.total_cmp(&levels[b].pixel_height))
        .unwrap_or(0)
}

impl TerrainSource {
    fn cache_of(&self, layer: GlobalLayer) -> &TileCache {
        match layer {
            GlobalLayer::Terrain => &self.cache,
            GlobalLayer::Bathymetry => &self.bathymetry_cache,
        }
    }

    fn build_tile(&self, coord: &TerrainTileCoord) -> Result<Vec<u8>, TileFailure> {
        let mut tile = if coord.zoom < FIRST_DEM_LEVEL {
            match &self.coarse_url {
                Some(url) => self.build_coarse_tile(url, CoarseBand::Surface, coord)?,
                None => self.encode_on_geoid(coord, |_, _| 0.0)?,
            }
        } else {
            let spacing = vertex_spacing(coord);
            let bounds = within_one_step(coord.bounds(), spacing);
            let cells = self.read_cells(CopernicusLayer::Height, bounds, spacing)?;
            self.encode_on_geoid(coord, |latitude, longitude| {
                cells.value(latitude, longitude)
            })?
        };
        if let Some(mask) = self.water_mask(coord)? {
            mask.append_to(&mut tile);
        }
        Ok(tile)
    }

    fn build_bathymetry_tile(&self, coord: &TerrainTileCoord) -> Result<Vec<u8>, TileFailure> {
        let url = self
            .coarse_url
            .as_ref()
            .expect("bathymetry_source refuses a source with no coarse url");
        self.build_coarse_tile(url, CoarseBand::Floor, coord)
    }

    fn build_coarse_tile(
        &self,
        url: &str,
        band: CoarseBand,
        coord: &TerrainTileCoord,
    ) -> Result<Vec<u8>, TileFailure> {
        let spacing = vertex_spacing(coord);
        let bounds = within_one_step(coord.bounds(), spacing);
        let window = self.read_coarse(url, band, bounds, spacing)?;
        self.encode_on_geoid(coord, |latitude, longitude| {
            window.value(latitude, longitude)
        })
    }

    fn encode_on_geoid(
        &self,
        coord: &TerrainTileCoord,
        orthometric_height: impl Fn(f64, f64) -> f64,
    ) -> Result<Vec<u8>, TileFailure> {
        let geoid = self.geoid()?;
        let mesh = terrain_tile_with_normals(coord, TERRAIN_GRID_SIZE, |latitude, longitude| {
            orthometric_height(latitude, longitude) + geoid.undulation(latitude, longitude)
        });
        Ok(encode_quantized_mesh(&mesh, coord))
    }

    fn water_mask(&self, coord: &TerrainTileCoord) -> Result<Option<WaterMask>, TileFailure> {
        let bounds = coord.bounds();
        let spacing = water_mask_spacing(coord);
        if coord.zoom >= FIRST_DEM_LEVEL {
            let cells = self.read_cells(CopernicusLayer::Water, bounds, spacing)?;
            return Ok(Some(WaterMask::sampled(coord, |latitude, longitude| {
                cells.value(latitude, longitude)
            })));
        }
        let Some(url) = &self.coarse_url else {
            return Ok(None);
        };
        let window = self.read_coarse(url, CoarseBand::Water, bounds, spacing)?;
        Ok(Some(WaterMask::sampled(coord, |latitude, longitude| {
            window.value(latitude, longitude)
        })))
    }

    fn geoid(&self) -> Result<Arc<Geoid>, TileFailure> {
        let mut loaded = lock(&self.geoid);
        if let Some(geoid) = loaded.as_ref() {
            return Ok(Arc::clone(geoid));
        }
        let reader = self
            .open_cog(&self.geoid_url)?
            .ok_or_else(|| unavailable(format!("{} answered 404", self.geoid_url)))?;
        let geoid = Arc::new(Geoid::read(&reader, &self.geoid_url)?);
        *loaded = Some(Arc::clone(&geoid));
        Ok(geoid)
    }

    fn heights_at_level(&self, points: &[[f64; 2]], level: u32) -> Result<Vec<f64>, TileFailure> {
        let spacing = 180.0 / 2f64.powi(level as i32) / f64::from(TERRAIN_GRID_SIZE - 1);
        let bounds = bounds_of(points);
        let orthometric_heights: Vec<f64> = if level >= FIRST_DEM_LEVEL {
            let cells = self.read_cells(CopernicusLayer::Height, bounds, spacing)?;
            points
                .iter()
                .map(|&[longitude, latitude]| cells.value(latitude, longitude))
                .collect()
        } else if let Some(url) = &self.coarse_url {
            let window = self.read_coarse(url, CoarseBand::Surface, bounds, spacing)?;
            points
                .iter()
                .map(|&[longitude, latitude]| window.value(latitude, longitude))
                .collect()
        } else {
            vec![0.0; points.len()]
        };
        let geoid = self.geoid()?;
        Ok(points
            .iter()
            .zip(orthometric_heights)
            .map(|(&[longitude, latitude], height)| height + geoid.undulation(latitude, longitude))
            .collect())
    }

    fn ellipsoid_heights(&self, points: &[[f64; 2]]) -> Result<Vec<f64>, TileFailure> {
        let geoid = self.geoid()?;
        let bounds = bounds_of(points);
        let cells = self.read_cells(CopernicusLayer::Height, bounds, ONE_ARC_SECOND)?;
        Ok(points
            .iter()
            .map(|&[longitude, latitude]| {
                cells.value(latitude, longitude) + geoid.undulation(latitude, longitude)
            })
            .collect())
    }

    fn read_cells(
        &self,
        layer: CopernicusLayer,
        bounds: [f64; 4],
        spacing: f64,
    ) -> Result<CopernicusCells, TileFailure> {
        let [west, south, east, north] = bounds;
        let mut cells = Vec::new();
        for latitude in cell_latitude(south)..=cell_latitude(north) {
            for unwrapped_longitude in cell_longitude(west)..=cell_longitude(east) {
                let longitude = (unwrapped_longitude + 180).rem_euclid(360) - 180;
                let wrap = f64::from(longitude - unwrapped_longitude);
                let overlap = [
                    (unwrapped_longitude as f64).max(west) + wrap,
                    (latitude as f64).max(south),
                    ((unwrapped_longitude + 1) as f64).min(east) + wrap,
                    ((latitude + 1) as f64).min(north),
                ];
                cells.push(DemCell {
                    latitude,
                    longitude,
                    window: self.read_cell(layer, latitude, longitude, overlap, spacing)?,
                });
            }
        }
        Ok(CopernicusCells {
            cells,
            value_without_cell: layer.value_without_cell(),
        })
    }

    fn read_cell(
        &self,
        layer: CopernicusLayer,
        latitude: i32,
        longitude: i32,
        overlap: [f64; 4],
        spacing: f64,
    ) -> Result<Option<CellWindow>, TileFailure> {
        if self.is_absent(latitude, longitude)? {
            return self.read_coarse_cell(layer.coarse_band(), latitude, longitude);
        }
        let url = layer.url(&self.dem_url, latitude, longitude);
        let reader = self
            .open_cog(&url)?
            .ok_or_else(|| unavailable(format!("{url} answered 404")))?;
        sample_window(&reader, &url, overlap, spacing, |sample| {
            layer.value_of_sample(sample)
        })
        .map(Some)
    }

    fn is_absent(&self, latitude: i32, longitude: i32) -> Result<bool, TileFailure> {
        if lock(&self.absent_cells).contains(&(latitude, longitude)) {
            return Ok(true);
        }
        let url = CopernicusLayer::Height.url(&self.dem_url, latitude, longitude);
        if self.open_cog(&url)?.is_some() {
            return Ok(false);
        }
        lock(&self.absent_cells).insert((latitude, longitude));
        Ok(true)
    }

    // copernicus has not released some land cells, and those answer 404 like ocean
    fn read_coarse_cell(
        &self,
        band: CoarseBand,
        latitude: i32,
        longitude: i32,
    ) -> Result<Option<CellWindow>, TileFailure> {
        let Some(url) = &self.coarse_url else {
            return Ok(None);
        };
        let reader = self.open_coarse(url)?;
        let globe = PointGrid::of_level(&reader, url, 0)?;
        let first_sample_from = |edge: f64, first: f64, step: f64| {
            ((edge - first) / step - GLOBE_TOLERANCE_DEGREES)
                .ceil()
                .max(0.0) as usize
        };
        let (west, north) = (f64::from(longitude), f64::from(latitude + 1));
        let first_column = first_sample_from(west, globe.first_x, globe.step_x);
        let end_column = first_sample_from(west + 1.0, globe.first_x, globe.step_x);
        let first_row = first_sample_from(-north, -globe.first_y, globe.step_y);
        let end_row = first_sample_from(1.0 - north, -globe.first_y, globe.step_y);
        let (columns, rows) = (end_column - first_column, end_row - first_row);
        if columns == 0 || rows == 0 {
            return Err(unavailable(format!(
                "{url} has no sample inside the one-degree cell at {latitude}, {longitude}"
            )));
        }
        let values = read_coarse_band(
            &reader,
            url,
            band,
            0,
            [first_column, first_row, columns, rows],
        )?;
        Ok(Some(CellWindow {
            grid: PointGrid {
                first_x: globe.first_x + first_column as f64 * globe.step_x,
                first_y: globe.first_y - first_row as f64 * globe.step_y,
                last_column: (columns - 1) as f64,
                last_row: (rows - 1) as f64,
                ..globe
            },
            first_column: 0,
            first_row: 0,
            columns,
            rows,
            values,
        }))
    }

    fn open_coarse(&self, url: &str) -> Result<CogReader<RemoteCog>, TileFailure> {
        let reader = self
            .open_cog(url)?
            .ok_or_else(|| unavailable(format!("{url} answered 404")))?;
        require_globe(&reader, url)?;
        Ok(reader)
    }

    fn read_coarse(
        &self,
        url: &str,
        band: CoarseBand,
        bounds: [f64; 4],
        spacing: f64,
    ) -> Result<CellWindow, TileFailure> {
        let reader = self.open_coarse(url)?;
        let [west, south, east, north] = bounds;
        let level = coarsest_level_as_fine_as(&reader, spacing);
        let globe = PointGrid::of_level(&reader, url, level)?;
        let width = reader.levels()[level].width;
        let first_column = ((west - globe.first_x) / globe.step_x).floor() as i64;
        let last_column = ((east - globe.first_x) / globe.step_x).ceil() as i64;
        let first_row = globe.row(north).floor() as usize;
        let last_row = globe.row(south).ceil() as usize;
        let columns = (last_column - first_column + 1) as usize;
        let rows = last_row - first_row + 1;
        if columns * rows > MAX_COARSE_WINDOW_SAMPLES {
            return Err(unavailable(format!(
                "{url} needs {columns}x{rows} samples of level {level} for one tile, more than the {MAX_COARSE_WINDOW_SAMPLES} read for one, add overviews to it"
            )));
        }
        let mut values = vec![0.0; columns * rows];
        let mut column = first_column;
        while column <= last_column {
            let offset = (column - first_column) as usize;
            // global grids continue past the antimeridian from their first column
            let start = column.rem_euclid(width as i64) as usize;
            let run = (width - start).min(columns - offset);
            let piece = read_coarse_band(&reader, url, band, level, [start, first_row, run, rows])?;
            for row in 0..rows {
                values[row * columns + offset..][..run].copy_from_slice(&piece[row * run..][..run]);
            }
            column += run as i64;
        }
        Ok(CellWindow {
            grid: PointGrid {
                first_x: globe.first_x + first_column as f64 * globe.step_x,
                last_column: (columns - 1) as f64,
                ..globe
            },
            first_column: 0,
            first_row,
            columns,
            rows,
            values,
        })
    }

    fn open_cog(&self, url: &str) -> Result<Option<CogReader<RemoteCog>>, TileFailure> {
        open_cog(&self.ranges, url)
    }
}

fn read_coarse_band(
    reader: &CogReader<RemoteCog>,
    url: &str,
    band: CoarseBand,
    level: usize,
    [first_column, first_row, columns, rows]: [usize; 4],
) -> Result<Vec<f64>, TileFailure> {
    let read = reader
        .read_window_bands(level, first_column, first_row, columns, rows)
        .map_err(|e| unavailable(format!("{url} could not be read: {e}")))?;
    if read.bands().len() != CoarseBand::COUNT {
        return Err(unavailable(format!(
            "{url} has {} bands and not the {} that {BUILD_COMMAND} writes",
            read.bands().len(),
            CoarseBand::COUNT
        )));
    }
    let samples = read.bands()[band as usize].data();
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(unavailable(format!("{url} has samples with no value")));
    }
    Ok(match band {
        CoarseBand::Surface | CoarseBand::Floor => samples.to_vec(),
        CoarseBand::Water => samples
            .iter()
            .map(|percent| percent / WATER_PERCENT_FULL)
            .collect(),
    })
}

fn largest_divisor_up_to(count: usize, most: f64) -> usize {
    (1..=(most as usize).max(1))
        .rev()
        .find(|divisor| count.is_multiple_of(*divisor))
        .expect("one divides every count")
}

pub(crate) fn sample_window(
    reader: &CogReader<RemoteCog>,
    url: &str,
    overlap: [f64; 4],
    spacing: f64,
    value_of_sample: impl Fn(f64) -> f64,
) -> Result<CellWindow, TileFailure> {
    let level = coarsest_level_as_fine_as(reader, spacing);
    let pixels = PointGrid::of_level(reader, url, level)?;
    let (width, height) = (reader.levels()[level].width, reader.levels()[level].height);
    // glo-30 overviews stop at 8 arc-seconds and level 7 steps 79, so one pixel per vertex would skip most of the ground
    let across = largest_divisor_up_to(width, spacing / pixels.step_x);
    let down = largest_divisor_up_to(height, spacing / pixels.step_y);
    let grid = pixels.averaged(across, down);

    let [west, south, east, north] = overlap;
    let first_column = grid.column(west).floor() as usize;
    let last_column = grid.column(east).ceil() as usize;
    let first_row = grid.row(north).floor() as usize;
    let last_row = grid.row(south).ceil() as usize;
    let (columns, rows) = (last_column - first_column + 1, last_row - first_row + 1);
    let samples = reader
        .read_window(
            level,
            first_column * across,
            first_row * down,
            columns * across,
            rows * down,
        )
        .map_err(|e| unavailable(format!("{url} could not be read: {e}")))?
        .into_data();
    let mut values = vec![0.0; columns * rows];
    for (at, sample) in samples.into_iter().enumerate() {
        if !sample.is_finite() {
            return Err(unavailable(format!("{url} has samples with no value")));
        }
        let column = at % (columns * across) / across;
        let row = at / (columns * across) / down;
        values[row * columns + column] += value_of_sample(sample) / (across * down) as f64;
    }
    Ok(CellWindow {
        grid,
        first_column,
        first_row,
        columns,
        rows,
        values,
    })
}

pub(crate) fn open_cog(
    ranges: &Arc<Mutex<RangeCache>>,
    url: &str,
) -> Result<Option<CogReader<RemoteCog>>, TileFailure> {
    let unreadable = |e: TerranoError| unavailable(format!("{url} could not be read: {e}"));
    let Some(header) = cached_header(ranges, url).map_err(unreadable)? else {
        return Ok(None);
    };
    let cog = RemoteCog {
        url: url.to_string(),
        header,
        ranges: Arc::clone(ranges),
    };
    CogReader::open(cog).map(Some).map_err(unreadable)
}

fn cell_latitude(latitude: f64) -> i32 {
    // copernicus cells start their rows at the north edge, so a whole-degree latitude is the first row of the cell south of it
    ((latitude - CELL_EDGE_TOLERANCE_DEGREES).ceil() as i32 - 1).clamp(-90, 89)
}

fn cell_longitude(longitude: f64) -> i32 {
    (longitude + CELL_EDGE_TOLERANCE_DEGREES).floor() as i32
}

fn on_the_first_turn(longitude: f64) -> f64 {
    if longitude >= 180.0 - CELL_EDGE_TOLERANCE_DEGREES {
        longitude - 360.0
    } else if longitude < -180.0 - CELL_EDGE_TOLERANCE_DEGREES {
        longitude + 360.0
    } else {
        longitude
    }
}

struct CopernicusCells {
    cells: Vec<DemCell>,
    value_without_cell: f64,
}

impl CopernicusCells {
    fn value(&self, latitude: f64, longitude: f64) -> f64 {
        let longitude = on_the_first_turn(longitude);
        let (wanted_latitude, wanted_longitude) =
            (cell_latitude(latitude), cell_longitude(longitude));
        let cell = self
            .cells
            .iter()
            .find(|cell| cell.latitude == wanted_latitude && cell.longitude == wanted_longitude)
            .expect("every cell under the tile is read before it is sampled");
        cell.window
            .as_ref()
            .map_or(self.value_without_cell, |window| {
                window.value(latitude, longitude)
            })
    }
}

struct DemCell {
    latitude: i32,
    longitude: i32,
    window: Option<CellWindow>,
}

pub(crate) struct CellWindow {
    grid: PointGrid,
    first_column: usize,
    first_row: usize,
    columns: usize,
    rows: usize,
    values: Vec<f64>,
}

impl CellWindow {
    pub(crate) fn nearest_value(&self, latitude: f64, longitude: f64) -> f64 {
        let column = self.grid.column(longitude).round() as usize - self.first_column;
        let row = self.grid.row(latitude).round() as usize - self.first_row;
        self.values[row * self.columns + column]
    }

    fn value(&self, latitude: f64, longitude: f64) -> f64 {
        let column = self.grid.column(longitude) - self.first_column as f64;
        let row = self.grid.row(latitude) - self.first_row as f64;
        let (left, top) = (column.floor() as usize, row.floor() as usize);
        let right = (left + 1).min(self.columns - 1);
        let bottom = (top + 1).min(self.rows - 1);
        let at = |x: usize, y: usize| self.values[y * self.columns + x];
        bilinear(
            [
                at(left, top),
                at(right, top),
                at(left, bottom),
                at(right, bottom),
            ],
            column - left as f64,
            row - top as f64,
        )
    }
}

fn bilinear(
    [top_left, top_right, bottom_left, bottom_right]: [f64; 4],
    across: f64,
    down: f64,
) -> f64 {
    top_left * (1.0 - across) * (1.0 - down)
        + top_right * across * (1.0 - down)
        + bottom_left * (1.0 - across) * down
        + bottom_right * across * down
}

struct PointGrid {
    first_x: f64,
    first_y: f64,
    step_x: f64,
    step_y: f64,
    last_column: f64,
    last_row: f64,
}

impl PointGrid {
    fn of_level<R: RangeRead>(
        reader: &CogReader<R>,
        url: &str,
        level: usize,
    ) -> Result<PointGrid, TileFailure> {
        let meta = reader
            .meta()
            .map_err(|e| unavailable(format!("{url} could not be read: {e}")))?;
        let this = &reader.levels()[level];
        let (step_x, step_y) = (this.pixel_width, this.pixel_height);
        // terrano moves pixel-is-point tiepoints to the corner of the north-west pixel
        let west_edge = meta.origin_x;
        let north_edge = meta.origin_y;
        Ok(PointGrid {
            first_x: west_edge + step_x / 2.0,
            first_y: north_edge - step_y / 2.0,
            step_x,
            step_y,
            last_column: (this.width - 1) as f64,
            last_row: (this.height - 1) as f64,
        })
    }

    fn averaged(&self, across: usize, down: usize) -> PointGrid {
        let (across, down) = (across as f64, down as f64);
        PointGrid {
            first_x: self.first_x + (across - 1.0) / 2.0 * self.step_x,
            first_y: self.first_y - (down - 1.0) / 2.0 * self.step_y,
            step_x: self.step_x * across,
            step_y: self.step_y * down,
            last_column: (self.last_column + 1.0) / across - 1.0,
            last_row: (self.last_row + 1.0) / down - 1.0,
        }
    }

    fn column(&self, longitude: f64) -> f64 {
        ((longitude - self.first_x) / self.step_x).clamp(0.0, self.last_column)
    }

    fn row(&self, latitude: f64) -> f64 {
        ((self.first_y - latitude) / self.step_y).clamp(0.0, self.last_row)
    }
}

fn require_globe<R: RangeRead>(reader: &CogReader<R>, url: &str) -> Result<(), TileFailure> {
    let level = &reader.levels()[0];
    let grid = PointGrid::of_level(reader, url, 0)?;
    let is_near = |a: f64, b: f64| (a - b).abs() < GLOBE_TOLERANCE_DEGREES;
    let height = level.height as f64 * grid.step_y;
    let has_samples_on_poles = is_near(grid.first_y, 90.0) && is_near(height - grid.step_y, 180.0);
    let has_edges_on_poles =
        is_near(grid.first_y + grid.step_y / 2.0, 90.0) && is_near(height, 180.0);
    let covers_globe = is_near(level.width as f64 * grid.step_x, 360.0)
        && (has_samples_on_poles || has_edges_on_poles);
    if covers_globe {
        Ok(())
    } else {
        Err(unavailable(format!(
            "{url} does not cover the globe from pole to pole and all the way round"
        )))
    }
}

struct Geoid {
    grid: PointGrid,
    width: usize,
    height: usize,
    undulations: Vec<f64>,
}

impl Geoid {
    fn read(reader: &CogReader<RemoteCog>, url: &str) -> Result<Geoid, TileFailure> {
        let level = &reader.levels()[0];
        let (width, height) = (level.width, level.height);
        if width * height > MAX_GEOID_SAMPLES {
            return Err(unavailable(format!(
                "{url} holds {width}x{height} undulations, more than the {MAX_GEOID_SAMPLES} kept in memory, use a coarser grid such as EGM96 at 15 minutes"
            )));
        }
        require_globe(reader, url)?;
        let grid = PointGrid::of_level(reader, url, 0)?;
        let undulations = reader
            .read_window(0, 0, 0, width, height)
            .map_err(|e| unavailable(format!("{url} could not be read: {e}")))?
            .into_data();
        if undulations.iter().any(|undulation| !undulation.is_finite()) {
            return Err(unavailable(format!("{url} has samples with no undulation")));
        }
        Ok(Geoid {
            grid,
            width,
            height,
            undulations,
        })
    }

    fn undulation(&self, latitude: f64, longitude: f64) -> f64 {
        let column =
            ((longitude - self.grid.first_x) / self.grid.step_x).rem_euclid(self.width as f64);
        let row = self.grid.row(latitude);
        let (left, top) = (column.floor() as usize % self.width, row.floor() as usize);
        let right = (left + 1) % self.width;
        let bottom = (top + 1).min(self.height - 1);
        let at = |x: usize, y: usize| self.undulations[y * self.width + x];
        bilinear(
            [
                at(left, top),
                at(right, top),
                at(left, bottom),
                at(right, bottom),
            ],
            column - column.floor(),
            row - top as f64,
        )
    }
}

pub(crate) struct RemoteCog {
    url: String,
    header: Arc<Vec<u8>>,
    ranges: Arc<Mutex<RangeCache>>,
}

impl RangeRead for RemoteCog {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>, TerranoError> {
        Ok(self.read_ranges(&[(offset, len)])?.remove(0))
    }

    fn read_ranges(&self, ranges: &[(u64, u64)]) -> Result<Vec<Vec<u8>>, TerranoError> {
        let in_header = |&(offset, len): &(u64, u64)| offset + len <= self.header.len() as u64;
        let past_header: Vec<(u64, u64)> = ranges
            .iter()
            .copied()
            .filter(|range| !in_header(range))
            .collect();
        let mut fetched = cached_ranges(&self.ranges, &self.url, &past_header)?.into_iter();
        Ok(ranges
            .iter()
            .map(|range| {
                if in_header(range) {
                    let (offset, len) = (range.0 as usize, range.1 as usize);
                    self.header[offset..offset + len].to_vec()
                } else {
                    fetched
                        .next()
                        .expect("one fetched range for every range past the header")
                }
            })
            .collect())
    }
}

type RangeKey = (String, u64, u64);

struct CachedRange {
    bytes: Arc<Vec<u8>>,
    last_used: u64,
}

#[derive(Default)]
pub(crate) struct RangeCache {
    entries: HashMap<RangeKey, CachedRange>,
    total_bytes: usize,
    tick: u64,
}

impl RangeCache {
    fn get(&mut self, key: &RangeKey) -> Option<Arc<Vec<u8>>> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(Arc::clone(&entry.bytes))
    }

    fn insert(&mut self, key: RangeKey, bytes: Arc<Vec<u8>>) {
        self.tick += 1;
        self.total_bytes += bytes.len();
        let entry = CachedRange {
            bytes,
            last_used: self.tick,
        };
        if let Some(replaced) = self.entries.insert(key, entry) {
            self.total_bytes -= replaced.bytes.len();
        }
        while self.total_bytes > RANGE_CACHE_BYTES {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else {
                break;
            };
            let removed = self
                .entries
                .remove(&oldest)
                .expect("the oldest key was just found");
            self.total_bytes -= removed.bytes.len();
        }
    }
}

fn cached_header(
    cache: &Mutex<RangeCache>,
    url: &str,
) -> Result<Option<Arc<Vec<u8>>>, TerranoError> {
    let key = (url.to_string(), 0, HEADER_BYTES);
    if let Some(header) = lock(cache).get(&key) {
        return Ok(Some(header));
    }
    let Some(header) = fetch_range(url, 0, HEADER_BYTES)? else {
        return Ok(None);
    };
    let header = Arc::new(header);
    lock(cache).insert(key, Arc::clone(&header));
    Ok(Some(header))
}

fn cached_ranges(
    cache: &Mutex<RangeCache>,
    url: &str,
    wanted: &[(u64, u64)],
) -> Result<Vec<Vec<u8>>, TerranoError> {
    let mut found: Vec<Option<Arc<Vec<u8>>>> = {
        let mut cached = lock(cache);
        wanted
            .iter()
            .map(|&(offset, len)| cached.get(&(url.to_string(), offset, len)))
            .collect()
    };
    let mut missing: Vec<usize> = (0..wanted.len())
        .filter(|&index| found[index].is_none())
        .collect();
    missing.sort_by_key(|&index| wanted[index].0);

    let end_of = |index: usize| wanted[index].0 + wanted[index].1;
    let mut runs: Vec<Vec<usize>> = Vec::new();
    for index in missing {
        match runs.last_mut() {
            Some(run)
                if wanted[index].0
                    <= run
                        .iter()
                        .map(|&member| end_of(member))
                        .max()
                        .expect("a run holds at least one range")
                        + MERGE_GAP_BYTES =>
            {
                run.push(index)
            }
            _ => runs.push(vec![index]),
        }
    }

    for run in runs {
        let start = wanted[run[0]].0;
        let end = run
            .iter()
            .map(|&member| end_of(member))
            .max()
            .expect("a run holds at least one range");
        let fetched = fetch_range(url, start, end - start)?.ok_or_else(|| {
            TerranoError::Format(format!("{url}: answered 404 to a read past its header"))
        })?;
        if fetched.len() as u64 != end - start {
            return Err(TerranoError::Format(format!(
                "{url}: answered {} bytes for a range of {}",
                fetched.len(),
                end - start
            )));
        }
        let mut cached = lock(cache);
        for index in run {
            let (offset, len) = wanted[index];
            let at = (offset - start) as usize;
            let piece = Arc::new(fetched[at..at + len as usize].to_vec());
            cached.insert((url.to_string(), offset, len), Arc::clone(&piece));
            found[index] = Some(piece);
        }
    }

    Ok(found
        .into_iter()
        .map(|piece| piece.expect("every range is cached or fetched").to_vec())
        .collect())
}

fn read_file_range(path: &str, offset: u64, len: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

const RETRY_PAUSE: Duration = Duration::from_millis(500);

fn fetch_range(url: &str, offset: u64, len: u64) -> Result<Option<Vec<u8>>, TerranoError> {
    let failed = |detail: String| TerranoError::Format(format!("{url}: {detail}"));
    if let Some(path) = url.strip_prefix("file://") {
        return read_file_range(path, offset, len).map_err(|e| failed(e.to_string()));
    }
    match request_range(url, offset, len) {
        Err(RangeFailure::Passing(detail)) => {
            tracing::warn!("reading {url} again after {detail}");
            std::thread::sleep(RETRY_PAUSE);
            request_range(url, offset, len)
        }
        outcome => outcome,
    }
    .map_err(|failure| match failure {
        RangeFailure::Passing(detail) | RangeFailure::Lasting(detail) => failed(detail),
    })
}

enum RangeFailure {
    Passing(String),
    Lasting(String),
}

impl From<reqwest::Error> for RangeFailure {
    fn from(error: reqwest::Error) -> Self {
        if error.is_builder() || error.is_redirect() {
            RangeFailure::Lasting(error.to_string())
        } else {
            RangeFailure::Passing(error.to_string())
        }
    }
}

const RANGE_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn blocking_http_client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .user_agent(concat!("tiletopia/", env!("CARGO_PKG_VERSION")))
            .timeout(RANGE_TIMEOUT)
            .build()
            .expect("rustls http client")
    })
}

fn request_range(url: &str, offset: u64, len: u64) -> Result<Option<Vec<u8>>, RangeFailure> {
    let last = offset + len - 1;
    let response = blocking_http_client()
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={offset}-{last}"))
        .send()?;
    let status = response.status();
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(RangeFailure::Passing(format!("answered {status}")));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(RangeFailure::Lasting(format!(
            "answered {status} to a range request, reading a COG needs a host that honours Range"
        )));
    }
    let bytes = response.bytes()?.to_vec();
    // http answers a range running past the end of a file with the bytes up to the end
    if bytes.is_empty() || bytes.len() as u64 > len {
        return Err(RangeFailure::Lasting(format!(
            "answered {} bytes for a range of {len}",
            bytes.len()
        )));
    }
    Ok(Some(bytes))
}
