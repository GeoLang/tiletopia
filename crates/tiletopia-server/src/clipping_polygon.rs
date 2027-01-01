use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Extension, Router, extract::State, http::StatusCode, middleware, response::Json, routing::post,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::json;
use tiletopia_core::BoundingVolume;
use tiletopia_core::spatial::enu_to_ecef_matrix;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::ifc_elements::ecef_to_geodetic;
use uuid::Uuid;

use crate::asset_clip::{
    ClipFormat, ClipSource, clip_source_of_tileset, for_each_placed_batch, root_tile_of,
};
use crate::asset_failure::AssetFailure;
use crate::asset_tiles::TileAccess;
use crate::audit::AuditedResource;
use crate::base_terrain::TerrainAccess;
use crate::clip_area::transformed;
use crate::cut_limits::{CutPlace, Deadline};
use crate::db::{JobRecord, JobStatus};
use crate::elements::{invalid_parameter, readable_asset, server_failure};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::footprint::FootprintGrid;
use crate::hosted_documents::{DOCUMENT_DIRECTORY, GEOJSON_DOCUMENT};
use crate::ion_compat::{AssetReader, IonAsset, IonError, to_ion_asset};
use crate::ion_upload::refuse_limited_token;
use crate::job_queue::{main_files, point_cloud_upload_reference};
use crate::photogrammetry::placement::to_east_north_up;
use crate::tilings::refuse_replaced_tiling;
use crate::user_storage::{MeasuredFiles, measure};
use crate::{AppState, Asset, AssetStatus, AssetType, users};

const DEFAULT_GRID_SIZE: f64 = 4096.0;
const MOST_GRID_SIZE: f64 = 8192.0;
const MOST_GRID_CELLS: u64 = 8194 * 8194;

// tracing an outline takes about 200 bytes for each edge of a cell
const MOST_OUTLINE_EDGES: usize = 1_000_000;

// two cells hold the staircase a slanted wall leaves on the grid
const AUTOMATIC_TOLERANCE_CELLS: f64 = 2.0;

