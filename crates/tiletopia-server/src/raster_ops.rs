mod classes;
mod other_rasters;

use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex as BlockingMutex, PoisonError};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path as RoutePath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::{Extension, Router, middleware};
use geoplumb::caps::ValueKind;
use geoplumb::elements::{CogSrc, projected_envelope};
use geoplumb::export::ExportGrid;
use geoplumb::{Bbox, Crs, Source};
use geoplumb_server::raster_op::{
    RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpResult, RasterOpRun, published_ops,
    value_kind_of_input,
};
#[cfg(unix)]
use libc::{SIGABRT, SIGXFSZ};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::asset_failure::AssetFailure;
use crate::asset_files::{disk_for_new_files, refuse_full_disk};
use crate::asset_tiles::TileAccess;
use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::building_jobs::{
    self, BUILDINGS_FORMAT, BuildingsWork, CheckedPhoto, PartsWatch, StoppedBetweenParts,
};
use crate::class_raster::ClassRaster;
use crate::db::{Database, ModelPlacement};
use crate::elevation::{DemFile, DemSource, ElevationGap, ElevationSources};
use crate::hosted_documents::{DOCUMENT_DIRECTORY, GEOJSON_DOCUMENT};
use crate::image_periods::{self, IMAGE_PERIOD_FORMAT, PeriodPlan};
use crate::imagery::{self, ImageryForm};
use crate::job_queue::{is_op, stored_input_path};
use crate::limited_process::{ProcessFailure, ProcessLimits, run_limited};
use crate::past_disconnect::run_past_disconnect;
use crate::raw_scenes::{self, SCENE_FORMAT, SceneWork};
use crate::scan_ops::ScanWork;
use crate::surfaces;
use crate::tiling_output::JobProgress;
use crate::upload::lowercase_extension;
use crate::{AppState, Asset, AssetStatus, AssetType, users, viewable_asset};
use other_rasters::StoredRasters;
pub(crate) use other_rasters::described_op;

// uploads can never choose a job's output format, and a file name could
pub(crate) const RASTER_OP_FORMAT: &str = "raster-op";
const RASTER_OP_TAG: &str = "raster-op";
const REQUEST_FILE: &str = "request.json";
pub(crate) const RASTER_FILE: &str = "imagery/result.tif";
pub(crate) const SUMMARY_DOCUMENT: &str = "summary.json";

const MOST_WAITING_OPS_PER_USER: usize = 10;
const MOST_NAME_CHARACTERS: usize = 200;
// 100000 corners of an outline with 15 digits each take 4 MB
pub(crate) const MOST_REQUEST_BYTES: usize = 8 << 20;
// ops at once share the processors, and the estimate is for a server with nothing else to do
pub(crate) const MOST_OPS_AT_ONCE: usize = 3;
pub(crate) const LONGEST_ESTIMATED_RUN: Duration = Duration::from_secs(60);
const LONGEST_RUN: Duration =
    Duration::from_secs(MOST_OPS_AT_ONCE as u64 * LONGEST_ESTIMATED_RUN.as_secs());
// classic tiff offsets end at 4 GiB
const LARGEST_RESULT_BYTES: u64 = 4 << 30;
const DISK_CHECK_INTERVAL: Duration = Duration::from_secs(1);

pub fn raster_op_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/raster-ops", get(list_ops))
        .route("/api/v1/assets/{id}/raster.tif", get(download_raster))
        .merge(
            Router::new()
                .route("/api/v1/raster-ops", post(run_op))
                .layer(DefaultBodyLimit::max(MOST_REQUEST_BYTES))
                .layer(middleware::from_fn(users::require_editor)),
        )
}

#[derive(Debug)]
pub(crate) struct Refusal {
    pub(crate) status: StatusCode,
    pub(crate) reason: String,
    pub(crate) finest_cell_size: Option<f64>,
}

impl Refusal {
    pub(crate) fn new(status: StatusCode, reason: impl Into<String>) -> Refusal {
        Refusal {
            status,
            reason: reason.into(),
            finest_cell_size: None,
        }
    }

    pub(crate) fn server(context: &str, error: impl std::fmt::Display) -> Refusal {
        tracing::error!("{context}: {error}");
        Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, context)
    }
}

impl From<StatusCode> for Refusal {
    fn from(status: StatusCode) -> Refusal {
        Refusal::new(status, status.canonical_reason().unwrap_or_default())
    }
}

impl From<RasterOpRefusal> for Refusal {
    fn from(refusal: RasterOpRefusal) -> Refusal {
        let reason = refusal.to_string();
        let finest_cell_size = match refusal {
            RasterOpRefusal::Invalid(_) => None,
            RasterOpRefusal::TooLarge {
                finest_cell_size_metres,
                ..
            } => finest_cell_size_metres,
        };
        Refusal {
            finest_cell_size,
            ..Refusal::new(StatusCode::BAD_REQUEST, reason)
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.reason });
        if let Some(cell_size) = self.finest_cell_size {
            body["finest_cell_size"] = json!(cell_size);
        }
        (self.status, Json(body)).into_response()
    }
}

