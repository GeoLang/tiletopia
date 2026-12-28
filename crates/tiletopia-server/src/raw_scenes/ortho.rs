use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as RoutePath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use geoplumb::caps::ValueKind;
use geoplumb::elements::raw_scene::RawScene;
use geoplumb::elements::sensor_heights::{Dem, DemGrid, DemInterpolation, DemOptions};
use geoplumb::elements::sensor_ortho::{SceneGrid, SensorOrtho, SensorSceneOptions};
use geoplumb::elements::{CogSrc, Decibels, projected_envelope};
use geoplumb::export::{ExportGrid, TiffOptions, overview_levels, write_geotiff};
use geoplumb::{Bbox, Caps, CapsSet, Crs, Engine, Graph, Source};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiletopia_core::crs::CrsDef;
use tiletopia_ingest::crs_detect::height_axis_of_geotiff;
use uuid::Uuid;

use super::{
    ProductFormat, SceneImage, StoredScene, reason_of, scene_directory, scene_files, scene_of,
    without_server_path,
};
use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::db::ModelPlacement;
use crate::elevation::{DemSource, ElevationSources, METERS_PER_DEG_LAT, SRTM_RESOLUTION_DEG};
use crate::past_disconnect::run_past_disconnect;
use crate::raster_ops::{
    InputRaster, MOST_OPS_AT_ONCE, NewResult, Refusal, ResultGrid, StartedOp, StoredInput,
    StoredJob, StoredWork, asset_input, check_heights_can_be_read, checked_name,
    download_missing_heights, refuse_other_systems, submit,
};
use crate::source_options::HeightReference;
use crate::{AppState, AssetType, imagery, users};

// a whole scene of the sharpest satellites has 1.6 billion cells
const LONGEST_ESTIMATED_RUN: Duration = Duration::from_secs(15 * 60);

// raster ops at once share the processors with it
pub(crate) fn longest_run() -> Duration {
    LONGEST_ESTIMATED_RUN * MOST_OPS_AT_ONCE as u32
}

// a scene keeps every processor busy for minutes, and requests of other users need them for moments
#[cfg(target_os = "linux")]
pub(crate) fn run_behind_other_work(command: &mut tokio::process::Command) {
    const NICENESS: libc::c_int = 10;
    // safety: a bare syscall, in the forked child
    unsafe {
        command.pre_exec(
            || match libc::setpriority(libc::PRIO_PROCESS, 0, NICENESS) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            },
        );
    }
}

