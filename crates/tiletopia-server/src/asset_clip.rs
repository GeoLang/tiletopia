use std::io::Write;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use geoplumb::window::Bbox;
use serde_json::json;
use tiletopia_core::mesh_tiler::{MeshBatchTiles, MeshData as TiledMesh, MeshTilingConfig};
use tiletopia_core::model_glb::{write_model_glb, write_points_glb};
use tiletopia_core::point_cloud_tiler::{CloudPoint, PointCompression, tile_point_cloud};
use tiletopia_core::spatial::{GeodeticPosition, enu_to_ecef_matrix, geodetic_to_ecef};
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::ifc_reader::bytes_held_by_mesh;
use tiletopia_ingest::splat_reader;
use tiletopia_ingest::{IngestError, Material, MeshData, Texture};
use uuid::Uuid;

use crate::analysis_tiles::{mercator_x, mercator_y};
use crate::asset_failure::AssetFailure;
use crate::asset_files::zip_files;
use crate::base_terrain::TerrainAccess;
use crate::citygml_tiling::{self, placed_city_model};
use crate::clip_area::{ClipArea, MeshClipper, transformed};
use crate::cut_limits::Deadline;
use crate::db::{JobRecord, ModelPlacement};
use crate::dxf_export::{MeshSource, TilesetMeshes, mesh_source};
use crate::elements::element_error;
use crate::elevation::JOB_BUDGET_BYTES;
use crate::imagery::{self, WindowPicture};
use crate::ion_compat::IonError;
use crate::job_queue::{
    MAXIMUM_SPLATS_PER_JOB, job_with_input_in_asset_dir, main_files, point_cloud_upload_crs,
    read_model, turn_z_up, upload_crs,
};
use crate::landxml_placement::is_landxml;
use crate::offline_export::tileset_files;
use crate::photogrammetry::placement::{Georeference, place_in_east_north_up, to_east_north_up};
use crate::raster_files;
use crate::source_options::SourceOptions;
use crate::terrain_mosaic::{DemMeaning, MergedDems};
use crate::tilings::{LiveTiling, live_tiling, refuse_replaced_tiling};
use crate::{AppState, Asset, AssetStatus, AssetType};

const MOST_TERRAIN_SIDE: f64 = 1024.0;

// copernicus GLO-30 samples are one arc second apart
const GLOBAL_TERRAIN_SPACING_DEGREES: f64 = 1.0 / 3600.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ClipFormat {
    Tileset,
    Gltf,
}

pub(crate) enum TerrainHeights {
    Upload {
        path: PathBuf,
        placement: Box<ModelPlacement>,
    },
    Global,
}

pub(crate) enum ClipSource {
    Meshes {
        source: Box<MeshSource>,
        tiling: LiveTiling,
    },
    PointCloud {
        job: Box<JobRecord>,
    },
    Splats {
        path: PathBuf,
        position: Option<GeodeticPosition>,
    },
    DrapedTerrain {
        heights: TerrainHeights,
        imagery_asset_id: Uuid,
    },
}

impl ClipSource {
    pub(crate) fn tiling(&self) -> Option<LiveTiling> {
        match self {
            Self::Meshes { tiling, .. } => Some(tiling.clone()),
            _ => None,
        }
    }

    pub(crate) fn source_options(&self) -> SourceOptions {
        match self {
            Self::Meshes { source, .. } => source.job.placement.source_options.clone(),
            Self::DrapedTerrain {
                heights: TerrainHeights::Upload { placement, .. },
                ..
            } => placement.source_options.clone(),
            _ => SourceOptions::default(),
        }
    }
}

fn not_clippable(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "ASSET_NOT_CLIPPABLE", message)
}