async fn list_ops(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    users::claims_from_headers(&headers)?;
    let find_buildings = building_jobs::listed_op().map_err(|error| {
        tracing::error!("{error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let ops: Vec<Value> = published_ops().into_iter().chain(find_buildings).collect();
    Ok(Json(json!({ "ops": ops })))
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InputRaster {
    Terrain,
    Asset(Uuid),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBody {
    input: InputRaster,
    op: Value,
    region: Option<[f64; 4]>,
    cell_size: Option<f64>,
    metres_per_height_unit: Option<f64>,
    name: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ResultGrid {
    pub(crate) crs: String,
    pub(crate) cell_size: f64,
    pub(crate) columns: usize,
    pub(crate) rows: usize,
}

impl ResultGrid {
    pub(crate) fn new(crs: &Crs, grid: &ExportGrid) -> Result<ResultGrid, Refusal> {
        let code = crs.epsg().ok_or_else(|| {
            Refusal::new(
                StatusCode::BAD_REQUEST,
                "the raster's coordinate system has no EPSG code: upload it again with asset_type imagery and a crs",
            )
        })?;
        Ok(ResultGrid {
            crs: format!("EPSG:{code}"),
            cell_size: grid.pixel_size,
            columns: grid.cols,
            rows: grid.rows,
        })
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct StartedOp {
    #[serde(flatten)]
    pub(crate) asset: Asset,
    job_id: Uuid,
    // none for a point cloud
    grid: Option<ResultGrid>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum StoredInput {
    Imagery(Uuid),
    TerrainUpload { asset: Uuid, file: String },
    Terrain { files: Vec<DemFile> },
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum StoredWork {
    Op {
        rasters: StoredRasters,
        request: RasterOpRequest,
    },
    Surface(nubis_surfaces::Surface),
    ImagePeriod(Box<PeriodPlan>),
    Scan(ScanWork),
    Scene(Box<SceneWork>),
    Buildings(BuildingsWork),
}

impl StoredWork {
    fn job_format(&self) -> &'static str {
        match self {
            StoredWork::Op { .. } | StoredWork::Surface(_) | StoredWork::Scan(_) => {
                RASTER_OP_FORMAT
            }
            StoredWork::ImagePeriod(_) => IMAGE_PERIOD_FORMAT,
            StoredWork::Scene(_) => SCENE_FORMAT,
            StoredWork::Buildings(_) => BUILDINGS_FORMAT,
        }
    }

    fn longest_run(&self) -> Duration {
        match self {
            StoredWork::Op { .. }
            | StoredWork::Surface(_)
            | StoredWork::Scan(_)
            | StoredWork::ImagePeriod(_) => LONGEST_RUN,
            StoredWork::Scene(_) => raw_scenes::longest_run(),
            // PartsWatch has the limit of each part
            StoredWork::Buildings(_) => Duration::MAX,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StoredJob {
    pub(crate) work: StoredWork,
    pub(crate) memory_bytes: u64,
}

impl StoredJob {
    pub(crate) fn read(path: &Path) -> Result<StoredJob, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }
}

pub(crate) fn open_raster(
    data_dir: &Path,
    input: &StoredInput,
    value_kind: ValueKind,
    on_single_cells: bool,
) -> Result<Arc<dyn Source>, String> {
    let raster = match input {
        StoredInput::Imagery(asset) => {
            let asset_dir = data_dir.join(asset.to_string());
            match on_single_cells {
                true => imagery::raster_source(&asset_dir, value_kind),
                false => imagery::raster_source_for_neighbours(&asset_dir, value_kind),
            }?
        }
        StoredInput::TerrainUpload { asset, file } => {
            let path = data_dir.join(asset.to_string()).join(file);
            CogSrc::open_file_cells(&path, value_kind, None)
                .and_then(|raster| raster.on_square_grid())
                .map(Arc::from)
                .map_err(|error| error.to_string())?
        }
        StoredInput::Terrain { files } => {
            Arc::new(DemSource::of_files(data_dir.to_path_buf(), files.clone()))
        }
    };
    match value_kind {
        ValueKind::Categorical => ClassRaster::new(raster)
            .map(|classes| Arc::new(classes) as Arc<dyn Source>)
            .map_err(|error| error.to_string()),
        _ => Ok(raster),
    }
}

pub(crate) fn checked_name(name: String) -> Result<String, Refusal> {
    let length = name.chars().count();
    if length == 0 || length > MOST_NAME_CHARACTERS || name.chars().any(char::is_control) {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            format!("name takes 1 to {MOST_NAME_CHARACTERS} characters on one line"),
        ));
    }
    Ok(name)
}

struct UploadedTerrain {
    stored: StoredInput,
    metres_per_height_unit: Option<f64>,
}

async fn uploaded_terrain(db: &Database, asset: &Asset) -> Result<UploadedTerrain, Refusal> {
    let job = db
        .list_jobs_for_asset(asset.id)
        .await
        .map_err(|error| Refusal::server("the terrain's source could not be read", error))?
        .into_iter()
        .next();
    let refuse = |reason: &str| {
        Refusal::new(
            StatusCode::BAD_REQUEST,
            format!("{reason}: upload it again with asset_type imagery"),
        )
    };
    let job = job.ok_or_else(|| refuse("the terrain has no source file"))?;
    if !matches!(
        lowercase_extension(Path::new(&job.input_path)).as_str(),
        "tif" | "tiff"
    ) {
        return Err(refuse("a raster op reads terrain from one GeoTIFF"));
    }
    let options = &job.placement.source_options;
    if options.crs_overrides_the_files {
        return Err(refuse("the terrain's crs is not the one in its file"));
    }
    Ok(UploadedTerrain {
        metres_per_height_unit: options.metres_per_height_unit,
        stored: StoredInput::TerrainUpload {
            asset: asset.id,
            file: job.input_path,
        },
    })
}

pub(crate) struct NamedInput {
    name: String,
    description: String,
    pub(crate) stored: StoredInput,
    pub(crate) metres_per_height_unit: Option<f64>,
}

pub(crate) async fn asset_input(
    state: &AppState,
    id: Uuid,
    claims: &Claims,
) -> Result<NamedInput, Refusal> {
    let asset = viewable_asset(state, id, claims)
        .await
        .map_err(|status| match status {
            StatusCode::NOT_FOUND => Refusal::new(status, format!("no asset {id}")),
            status => status.into(),
        })?;
    if !matches!(asset.status, AssetStatus::Ready) {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "the input is not ready yet",
        ));
    }
    let (stored, metres_per_height_unit) = match asset.asset_type {
        AssetType::Imagery => (StoredInput::Imagery(asset.id), None),
        AssetType::Terrain => {
            let terrain = uploaded_terrain(&state.db, &asset).await?;
            (terrain.stored, terrain.metres_per_height_unit)
        }
        _ => {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                "the input is not a raster",
            ));
        }
    };
    Ok(NamedInput {
        name: asset.name,
        description: format!("asset {id}"),
        stored,
        metres_per_height_unit,
    })
}

fn platform_terrain(request: &RasterOpRequest) -> Result<NamedInput, Refusal> {
    let refuse = |reason: &str| Err(Refusal::new(StatusCode::BAD_REQUEST, reason));
    if request.region.is_none() {
        return refuse("terrain covers the whole earth, so set region to the part the op computes");
    }
    if request.metres_per_height_unit.is_some() {
        return refuse("the heights of terrain are in metres, so leave metres_per_height_unit out");
    }
    if value_kind_of_input(&request.op) == Ok(ValueKind::Categorical) {
        return refuse("terrain has heights, and this op reads a raster of classes");
    }
    Ok(NamedInput {
        name: "terrain".to_string(),
        description: "terrain".to_string(),
        // known when the op's grid is
        stored: StoredInput::Terrain { files: Vec::new() },
        metres_per_height_unit: None,
    })
}

pub(crate) fn refuse_other_systems() -> Result<(), Refusal> {
    // other systems do not count mapped memory in RLIMIT_DATA, so an op there could take all of the server's memory
    if cfg!(not(target_os = "linux")) {
        return Err(Refusal::new(
            StatusCode::NOT_IMPLEMENTED,
            "raster ops run on a Linux server only, where their memory can be limited",
        ));
    }
    Ok(())
}

async fn run_op(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<RunBody>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<StartedOp>), Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    refuse_other_systems()?;
    let Json(body) =
        body.map_err(|rejection| Refusal::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let name = body.name.map(checked_name).transpose()?;
    let mut request = RasterOpRequest {
        op: body.op,
        region: body.region,
        cell_size_metres: body.cell_size,
        metres_per_height_unit: body.metres_per_height_unit,
    };
    let finds_buildings = building_jobs::is_find_buildings(&request.op);
    if finds_buildings {
        building_jobs::refuse_without_a_model()?;
    } else {
        value_kind_of_input(&request.op)
            .map_err(|reason| Refusal::new(StatusCode::BAD_REQUEST, reason))?;
    }
    let input = match body.input {
        InputRaster::Terrain if finds_buildings => {
            return Err(building_jobs::terrain_is_no_photo());
        }
        InputRaster::Asset(id) => asset_input(&state, id, &claims).await?,
        InputRaster::Terrain => platform_terrain(&request)?,
    };
    request.metres_per_height_unit = request
        .metres_per_height_unit
        .or(input.metres_per_height_unit);
    let started = match finds_buildings {
        true => run_past_disconnect(start_buildings(state, claims, input, name, request)).await?,
        false => run_past_disconnect(start_op(state, claims, input, name, request)).await?,
    };
    let audited = AuditedResource(started.asset.id.to_string());
    Ok((StatusCode::ACCEPTED, Extension(audited), Json(started)))
}

// an op reads the ground around its area for the cells at the edge
const TERRAIN_MARGIN_CELLS: f64 = 100.0;
// geoplumb's RasterOpRun reads a source over the whole earth no further than this from the region
const TERRAIN_MARGIN_DEGREES: f64 = 1.0;
// SRTM tiles are about 10 MB to download and 25 MB on the disk
pub(crate) const MOST_DOWNLOADED_TILES: usize = 16;

fn terrain_files(
    elevation: &ElevationSources,
    run: &RasterOpRun,
    region: Option<[f64; 4]>,
) -> Result<Vec<DemFile>, Refusal> {
    let grid = run.grid();
    let margin = TERRAIN_MARGIN_CELLS * grid.pixel_size;
    let around = projected_envelope(run.crs(), &Crs::wgs84(), &grid.bbox().expand(margin))
        .map_err(|error| Refusal::new(StatusCode::BAD_REQUEST, error.to_string()))?;
    let read = match region {
        Some([west, south, east, north]) => {
            // envelopes that cross 180 degrees go all the way around the earth
            let near_the_region =
                Bbox::new(west, south, east, north).expand(TERRAIN_MARGIN_DEGREES);
            around
                .intersection(&near_the_region)
                .expect("the grid is in the region")
        }
        None => around,
    };
    let files = elevation.dem_files(&read);
    check_heights_can_be_read(elevation, &files, MOST_DOWNLOADED_TILES)?;
    Ok(files)
}

pub(crate) fn check_heights_can_be_read(
    elevation: &ElevationSources,
    files: &[DemFile],
    most_downloaded: usize,
) -> Result<(), Refusal> {
    if files.is_empty() {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "no elevation data staged for this region",
        ));
    }
    let not_here = missing_files(elevation, files).count();
    if not_here > most_downloaded {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            format!(
                "the heights of {not_here} square degrees would have to be downloaded, and the most at once is {most_downloaded}: choose a smaller region"
            ),
        ));
    }
    Ok(())
}

fn missing_files<'a>(
    elevation: &'a ElevationSources,
    files: &'a [DemFile],
) -> impl Iterator<Item = &'a DemFile> {
    files
        .iter()
        .filter(|file| !file.is_on_disk(elevation.data_dir()))
}