// refuse_other_systems refuses a scene there
#[cfg(not(target_os = "linux"))]
pub(crate) fn run_behind_other_work(_command: &mut tokio::process::Command) {}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HeightsAbove {
    MeanSeaLevel,
    Wgs84,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunBody {
    image: String,
    #[serde(default = "platform_terrain")]
    terrain: InputRaster,
    heights_above: Option<HeightsAbove>,
    metres_per_height_unit: Option<f64>,
    cell_size: Option<f64>,
    name: Option<String>,
}

fn platform_terrain() -> InputRaster {
    InputRaster::Terrain
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Heights {
    // with a vertical part when the heights are above a geoid
    crs: String,
    metres_per_unit: f64,
}

// SRTM, and the DEM files staged in its place, are above the EGM96 geoid
const PLATFORM_TERRAIN_CRS: &str = "EPSG:4326+5773";
const EGM96_HEIGHT: &str = "5773";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SceneWork {
    scene: Uuid,
    image: String,
    format: ProductFormat,
    nodata: Option<f64>,
    colour_bands: Option<[usize; 3]>,
    terrain: StoredInput,
    heights: Heights,
    // of the area that both the scene and the terrain cover
    share_of_scene: f64,
    epsg: u32,
    extent: [f64; 4],
    cell_size: f64,
}

fn bad_request(reason: impl Into<String>) -> Refusal {
    Refusal::new(StatusCode::BAD_REQUEST, reason)
}

fn open_terrain(
    data_dir: &Path,
    terrain: &StoredInput,
    lowest_metres: Option<f64>,
) -> Result<Arc<dyn Source>, String> {
    match terrain {
        StoredInput::Imagery(asset) => imagery::raster_source_for_neighbours(
            &data_dir.join(asset.to_string()),
            ValueKind::Continuous,
        ),
        StoredInput::TerrainUpload { asset, file } => {
            let path = data_dir.join(asset.to_string()).join(file);
            CogSrc::open_file_cells(&path, ValueKind::Continuous, None)
                .and_then(|raster| raster.on_square_grid())
                .map(Arc::from)
                .map_err(|error| error.to_string())
        }
        StoredInput::Terrain { files } => Ok(Arc::new(DemSource::on_srtm_samples(
            data_dir.to_path_buf(),
            files.clone(),
            lowest_metres,
        ))),
    }
}

#[derive(Clone, Copy)]
struct TerrainCells {
    cell_metres: f64,
    // decoded together
    block_cells: f64,
}

struct OwnTerrain {
    heights: Heights,
    crs: Crs,
    extent: Bbox,
    cells: TerrainCells,
}

struct StatedHeights {
    above: Option<HeightsAbove>,
    metres_per_unit: Option<f64>,
}

fn own_terrain(
    data_dir: &Path,
    terrain: &StoredInput,
    stated: &StatedHeights,
) -> Result<OwnTerrain, String> {
    let source = open_terrain(data_dir, terrain, None)?;
    let caps = source.constraint().output_set(&CapsSet::any()).fixate();
    let (Some(Caps::Raster(caps)), Some(extent)) = (caps, source.extent()) else {
        return Err("it is not a raster with an extent".to_string());
    };
    if caps.bands != 1 {
        return Err(format!("it has {} bands, and heights are one", caps.bands));
    }
    let epsg = caps
        .crs
        .epsg()
        .ok_or("its coordinate system has no EPSG code")?;
    let file = match terrain {
        StoredInput::Imagery(asset) => {
            imagery::file_with_its_own_tags(&data_dir.join(asset.to_string()))?
        }
        StoredInput::TerrainUpload { asset, file } => {
            Some(data_dir.join(asset.to_string()).join(file))
        }
        StoredInput::Terrain { .. } => None,
    };
    let axis = file
        .map(|file| height_axis_of_geotiff(&file, epsg))
        .transpose()
        .map_err(|error| error.to_string())?
        .flatten();
    let crs = match (stated.above, &axis) {
        (Some(HeightsAbove::MeanSeaLevel), _) => format!("EPSG:{epsg}+{EGM96_HEIGHT}"),
        (Some(HeightsAbove::Wgs84), _) => format!("EPSG:{epsg}"),
        (None, Some(axis)) if !axis.names_a_datum => return Err(unknown_heights()),
        (None, Some(axis)) if axis.is_above_ellipsoid() => format!("EPSG:{epsg}"),
        (None, Some(axis)) => axis
            .crs_with(&CrsDef::Epsg(epsg))
            .map_err(|error| error.to_string())?,
        (None, None) => return Err(unknown_heights()),
    };
    let heights = Heights {
        crs,
        metres_per_unit: stated
            .metres_per_unit
            .or(axis.map(|axis| axis.metres_per_unit))
            .unwrap_or(1.0),
    };
    check_geoid(source.as_ref(), &heights)?;
    let resolution = source.grid().base_resolution;
    let is_in_degrees = caps.crs.is_geographic().map_err(reason_of)?;
    let metres_per_unit = match is_in_degrees {
        true => METERS_PER_DEG_LAT,
        false => caps.crs.metres_per_unit().map_err(reason_of)?,
    };
    Ok(OwnTerrain {
        cells: TerrainCells {
            cell_metres: resolution * metres_per_unit,
            block_cells: source
                .cells_held_by_read(resolution, CHUNK_SIDE)
                .decoded_block,
        },
        heights,
        crs: caps.crs,
        extent,
    })
}

fn unknown_heights() -> String {
    "its file does not say what its heights are above, and a wrong answer moves the scene by tens of metres: choose sea level or the ellipsoid".to_string()
}

fn dem_options(heights: &Heights) -> DemOptions {
    DemOptions {
        interpolation: DemInterpolation::Bilinear,
        missing_value: None,
        height: 0.0,
        height_scale: heights.metres_per_unit,
    }
}

fn check_geoid(terrain: &dyn Source, heights: &Heights) -> Result<(), String> {
    let grid = DemGrid::of_source(terrain).map_err(|error| error.to_string())?;
    let crs = Crs::parse_projicio(&heights.crs).map_err(|error| error.to_string())?;
    Dem::new(grid, &crs, dem_options(heights), (0.0, 0.0))
        .map(drop)
        .map_err(|error| error.to_string())
}

struct PlacedTerrain {
    stored: StoredInput,
    heights: Heights,
    cells: TerrainCells,
    // where both the scene and the terrain are
    extent: Bbox,
}

const TERRAIN_MARGIN_DEGREES: f64 = 0.01;
// a sentinel-1 iw product is 250 km wide, 13 degrees of longitude at 80 degrees north
const MOST_DOWNLOADED_TILES_OF_A_SCENE: usize = 60;

fn place_on_platform_terrain(
    elevation: &ElevationSources,
    image: &SceneImage,
) -> Result<PlacedTerrain, Refusal> {
    let [west, south, east, north] = image.bounds_degrees;
    if east - west > 180.0 {
        return Err(bad_request(
            "the scene crosses 180 degrees of longitude, where the terrain of this server cannot be read: choose a terrain of your own",
        ));
    }
    let files =
        elevation.dem_files(&Bbox::new(west, south, east, north).expand(TERRAIN_MARGIN_DEGREES));
    check_heights_can_be_read(elevation, &files, MOST_DOWNLOADED_TILES_OF_A_SCENE)?;
    let heights = Heights {
        crs: PLATFORM_TERRAIN_CRS.to_string(),
        metres_per_unit: 1.0,
    };
    let terrain = DemSource::on_srtm_samples(elevation.data_dir().to_path_buf(), Vec::new(), None);
    check_geoid(&terrain, &heights)
        .map_err(|error| Refusal::server("the terrain of this server cannot be used", error))?;
    Ok(PlacedTerrain {
        stored: StoredInput::Terrain { files },
        heights,
        cells: TerrainCells {
            cell_metres: SRTM_RESOLUTION_DEG * METERS_PER_DEG_LAT,
            block_cells: 0.0,
        },
        extent: extent_of(image),
    })
}

fn extent_of(image: &SceneImage) -> Bbox {
    let [west, south, east, north] = image.extent;
    Bbox::new(west, south, east, north)
}

fn place_on_own_terrain(
    data_dir: &Path,
    image: &SceneImage,
    stored: StoredInput,
    stated: &StatedHeights,
) -> Result<PlacedTerrain, Refusal> {
    let terrain = own_terrain(data_dir, &stored, stated)
        .map_err(|reason| bad_request(format!("the terrain cannot be used: {reason}")))?;
    let scene_crs = Crs::from_epsg(image.epsg)
        .map_err(|error| Refusal::server("the scene cannot be placed", error))?;
    let extent = projected_envelope(&terrain.crs, &scene_crs, &terrain.extent)
        .ok()
        .and_then(|ground| ground.intersection(&extent_of(image)))
        .ok_or_else(|| bad_request("the terrain does not reach the scene, choose another"))?;
    Ok(PlacedTerrain {
        stored,
        heights: terrain.heights,
        cells: terrain.cells,
        extent,
    })
}

const FEWEST_CELLS: usize = 3;
// terrano writes the sides of a cog in 16 bits
const LONGEST_SIDE: usize = u16::MAX as usize;
// classic tiff offsets end at 4 GiB, and noise does not get smaller by deflate
const LARGEST_RESULT_BYTES: f64 = 4.0 * 1024.0 * 1024.0 * 1024.0;
const CELLS_WITH_OVERVIEWS: f64 = 4.0 / 3.0;

const MOST_BLOCK_SIDE: usize = 4096;
const CHUNK_SIDE: f64 = 256.0;

struct SceneCost<'a> {
    image: &'a SceneImage,
    terrain: TerrainCells,
    processors: f64,
}

impl SceneCost<'_> {
    fn values(&self, grid: &ExportGrid) -> f64 {
        let cells = grid.cols as f64 * grid.rows as f64;
        cells * f64::from(self.image.bands) * CELLS_WITH_OVERVIEWS
    }

    // windows of a side are read one by one, and each decodes the blocks it touches whole
    fn pixels_decoded(&self, side: f64) -> f64 {
        let image = self.image;
        let (columns, rows) = (image.columns as f64, image.rows as f64);
        let decoded = |block: usize, length: f64| (side + block as f64).min(length);
        let per_window = decoded(image.block_columns, columns) * decoded(image.block_rows, rows);
        (columns / side).ceil() * (rows / side).ceil() * per_window
    }

    fn seconds(&self, grid: &ExportGrid) -> f64 {
        // 1200 to 2300 with the processors shared by other work
        const NANOSECONDS_PER_VALUE: f64 = 1200.0;
        const NANOSECONDS_PER_DECODED_VALUE: f64 = 12.0;
        // geoplumb reads at most 2 million samples at once
        let coarse_side = ((1 << 21) as f64 / f64::from(self.image.bands)).sqrt();
        let coarse_levels = match self.image.has_overviews {
            true => 0.0,
            false => f64::from(overview_levels(grid.cols, grid.rows)),
        };
        let decoded =
            self.pixels_decoded(CHUNK_SIDE) + coarse_levels * self.pixels_decoded(coarse_side);
        let nanoseconds = self.values(grid) * NANOSECONDS_PER_VALUE
            + decoded * f64::from(self.image.bands) * NANOSECONDS_PER_DECODED_VALUE;
        nanoseconds * 1e-9 / self.processors
    }

    fn memory_bytes(&self, grid: &ExportGrid) -> u64 {
        const MEBIBYTE: f64 = 1048576.0;
        let image = self.image;
        let bands = f64::from(image.bands);
        let bytes_per_sample = image.bytes_per_sample as f64;
        // a window of 2 million samples, which a file without overviews needs
        let window = match image.has_overviews {
            true => 0.0,
            false => 32.0 * MEBIBYTE,
        };
        let block = image.block_columns as f64 * image.block_rows as f64 * bands * bytes_per_sample;
        // geoplumb reads at most 4 cells of the terrain along a cell of the result, in whole chunks
        let cells_along_a_cell = (grid.pixel_size / self.terrain.cell_metres).min(4.0);
        let terrain_side = CHUNK_SIDE * (cells_along_a_cell + 2.0);
        // the cells of the source, of the window put together from them, and two copies as f64
        const BYTES_PER_TERRAIN_CELL: f64 = 32.0;
        const BYTES_PER_BLOCK_CELL: f64 = 12.0;
        let terrain = terrain_side * terrain_side * BYTES_PER_TERRAIN_CELL
            + self.terrain.block_cells * BYTES_PER_BLOCK_CELL;
        let bytes = 100.0 * MEBIBYTE
            + CACHE_BYTES as f64
            + self.processors * (window + 2.0 * block + terrain)
            + bands * (12.0 * MEBIBYTE + 1024.0 * bytes_per_sample * grid.cols as f64);
        bytes as u64
    }
}