async fn input_job(state: &AppState, asset: &Asset) -> Result<JobRecord, IonError> {
    if !matches!(asset.status, AssetStatus::Ready) {
        return Err(not_clippable(format!(
            "asset {} is {:?}, and only a complete asset is clipped",
            asset.id, asset.status
        )));
    }
    let job = state
        .db
        .list_jobs_for_asset(asset.id)
        .await
        .map_err(|error| {
            crate::elements::server_failure("the asset's tiling job could not be read", error)
        })?
        .into_iter()
        .next()
        .map(|job| job_with_input_in_asset_dir(&job, &state.data_dir.join(asset.id.to_string())))
        .filter(|job| Path::new(&job.input_path).is_file());
    job.ok_or_else(|| {
        not_clippable(format!(
            "asset {} has no source file on this server, and a clip is cut from the source",
            asset.id
        ))
    })
}

pub(crate) async fn clip_source_of_tileset(
    state: &AppState,
    asset: &Asset,
    format: ClipFormat,
) -> Result<ClipSource, IonError> {
    match asset.asset_type {
        AssetType::Model => {
            let source = mesh_source(state, asset, &asset.id.to_string())
                .await
                .map_err(|(_, answer)| {
                    not_clippable(answer["message"].as_str().unwrap_or_default())
                })?;
            let tiling = live_tiling(&state.db, &state.data_dir, asset.id)
                .await
                .map_err(|error| {
                    crate::elements::server_failure("the asset's tiling could not be read", error)
                })?
                .ok_or_else(|| not_clippable(format!("asset {} has no tiles", asset.id)))?;
            Ok(ClipSource::Meshes {
                source: Box::new(source),
                tiling,
            })
        }
        AssetType::PointCloud => {
            let job = input_job(state, asset).await?;
            let path = PathBuf::from(&job.input_path);
            let is_splat = splat_reader::is_splat_capture(&path)
                .map_err(|error| not_clippable(format!("asset {}: {error}", asset.id)))?;
            if !is_splat {
                return Ok(ClipSource::PointCloud { job: Box::new(job) });
            }
            if format == ClipFormat::Gltf {
                return Err(not_clippable(
                    "a Gaussian splat asset is clipped to TILESET, and GLTF is not written for one",
                ));
            }
            Ok(ClipSource::Splats {
                path,
                position: job.placement.position(),
            })
        }
        _ => Err(not_clippable(format!(
            "asset {} is {:?}: one 3DTILES model or point cloud, or a TERRAIN and IMAGERY pair, is clipped",
            asset.id, asset.asset_type
        ))),
    }
}

pub(crate) async fn uploaded_terrain(
    state: &AppState,
    asset: &Asset,
) -> Result<TerrainHeights, IonError> {
    let job = input_job(state, asset).await?;
    Ok(TerrainHeights::Upload {
        path: PathBuf::from(job.input_path),
        placement: Box::new(job.placement),
    })
}

struct ClipFrame {
    to_ecef: [f64; 16],
    extras: serde_json::Value,
}

impl ClipFrame {
    fn of(area: &ClipArea) -> Self {
        let [longitude, latitude] = area.centre_degrees();
        let to_ecef = enu_to_ecef_matrix(latitude.to_radians(), longitude.to_radians(), 0.0);
        ClipFrame {
            to_ecef,
            extras: json!({
                "longitude": longitude,
                "latitude": latitude,
                "height": 0.0,
                "eastNorthUpToEcef": to_ecef,
            }),
        }
    }

    fn local(&self, ecef: [f64; 3]) -> [f64; 3] {
        to_east_north_up(&self.to_ecef, ecef)
    }

    fn take_mesh(&self, mesh: &mut MeshData, source_to_ecef: &[f64; 16]) {
        for position in &mut mesh.positions {
            *position = self.local(transformed(source_to_ecef, *position));
        }
        let origin = self.local(transformed(source_to_ecef, [0.0; 3]));
        for normal in &mut mesh.normals {
            let tip = self.local(transformed(source_to_ecef, normal.map(f64::from)));
            *normal = std::array::from_fn(|axis| (tip[axis] - origin[axis]) as f32);
        }
    }
}

fn nothing_inside() -> AssetFailure {
    AssetFailure::UploadedData("the asset has no geometry inside the clip area".to_string())
}

