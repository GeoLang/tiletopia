//! Elevation lookups over the DEM data this server holds.
//!
//! Two stores, read in this order: grids loaded into [`DemStore`], then the
//! one-degree tiles staged under `<data-dir>/dem/`, and behind those the SRTM
//! cache. Every elevation route, the terrain meshes and the analysis endpoints
//! read the same two, so a point, a profile and a hillshade of the same ground
//! agree.
//!
//! Nothing is invented. A query no DEM covers answers
//! [`ElevationGap::NoCoverage`] naming the location, and a tile that should be
//! there but cannot be read answers [`ElevationGap::Unreadable`].

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures::future::BoxFuture;
use geoplumb::RasterBands;
use geoplumb::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use geoplumb::chunk::{Chunk, RasterChunk};
use geoplumb::element::Source;
use geoplumb::window::{Bbox, GridSpec, WindowReq};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use terrano_core::{SampleGrid, TypedBand};
use tiletopia_terrain::dem_cache::{DemCache, srtm_tile_name};
use tiletopia_terrain::global_dem::{BetweenSamples, DemTile, required_dem_tiles};

use crate::users::to_hex;

/// Metres per degree of latitude, and per degree of longitude at the equator.
pub const METERS_PER_DEG_LAT: f64 = 111_320.0;

// infrastructure sizes the tiletopia task at 1024 MiB
pub(crate) const TASK_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;
pub(crate) const CONCURRENT_BUILDS: usize = 2;
// one job at this budget fits beside two builds, each a third of the task
pub(crate) const BUILD_BUDGET_BYTES: u64 = TASK_MEMORY_BYTES / 3;
pub(crate) const JOB_BUDGET_BYTES: u64 = TASK_MEMORY_BYTES / 3;
const SRTM1_SAMPLES: u64 = 3601 * 3601;
// every fetched tile stays in memory as f32 samples until the caller is done
const SRTM_KEPT_BYTES_PER_TILE: u64 = SRTM1_SAMPLES * 4;
// one tile at a time is decoded through its raw i16 bytes and an f64 heightmap
const SRTM_DECODE_BYTES: u64 = SRTM1_SAMPLES * (2 + 8);

/// Ladder anchor when no grid is loaded: one arc-second, the spacing of the
/// SRTM tiles the store falls back to.
pub(crate) const SRTM_RESOLUTION_DEG: f64 = 1.0 / 3600.0;

fn srtm_build_bytes(tiles: usize) -> u64 {
    SRTM_KEPT_BYTES_PER_TILE * tiles as u64 + SRTM_DECODE_BYTES
}

/// Nodata value the staged `.bin` and HGT tiles carry.
const DEM_NODATA: f32 = -9999.0;

/// Elevation at a single point.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElevationPoint {
    pub latitude: f64,
    pub longitude: f64,
    pub elevation_m: f64,
    /// Sample spacing of the DEM the value came from, in metres.
    pub resolution_m: f64,
    pub source: ElevationSource,
}

/// Elevation profile along a path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElevationProfile {
    pub points: Vec<ElevationPoint>,
    pub total_distance_m: f64,
    pub elevation_gain_m: f64,
    pub elevation_loss_m: f64,
    pub min_elevation_m: f64,
    pub max_elevation_m: f64,
}

/// Which store an elevation came from.
///
/// Only what the server can actually serve: a grid or staged file an operator
/// put on disk, or a tile downloaded from the SRTM bucket.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum ElevationSource {
    Srtm30m,
    LocalDem,
}

/// Why a DEM query has no answer.
#[derive(Debug, Clone, PartialEq)]
pub enum ElevationGap {
    /// No loaded grid, no staged tile and no cached tile covers the query.
    NoCoverage(String),
    /// The DEM this query needs could not be read or fetched.
    Unreadable(String),
    TooFar(String),
}

impl ElevationGap {
    pub fn message(&self) -> &str {
        match self {
            ElevationGap::NoCoverage(message)
            | ElevationGap::Unreadable(message)
            | ElevationGap::TooFar(message) => message,
        }
    }
}

impl IntoResponse for ElevationGap {
    fn into_response(self) -> Response {
        match self {
            ElevationGap::NoCoverage(message) => (StatusCode::NOT_FOUND, message).into_response(),
            ElevationGap::TooFar(message) => (StatusCode::BAD_REQUEST, message).into_response(),
            ElevationGap::Unreadable(message) => {
                tracing::warn!("elevation refused: {message}");
                (StatusCode::SERVICE_UNAVAILABLE, message).into_response()
            }
        }
    }
}

/// The one message for a query no DEM covers.
fn no_coverage(latitude: f64, longitude: f64) -> ElevationGap {
    ElevationGap::NoCoverage(format!(
        "no elevation data staged for this location ({latitude}, {longitude})"
    ))
}

/// A loaded DEM grid for elevation lookups.
pub struct DemGrid {
    pub bounds: [f64; 4], // [west, south, east, north]
    pub width: usize,
    pub height: usize,
    pub cell_size_x: f64,
    pub cell_size_y: f64,
    pub elevations: Vec<f64>, // row-major, [height][width]
    pub nodata: f64,
}

impl DemGrid {
    /// Bilinear interpolation at (lat, lon).
    pub fn sample(&self, lat: f64, lon: f64) -> Option<f64> {
        let col_f = (lon - self.bounds[0]) / self.cell_size_x;
        let row_f = (self.bounds[3] - lat) / self.cell_size_y; // north-down

        if col_f < 0.0 || row_f < 0.0 {
            return None;
        }

        let col0 = col_f.floor() as usize;
        let row0 = row_f.floor() as usize;
        if col0 + 1 >= self.width || row0 + 1 >= self.height {
            return None;
        }

        let fx = col_f - col0 as f64;
        let fy = row_f - row0 as f64;

        let v00 = self.elevations[row0 * self.width + col0];
        let v10 = self.elevations[row0 * self.width + col0 + 1];
        let v01 = self.elevations[(row0 + 1) * self.width + col0];
        let v11 = self.elevations[(row0 + 1) * self.width + col0 + 1];

        // Skip nodata cells
        for v in [v00, v10, v01, v11] {
            if (v - self.nodata).abs() < 1e-10 {
                return None;
            }
        }

        let val = v00 * (1.0 - fx) * (1.0 - fy)
            + v10 * fx * (1.0 - fy)
            + v01 * (1.0 - fx) * fy
            + v11 * fx * fy;
        Some(val)
    }

    /// Sample spacing in metres, the coarser of the two axes.
    fn resolution_m(&self) -> f64 {
        self.cell_size_x.max(self.cell_size_y) * METERS_PER_DEG_LAT
    }
}

/// Store of loaded DEM grids for elevation lookup.
pub struct DemStore {
    grids: Vec<DemGrid>,
    build_slots: Arc<Semaphore>,
}