#[derive(Clone, Copy)]
struct SceneLimits {
    memory_bytes: u64,
    seconds: f64,
}

impl SceneLimits {
    fn problem(self, cost: &SceneCost<'_>, grid: &ExportGrid) -> Option<String> {
        let bytes = result_bytes(cost.image, grid);
        let seconds = cost.seconds(grid);
        let memory = cost.memory_bytes(grid);
        if grid.cols.max(grid.rows) > LONGEST_SIDE {
            Some(format!("a side has at most {LONGEST_SIDE} cells"))
        } else if bytes > LARGEST_RESULT_BYTES {
            Some(format!(
                "the GeoTIFF could reach {:.1} GiB, and 4 is the most",
                bytes / f64::from(1 << 30)
            ))
        } else if seconds > self.seconds {
            let advice = match cost.image.block_columns > MOST_BLOCK_SIDE
                || cost.image.block_rows > MOST_BLOCK_SIDE
            {
                true => {
                    ". Its pixels are stored in rows, which makes it slow: gdal_translate -co TILED=YES makes a faster file"
                }
                false => "",
            };
            Some(format!(
                "it takes about {:.0} minutes, and {:.0} is the most{advice}",
                (seconds / 60.0).ceil(),
                self.seconds / 60.0
            ))
        } else if memory > self.memory_bytes {
            Some(format!(
                "it needs {} MiB of memory, and {} is the most",
                memory >> 20,
                self.memory_bytes >> 20
            ))
        } else {
            None
        }
    }
}