pub(crate) fn root_tile_of(tileset_dir: &Path) -> Result<tiletopia_core::Tile, AssetFailure> {
    let path = tileset_dir.join("tileset.json");
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("reading {} failed: {error}", path.display()))?;
    let tileset: tiletopia_core::Tileset = serde_json::from_str(&text)
        .map_err(|error| format!("{} does not parse: {error}", path.display()))?;
    Ok(tileset.root)
}

fn root_transform_of(tileset_dir: &Path) -> Result<[f64; 16], AssetFailure> {
    root_tile_of(tileset_dir)?.transform.ok_or_else(|| {
        AssetFailure::UploadedData("the asset's tileset has no place on the globe".to_string())
    })
}

pub(crate) fn for_each_placed_batch(
    source: &MeshSource,
    tileset_dir: &Path,
    terrain: &TerrainAccess,
    mut on_batch: impl FnMut(&[MeshData], &[f64; 16]) -> Result<(), IngestError> + Send,
) -> Result<(), AssetFailure> {
    if source.extension == "ifc" || is_landxml(&source.extension) {
        let to_ecef = root_transform_of(tileset_dir)?;
        TilesetMeshes::open(&source.job, &source.extension, JOB_BUDGET_BYTES)?
            .for_each_batch(|batch| on_batch(batch, &to_ecef))?;
        return Ok(());
    }

    if citygml_tiling::takes(Path::new(&source.job.input_path))? {
        let model = placed_city_model(&source.job, terrain, JOB_BUDGET_BYTES)?;
        return Ok(on_batch(&model.meshes, &model.east_north_up_to_ecef)?);
    }
    let crs = upload_crs(&source.job.placement)?;
    let mut meshes = read_model(&source.job, crs.as_ref(), JOB_BUDGET_BYTES)?.meshes;
    turn_z_up(&mut meshes, source.source_is_z_up);
    let to_ecef = match crs {
        None => root_transform_of(tileset_dir)?,
        Some(crs) => {
            let georeference = Georeference {
                crs,
                east_offset: 0.0,
                north_offset: 0.0,
            };
            place_in_east_north_up(&mut meshes, &georeference)
                .map_err(AssetFailure::UploadedData)?
                .east_north_up_to_ecef
        }
    };
    Ok(on_batch(&meshes, &to_ecef)?)
}

fn for_each_clipped_batch(
    source: &MeshSource,
    tileset_dir: &Path,
    terrain: &TerrainAccess,
    area: &ClipArea,
    mut on_batch: impl FnMut(Vec<MeshData>, &[f64; 16]) -> Result<(), IngestError> + Send,
) -> Result<(), AssetFailure> {
    let deadline = Deadline::from_now();
    for_each_placed_batch(source, tileset_dir, terrain, |batch, to_ecef| {
        let clipper = MeshClipper {
            area,
            to_ecef: *to_ecef,
            deadline,
        };
        let clipped = batch
            .iter()
            .filter_map(|mesh| clipper.clip(mesh).transpose())
            .collect::<Result<_, _>>()?;
        on_batch(clipped, to_ecef)
    })
}

struct ClipOutput<'a> {
    format: ClipFormat,
    staging: &'a Path,
    path: &'a Path,
}

impl ClipOutput<'_> {
    fn zip_tileset(&self) -> Result<(), AssetFailure> {
        let files = tileset_files(self.staging)
            .map_err(|error| format!("reading the clipped tileset failed: {error}"))?;
        Ok(zip_files(&files, self.path, |_| Ok(()))?)
    }

    fn write_glb(
        &self,
        write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>,
    ) -> Result<(), AssetFailure> {
        let written = std::fs::File::create(self.path).and_then(|file| {
            let mut writer = std::io::BufWriter::new(file);
            write(&mut writer)?;
            writer.flush()
        });
        Ok(written.map_err(|error| format!("writing the GLB failed: {error}"))?)
    }
}