struct CheckedOp {
    rasters: StoredRasters,
    request: RasterOpRequest,
    memory_bytes: u64,
    asset_type: AssetType,
    grid: ResultGrid,
}

fn check_op(
    elevation: &ElevationSources,
    rasters: StoredRasters,
    request: RasterOpRequest,
    most_memory_bytes: u64,
) -> Result<CheckedOp, Refusal> {
    let data_dir = elevation.data_dir();
    let opened = rasters.open(data_dir, &request.op).map_err(|reason| {
        Refusal::new(
            StatusCode::BAD_REQUEST,
            format!("the input raster cannot be used: {reason}"),
        )
    })?;
    let limits = RasterOpLimits {
        memory_bytes: most_memory_bytes,
        time: LONGEST_ESTIMATED_RUN,
    };
    let run = RasterOpRun::open(opened, &request, limits)?;
    let grid = ResultGrid::new(run.crs(), run.grid())?;
    let rasters = match rasters.has_terrain() {
        true => rasters.with_terrain_files(&terrain_files(elevation, &run, request.region)?),
        false => rasters,
    };
    Ok(CheckedOp {
        asset_type: match run.result() {
            RasterOpResult::Raster { .. } => AssetType::Imagery,
            RasterOpResult::Features => AssetType::Geojson,
        },
        grid,
        memory_bytes: run.memory_bytes(),
        rasters,
        request,
    })
}