fn three_digits(value: f64) -> f64 {
    format!("{value:.2e}")
        .parse()
        .expect("a formatted number parses")
}

fn grid_over(extent: &Bbox, cell_size: f64) -> ExportGrid {
    // the edges are at multiples of the cell size, where geoplumb puts the cells of the scene
    let first_column = (extent.min_x / cell_size).floor();
    let first_row = (extent.max_y / cell_size).ceil();
    let cells = |count: f64| count.max(1.0) as usize;
    ExportGrid {
        origin_x: first_column * cell_size,
        origin_y: first_row * cell_size,
        pixel_size: cell_size,
        cols: cells((extent.max_x / cell_size).ceil() - first_column),
        rows: cells(first_row - (extent.min_y / cell_size).floor()),
    }
}

fn result_bytes(image: &SceneImage, grid: &ExportGrid) -> f64 {
    let cells = grid.cols as f64 * grid.rows as f64;
    cells * f64::from(image.bands) * CELLS_WITH_OVERVIEWS * image.bytes_per_sample as f64
}

pub(super) fn cell_size_that_fits(image: &SceneImage, pixel_metres: f64) -> f64 {
    let mut cell_size = pixel_metres;
    while result_bytes(image, &grid_over(&extent_of(image), cell_size)) > LARGEST_RESULT_BYTES {
        cell_size *= 2.0;
    }
    cell_size
}