impl Default for DemStore {
    fn default() -> Self {
        Self::new()
    }
}

impl DemStore {
    pub fn new() -> Self {
        Self {
            grids: Vec::new(),
            build_slots: Arc::new(Semaphore::new(CONCURRENT_BUILDS)),
        }
    }

    pub async fn build_slot(&self) -> OwnedSemaphorePermit {
        Arc::clone(&self.build_slots)
            .acquire_owned()
            .await
            .expect("the build semaphore is never closed")
    }

    pub fn grids(&self) -> &[DemGrid] {
        &self.grids
    }

    pub fn add_grid(&mut self, grid: DemGrid) {
        self.grids.push(grid);
    }

    /// The best-resolution grid loaded, whatever it covers. Callers that need a
    /// grid to anchor a pixel ladder on use this; point lookups go through
    /// `find_grid`, which also checks coverage.
    pub fn finest_grid(&self) -> Option<&DemGrid> {
        self.grids.iter().min_by(|a, b| {
            let res_a = a.cell_size_x * a.cell_size_y;
            let res_b = b.cell_size_x * b.cell_size_y;
            res_a.partial_cmp(&res_b).unwrap()
        })
    }

    /// Find the grid containing this point, preferring the best (smallest cell) resolution.
    fn find_grid(&self, lat: f64, lon: f64) -> Option<&DemGrid> {
        self.grids
            .iter()
            .filter(|g| {
                lon >= g.bounds[0] && lon <= g.bounds[2] && lat >= g.bounds[1] && lat <= g.bounds[3]
            })
            .min_by(|a, b| {
                let res_a = a.cell_size_x * a.cell_size_y;
                let res_b = b.cell_size_x * b.cell_size_y;
                res_a.partial_cmp(&res_b).unwrap()
            })
    }
}

const SRTM_DIRECTORY: &str = "dem_cache";

// a first profile downloads up to 25 MB for each cell
const MOST_PROFILE_CELLS: usize = 16;

async fn fetched_srtm_tile(cache: &DemCache, lat: i32, lon: i32) -> Result<PathBuf, ElevationGap> {
    cache.get_srtm_tile(lat, lon).await.map_err(|e| {
        let name = srtm_tile_name(lat, lon);
        ElevationGap::Unreadable(format!("SRTM tile {name} could not be fetched: {e}"))
    })
}

async fn off_the_async_threads<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, ElevationGap> + Send + 'static,
) -> Result<T, ElevationGap> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|error| ElevationGap::Unreadable(format!("reading a DEM file stopped: {error}")))?
}

/// The DEM stores the server reads, in the order it reads them.
///
/// Cheap to clone, so an analysis engine can hold one for as long as it lives
/// rather than borrowing the application state.
#[derive(Clone)]
pub struct ElevationSources {
    grids: Arc<DemStore>,
    data_dir: PathBuf,
    /// Where the SRTM fallback downloads from. Empty turns the fallback off, so
    /// an air-gapped server answers no coverage instead of a fetch failure.
    srtm_base_url: String,
}

impl ElevationSources {
    pub fn new(grids: Arc<DemStore>, data_dir: PathBuf, srtm_base_url: String) -> Self {
        ElevationSources {
            grids,
            data_dir,
            srtm_base_url,
        }
    }