const LONGEST_DOWNLOAD: Duration = Duration::from_secs(30);

pub(crate) type BusyUsers = BlockingMutex<BTreeSet<String>>;

// the server downloads two tiles at a time, so each user waits in that line once
static DOWNLOADING_USERS: BusyUsers = BlockingMutex::new(BTreeSet::new());

pub(crate) struct OnlyTurnOfUser {
    busy: &'static BusyUsers,
    user: String,
}

impl OnlyTurnOfUser {
    pub(crate) fn take(busy: &'static BusyUsers, user: &str) -> Option<OnlyTurnOfUser> {
        let mut users = busy.lock().unwrap_or_else(PoisonError::into_inner);
        users.insert(user.to_string()).then(|| OnlyTurnOfUser {
            busy,
            user: user.to_string(),
        })
    }
}

impl Drop for OnlyTurnOfUser {
    fn drop(&mut self) {
        self.busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.user);
    }
}

pub(crate) async fn download_missing_heights(
    elevation: &ElevationSources,
    files: &[DemFile],
    user: &str,
) -> Result<(), Refusal> {
    let missing: Vec<&DemFile> = missing_files(elevation, files).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let _turn = OnlyTurnOfUser::take(&DOWNLOADING_USERS, user).ok_or_else(|| {
        Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            "heights for another of your requests are being downloaded, run this one after that",
        )
    })?;
    let downloads = async {
        for file in &missing {
            elevation.download(file).await?;
        }
        Ok(())
    };
    match tokio::time::timeout(LONGEST_DOWNLOAD, downloads).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(gap)) => {
            let gap: ElevationGap = gap;
            tracing::warn!("no heights for a raster request: {}", gap.message());
            Err(Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "the heights of this region could not be downloaded, try again later",
            ))
        }
        Err(_) => Err(Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "{} of {} files with the heights of this region were still not here after {} seconds, try again to go on with the download",
                missing_files(elevation, files).count(),
                missing.len(),
                LONGEST_DOWNLOAD.as_secs()
            ),
        )),
    }
}