fn checked_grid(
    cost: &SceneCost<'_>,
    extent: &Bbox,
    asked_cell_size: Option<f64>,
    limits: SceneLimits,
) -> Result<ExportGrid, Refusal> {
    if let Some(cell_size) = asked_cell_size
        && !(cell_size.is_finite() && cell_size >= 0.01)
    {
        return Err(bad_request(format!(
            "cell_size is {cell_size}, and the least is 0.01"
        )));
    }
    let cell_size = asked_cell_size.unwrap_or_else(|| three_digits(cost.image.cell_size));
    let grid = grid_over(extent, cell_size);
    if grid.cols.min(grid.rows) < FEWEST_CELLS {
        return Err(bad_request(format!(
            "cell_size leaves {} x {} cells, the least is {FEWEST_CELLS} a side",
            grid.cols, grid.rows
        )));
    }
    let Some(problem) = limits.problem(cost, &grid) else {
        return Ok(grid);
    };
    let finest = std::iter::successors(Some(cell_size), |size| Some(size * 1.03))
        .take(200)
        .map(three_digits)
        .find(|size| limits.problem(cost, &grid_over(extent, *size)).is_none());
    let advice = match finest {
        Some(finest) => format!(" Cells of {finest} m fit."),
        None => String::new(),
    };
    Err(Refusal {
        finest_cell_size: finest,
        ..bad_request(format!(
            "The scene is too large for cells of {cell_size} m: {problem}.{advice}"
        ))
    })
}