    /// The loaded grids, for callers that anchor a resolution ladder on one.
    pub fn grids(&self) -> &Arc<DemStore> {
        &self.grids
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn srtm_base_url(&self) -> &str {
        &self.srtm_base_url
    }

    /// Elevation over `bounds`, resolved once so a whole raster can then be
    /// sampled from memory.
    pub async fn field(&self, bounds: [f64; 4]) -> Result<ElevationField, ElevationGap> {
        Ok(ElevationField {
            grids: Arc::clone(&self.grids),
            coverage: self.dem_tiles(bounds).await?,
        })
    }

    pub async fn profile(&self, path: &[[f64; 2]]) -> Result<ElevationProfile, ElevationGap> {
        let is_on_a_border =
            |&stop: &usize| path[stop].iter().any(|degrees| degrees.fract() == 0.0);
        let mut stops: Vec<usize> = (0..path.len()).collect();
        stops.sort_by_key(is_on_a_border);
        let mut stops_by_cell: BTreeMap<[i32; 2], Vec<usize>> = BTreeMap::new();
        for stop in stops {
            let point = path[stop];
            // two DEM files have the heights of their common border, and only one of them may be there
            let known = stops_by_cell.keys().copied().find(|cell| {
                (0..2).all(|axis| (0.0..=1.0).contains(&(point[axis] - f64::from(cell[axis]))))
            });
            // the easternmost and northernmost cells end at 180 and 90 degrees
            let cell = known.unwrap_or([
                (point[0].floor() as i32).min(179),
                (point[1].floor() as i32).min(89),
            ]);
            stops_by_cell.entry(cell).or_default().push(stop);
        }
        if stops_by_cell.len() > MOST_PROFILE_CELLS {
            return Err(ElevationGap::TooFar(format!(
                "the line crosses {} cells of one degree, and {MOST_PROFILE_CELLS} is the most: send a shorter one",
                stops_by_cell.len()
            )));
        }
        let mut points: Vec<Option<ElevationPoint>> = vec![None; path.len()];
        for ([west, south], stops) in stops_by_cell {
            let [longitude, latitude] = [f64::from(west) + 0.5, f64::from(south) + 0.5];
            let field = self
                .field([longitude, latitude, longitude, latitude])
                .await?;
            for stop in stops {
                let [longitude, latitude] = path[stop];
                points[stop] = Some(field.point(latitude, longitude)?);
            }
        }
        Ok(ElevationProfile::of(points.into_iter().flatten().collect()))
    }

    /// One-degree DEM tiles covering `bounds`: the staged file of a cell, else
    /// its SRTM tile. A cell with no staged file has no tile when the area is
    /// too wide to fetch, or when the SRTM fallback is off.
    ///
    /// A tile the fetch reaches for but cannot get is an error, not a gap:
    /// skadi covers the whole globe, ocean and poles included, so an
    /// unreachable tile means upstream trouble rather than no data there.
    /// Dropping it would render as sea level, which looks like terrain that is
    /// simply flat.
    pub async fn dem_tiles(&self, bounds: [f64; 4]) -> Result<DemCoverage, ElevationGap> {
        let bounds = whole_degrees(bounds);
        let sources = self.clone();
        let mut tiles = off_the_async_threads(move || sources.staged_tiles(bounds)).await?;
        let staged_count = tiles.len();
        if self.srtm_base_url.is_empty() {
            return Ok(DemCoverage {
                tiles,
                staged_count,
                _srtm_build_slot: None,
            });
        }

        let cache = self.srtm_cache();
        let mut to_fetch = srtm_tiles_to_fetch(bounds);
        to_fetch.retain(|&(lat, lon)| !self.staged_path(lat, lon).exists());
        let mut fetched = Vec::new();
        for (lat, lon) in to_fetch {
            let hgt_path = fetched_srtm_tile(&cache, lat, lon).await?;
            fetched.push((lat, lon, srtm_tile_name(lat, lon), hgt_path));
        }
        let srtm_build_slot = if fetched.is_empty() {
            None
        } else {
            Some(self.grids.build_slot().await)
        };
        for (lat, lon, name, hgt_path) in fetched {
            let read = move || {
                dem_tile_from_hgt(&hgt_path, lat, lon).map_err(|e| {
                    ElevationGap::Unreadable(format!("SRTM tile {name} is unusable: {e}"))
                })
            };
            tiles.push(off_the_async_threads(read).await?);
        }
        Ok(DemCoverage {
            tiles,
            staged_count,
            _srtm_build_slot: srtm_build_slot,
        })
    }

    fn staged_path(&self, lat: i32, lon: i32) -> PathBuf {
        self.data_dir.join(DemFile::staged(lat, lon).name())
    }

    fn srtm_cache(&self) -> DemCache {
        DemCache::new(
            self.data_dir.join(SRTM_DIRECTORY),
            self.srtm_base_url.clone(),
        )
    }

    pub(crate) fn dem_files(&self, area: &Bbox) -> Vec<DemFile> {
        let on_the_globe = [
            area.min_x.max(-180.0),
            area.min_y.max(-90.0),
            area.max_x.min(180.0),
            area.max_y.min(90.0),
        ];
        let (mut files, not_staged): (Vec<DemFile>, Vec<DemFile>) =
            required_dem_tiles(on_the_globe)
                .into_iter()
                .map(|(south, west)| DemFile::staged(south, west))
                .partition(|file| file.is_on_disk(&self.data_dir));
        if !self.srtm_base_url.is_empty() {
            files.extend(not_staged.into_iter().map(|file| DemFile {
                format: DemFileFormat::Srtm,
                ..file
            }));
        }
        files
    }

    pub(crate) async fn download(&self, file: &DemFile) -> Result<(), ElevationGap> {
        fetched_srtm_tile(&self.srtm_cache(), file.south, file.west)
            .await
            .map(drop)
    }

    /// DEM tiles for these bounds that are already on disk under `dem/`.
    fn staged_tiles(&self, bounds: [f64; 4]) -> Result<Vec<DemTile>, ElevationGap> {
        required_dem_tiles(bounds)
            .into_iter()
            .map(|(lat, lon)| (self.staged_path(lat, lon), lat, lon))
            .filter(|(path, _, _)| path.exists())
            .map(|(path, lat, lon)| {
                staged_tile_from_file(&path, lat, lon).map_err(|e| {
                    ElevationGap::Unreadable(format!(
                        "staged DEM tile dem/{lat}_{lon}.bin is unusable: {e}"
                    ))
                })
            })
            .collect()
    }
}

/// DEM tiles covering an area, the staged ones first.
pub struct DemCoverage {
    pub tiles: Vec<DemTile>,
    staged_count: usize,
    // held until the fetched tiles are dropped
    _srtm_build_slot: Option<OwnedSemaphorePermit>,
}

/// Elevation over one area, resolved once and then sampled per point.
pub struct ElevationField {
    grids: Arc<DemStore>,
    coverage: DemCoverage,
}

impl ElevationField {
    /// Elevation at one point, `None` where no DEM covers it.
    pub fn sample(&self, latitude: f64, longitude: f64) -> Option<ElevationPoint> {
        if let Some(grid) = self.grids.find_grid(latitude, longitude)
            && let Some(elevation_m) = grid.sample(latitude, longitude)
        {
            return Some(ElevationPoint {
                latitude,
                longitude,
                elevation_m,
                resolution_m: grid.resolution_m(),
                source: ElevationSource::LocalDem,
            });
        }
        let mut tiles = self.coverage.tiles.iter().enumerate();
        tiles.find_map(|(index, tile)| {
            let elevation_m = tile.sample(latitude, longitude)? as f64;
            let is_staged = index < self.coverage.staged_count;
            Some(ElevationPoint {
                latitude,
                longitude,
                elevation_m,
                resolution_m: tile.resolution_deg() * METERS_PER_DEG_LAT,
                source: if is_staged {
                    ElevationSource::LocalDem
                } else {
                    ElevationSource::Srtm30m
                },
            })
        })
    }

    /// Elevation in metres at one point, `None` where no DEM covers it.
    pub fn elevation_at(&self, latitude: f64, longitude: f64) -> Option<f64> {
        self.sample(latitude, longitude).map(|p| p.elevation_m)
    }

    /// Elevation at one point, refusing the query when no DEM covers it.
    pub fn point(&self, latitude: f64, longitude: f64) -> Result<ElevationPoint, ElevationGap> {
        self.sample(latitude, longitude)
            .ok_or_else(|| no_coverage(latitude, longitude))
    }
}

impl ElevationProfile {
    fn of(points: Vec<ElevationPoint>) -> Self {
        let mut total_distance_m = 0.0;
        let mut elevation_gain_m = 0.0;
        let mut elevation_loss_m = 0.0;
        for step in points.windows(2) {
            let [previous, point] = [&step[0], &step[1]];
            total_distance_m += crate::terrain_api::haversine_distance_km(
                previous.latitude,
                previous.longitude,
                point.latitude,
                point.longitude,
            ) * 1000.0;
            let climb = point.elevation_m - previous.elevation_m;
            if climb > 0.0 {
                elevation_gain_m += climb;
            } else {
                elevation_loss_m += climb.abs();
            }
        }
        let heights = || points.iter().map(|point| point.elevation_m);
        ElevationProfile {
            min_elevation_m: heights().fold(f64::INFINITY, f64::min),
            max_elevation_m: heights().fold(f64::NEG_INFINITY, f64::max),
            total_distance_m,
            elevation_gain_m,
            elevation_loss_m,
            points,
        }
    }
}

/// Whether a coordinate names a point on the globe.
pub fn on_the_globe(longitude: f64, latitude: f64) -> bool {
    (-180.0..=180.0).contains(&longitude) && (-90.0..=90.0).contains(&latitude)
}

/// Snap a box out to whole degrees, at least one degree per axis: the DEM
/// stores hold one-degree tiles, and a box of no width names none of them.
fn whole_degrees(bounds: [f64; 4]) -> [f64; 4] {
    let [west, south, east, north] = bounds;
    let (west, south) = (west.floor(), south.floor());
    [
        west,
        south,
        east.ceil().max(west + 1.0),
        north.ceil().max(south + 1.0),
    ]
}

/// SRTM tiles to fetch for these bounds, empty when the area is too wide to
/// serve from upstream downloads.
pub(crate) fn srtm_tiles_to_fetch(bounds: [f64; 4]) -> Vec<(i32, i32)> {
    let required = tiletopia_terrain::dem_cache::required_srtm_tiles(
        bounds[0], bounds[1], bounds[2], bounds[3],
    );
    let build_bytes = srtm_build_bytes(required.len());
    if build_bytes > BUILD_BUDGET_BYTES {
        tracing::debug!(
            "area spans {} SRTM tiles needing {build_bytes} bytes, over the {BUILD_BUDGET_BYTES} byte build budget",
            required.len()
        );
        return Vec::new();
    }
    required
}

/// Read a cached HGT file into a DEM tile.
///
/// HGT rows run north-to-south, the opposite of the order [`DemTile`] samples,
/// so this must go through [`DemTile::from_north_up`]. Getting it wrong mirrors
/// every elevation about the tile's mid-latitude, which reads as plausible
/// terrain in the wrong place rather than as an error.
fn dem_tile_from_hgt(path: &Path, lat: i32, lon: i32) -> Result<DemTile, std::io::Error> {
    let hm = tiletopia_ingest::hgt_reader::read(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let elevations = hm.elevations.iter().map(|&e| e as f32).collect();
    DemTile::from_north_up(lat, lon, elevations, hm.width as u32, DEM_NODATA).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{}×{} is not a usable DEM grid", hm.width, hm.height),
        )
    })
}