async fn start_op(
    state: Arc<AppState>,
    claims: Claims,
    input: NamedInput,
    name: Option<String>,
    request: RasterOpRequest,
) -> Result<StartedOp, Refusal> {
    let rasters = StoredRasters::of_request(&state, &claims, input.stored, &request.op).await?;
    let elevation = state.elevation_sources();
    let most_memory_bytes = state.job_queue.most_bytes_of_a_job();
    let CheckedOp {
        rasters: stored_rasters,
        request,
        memory_bytes,
        asset_type,
        grid,
    } = tokio::task::spawn_blocking(move || {
        check_op(&elevation, rasters, request, most_memory_bytes)
    })
    .await
    .map_err(|error| Refusal::server("the op could not be checked", error))??;
    if let Some(files) = stored_rasters.terrain_files() {
        download_missing_heights(&state.elevation_sources(), files, &claims.sub).await?;
    }

    let op_name = request.op["kind"].as_str().unwrap_or_default();
    let result = NewResult {
        name: name.unwrap_or_else(|| format!("{op_name} of {}", input.name)),
        description: format!("{} of {}", described_op(&request.op), input.description),
        asset_type,
        grid: Some(grid),
        placement: ModelPlacement::default(),
        stored: StoredJob {
            work: StoredWork::Op {
                rasters: stored_rasters,
                request,
            },
            memory_bytes,
        },
    };
    submit(state, claims.sub, result).await
}

async fn start_buildings(
    state: Arc<AppState>,
    claims: Claims,
    input: NamedInput,
    name: Option<String>,
    request: RasterOpRequest,
) -> Result<StartedOp, Refusal> {
    let StoredInput::Imagery(photo) = input.stored else {
        return Err(building_jobs::terrain_is_no_photo());
    };
    let description = format!("{} of {}", described_op(&request.op), input.description);
    let work = BuildingsWork { photo, request };
    let data_dir = state.data_dir.clone();
    let most_memory_bytes = state.job_queue.most_bytes_of_a_job();
    let (work, checked) = tokio::task::spawn_blocking(move || {
        let checked = work.check(&data_dir, most_memory_bytes);
        (work, checked)
    })
    .await
    .map_err(|error| Refusal::server("the photo could not be checked", error))?;
    let CheckedPhoto { grid, memory_bytes } = checked?;
    let result = NewResult {
        name: name.unwrap_or_else(|| format!("buildings of {}", input.name)),
        description,
        asset_type: AssetType::Geojson,
        grid: Some(grid),
        placement: ModelPlacement::default(),
        stored: StoredJob {
            work: StoredWork::Buildings(work),
            memory_bytes,
        },
    };
    submit(state, claims.sub, result).await
}

pub(crate) struct NewResult {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) asset_type: AssetType,
    pub(crate) grid: Option<ResultGrid>,
    pub(crate) placement: ModelPlacement,
    pub(crate) stored: StoredJob,
}

// two requests at once both count the jobs before either adds one
static SUBMITTING: Mutex<()> = Mutex::const_new(());