pub(super) async fn orthorectify(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<Uuid>,
    headers: HeaderMap,
    body: Result<Json<RunBody>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<StartedOp>), Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    refuse_other_systems()?;
    let Json(body) = body.map_err(|rejection| bad_request(rejection.body_text()))?;
    let name = body.name.clone().map(checked_name).transpose()?;
    if let Some(metres) = body.metres_per_height_unit
        && !(metres.is_finite() && metres > 0.0)
    {
        return Err(bad_request(format!(
            "metres_per_height_unit is {metres}, and it has to be above 0"
        )));
    }
    let scene = scene_of(&state, id, &claims.sub).await?;
    let started = run_past_disconnect(start(state, claims, scene, body, name)).await?;
    let audited = AuditedResource(started.asset.id.to_string());
    Ok((StatusCode::ACCEPTED, Extension(audited), Json(started)))
}

fn image_named(scene: &StoredScene, name: &str) -> Result<SceneImage, Refusal> {
    let image = scene.images.iter().find(|image| image.name == name);
    image
        .cloned()
        .ok_or_else(|| bad_request(format!("the scene has no image {name}")))
}

async fn start(
    state: Arc<AppState>,
    claims: Claims,
    scene: StoredScene,
    body: RunBody,
    name: Option<String>,
) -> Result<StartedOp, Refusal> {
    let image = image_named(&scene, &body.image)?;
    let elevation = state.elevation_sources();
    let own = match body.terrain {
        InputRaster::Terrain if body.heights_above.is_some() => {
            return Err(bad_request(
                "heights_above is for a terrain of your own, the terrain of this server is above sea level",
            ));
        }
        InputRaster::Terrain => None,
        InputRaster::Asset(terrain) => {
            let input = asset_input(&state, terrain, &claims).await?;
            let stated = StatedHeights {
                above: match body.heights_above {
                    Some(above) => Some(above),
                    None => height_reference_of_upload(&state, terrain).await?,
                },
                metres_per_unit: body.metres_per_height_unit.or(input.metres_per_height_unit),
            };
            Some((input.stored, stated))
        }
    };
    let most_memory_bytes = state.job_queue.most_bytes_of_a_job();
    let checked = tokio::task::spawn_blocking(move || {
        let terrain = match own {
            None => place_on_platform_terrain(&elevation, &image)?,
            Some((stored, stated)) => {
                place_on_own_terrain(elevation.data_dir(), &image, stored, &stated)?
            }
        };
        let cost = SceneCost {
            image: &image,
            terrain: terrain.cells,
            processors: std::thread::available_parallelism()
                .map_or(1.0, |count| count.get() as f64),
        };
        let limits = SceneLimits {
            memory_bytes: most_memory_bytes,
            seconds: LONGEST_ESTIMATED_RUN.as_secs_f64(),
        };
        let grid = checked_grid(&cost, &terrain.extent, body.cell_size, limits)?;
        let memory_bytes = cost.memory_bytes(&grid);
        Ok::<_, Refusal>((image, terrain, grid, memory_bytes))
    });
    let (image, terrain, grid, memory_bytes) = checked
        .await
        .map_err(|error| Refusal::server("the scene could not be checked", error))??;
    if let StoredInput::Terrain { files } = &terrain.stored {
        download_missing_heights(&state.elevation_sources(), files, &claims.sub).await?;
    }
    let used = StoredScene {
        last_used_at: Timestamp::now(),
        ..scene
    };
    used.write(&scene_directory(&state.data_dir, used.id))
        .map_err(|error| Refusal::server("the scene could not be read", error))?;

    let area = |extent: &Bbox| extent.width() * extent.height();
    let ground = &terrain.extent;
    let work = SceneWork {
        scene: used.id,
        share_of_scene: area(ground) / area(&extent_of(&image)),
        nodata: (!image.declares_nodata && image.is_whole_numbers).then_some(0.0),
        colour_bands: image.colour_bands,
        format: image.format,
        terrain: terrain.stored,
        heights: terrain.heights,
        epsg: image.epsg,
        extent: [ground.min_x, ground.min_y, ground.max_x, ground.max_y],
        cell_size: grid.pixel_size,
        image: image.name,
    };
    let result = NewResult {
        name: name.unwrap_or_else(|| used.name.clone()),
        description: format!("{} of {} set onto the terrain", work.image, used.name),
        asset_type: AssetType::Imagery,
        grid: Some(ResultGrid {
            crs: format!("EPSG:{}", work.epsg),
            cell_size: grid.pixel_size,
            columns: grid.cols,
            rows: grid.rows,
        }),
        placement: ModelPlacement::default(),
        stored: StoredJob {
            work: StoredWork::Scene(Box::new(work)),
            memory_bytes,
        },
    };
    submit(state, claims.sub, result).await
}