fn staged_tile_from_file(path: &Path, lat: i32, lon: i32) -> std::io::Result<DemTile> {
    let file = OpenDemFile::open(DemFile::staged(lat, lon), path)?;
    file.rows(0, file.samples)
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum DemFileFormat {
    // little endian f32, the south row first
    Staged,
    // big endian i16, the north row first
    Srtm,
}

impl DemFileFormat {
    fn bytes_per_sample(self) -> u64 {
        match self {
            DemFileFormat::Staged => 4,
            DemFileFormat::Srtm => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct DemFile {
    south: i32,
    west: i32,
    format: DemFileFormat,
}

impl DemFile {
    fn staged(south: i32, west: i32) -> DemFile {
        DemFile {
            south,
            west,
            format: DemFileFormat::Staged,
        }
    }

    fn name(&self) -> PathBuf {
        let DemFile { south, west, .. } = *self;
        match self.format {
            DemFileFormat::Staged => PathBuf::from(format!("dem/{south}_{west}.bin")),
            DemFileFormat::Srtm => {
                Path::new(SRTM_DIRECTORY).join(format!("{}.hgt", srtm_tile_name(south, west)))
            }
        }
    }

    pub(crate) fn is_on_disk(&self, data_dir: &Path) -> bool {
        data_dir.join(self.name()).exists()
    }

    fn bbox(&self) -> Bbox {
        let (west, south) = (f64::from(self.west), f64::from(self.south));
        Bbox::new(west, south, west + 1.0, south + 1.0)
    }
}

struct OpenDemFile {
    cell: DemFile,
    file: File,
    samples: u32,
}

impl OpenDemFile {
    fn open(cell: DemFile, path: &Path) -> std::io::Result<OpenDemFile> {
        let file = File::open(path)?;
        let bytes = file.metadata()?.len();
        let samples = (bytes / cell.format.bytes_per_sample()).isqrt();
        if samples < 2 || samples * samples * cell.format.bytes_per_sample() != bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{bytes} bytes are not a square DEM grid"),
            ));
        }
        Ok(OpenDemFile {
            cell,
            file,
            samples: samples as u32,
        })
    }

    fn rows(&self, southmost_row: u32, rows: u32) -> std::io::Result<DemTile> {
        let first_stored_row = match self.cell.format {
            DemFileFormat::Staged => southmost_row,
            DemFileFormat::Srtm => self.samples - southmost_row - rows,
        };
        let row_bytes = u64::from(self.samples) * self.cell.format.bytes_per_sample();
        let mut bytes = vec![0; (u64::from(rows) * row_bytes) as usize];
        let mut file = &self.file;
        file.seek(SeekFrom::Start(u64::from(first_stored_row) * row_bytes))?;
        file.read_exact(&mut bytes)?;
        let elevations: Vec<f32> = match self.cell.format {
            DemFileFormat::Staged => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|sample| f32::from_le_bytes(*sample))
                .collect(),
            DemFileFormat::Srtm => bytes
                .chunks_exact(row_bytes as usize)
                .rev()
                .flat_map(|row| row.as_chunks::<2>().0)
                .map(|sample| match i16::from_be_bytes(*sample) {
                    i16::MIN => f32::NAN,
                    metres => f32::from(metres),
                })
                .collect(),
        };
        let DemFile { south, west, .. } = self.cell;
        Ok(DemTile::from_south_up_rows(
            south,
            west,
            elevations,
            southmost_row,
            self.samples,
            DEM_NODATA,
        )
        .expect("the rows are whole"))
    }

    fn rows_around(&self, latitude: f64) -> std::io::Result<DemTile> {
        let row = BetweenSamples::at(latitude - f64::from(self.cell.south), self.samples);
        self.rows(row.before, row.after - row.before + 1)
    }
}

struct CellCentres {
    window: WindowReq,
    columns: usize,
    rows: usize,
}

impl CellCentres {
    fn of(window: &WindowReq) -> CellCentres {
        let cells = |length: f64| (length / window.resolution).round().max(1.0) as usize;
        CellCentres {
            window: *window,
            columns: cells(window.bbox.width()),
            rows: cells(window.bbox.height()),
        }
    }

    fn latitude(&self, row: usize) -> f64 {
        self.window.bbox.max_y - (row as f64 + 0.5) * self.window.resolution
    }

    fn longitude(&self, column: usize) -> f64 {
        self.window.bbox.min_x + (column as f64 + 0.5) * self.window.resolution
    }

    fn chunk(&self, heights: Vec<f32>) -> RasterChunk {
        let WindowReq {
            bbox, resolution, ..
        } = self.window;
        let heights = SampleGrid::new(self.columns, self.rows, resolution, heights)
            .expect("one height for every cell");
        RasterChunk {
            bands: RasterBands::new(vec![TypedBand::F32(heights)]).expect("one band"),
            bbox,
            resolution,
            crs: Crs::wgs84(),
        }
    }
}