pub fn clipping_polygon_routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/v1/assets/clipping-polygon",
        post(create_clipping_polygon).layer(middleware::from_fn(users::require_editor)),
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClippingPolygonRequest {
    asset_id: i64,
    #[serde(default)]
    options: ClippingPolygonOptions,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct ClippingPolygonOptions {
    resolution: f64,
    grid_size: f64,
    simplification_tolerance: f64,
}

impl Default for ClippingPolygonOptions {
    fn default() -> Self {
        ClippingPolygonOptions {
            resolution: 0.0,
            grid_size: DEFAULT_GRID_SIZE,
            simplification_tolerance: 0.0,
        }
    }
}

impl ClippingPolygonOptions {
    fn check(&self) -> Result<(), IonError> {
        if !(self.resolution >= 0.0 && self.simplification_tolerance >= 0.0) {
            return Err(invalid_parameter(
                "resolution and simplificationTolerance are metres from 0 up",
            ));
        }
        if !(1.0..=MOST_GRID_SIZE).contains(&self.grid_size) {
            return Err(invalid_parameter(format!(
                "gridSize takes 1 to {MOST_GRID_SIZE}"
            )));
        }
        Ok(())
    }

    fn cell_over(&self, low: [f64; 2], high: [f64; 2], least_automatic: f64) -> f64 {
        if self.resolution > 0.0 {
            return self.resolution;
        }
        let longest_side = (high[0] - low[0]).max(high[1] - low[1]);
        // 1 mm keeps a grid cell above zero for an asset with no width
        (longest_side / self.grid_size)
            .max(least_automatic)
            .max(1e-3)
    }

    fn outlines(&self, mut grid: FootprintGrid) -> Result<Vec<Vec<[f64; 2]>>, AssetFailure> {
        grid.fill_courtyards();
        while grid.outline_edges() > MOST_OUTLINE_EDGES {
            if self.resolution > 0.0 {
                return Err(AssetFailure::UploadedData(format!(
                    "the outline has over {MOST_OUTLINE_EDGES} edges: send a larger resolution"
                )));
            }
            grid = grid.with_cells_twice_as_large();
        }
        let tolerance = if self.simplification_tolerance > 0.0 {
            self.simplification_tolerance
        } else {
            grid.cell() * AUTOMATIC_TOLERANCE_CELLS
        };
        Ok(grid.outlines(tolerance))
    }
}

struct Footprint {
    outlines: Vec<Vec<[f64; 2]>>,
    to_ecef: [f64; 16],
    height: f64,
}

impl Footprint {
    fn geojson(&self, name: &str) -> serde_json::Value {
        let polygons: Vec<serde_json::Value> = self
            .outlines
            .iter()
            .map(|ring| {
                let mut corners: Vec<[f64; 2]> = ring
                    .iter()
                    .map(|&[x, y]| {
                        let ecef = transformed(&self.to_ecef, [x, y, self.height]);
                        let (latitude, longitude, _) = ecef_to_geodetic(ecef);
                        [longitude.to_degrees(), latitude.to_degrees()]
                    })
                    .collect();
                corners.push(corners[0]);
                json!([corners])
            })
            .collect();
        let geometry = match polygons.as_slice() {
            [polygon] => json!({ "type": "Polygon", "coordinates": polygon }),
            polygons => json!({ "type": "MultiPolygon", "coordinates": polygons }),
        };
        json!({
            "type": "FeatureCollection",
            "features": [{
                "type": "Feature",
                "properties": { "name": name },
                "geometry": geometry,
            }],
        })
    }
}

fn mesh_footprint(
    source: &crate::dxf_export::MeshSource,
    tileset_dir: &Path,
    terrain: &TerrainAccess,
    options: ClippingPolygonOptions,
) -> Result<Footprint, AssetFailure> {
    let root = root_tile_of(tileset_dir)?;
    let BoundingVolume::Box { r#box: bounds } = root.bounding_volume else {
        return Err(AssetFailure::Server(
            "the asset's root tile has no box".to_string(),
        ));
    };
    let half_extents =
        [0, 1].map(|axis| bounds[3 + axis].abs() + bounds[6 + axis].abs() + bounds[9 + axis].abs());
    let low = [0, 1].map(|axis| bounds[axis] - half_extents[axis]);
    let high = [0, 1].map(|axis| bounds[axis] + half_extents[axis]);
    let cell = options.cell_over(low, high, 0.0);
    let mut grid =
        FootprintGrid::new(low, high, cell, MOST_GRID_CELLS).map_err(AssetFailure::UploadedData)?;
    let deadline = Deadline::from_now();
    let mut placement = None;
    for_each_placed_batch(source, tileset_dir, terrain, |batch, to_ecef| {
        placement = Some(*to_ecef);
        for mesh in batch {
            for triangle in mesh.indices.as_chunks::<3>().0 {
                deadline.check()?;
                let corners = triangle.map(|vertex| {
                    let [x, y, _] = mesh.positions[vertex as usize];
                    [x, y]
                });
                if corners.iter().flatten().all(|value| value.is_finite()) {
                    grid.cover_triangle(corners);
                }
            }
        }
        Ok(())
    })?;
    let to_ecef = placement
        .ok_or_else(|| AssetFailure::UploadedData("the asset has no geometry".to_string()))?;
    Ok(Footprint {
        outlines: options.outlines(grid)?,
        to_ecef,
        height: bounds[2],
    })
}

fn point_footprint(
    job: &JobRecord,
    options: ClippingPolygonOptions,
) -> Result<Footprint, AssetFailure> {
    let upload =
        point_cloud_upload_reference(&job.placement).map_err(AssetFailure::UploadedData)?;
    let located = tiletopia_ingest::read_merged_point_cloud(
        &main_files(Path::new(&job.input_path))?,
        &upload,
        JOB_BUDGET_BYTES,
        &TilingProgress::unreported(),
    )?;
    let earth_position = |point| {
        located
            .earth_position(point)
            .map_err(|error| AssetFailure::UploadedData(error.to_string()))
    };
    let points = located.cloud.points();
    let first = points
        .first()
        .ok_or_else(|| AssetFailure::UploadedData("the asset has no points".to_string()))?;
    let (latitude, longitude, height) = ecef_to_geodetic(earth_position(first)?);
    let to_ecef = enu_to_ecef_matrix(latitude, longitude, height);
    let plan_of = |point| -> Result<[f64; 2], AssetFailure> {
        let [x, y, _] = to_east_north_up(&to_ecef, earth_position(point)?);
        Ok([x, y])
    };
    let deadline = Deadline::from_now();
    let mut low = [f64::INFINITY; 2];
    let mut high = [f64::NEG_INFINITY; 2];
    for point in points {
        deadline.check()?;
        let point = plan_of(point)?;
        for axis in 0..2 {
            low[axis] = low[axis].min(point[axis]);
            high[axis] = high[axis].max(point[axis]);
        }
    }
    // evenly spread points are this far apart, so a cell of twice that is seldom empty
    let spacing = ((high[0] - low[0]) * (high[1] - low[1]) / points.len() as f64).sqrt();
    let cell = options.cell_over(low, high, spacing * 2.0);
    let mut grid =
        FootprintGrid::new(low, high, cell, MOST_GRID_CELLS).map_err(AssetFailure::UploadedData)?;
    for point in points {
        deadline.check()?;
        grid.cover_point(plan_of(point)?);
    }
    grid.close_gaps();
    Ok(Footprint {
        outlines: options.outlines(grid)?,
        to_ecef,
        height: 0.0,
    })
}

fn write_document(
    source: &ClipSource,
    terrain: &TerrainAccess,
    options: ClippingPolygonOptions,
    name: &str,
    directory: &Path,
) -> Result<u64, AssetFailure> {
    let footprint = match source {
        ClipSource::Meshes { source, tiling } => {
            mesh_footprint(source, &tiling.directory, terrain, options)?
        }
        ClipSource::PointCloud { job } => point_footprint(job, options)?,
        ClipSource::Splats { .. } | ClipSource::DrapedTerrain { .. } => {
            return Err(AssetFailure::Server(
                "splats and terrain have no clipping polygon".to_string(),
            ));
        }
    };
    if footprint.outlines.is_empty() {
        return Err(AssetFailure::UploadedData(
            "the asset covers no ground".to_string(),
        ));
    }
    let document = serde_json::to_vec(&footprint.geojson(name))
        .map_err(|error| AssetFailure::Server(error.to_string()))?;
    std::fs::create_dir_all(directory)
        .and_then(|()| std::fs::write(directory.join(GEOJSON_DOCUMENT), &document))
        .map_err(|error| format!("writing the clipping polygon failed: {error}"))?;
    Ok(document.len() as u64)
}

async fn create_clipping_polygon(
    State(state): State<Arc<AppState>>,
    caller: AssetReader,
    body: Result<Json<ClippingPolygonRequest>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<IonAsset>), IonError> {
    let Json(request) = body.map_err(|rejection| invalid_parameter(rejection.body_text()))?;
    request.options.check()?;
    refuse_limited_token(&caller)?;
    let (source_asset, _) = readable_asset(&state, &caller, &request.asset_id.to_string()).await?;
    // GLTF is the format splats are refused for, and they have no outline here either
    let source = clip_source_of_tileset(&state, &source_asset, ClipFormat::Gltf).await?;

    state.storage.refuse_when_full(&caller.claims().sub).await?;

    let created_at = Timestamp::now();
    let asset = Asset {
        id: Uuid::new_v4(),
        name: format!("{} clipping polygon", source_asset.name),
        asset_type: AssetType::Geojson,
        status: AssetStatus::Tiling,
        created_at,
        tile_count: 0,
        size_bytes: 0,
        description: String::new(),
        tags: Vec::new(),
        owner_id: Some(caller.claims().sub.clone()),
        tile_access: TileAccess::private(),
        converted_from: None,
    };
    let job = JobRecord {
        id: Uuid::new_v4(),
        asset_id: asset.id,
        // the worker takes queued jobs only, and a restart fails the running ones
        status: JobStatus::Running,
        progress: 0.0,
        input_path: String::new(),
        output_format: "geojson".to_string(),
        created_at,
        started_at: Some(created_at),
        completed_at: None,
        error: None,
        points_processed: 0,
        tiles_written: 0,
        placement: Default::default(),
        mesh_compression: Default::default(),
        texture_compression: Default::default(),
        photogrammetry_preset: Default::default(),
    };
    let create_failed =
        |error: sqlx::Error| server_failure("the clipping polygon could not be created", error);
    let ion_id = state.db.create_asset(&asset).await.map_err(create_failed)?;
    state.db.create_job(&job).await.map_err(create_failed)?;

    let answer = to_ion_asset(&asset, ion_id, String::new(), false, None, Vec::new());
    let audited = AuditedResource(asset.id.to_string());
    tokio::spawn(run_clipping_polygon(
        Arc::clone(&state),
        asset,
        job,
        source,
        request.options,
    ));
    // ion's openapi spec answers this call with 200
    Ok((StatusCode::OK, Extension(audited), Json(answer)))
}

async fn written_polygon(
    state: &AppState,
    source: ClipSource,
    options: ClippingPolygonOptions,
    name: String,
    directory: PathBuf,
) -> Result<u64, AssetFailure> {
    let terrain = state.terrain_access(&source.source_options()).await?;
    let read_tilings = [source.tiling(), terrain.base_tiling.clone()];
    let build_slot = state.build_slots.take().await;
    let written = tokio::task::spawn_blocking(move || {
        let _build_slot = build_slot;
        write_document(&source, &terrain, options, &name, &directory)
    })
    .await
    .map_err(|error| AssetFailure::Server(format!("the clipping polygon stopped: {error}")))?;
    for tiling in &read_tilings {
        refuse_replaced_tiling(&state.db, tiling.as_ref()).await?;
    }
    written
}

async fn run_clipping_polygon(
    state: Arc<AppState>,
    mut asset: Asset,
    mut job: JobRecord,
    source: ClipSource,
    options: ClippingPolygonOptions,
) {
    let _place = CutPlace::of_owner(asset.owner_id.as_deref().unwrap_or_default()).await;
    let asset_dir: PathBuf = state.data_dir.join(asset.id.to_string());
    let directory = asset_dir.join(DOCUMENT_DIRECTORY);
    let claim = state
        .storage
        .claim(asset.owner_id.as_deref().unwrap_or_default());
    let written = async {
        let name = asset.name.clone();
        let bytes = written_polygon(&state, source, options, name, directory.clone()).await?;
        if let Err(full) = claim.make_room(bytes).await {
            crate::ion_upload::remove_dir_if_present(&directory).await?;
            return Err(full.into());
        }
        Ok::<u64, AssetFailure>(bytes)
    }
    .await;
    measure(&state.db, &state.data_dir, MeasuredFiles::Asset(asset.id)).await;

    job.completed_at = Some(Timestamp::now());
    match written {
        Ok(bytes) => {
            asset.size_bytes = bytes;
            asset.status = AssetStatus::Ready;
            job.status = JobStatus::Done;
            job.progress = 1.0;
        }
        Err(failure) => {
            tracing::warn!("the clipping polygon asset {} failed: {failure}", asset.id);
            asset.status = failure.asset_status();
            job.status = JobStatus::Failed;
            job.error = Some(failure.to_string());
        }
    }
    let asset_is_gone = matches!(state.db.get_asset(asset.id).await, Ok(None));
    if asset_is_gone {
        if let Err(error) = crate::ion_upload::remove_dir_if_present(&asset_dir).await {
            tracing::error!("{error}");
        }
        return;
    }
    if let Err(error) = state.db.update_asset(&asset).await {
        tracing::error!("asset {}: status write failed: {error}", asset.id);
    }
    if let Err(error) = state.db.update_job(&job).await {
        tracing::error!("job {}: status write failed: {error}", job.id);
    }
}