async fn height_reference_of_upload(
    state: &AppState,
    terrain: Uuid,
) -> Result<Option<HeightsAbove>, Refusal> {
    let jobs = state
        .db
        .list_jobs_for_asset(terrain)
        .await
        .map_err(|error| Refusal::server("the terrain's source could not be read", error))?;
    let options = jobs.first().map(|job| &job.placement.source_options);
    Ok(options
        .and_then(|options| options.height_reference)
        .map(|reference| match reference {
            HeightReference::MeanSeaLevel => HeightsAbove::MeanSeaLevel,
            HeightReference::Wgs84 => HeightsAbove::Wgs84,
        }))
}

const CACHE_BYTES: usize = 64 << 20;
// noise removal leaves calm water at powers around 0, and sentinel-1's noise is above -30
const DARKEST_DECIBELS: f64 = -40.0;

impl SceneWork {
    pub(crate) fn crs(&self) -> String {
        format!("EPSG:{}", self.epsg)
    }

    pub(crate) fn colour_bands(&self) -> Option<[usize; 3]> {
        self.colour_bands
    }

    pub(crate) async fn write(&self, data_dir: &Path, file: &Path) -> Result<Value, String> {
        let files = scene_files(data_dir, self.scene);
        if !files.is_dir() {
            return Err(
                "the uploaded scene was deleted before its turn came, upload it again".to_string(),
            );
        }
        self.write_from(&files, data_dir, file)
            .await
            .map_err(|reason| without_server_path(&files, &reason))
    }