fn clip_meshes(
    source: &MeshSource,
    tileset_dir: &Path,
    terrain: &TerrainAccess,
    area: &ClipArea,
    output: &ClipOutput,
) -> Result<(), AssetFailure> {
    match output.format {
        ClipFormat::Tileset => {
            let mut tiles = None;
            for_each_clipped_batch(source, tileset_dir, terrain, area, |meshes, to_ecef| {
                if meshes.is_empty() {
                    return Ok(());
                }
                let meshes: Vec<TiledMesh> = meshes.into_iter().map(Into::into).collect();
                let tiles = tiles.get_or_insert_with(|| {
                    MeshBatchTiles::new(
                        output.staging,
                        MeshTilingConfig {
                            root_transform: Some(*to_ecef),
                            content_y_up: true,
                            mesh_compression: source.job.mesh_compression,
                            texture_compression: source.job.texture_compression,
                            cad_edges: source.extension == "ifc",
                            ..Default::default()
                        },
                    )
                });
                Ok(tiles.write_batch(&meshes, &TilingProgress::unreported())?)
            })?;
            tiles.ok_or_else(nothing_inside)?.finish()?;
            output.zip_tileset()
        }
        ClipFormat::Gltf => {
            let frame = ClipFrame::of(area);
            let mut kept: Vec<TiledMesh> = Vec::new();
            let mut bytes_held = 0;
            for_each_clipped_batch(source, tileset_dir, terrain, area, |meshes, to_ecef| {
                bytes_held += meshes.iter().map(bytes_held_by_mesh).sum::<u64>();
                if bytes_held > JOB_BUDGET_BYTES {
                    return Err(IngestError::TooLarge(format!(
                        "the clip has over {JOB_BUDGET_BYTES} bytes of geometry and textures for one GLB: clip a smaller area, or use TILESET"
                    )));
                }
                for mut mesh in meshes {
                    frame.take_mesh(&mut mesh, to_ecef);
                    kept.push(mesh.into());
                }
                Ok(())
            })?;
            if kept.is_empty() {
                return Err(nothing_inside());
            }
            output.write_glb(|writer| write_model_glb(&kept, &frame.extras, writer))
        }
    }
}

fn clip_point_cloud(
    job: &JobRecord,
    area: &ClipArea,
    output: &ClipOutput,
) -> Result<(), AssetFailure> {
    let upload_crs = point_cloud_upload_crs(&job.placement).map_err(AssetFailure::UploadedData)?;
    let mut located = tiletopia_ingest::read_merged_point_cloud(
        &main_files(Path::new(&job.input_path))?,
        upload_crs.as_ref(),
        JOB_BUDGET_BYTES,
        &TilingProgress::unreported(),
    )?;
    let to_earth = &located.to_earth;
    let deadline = Deadline::from_now();
    let mut failure = None;
    located.cloud.retain(|position| {
        if failure.is_some() {
            return false;
        }
        let ecef = deadline
            .check()
            .and_then(|()| Ok(to_earth.apply(position)?));
        ecef.map(|ecef| area.contains_ecef(ecef))
            .unwrap_or_else(|error| {
                failure = Some(error);
                false
            })
    });
    if let Some(error) = failure {
        return Err(error.into());
    }
    if located.cloud.points().is_empty() {
        return Err(nothing_inside());
    }
    match output.format {
        ClipFormat::Tileset => {
            let compression = PointCompression::try_from(job.mesh_compression)
                .map_err(|reason| AssetFailure::UploadedData(reason.into()))?;
            tile_point_cloud(
                located,
                output.staging,
                compression,
                &TilingProgress::unreported(),
            )?;
            output.zip_tileset()
        }
        ClipFormat::Gltf => {
            let frame = ClipFrame::of(area);
            let points: Vec<([f64; 3], CloudPoint)> = located
                .cloud
                .points()
                .iter()
                .map(|point| Ok((frame.local(located.earth_position(point)?), *point)))
                .collect::<Result<_, IngestError>>()?;
            output.write_glb(|writer| write_points_glb(&points, &frame.extras, writer))
        }
    }
}

struct TerrainGrid {
    columns: usize,
    rows: usize,
    // longitude offsets from the area's centre and latitudes, both in degrees
    points: Vec<[f64; 2]>,
}