pub(crate) async fn submit(
    state: Arc<AppState>,
    owner: String,
    result: NewResult,
) -> Result<StartedOp, Refusal> {
    refuse_full_disk(&state.data_dir)
        .map_err(|reason| Refusal::new(StatusCode::INSUFFICIENT_STORAGE, reason))?;
    state.storage.refuse_when_full(&owner).await?;
    let _submitting = SUBMITTING.lock().await;
    let waiting = state
        .db
        .queued_jobs()
        .await
        .map_err(|error| Refusal::server("the job queue could not be read", error))?
        .iter()
        .filter(|queued| is_op(&queued.job) && queued.owner_id.as_ref() == Some(&owner))
        .count();
    if waiting >= MOST_WAITING_OPS_PER_USER {
        return Err(Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "{waiting} of your raster ops are waiting already, run this one when some have ended"
            ),
        ));
    }

    let NewResult {
        name,
        description,
        asset_type,
        grid,
        placement,
        stored,
    } = result;
    let asset = Asset {
        id: Uuid::new_v4(),
        name,
        asset_type,
        status: AssetStatus::Uploading,
        created_at: jiff::Timestamp::now(),
        tile_count: 0,
        size_bytes: 0,
        description,
        tags: vec![RASTER_OP_TAG.to_string()],
        owner_id: Some(owner),
        tile_access: TileAccess::private(),
        converted_from: None,
    };
    let asset_dir = state.data_dir.join(asset.id.to_string());
    let not_stored =
        |error: &dyn std::fmt::Display| Refusal::server("the raster op could not be stored", error);
    let request_json = serde_json::to_vec(&stored).map_err(|error| not_stored(&error))?;
    let input_dir = asset_dir.join("input");
    tokio::fs::create_dir_all(&input_dir)
        .await
        .map_err(|error| not_stored(&error))?;
    tokio::fs::write(input_dir.join(REQUEST_FILE), request_json)
        .await
        .map_err(|error| not_stored(&error))?;
    state
        .db
        .create_asset(&asset)
        .await
        .map_err(|error| not_stored(&error))?;
    let job = state
        .job_queue
        .submit_op(
            asset.id,
            stored_input_path(REQUEST_FILE.as_ref()),
            stored.work.job_format(),
            placement,
        )
        .await
        .map_err(|error| not_stored(&error))?;
    Ok(StartedOp {
        asset,
        job_id: job.id,
        grid,
    })
}

pub(crate) fn memory_needed(request_file: &Path) -> Result<u64, String> {
    StoredJob::read(request_file).map(|stored| stored.memory_bytes)
}

fn memory_beside_the_op() -> u64 {
    let processors = std::thread::available_parallelism().map_or(1, |count| count.get()) as u64;
    // geoplumb resamples a tile on every processor with a thread for every processor, and a thread's stack is 2 MiB
    let resampling_stacks = 2 * processors * processors;
    // an op estimated at 102 MiB took 75 MiB of private memory on one processor and 152 MiB on 12
    (64 + 8 * processors + resampling_stacks) << 20
}

#[cfg(not(unix))]
const SIGABRT: i32 = 6;
#[cfg(not(unix))]
const SIGXFSZ: i32 = 25;

#[cfg(unix)]
fn signal_of(status: &ExitStatus) -> Option<i32> {
    status.signal()
}

#[cfg(not(unix))]
fn signal_of(_status: &ExitStatus) -> Option<i32> {
    None
}

fn run_failure(failure: ProcessFailure, limits: ProcessLimits, memory_bytes: u64) -> AssetFailure {
    // the texts of rust's allocator, of zlib-rs, and of tokio, rayon and std when there is no memory for a thread's stack
    const OUT_OF_MEMORY_TEXTS: [&str; 6] = [
        "memory allocation of",
        "Cannot allocate memory",
        "MemError",
        "OS can't spawn worker thread",
        "ThreadPoolBuildError",
        "failed to spawn thread",
    ];
    let ran_out_of_memory =
        |stderr: &str| OUT_OF_MEMORY_TEXTS.iter().any(|text| stderr.contains(text));
    AssetFailure::Server(match failure {
        ProcessFailure::Cancelled => return AssetFailure::Cancelled,
        ProcessFailure::NotStarted(error) => format!("the raster op could not be started: {error}"),
        ProcessFailure::TimedOut { stderr } => {
            tracing::error!("a raster op ran out of time: {stderr}");
            format!(
                "the raster op was stopped after {} minutes, choose a larger cell size or a smaller region",
                limits.timeout.as_secs() / 60
            )
        }
        ProcessFailure::Exited { status, .. } if signal_of(&status) == Some(SIGXFSZ) => format!(
            "the result did not fit in the {} MiB of disk that the server has for it, choose a larger cell size or a smaller region, or delete results you no longer need",
            limits.file_bytes >> 20
        ),
        ProcessFailure::Exited { stderr, .. } if ran_out_of_memory(&stderr) => format!(
            "the raster op needed more than its {} MiB of memory, choose a larger cell size or a smaller region",
            memory_bytes >> 20
        ),
        ProcessFailure::Exited { status, stderr } if status.code() == Some(1) => stderr,
        // rust aborts when a panic finds no memory to unwind with, and stderr can lack the first cause
        ProcessFailure::Exited { status, stderr } if signal_of(&status) == Some(SIGABRT) => {
            tracing::error!("a raster op was aborted: {stderr}");
            format!(
                "the raster op was aborted, most likely because it needed more than its {} MiB of memory, choose a larger cell size or a smaller region",
                memory_bytes >> 20
            )
        }
        ProcessFailure::Exited { status, stderr } => {
            tracing::error!("a raster op stopped with {status}: {stderr}");
            format!("the raster op stopped with {status}")
        }
    })
}

async fn disk_filled_up(data_dir: &Path) -> String {
    loop {
        tokio::time::sleep(DISK_CHECK_INTERVAL).await;
        if let Err(reason) = refuse_full_disk(data_dir) {
            return reason;
        }
    }
}