    async fn write_from(
        &self,
        files: &Path,
        data_dir: &Path,
        file: &Path,
    ) -> Result<Value, String> {
        let [west, south, east, north] = self.extent;
        let extent = Bbox::new(west, south, east, north);
        let product = self.format.product(files, &self.image);
        let is_radar = self.format.polarisations().is_some();
        let heights_crs = Crs::parse_projicio(&self.heights.crs).map_err(reason_of)?;
        // skadi's SRTM tiles have the sea floor under the sea, which moves a radar image by more than its depth
        let lowest_metres = match is_radar {
            true => {
                let scene = RawScene::open(&product).map_err(reason_of)?;
                let lowest = scene.lowest_listed_height();
                Some(lowest.map_or(0.0, |lowest| lowest.min(0.0)))
            }
            false => None,
        };
        let terrain = open_terrain(data_dir, &self.terrain, lowest_metres)?;
        let options = SensorSceneOptions {
            product,
            value_kinds: ValueKind::Continuous.into(),
            nodata: self.nodata,
            continuous_kernel: self.format.kernel(),
            toa_reflectance: false,
            crs: Crs::from_epsg(self.epsg).map_err(reason_of)?,
            grid: SceneGrid::Within {
                extent,
                resolution: self.cell_size,
            },
        };
        // opening reads the terrain, which blocks
        let opened = {
            let (terrain, heights) = (Arc::clone(&terrain), dem_options(&self.heights));
            tokio::task::spawn_blocking(move || {
                SensorOrtho::open(options, terrain.as_ref(), &heights_crs, heights)
            })
        };
        let ortho = opened
            .await
            .map_err(|error| error.to_string())?
            .map_err(reason_of)?;
        let mut graph = Graph::new();
        let node = graph.add_shared_source(terrain);
        let node = graph.add_transform(node, Box::new(ortho));
        let node = match is_radar {
            true => graph.add_transform(node, Box::new(Decibels::not_below(DARKEST_DECIBELS))),
            false => node,
        };
        let engine = Engine::new(graph, CACHE_BYTES).map_err(reason_of)?;
        let grid = grid_over(&extent, self.cell_size);
        let created = File::create(file).map_err(|error| error.to_string())?;
        write_geotiff(
            Arc::new(engine),
            node,
            grid,
            None,
            TiffOptions::DEFLATE_COG,
            created,
        )
        .await
        .map_err(reason_of)?;
        Ok(json!({
            "kind": "scene",
            "image": self.image,
            "cell_size": self.cell_size,
            "columns": grid.cols,
            "rows": grid.rows,
            "share_of_scene": self.share_of_scene,
            "polarisations": self.format.polarisations(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: SceneLimits = SceneLimits {
        memory_bytes: 1 << 30,
        seconds: 900.0,
    };

    fn image(columns: usize, bands: u16, block: [usize; 2]) -> SceneImage {
        SceneImage {
            name: "scene.TIL".to_string(),
            format: ProductFormat::Til,
            columns,
            rows: columns,
            bands,
            is_whole_numbers: true,
            bytes_per_sample: 2,
            declares_nodata: false,
            colour_bands: None,
            block_columns: block[0],
            block_rows: block[1],
            has_overviews: false,
            epsg: 32632,
            extent: [
                500_000.0,
                5_000_000.0,
                500_000.0 + columns as f64 / 2.0,
                5_000_000.0 + columns as f64 / 2.0,
            ],
            cell_size: 0.5,
            bounds_degrees: [0.0; 4],
        }
    }

    fn checked(image: &SceneImage, cell_size: Option<f64>) -> Result<ExportGrid, Refusal> {
        let cost = SceneCost {
            image,
            terrain: TerrainCells {
                cell_metres: 30.0,
                block_cells: 0.0,
            },
            processors: 4.0,
        };
        checked_grid(&cost, &extent_of(image), cell_size, LIMITS)
    }

    #[test]
    fn a_whole_scene_fits_and_a_larger_one_names_the_cells_that_do() {
        let whole = image(40_000, 1, [256, 256]);
        let grid = checked(&whole, None).unwrap();
        assert_eq!(
            (grid.pixel_size, grid.cols, grid.rows),
            (0.5, 40_000, 40_000)
        );

        for (scene, cell_size, reason) in [
            (&whole, Some(0.25), "a side has at most 65535 cells"),
            (&image(40_000, 4, [256, 256]), None, "4 is the most"),
            (&image(40_000, 1, [40_000, 1]), None, "stored in rows"),
        ] {
            let refusal = checked(scene, cell_size).unwrap_err();
            assert!(refusal.reason.contains(reason), "{}", refusal.reason);
            let finest = refusal.finest_cell_size;
            if reason != "stored in rows" {
                assert!(checked(scene, finest).is_ok(), "{finest:?}");
            }
        }
    }

    #[test]
    fn a_radar_image_starts_at_its_pixels_or_at_cells_twice_as_large_until_it_fits() {
        // 28 000 x 28 000 cells of 4 bytes and their overviews have 3.9 GiB for each band
        let radar = |bands: u16| SceneImage {
            bytes_per_sample: 4,
            ..image(28_000, bands, [512, 512])
        };
        assert_eq!(cell_size_that_fits(&radar(1), 0.5), 0.5);
        assert_eq!(cell_size_that_fits(&radar(2), 0.5), 1.0);
    }

    #[test]
    fn the_cells_of_a_grid_are_at_multiples_of_their_size() {
        let grid = grid_over(&Bbox::new(100.3, 200.1, 103.9, 204.2), 0.5);
        assert_eq!((grid.origin_x, grid.origin_y), (100.0, 204.5));
        assert_eq!((grid.cols, grid.rows), (8, 9));
    }
}