fn terrain_grid(area: &ClipArea, spacing: [f64; 2]) -> TerrainGrid {
    let bounds = area.plan_bounds();
    let [cells_across, cells_down] = [0, 1].map(|axis| {
        ((bounds.high[axis] - bounds.low[axis]) / spacing[axis])
            .ceil()
            .clamp(1.0, MOST_TERRAIN_SIDE)
    });
    let mut points = Vec::with_capacity((cells_across as usize + 1) * (cells_down as usize + 1));
    for row in 0..=cells_down as usize {
        for column in 0..=cells_across as usize {
            let along = |axis: usize, step: usize, steps: f64| {
                let fraction = step as f64 / steps;
                bounds.low[axis] * (1.0 - fraction) + bounds.high[axis] * fraction
            };
            points.push([along(0, column, cells_across), along(1, row, cells_down)]);
        }
    }
    TerrainGrid {
        columns: cells_across as usize + 1,
        rows: cells_down as usize + 1,
        points,
    }
}

fn sampled_heights(
    state: &AppState,
    heights: &TerrainHeights,
    terrain: &TerrainAccess,
    area: &ClipArea,
    staging: &Path,
) -> Result<(TerrainGrid, Vec<Option<f64>>), AssetFailure> {
    let places_of = |grid: &TerrainGrid| -> Vec<[f64; 2]> {
        grid.points
            .iter()
            .map(|[plan_longitude, latitude]| [area.longitude_of(*plan_longitude), *latitude])
            .collect()
    };
    match heights {
        TerrainHeights::Upload { path, placement } => {
            let files = raster_files::readable_dems(
                main_files(path)?,
                &staging.join("converted-dems"),
                JOB_BUDGET_BYTES,
            )?;
            let meaning = DemMeaning::of(&placement.source_options, terrain)?;
            let dems =
                MergedDems::open(&files, placement.crs.as_deref(), meaning, JOB_BUDGET_BYTES)?;
            let grid = terrain_grid(area, dems.finest_spacing_degrees());
            let sampled = dems.elevations(&places_of(&grid))?;
            Ok((grid, sampled))
        }
        TerrainHeights::Global => {
            let grid = terrain_grid(area, [GLOBAL_TERRAIN_SPACING_DEGREES; 2]);
            let sampled = state
                .global_terrain
                .ellipsoid_heights(&places_of(&grid))
                .map_err(|(_, message)| AssetFailure::Server(message))?
                .into_iter()
                .map(Some)
                .collect();
            Ok((grid, sampled))
        }
    }
}

fn terrain_mesh(
    grid: &TerrainGrid,
    heights: &[Option<f64>],
    area: &ClipArea,
    frame: &ClipFrame,
    picture: WindowPicture,
) -> MeshData {
    let bounds = area.plan_bounds();
    let [south_y, north_y] = [bounds.low[1], bounds.high[1]].map(mercator_y);
    let mut mesh = MeshData {
        positions: Vec::with_capacity(grid.points.len()),
        normals: Vec::new(),
        texcoords: Vec::with_capacity(grid.points.len()),
        indices: Vec::new(),
        name: "terrain".to_string(),
        material: Some(Material {
            base_color_factor: [1.0; 4],
            texture: Some(Texture {
                image_data: picture.png,
                mime_type: "image/png".to_string(),
                width: picture.cols,
                height: picture.rows,
            }),
        }),
        asset_id: None,
        class: None,
        storey: None,
        element_color: None,
        drawing: None,
        double_sided: false,
    };
    for ([plan_longitude, latitude], height) in grid.points.iter().zip(heights) {
        mesh.positions.push(frame.local(geodetic_to_ecef(
            latitude.to_radians(),
            area.longitude_of(*plan_longitude).to_radians(),
            height.unwrap_or(f64::NAN),
        )));
        mesh.texcoords.push([
            ((plan_longitude - bounds.low[0]) / (bounds.high[0] - bounds.low[0])) as f32,
            ((north_y - mercator_y(*latitude)) / (north_y - south_y)) as f32,
        ]);
    }
    for row in 0..grid.rows - 1 {
        for column in 0..grid.columns - 1 {
            let south_west = row * grid.columns + column;
            let north_west = south_west + grid.columns;
            for triangle in [
                [south_west, south_west + 1, north_west + 1],
                [south_west, north_west + 1, north_west],
            ] {
                // ground with no sample stays open
                if triangle.iter().all(|&point| heights[point].is_some()) {
                    mesh.indices.extend(triangle.map(|point| point as u32));
                }
            }
        }
    }
    mesh
}