fn heights_of_files(
    data_dir: &Path,
    files: &[DemFile],
    centres: &CellCentres,
) -> Result<Vec<f32>, ElevationGap> {
    let mut heights = vec![f32::NAN; centres.columns * centres.rows];
    let touched = files
        .iter()
        .filter(|file| file.bbox().intersects(&centres.window.bbox));
    for cell in touched {
        let name = cell.name();
        let unreadable = |e: std::io::Error| {
            ElevationGap::Unreadable(format!("DEM file {}: {e}", name.display()))
        };
        let file = OpenDemFile::open(*cell, &data_dir.join(&name)).map_err(unreadable)?;
        let bbox = cell.bbox();
        for (row, heights) in heights.chunks_exact_mut(centres.columns).enumerate() {
            let latitude = centres.latitude(row);
            if !(bbox.min_y..=bbox.max_y).contains(&latitude) {
                continue;
            }
            // a whole SRTM tile takes 50 MiB, and a raster op reads a window on every processor
            let tile = file.rows_around(latitude).map_err(unreadable)?;
            for (column, height) in heights.iter_mut().enumerate() {
                if height.is_nan()
                    && let Some(metres) = tile.sample(latitude, centres.longitude(column))
                {
                    *height = metres;
                }
            }
        }
    }
    Ok(heights)
}

/// geoplumb source over the server's DEM stores: every pixel is an
/// [`ElevationField`] sample, so loaded grids, staged tiles and the SRTM cache
/// all serve, exactly as they do for the one-shot handlers.
pub(crate) struct DemSource {
    heights: Heights,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    extent: Bbox,
}

// ElevationSources::field resolves any window on the globe, and skadi's SRTM tiles cover the poles
const WHOLE_EARTH: Bbox = Bbox {
    min_x: -180.0,
    min_y: -90.0,
    max_x: 180.0,
    max_y: 90.0,
};

enum Heights {
    OfEveryStore(ElevationSources),
    OfFiles {
        data_dir: PathBuf,
        files: Vec<DemFile>,
        lowest_metres: Option<f64>,
    },
}

impl DemSource {
    /// The grid anchors the resolution ladder on the finest loaded DEM when
    /// there is one, so its cells land on ladder level 0 instead of between two
    /// levels. With no grid loaded it is a whole-world WGS84 grid at the SRTM
    /// spacing the store falls back to.
    pub(crate) fn new(elevation: ElevationSources) -> DemSource {
        let (origin_x, origin_y, base_resolution) = match elevation.grids().finest_grid() {
            Some(g) => (
                g.bounds[0],
                g.bounds[3],
                g.cell_size_x.min(g.cell_size_y).max(f64::MIN_POSITIVE),
            ),
            None => (-180.0, 90.0, SRTM_RESOLUTION_DEG),
        };
        DemSource {
            heights: Heights::OfEveryStore(elevation),
            origin_x,
            origin_y,
            base_resolution,
            extent: WHOLE_EARTH,
        }
    }

    pub(crate) fn of_files(data_dir: PathBuf, files: Vec<DemFile>) -> DemSource {
        DemSource {
            heights: Heights::OfFiles {
                data_dir,
                files,
                lowest_metres: None,
            },
            origin_x: -180.0,
            origin_y: 90.0,
            base_resolution: SRTM_RESOLUTION_DEG,
            extent: WHOLE_EARTH,
        }
    }

    // SRTM samples are on whole arc-seconds, and cells centred there read them without smoothing
    pub(crate) fn on_srtm_samples(
        data_dir: PathBuf,
        files: Vec<DemFile>,
        lowest_metres: Option<f64>,
    ) -> DemSource {
        let to_the_corner = SRTM_RESOLUTION_DEG / 2.0;
        DemSource {
            origin_x: WHOLE_EARTH.min_x - to_the_corner,
            origin_y: WHOLE_EARTH.max_y + to_the_corner,
            extent: WHOLE_EARTH.expand(to_the_corner),
            heights: Heights::OfFiles {
                data_dir,
                files,
                lowest_metres,
            },
            base_resolution: SRTM_RESOLUTION_DEG,
        }
    }
}