pub(crate) struct OpRun<'a> {
    pub(crate) data_dir: &'a Path,
    pub(crate) request_file: &'a Path,
    pub(crate) output_dir: &'a Path,
    pub(crate) memory_bytes: u64,
    pub(crate) cancellation: &'a CancellationToken,
    // also cancelled when the op has to give way
    pub(crate) stop: &'a CancellationToken,
    pub(crate) progress: &'a JobProgress,
}

enum EndedEarly {
    DiskFull(String),
    BetweenParts(StoppedBetweenParts),
}

pub(crate) async fn run_job(op: OpRun<'_>) -> Result<(), AssetFailure> {
    let OpRun {
        data_dir,
        request_file,
        output_dir,
        memory_bytes,
        cancellation,
        stop,
        progress,
    } = op;
    let disk_bytes = disk_for_new_files(data_dir)?;
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::new(program);
    command
        .arg("raster-op")
        .args([data_dir, request_file, output_dir])
        // the server's environment has the JWT secret
        .env_clear()
        // glibc keeps freed memory in up to 8 arenas a processor
        .env("MALLOC_ARENA_MAX", "2");
    if let Some(proj_data) = std::env::var_os("PROJ_DATA") {
        command.env("PROJ_DATA", proj_data);
    }
    let work = StoredJob::read(request_file)?.work;
    if let StoredWork::Scene(_) = work {
        raw_scenes::run_behind_other_work(&mut command);
    }
    let finds_buildings = matches!(work, StoredWork::Buildings(_));
    if finds_buildings {
        building_jobs::model_from_env()?
            .ok_or_else(|| building_jobs::NO_MODEL.to_string())?
            .add_to(&mut command);
    }
    let limits = ProcessLimits {
        timeout: work.longest_run(),
        // 40 bands and blocks of 4096 x 4096 cells took a third more addresses than memory
        memory_bytes: memory_bytes + memory_bytes / 3 + memory_beside_the_op(),
        file_bytes: LARGEST_RESULT_BYTES.min(disk_bytes),
    };
    let watch = PartsWatch {
        asset_dir: output_dir
            .parent()
            .expect("the output is in the directory of the asset"),
        give_way: stop,
        progress,
    };
    let stop = match finds_buildings {
        true => cancellation.child_token(),
        false => stop.child_token(),
    };
    let mut run = pin!(run_limited(command, limits, &stop));
    let ended_early = tokio::select! {
        ended = &mut run => {
            return ended.map_err(|failure| run_failure(failure, limits, memory_bytes));
        }
        reason = disk_filled_up(data_dir) => EndedEarly::DiskFull(reason),
        reason = watch.until_it_has_to_stop(), if finds_buildings => EndedEarly::BetweenParts(reason),
    };
    stop.cancel();
    // the job's files are deleted next, and the process still writes them until it has ended
    let _ = run.await;
    Err(match ended_early {
        EndedEarly::DiskFull(reason) => AssetFailure::Server(reason),
        EndedEarly::BetweenParts(StoppedBetweenParts::GaveWay) => AssetFailure::Cancelled,
        EndedEarly::BetweenParts(StoppedBetweenParts::Stalled) => {
            AssetFailure::Server(building_jobs::stalled())
        }
    })
}

pub async fn run_request(
    data_dir: &Path,
    request_file: &Path,
    output_dir: &Path,
) -> Result<(), String> {
    match StoredJob::read(request_file)?.work {
        StoredWork::Op { rasters, request } => {
            run_stored_op(data_dir, &rasters, &request, output_dir).await
        }
        StoredWork::Surface(surface) => {
            let file = output_dir.join(RASTER_FILE);
            create_directory_of(&file)?;
            let summary = surfaces::write(&surface, &file)?;
            describe_raster(
                &file,
                output_dir,
                Some(surfaces::crs_of(&surface)),
                false,
                None,
                summary,
            )
        }
        StoredWork::Scan(work) => work.run(data_dir, output_dir),
        StoredWork::ImagePeriod(plan) => {
            let file = output_dir.join(RASTER_FILE);
            create_directory_of(&file)?;
            let summary = image_periods::write(&plan, request_file, &file).await?;
            describe_raster(
                &file,
                output_dir,
                Some(format!("EPSG:{}", plan.epsg)),
                false,
                None,
                summary,
            )
        }
        StoredWork::Scene(scene) => {
            let file = output_dir.join(RASTER_FILE);
            create_directory_of(&file)?;
            let summary = scene.write(data_dir, &file).await?;
            describe_raster(
                &file,
                output_dir,
                Some(scene.crs()),
                false,
                None,
                Value::Null,
            )?;
            imagery::describe_scene(output_dir, scene.colour_bands(), summary)
        }
        StoredWork::Buildings(work) => work.write(data_dir, output_dir).await,
    }
}

pub(crate) fn not_written(error: impl std::fmt::Display) -> String {
    format!("the result could not be written: {error}")
}