fn clip_terrain(
    state: &AppState,
    heights: &TerrainHeights,
    terrain: &TerrainAccess,
    picture: WindowPicture,
    area: &ClipArea,
    output: &ClipOutput,
) -> Result<(), AssetFailure> {
    let frame = ClipFrame::of(area);
    let (grid, sampled) = sampled_heights(state, heights, terrain, area, output.staging)?;
    let whole = terrain_mesh(&grid, &sampled, area, &frame, picture);
    let clipped = MeshClipper {
        area,
        to_ecef: frame.to_ecef,
        deadline: Deadline::from_now(),
    }
    .clip(&whole)?
    .ok_or_else(nothing_inside)?;
    let meshes = [TiledMesh::from(clipped)];
    match output.format {
        ClipFormat::Tileset => {
            let config = MeshTilingConfig {
                root_transform: Some(frame.to_ecef),
                content_y_up: true,
                ..Default::default()
            };
            tiletopia_core::mesh_tiler::tile_meshes(&meshes, output.staging, &config)?;
            output.zip_tileset()
        }
        ClipFormat::Gltf => {
            output.write_glb(|writer| write_model_glb(&meshes, &frame.extras, writer))
        }
    }
}

fn clip_splats(
    path: &Path,
    position: Option<&GeodeticPosition>,
    area: &ClipArea,
    output: &ClipOutput,
) -> Result<(), AssetFailure> {
    let tiles = splat_reader::tile_splats_inside(
        path,
        position,
        MAXIMUM_SPLATS_PER_JOB,
        output.staging,
        |position| area.contains_ecef(position),
    )?;
    if tiles == 0 {
        return Err(nothing_inside());
    }
    output.zip_tileset()
}

fn mercator_window(area: &ClipArea) -> Bbox {
    let bounds = area.plan_bounds();
    let west = area.longitude_of(bounds.low[0]);
    let east = west + bounds.high[0] - bounds.low[0];
    Bbox::new(
        mercator_x(west),
        mercator_y(bounds.low[1]),
        mercator_x(east),
        mercator_y(bounds.high[1]),
    )
}

pub(crate) async fn write_clip(
    state: std::sync::Arc<AppState>,
    source: ClipSource,
    area: ClipArea,
    format: ClipFormat,
    staging: PathBuf,
    path: PathBuf,
) -> Result<(), AssetFailure> {
    let picture = match &source {
        ClipSource::DrapedTerrain {
            imagery_asset_id, ..
        } => {
            Some(imagery::window_picture(&state, *imagery_asset_id, mercator_window(&area)).await?)
        }
        _ => None,
    };
    let build_slot = state.elevation_store.build_slot().await;
    let db = std::sync::Arc::clone(&state.db);
    let terrain = state.terrain_access(&source.source_options()).await?;
    let read_tilings = [source.tiling(), terrain.base_tiling.clone()];
    let written = tokio::task::spawn_blocking(move || {
        let _build_slot = build_slot;
        let output = ClipOutput {
            format,
            staging: &staging,
            path: &path,
        };
        match &source {
            ClipSource::Meshes { source, tiling } => {
                clip_meshes(source, &tiling.directory, &terrain, &area, &output)
            }
            ClipSource::PointCloud { job } => clip_point_cloud(job, &area, &output),
            ClipSource::Splats { path, position } => {
                clip_splats(path, position.as_ref(), &area, &output)
            }
            ClipSource::DrapedTerrain { heights, .. } => {
                let picture = picture.expect("the imagery of a draped terrain was rendered above");
                clip_terrain(&state, heights, &terrain, picture, &area, &output)
            }
        }
    })
    .await
    .map_err(|error| AssetFailure::Server(format!("the clip stopped: {error}")))?;
    for tiling in &read_tilings {
        refuse_replaced_tiling(&db, tiling.as_ref()).await?;
    }
    written
}