impl Source for DemSource {
    fn identity(&self) -> String {
        let elevation = match &self.heights {
            Heights::OfEveryStore(elevation) => elevation,
            Heights::OfFiles {
                data_dir,
                files,
                lowest_metres,
            } => {
                return format!(
                    "DemSource data_dir={data_dir:?} files={files:?} lowest_metres={lowest_metres:?}"
                );
            }
        };
        // the loaded grids never change after startup, so their cells stand
        // in for the content, and the srtm fallback is named by where it reads
        let mut digest = Sha256::new();
        let grids = elevation.grids().grids();
        for grid in grids {
            digest.update(
                format!(
                    "{:?} {} {} {:?} {:?} {:?}",
                    grid.bounds,
                    grid.width,
                    grid.height,
                    grid.cell_size_x,
                    grid.cell_size_y,
                    grid.nodata
                )
                .as_bytes(),
            );
            for v in &grid.elevations {
                digest.update(v.to_le_bytes());
            }
        }
        format!(
            "DemSource grids={} origin_x={:?} origin_y={:?} base_resolution={:?} srtm_dir={:?} srtm_base_url={:?} content={}",
            grids.len(),
            self.origin_x,
            self.origin_y,
            self.base_resolution,
            elevation.data_dir(),
            elevation.srtm_base_url(),
            to_hex(&digest.finalize())
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
            bands: SetField::one(1),
            crs: SetField::one(Crs::wgs84()),
            resolution: ResRange::at_least(self.base_resolution),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            base_resolution: self.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        Box::pin(async move {
            let unreadable = |gap: ElevationGap| geoplumb::Error::Source(gap.message().to_string());
            let centres = CellCentres::of(req);
            let elevation = match &self.heights {
                Heights::OfEveryStore(elevation) => elevation,
                Heights::OfFiles {
                    data_dir,
                    files,
                    lowest_metres,
                } => {
                    let (data_dir, files) = (data_dir.clone(), files.clone());
                    let lowest = lowest_metres.map(|metres| metres as f32);
                    return tokio::task::spawn_blocking(move || {
                        let mut heights = heights_of_files(&data_dir, &files, &centres)?;
                        if let Some(lowest) = lowest {
                            for height in heights.iter_mut().filter(|height| **height < lowest) {
                                *height = lowest;
                            }
                        }
                        Ok(Chunk::Raster(centres.chunk(heights)))
                    })
                    .await
                    .expect("reading DEM files panicked")
                    .map_err(unreadable);
                }
            };
            let bbox = req.bbox;
            let field = elevation
                .field([bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y])
                .await
                .map_err(unreadable)?;
            // ground without a DEM stays NaN, the chunk's nodata
            let heights = (0..centres.rows)
                .flat_map(|row| (0..centres.columns).map(move |column| (row, column)))
                .map(|(row, column)| {
                    let (latitude, longitude) = (centres.latitude(row), centres.longitude(column));
                    field
                        .elevation_at(latitude, longitude)
                        .map_or(f32::NAN, |metres| metres as f32)
                })
                .collect();
            Ok(Chunk::Raster(centres.chunk(heights)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DEM tile store rooted in a temp directory, cleaned up on drop.
    struct StagedDir {
        path: PathBuf,
    }

    impl StagedDir {
        fn new(name: &str) -> StagedDir {
            let path = std::env::temp_dir().join(format!("tiletopia_elevation_{name}"));
            std::fs::create_dir_all(path.join("dem")).unwrap();
            StagedDir { path }
        }

        /// Stage a one-degree tile whose elevation is `100 * (row + col)`, so a
        /// sample says which corner of the tile it came from.
        fn stage(&self, lat: i32, lon: i32, samples: usize) {
            let mut bytes = Vec::with_capacity(samples * samples * 4);
            for row in 0..samples {
                for col in 0..samples {
                    let elevation = 100.0 * (row + col) as f32;
                    bytes.extend_from_slice(&elevation.to_le_bytes());
                }
            }
            let path = self.path.join(format!("dem/{lat}_{lon}.bin"));
            std::fs::write(path, bytes).unwrap();
        }

        /// Sources over this directory with the SRTM fallback off, so a test
        /// never reaches the network.
        fn sources(&self) -> ElevationSources {
            ElevationSources::new(Arc::new(DemStore::new()), self.path.clone(), String::new())
        }
    }

    impl Drop for StagedDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.path).ok();
        }
    }

    #[tokio::test]
    async fn a_staged_tile_answers_with_its_own_source_and_resolution() {
        let dir = StagedDir::new("staged_point");
        dir.stage(43, 7, 3);
        let field = dir.sources().field([7.4, 43.7, 7.4, 43.7]).await.unwrap();

        // south-up rows: the tile's south-west corner is row 0, col 0
        let south_west = field.point(43.0, 7.0).unwrap();
        assert_eq!(south_west.elevation_m, 0.0);
        assert_eq!(field.point(44.0, 8.0).unwrap().elevation_m, 400.0);
        assert_eq!(south_west.source, ElevationSource::LocalDem);
        // 3 samples across a degree is a half-degree step
        assert!((south_west.resolution_m - METERS_PER_DEG_LAT / 2.0).abs() < 1.0);
    }

    #[tokio::test]
    async fn nothing_staged_is_an_explicit_gap_not_a_guess() {
        let dir = StagedDir::new("no_coverage");
        let field = dir.sources().field([7.4, 43.7, 7.4, 43.7]).await.unwrap();
        let Err(gap) = field.point(43.7, 7.4) else {
            panic!("an unstaged location has no elevation");
        };
        assert!(
            gap.message().contains("no elevation data staged"),
            "{gap:?}"
        );
        assert!(gap.message().contains("43.7"), "{gap:?}");
        assert!(field.sample(43.7, 7.4).is_none());
    }

    #[tokio::test]
    async fn heights_read_by_rows_are_those_of_the_elevation_routes() {
        let dir = StagedDir::new("rows");
        dir.stage(43, 7, 5);
        dir.stage(44, 7, 9);
        let cache = dir.path.join(SRTM_DIRECTORY);
        std::fs::create_dir_all(&cache).unwrap();
        let hgt = |first: i16| -> Vec<u8> {
            (0..7 * 7)
                .map(|index| {
                    if index == 17 {
                        i16::MIN
                    } else {
                        first + index * 13
                    }
                })
                .flat_map(i16::to_be_bytes)
                .collect()
        };
        std::fs::write(cache.join("N43E008.hgt"), hgt(100)).unwrap();
        std::fs::write(cache.join("N44E008.hgt"), hgt(-300)).unwrap();
        let unreachable = "http://127.0.0.1:9".to_string();
        let sources =
            ElevationSources::new(Arc::new(DemStore::new()), dir.path.clone(), unreachable);
        let window = WindowReq {
            bbox: Bbox::new(7.0, 43.0, 9.0, 45.0),
            resolution: 1.0 / 32.0,
            time: None,
        };
        let files = sources.dem_files(&window.bbox);
        assert_eq!(files.len(), 4);

        let field = sources.field([7.0, 43.0, 9.0, 45.0]).await.unwrap();
        let by_rows = DemSource::of_files(dir.path.clone(), files.clone());
        let chunk = by_rows.read(&window).await.unwrap().into_raster().unwrap();
        let heights = chunk.bands.band(0).unwrap().to_raster().unwrap();
        let centres = CellCentres::of(&window);
        let mut voids = 0;
        for (index, height) in heights.data().iter().enumerate() {
            let latitude = centres.latitude(index / centres.columns);
            let longitude = centres.longitude(index % centres.columns);
            match field.elevation_at(latitude, longitude) {
                Some(expected) => assert_eq!(*height, expected, "{latitude} {longitude}"),
                None => {
                    assert!(height.is_nan());
                    voids += 1;
                }
            }
        }
        assert!((1..300).contains(&voids), "{voids}");

        std::fs::remove_file(cache.join("N43E008.hgt")).unwrap();
        let error = by_rows.read(&window).await.unwrap_err().to_string();
        assert!(error.contains("N43E008.hgt"), "{error}");
        assert!(!error.contains(dir.path.to_str().unwrap()), "{error}");
    }

    #[tokio::test]
    async fn a_scene_reads_the_samples_of_the_terrain_and_no_mean_of_them() {
        let dir = StagedDir::new("samples");
        let cache = dir.path.join(SRTM_DIRECTORY);
        std::fs::create_dir_all(&cache).unwrap();
        // the north row first, a spike of 1000 m on the sample at row 3 and column 2, and a sea floor
        let height = |index: usize| match index {
            3 => -5000,
            10_805 => 1000,
            _ => 0,
        };
        let samples: Vec<u8> = (0..3601 * 3601)
            .map(height)
            .flat_map(i16::to_be_bytes)
            .collect();
        std::fs::write(cache.join("N43E008.hgt"), samples).unwrap();
        let unreachable = "http://127.0.0.1:9".to_string();
        let sources =
            ElevationSources::new(Arc::new(DemStore::new()), dir.path.clone(), unreachable);
        let files = sources.dem_files(&Bbox::new(8.1, 43.1, 8.2, 43.2));
        let terrain = DemSource::on_srtm_samples(dir.path.clone(), files, Some(-3.0));
        let grid = geoplumb::elements::sensor_heights::DemGrid::of_source(&terrain).unwrap();
        assert_eq!((grid.columns, grid.rows), (360 * 3600 + 1, 180 * 3600 + 1));
        let step = SRTM_RESOLUTION_DEG;
        let window = WindowReq {
            bbox: Bbox::new(
                8.0 - step / 2.0,
                44.0 - 4.5 * step,
                8.0 + 3.5 * step,
                44.0 + step / 2.0,
            ),
            resolution: step,
            time: None,
        };
        let chunk = terrain.read(&window).await.unwrap().into_raster().unwrap();
        let heights = chunk.bands.band(0).unwrap().to_raster().unwrap();
        assert_eq!((heights.width(), heights.height()), (4, 5));
        let highest = (0..20)
            .max_by(|&a, &b| heights.data()[a].total_cmp(&heights.data()[b]))
            .unwrap();
        assert_eq!((highest / 4, highest % 4), (3, 2));
        assert!((heights.data()[highest] - 1000.0).abs() < 0.01);
        assert_eq!(heights.data()[3], -3.0);
    }

    #[test]
    fn a_server_without_downloads_lists_only_staged_files() {
        let dir = StagedDir::new("listed");
        dir.stage(43, 7, 3);
        let area = Bbox::new(7.5, 43.5, 8.5, 43.6);
        assert_eq!(dir.sources().dem_files(&area), [DemFile::staged(43, 7)]);
        let globe = Bbox::new(-200.0, -100.0, 200.0, 100.0);
        assert_eq!(dir.sources().dem_files(&globe), [DemFile::staged(43, 7)]);
        let downloads = "http://127.0.0.1:9".to_string();
        let sources = ElevationSources::new(Arc::new(DemStore::new()), dir.path.clone(), downloads);
        let past_the_edge = Bbox::new(179.5, 89.5, 180.5, 90.5);
        assert_eq!(sources.dem_files(&past_the_edge).len(), 1);
    }

    /// A point outside every staged tile is a gap even when the field holds
    /// tiles for its neighbours.
    #[tokio::test]
    async fn a_point_off_the_staged_tile_is_a_gap() {
        let dir = StagedDir::new("off_tile");
        dir.stage(43, 7, 3);
        let field = dir.sources().field([7.0, 43.0, 9.0, 44.0]).await.unwrap();
        assert!(field.sample(43.5, 7.5).is_some());
        assert!(field.sample(43.5, 8.5).is_none());
    }

    #[tokio::test]
    async fn a_profile_walks_the_path_and_measures_the_climb() {
        let dir = StagedDir::new("profile");
        dir.stage(43, 7, 3);
        let sources = dir.sources();
        // north-east along the tile, so every step climbs
        let profile = sources
            .profile(&[[7.0, 43.0], [7.5, 43.5], [8.0, 44.0]])
            .await
            .unwrap();
        assert_eq!(profile.points.len(), 3);
        assert_eq!(profile.min_elevation_m, 0.0);
        assert_eq!(profile.max_elevation_m, 400.0);
        assert_eq!(profile.elevation_gain_m, 400.0);
        assert_eq!(profile.elevation_loss_m, 0.0);
        assert!(profile.total_distance_m > 100_000.0);

        // one point off the tile refuses the whole profile
        let gap = sources
            .profile(&[[7.5, 43.5], [8.5, 43.5]])
            .await
            .unwrap_err();
        assert!(
            gap.message().contains("no elevation data staged"),
            "{gap:?}"
        );
    }

    #[tokio::test]
    async fn a_profile_crosses_cells_and_keeps_the_order_of_its_points() {
        let dir = StagedDir::new("long-profile");
        for west in 0..17 {
            dir.stage(43, west, 3);
        }
        let sources = dir.sources();
        let across = |cells: usize| -> Vec<[f64; 2]> {
            (0..cells).map(|west| [west as f64 + 0.25, 43.5]).collect()
        };

        let mut path = across(16);
        path.reverse();
        let profile = sources.profile(&path).await.unwrap();
        let longitudes: Vec<f64> = profile.points.iter().map(|point| point.longitude).collect();
        assert_eq!(
            longitudes,
            path.iter().map(|[west, _]| *west).collect::<Vec<_>>()
        );

        let gap = sources.profile(&across(17)).await.unwrap_err();
        assert!(matches!(gap, ElevationGap::TooFar(_)), "{gap:?}");
        assert!(gap.message().contains("17 cells"), "{gap:?}");
    }

    #[tokio::test]
    async fn a_loaded_grid_wins_over_the_staged_tile() {
        let dir = StagedDir::new("grid_first");
        dir.stage(43, 7, 3);
        let mut store = DemStore::new();
        store.add_grid(DemGrid {
            bounds: [7.0, 43.0, 8.0, 44.0],
            width: 2,
            height: 2,
            cell_size_x: 1.0,
            cell_size_y: 1.0,
            elevations: vec![777.0; 4],
            nodata: -9999.0,
        });
        let sources = ElevationSources::new(Arc::new(store), dir.path.clone(), String::new());
        let field = sources.field([7.0, 43.0, 8.0, 44.0]).await.unwrap();
        assert_eq!(field.point(43.5, 7.5).unwrap().elevation_m, 777.0);
    }

    #[test]
    fn a_zero_width_box_still_names_its_degree_cell() {
        assert_eq!(
            whole_degrees([7.4, 43.7, 7.4, 43.7]),
            [7.0, 43.0, 8.0, 44.0]
        );
        assert_eq!(
            whole_degrees([7.0, 43.0, 7.0, 43.0]),
            [7.0, 43.0, 8.0, 44.0]
        );
        // a real span is only rounded outwards
        assert_eq!(
            whole_degrees([7.4, 43.7, 9.2, 45.1]),
            [7.0, 43.0, 10.0, 46.0]
        );
        assert_eq!(
            whole_degrees([-7.4, -43.7, -7.1, -43.2]),
            [-8.0, -44.0, -7.0, -43.0]
        );
    }

    #[test]
    fn the_build_budget_fits_a_corner_tile_and_not_a_zoom_6_tile() {
        // any tile can straddle a degree corner, so four SRTM tiles have to fit
        assert!(srtm_build_bytes(4) <= BUILD_BUDGET_BYTES);
        assert_eq!(srtm_tiles_to_fetch([7.5, 43.5, 8.5, 44.5]).len(), 4);
        // a zoom 6 terrain tile rounds out to 4 by 4 whole degrees
        assert!(srtm_build_bytes(16) > BUILD_BUDGET_BYTES);
        assert!(srtm_tiles_to_fetch([0.0, 40.0, 4.0, 44.0]).is_empty());
        assert!(srtm_build_bytes(4) * CONCURRENT_BUILDS as u64 <= TASK_MEMORY_BYTES * 2 / 3);
    }

    #[tokio::test]
    async fn an_over_budget_area_reads_no_srtm_data() {
        let dir = StagedDir::new("over-budget");
        // nothing listens here, so any download attempt answers Unreadable
        let unreachable = "http://127.0.0.1:9".to_string();
        let sources =
            ElevationSources::new(Arc::new(DemStore::new()), dir.path.clone(), unreachable);

        let wide = sources.dem_tiles([0.0, 40.0, 4.0, 44.0]).await.unwrap();
        assert!(wide.tiles.is_empty());
        assert!(!dir.path.join("dem_cache").exists());

        let narrow = sources.dem_tiles([7.2, 43.2, 7.4, 43.4]).await;
        assert!(matches!(narrow, Err(ElevationGap::Unreadable(_))));
    }

    #[tokio::test]
    async fn stalled_srtm_downloads_leave_the_build_slots_free() {
        let dir = StagedDir::new("stalled-downloads");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bucket = format!("http://{}", listener.local_addr().unwrap());
        let sources = ElevationSources::new(Arc::new(DemStore::new()), dir.path.clone(), bucket);

        let mut stalled = Vec::new();
        for south in [43.2, 45.2] {
            let sources = sources.clone();
            let request = tokio::spawn(async move {
                let _ = sources.dem_tiles([7.2, south, 7.4, south + 0.2]).await;
            });
            let (connection, _) = listener.accept().await.unwrap();
            stalled.push((request, connection));
        }

        let five_seconds = std::time::Duration::from_secs(5);
        let free_slot = tokio::time::timeout(five_seconds, sources.grids().build_slot()).await;
        assert!(free_slot.is_ok(), "a stalled download has a build slot");
        for (request, _connection) in stalled {
            assert!(!request.is_finished());
            request.abort();
        }
    }

    #[test]
    fn wide_areas_do_not_fetch_srtm() {
        // a degree cell is one tile, a continent is thousands
        assert_eq!(srtm_tiles_to_fetch([7.0, 43.0, 8.0, 44.0]), vec![(43, 7)]);
        assert!(srtm_tiles_to_fetch([-180.0, -90.0, 180.0, 90.0]).is_empty());
        assert!(srtm_tiles_to_fetch([0.0, 0.0, 10.0, 10.0]).is_empty());
    }

    #[test]
    fn truncated_dem_files_are_refused_by_name() {
        let dir = StagedDir::new("truncated");

        // empty file: the shape that crashed the sampler
        let empty = dir.path.join("dem/43_7.bin");
        std::fs::write(&empty, []).unwrap();
        assert!(staged_tile_from_file(&empty, 43, 7).is_err());

        // half a grid written so far
        let partial = dir.path.join("dem/43_8.bin");
        std::fs::write(&partial, vec![0u8; 4 * 10]).unwrap();
        assert!(staged_tile_from_file(&partial, 43, 8).is_err());

        let refusal = dir.sources().staged_tiles([8.0, 43.0, 9.0, 44.0]);
        let Err(ElevationGap::Unreadable(message)) = refusal else {
            panic!("a truncated staged tile was read");
        };
        assert!(message.contains("dem/43_8.bin"), "{message}");
    }

    #[tokio::test]
    async fn a_cell_beside_a_staged_tile_is_read_from_srtm() {
        let dir = StagedDir::new("partly_staged");
        dir.stage(43, 7, 3);
        let cache = dir.path.join("dem_cache");
        std::fs::create_dir_all(&cache).unwrap();
        let flat_at_512_metres = 512i16.to_be_bytes().repeat(3 * 3);
        std::fs::write(cache.join("N43E008.hgt"), flat_at_512_metres).unwrap();
        // nothing listens here, so only the cached tile can answer
        let unreachable = "http://127.0.0.1:9".to_string();
        let sources =
            ElevationSources::new(Arc::new(DemStore::new()), dir.path.clone(), unreachable);

        let field = sources.field([7.2, 43.2, 8.8, 43.8]).await.unwrap();

        let staged = field.point(43.5, 7.5).unwrap();
        assert_eq!(staged.elevation_m, 200.0);
        assert_eq!(staged.source, ElevationSource::LocalDem);
        let from_srtm = field.point(43.5, 8.5).unwrap();
        assert_eq!(from_srtm.elevation_m, 512.0);
        assert_eq!(from_srtm.source, ElevationSource::Srtm30m);
    }

    #[test]
    fn hgt_rows_keep_their_latitude_through_the_reader() {
        // guards the seam the flip lived in: hgt_reader hands back north-up
        // rows, DemTile samples south-up
        let dir = StagedDir::new("hgt_orientation");
        let path = dir.path.join("N43E007.hgt");

        // 61×61, alpine along the north edge and sea level along the south
        let side = 61usize;
        let mut raw = Vec::with_capacity(side * side * 2);
        for row in 0..side {
            let height = (1658.0 * (1.0 - row as f64 / (side - 1) as f64)) as i16;
            for _ in 0..side {
                raw.extend_from_slice(&height.to_be_bytes());
            }
        }
        std::fs::write(&path, &raw).unwrap();

        let tile = dem_tile_from_hgt(&path, 43, 7).unwrap();
        assert!(
            tile.sample(43.97, 7.4).unwrap() > 1500.0,
            "north edge must stay alpine"
        );
        assert!(
            tile.sample(43.03, 7.4).unwrap() < 100.0,
            "south edge must stay coast"
        );
    }

    /// Build a 3x3 DEM grid and verify bilinear interpolation.
    #[test]
    fn dem_grid_interpolates_bilinearly() {
        // 3x3 grid covering [0,0] to [2,2] in lon/lat
        // Elevations:
        //   row0 (north=2): 100  200  300
        //   row1 (lat=1):   400  500  600
        //   row2 (south=0): 700  800  900
        let grid = DemGrid {
            bounds: [0.0, 0.0, 2.0, 2.0], // [west, south, east, north]
            width: 3,
            height: 3,
            cell_size_x: 1.0,
            cell_size_y: 1.0,
            elevations: vec![
                100.0, 200.0, 300.0, // row 0 (north)
                400.0, 500.0, 600.0, // row 1
                700.0, 800.0, 900.0, // row 2 (south)
            ],
            nodata: -9999.0,
        };

        // Centre of grid at lat=1.0, lon=1.0 → row_f=1.0, col_f=1.0 → exactly cell [1][1]=500
        let v = grid.sample(1.0, 1.0).unwrap();
        assert!((v - 500.0).abs() < 1e-9);

        // Midpoint between cells (0,0)=100 and (0,1)=200 at lat=2.0 (top row), lon=0.5
        // row_f = (2-2)/1 = 0.0, col_f = 0.5, fx=0.5, fy=0.0
        // = 100*0.5*1 + 200*0.5*1 + 400*0.5*0 + 500*0.5*0 = 150
        let v = grid.sample(2.0, 0.5).unwrap();
        assert!((v - 150.0).abs() < 1e-9);

        // Out-of-bounds should return None
        assert!(grid.sample(3.0, 1.0).is_none());
    }

    #[test]
    fn dem_grid_nodata_returns_none() {
        let grid = DemGrid {
            bounds: [0.0, 0.0, 2.0, 2.0],
            width: 3,
            height: 3,
            cell_size_x: 1.0,
            cell_size_y: 1.0,
            elevations: vec![
                100.0, -9999.0, 300.0, 400.0, 500.0, 600.0, 700.0, 800.0, 900.0,
            ],
            nodata: -9999.0,
        };
        // Interpolation touching the nodata cell should return None
        assert!(grid.sample(2.0, 0.5).is_none());
    }
}