pub(crate) fn create_directory_of(file: &Path) -> Result<(), String> {
    std::fs::create_dir_all(file.parent().expect("the result is in a directory"))
        .map_err(not_written)
}

pub(crate) fn describe_raster(
    file: &Path,
    output_dir: &Path,
    crs: Option<String>,
    is_categorical: bool,
    transparent_class: Option<f64>,
    mut summary: Value,
) -> Result<(), String> {
    if is_categorical {
        classes::add_colors(&mut summary);
    }
    let form = ImageryForm {
        crs,
        asset_type: Some("imagery".to_string()),
        ..ImageryForm::default()
    };
    imagery::prepare_upload(file, output_dir, AssetType::Imagery, &form)
        .and_then(|_| {
            imagery::describe_op_result(output_dir, is_categorical, transparent_class, summary)
        })
        .map_err(|error| format!("the result cannot be drawn: {error}"))
}

async fn run_stored_op(
    data_dir: &Path,
    rasters: &StoredRasters,
    request: &RasterOpRequest,
    output_dir: &Path,
) -> Result<(), String> {
    let opened = rasters
        .open(data_dir, &request.op)
        .map_err(|error| format!("the input raster cannot be used: {error}"))?;
    let run = RasterOpRun::open(opened, request, RasterOpLimits::NONE)
        .map_err(|refusal| refusal.to_string())?;
    let crs = run.crs().epsg().map(|code| format!("EPSG:{code}"));

    let result = run.result();
    let file = output_dir.join(match result {
        RasterOpResult::Raster { .. } => RASTER_FILE.to_string(),
        RasterOpResult::Features => format!("{DOCUMENT_DIRECTORY}/{GEOJSON_DOCUMENT}"),
    });
    create_directory_of(&file)?;
    let transparent_class = run.transparent_class();
    let summary = serde_json::to_value(run.write(&file).await?).map_err(not_written)?;
    let RasterOpResult::Raster { is_categorical, .. } = result else {
        return std::fs::write(file.with_file_name(SUMMARY_DOCUMENT), summary.to_string())
            .map_err(not_written);
    };
    describe_raster(
        &file,
        output_dir,
        crs,
        is_categorical,
        transparent_class,
        summary,
    )
}

async fn raster_file(state: &AppState, asset: &Asset) -> Result<PathBuf, Refusal> {
    let asset_dir = state.data_dir.join(asset.id.to_string());
    let manifest = imagery::read_manifest(&state.data_dir, asset.id)
        .await
        .map_err(|error| Refusal::server("the raster could not be read", error))?
        .ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, "the asset has no raster file"))?;
    manifest
        .only_file(&asset_dir)
        .ok_or_else(|| Refusal::new(StatusCode::CONFLICT, "the asset is made of several files"))
}

async fn download_raster(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<Uuid>,
    request: Request,
) -> Result<Response, Refusal> {
    let claims = users::claims_from_headers(request.headers())?;
    let asset = viewable_asset(&state, id, &claims).await?;
    let path = raster_file(&state, &asset).await?;
    served_download(&path, request, "image/tiff", &format!("raster-{id}.tif")).await
}

pub(crate) async fn served_download(
    path: &Path,
    request: Request,
    content_type: &str,
    file_name: &str,
) -> Result<Response, Refusal> {
    // ServeFile answers Range and If-Range requests
    let served = ServeFile::new(path)
        .try_call(request)
        .await
        .map_err(|error| Refusal::server("the file could not be read", error))?;
    let mut response = served.into_response();
    let disposition = format!("attachment; filename=\"{file_name}\"");
    for (name, value) in [
        (header::CONTENT_TYPE, content_type),
        (header::CONTENT_DISPOSITION, disposition.as_str()),
        (header::CACHE_CONTROL, "private, no-store"),
    ] {
        let value = HeaderValue::from_str(value).expect("these header values are ASCII");
        response.headers_mut().insert(name, value);
    }
    Ok(response)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn shown_failure(script: &str, limits: ProcessLimits) -> String {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", script]);
        let failure = run_limited(command, limits, &CancellationToken::new())
            .await
            .unwrap_err();
        run_failure(failure, limits, 300 << 20).to_string()
    }

    #[tokio::test]
    async fn a_run_past_a_limit_names_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("result");
        let limits = ProcessLimits {
            timeout: Duration::from_secs(60),
            memory_bytes: 1 << 30,
            file_bytes: 2 << 20,
        };
        let write = format!("exec head -c 9000000 /dev/zero > {}", file.display());
        let shown = shown_failure(&write, limits).await;
        assert!(shown.contains("fit in the 2 MiB of disk"), "{shown}");
        let shown = shown_failure("kill -ABRT $$", limits).await;
        assert!(shown.contains("needed more than its 300 MiB"), "{shown}");
        let shown = shown_failure("echo '  left: MemError' >&2; exit 101", limits).await;
        assert!(shown.contains("needed more than its 300 MiB"), "{shown}");
    }
}
