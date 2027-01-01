//! File upload handler (multipart).

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{FromRequest, Multipart, Request, State},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use futures::StreamExt;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tiletopia_core::glb_writer::MeshCompression;
use uuid::Uuid;

use crate::asset_failure::AssetFailure;
use crate::asset_tiles::TileAccess;
use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::converted_models::ConvertedFrom;
use crate::db::ModelPlacement;
use crate::dgn;
use crate::elevation::JOB_BUDGET_BYTES;
use crate::hosted_documents;
use crate::ids_check::{FILE_NAME_FILE, IDS_DIR, MOST_IDS_UPLOAD_BYTES, STORED_IDS_FILE};
use crate::imagery::{self, ImageryForm, PreparedUpload, RasterStyle};
use crate::job_queue::{Tiler, main_files, stored_input_path, tiler_for};
use crate::landxml_placement::is_landxml;
use crate::model_versions;
use crate::navisworks;
use crate::past_disconnect::run_past_disconnect;
use crate::photogrammetry::{self, NODE_ODM_URL_ENV, PhotogrammetryPreset};
use crate::revit;
use crate::scratch_files::UploadDir;
use crate::source_options::{HeightReference, SourceOptions};
use crate::source_sets;
use crate::user_storage::{MeasuredFiles, StorageClaim, bytes_below, measure};
use crate::voxels::{self, VoxelOptions};
use crate::zip_unpack::unpack_zip;
use crate::{AppState, Asset, AssetStatus, AssetType, users};
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_core::point_cloud_tiler::PointCompression;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::dxf_reader::{DrawingUnit, is_drawing};
use tiletopia_ingest::splat_reader;

/// Extensions the upload takes, named back to a caller that sent anything else.
pub(crate) const ACCEPTED_EXTENSIONS: &str = "las, laz, e57, ply, spz, tif, tiff, hgt, dt0, dt1, dt2, \
     asc, img, gltf, glb, obj, fbx, dae, dxf, dwg, ifc, ifczip, rvt, nwc, nwd, dgn, xml and landxml of a LandXML file, geojson, json, topojson, gpkg, kml, kmz, gml, czml, \
     jpg, jpeg, png, jp2, j2k, nc, nc4, and zip of a photo set, a shapefile, a file geodatabase, or an asc, flt or img raster";

/// Largest upload the server takes, on the asset and tileset routes alike.
/// Axum's own default is 2 MB, which is smaller than most of what either takes.
pub const MAX_UPLOAD_BYTES: usize = 4 * 1024 * 1024 * 1024;

// world files are six numbers and WKT CRS strings run to a few KiB
pub const MAX_TEXT_FIELD_BYTES: usize = 64 * 1024;

// hyper's http/2 window delivers up to 1 MiB of file bytes inside one next_field call
pub const MAX_BYTES_AWAITING_FIELD: usize = 4 * 1024 * 1024;

type UploadError = (StatusCode, String);

struct BytesAwaitingField {
    counting: AtomicBool,
    bytes: AtomicUsize,
    most_bytes: usize,
}

pub struct UploadMultipart {
    inner: Multipart,
    awaiting_field: Arc<BytesAwaitingField>,
}

impl UploadMultipart {
    async fn with_limit_awaiting_field(
        request: Request,
        most_bytes: usize,
    ) -> Result<Self, axum::extract::multipart::MultipartRejection> {
        let awaiting_field = Arc::new(BytesAwaitingField {
            counting: AtomicBool::new(false),
            bytes: AtomicUsize::new(0),
            most_bytes,
        });
        let counted = Arc::clone(&awaiting_field);
        let request = request.map(|body| {
            Body::from_stream(body.into_data_stream().map(
                move |frame| -> Result<Bytes, axum::BoxError> {
                    let frame = frame?;
                    if !counted.counting.load(Ordering::SeqCst) {
                        return Ok(frame);
                    }
                    // Body::from puts a whole multipart body in one frame, file bytes included
                    let bytes_before_frame = counted.bytes.fetch_add(frame.len(), Ordering::SeqCst);
                    if bytes_before_frame > counted.most_bytes {
                        return Err("no multipart field within the limit".into());
                    }
                    Ok(frame)
                },
            ))
        });
        Ok(Self {
            inner: Multipart::from_request(request, &()).await?,
            awaiting_field,
        })
    }

    pub(crate) async fn next_field(
        &mut self,
    ) -> Result<Option<axum::extract::multipart::Field<'_>>, UploadError> {
        // multer buffers a preamble or field headers with no limit until the boundary or blank line arrives
        self.awaiting_field.bytes.store(0, Ordering::SeqCst);
        self.awaiting_field.counting.store(true, Ordering::SeqCst);
        let next = self.inner.next_field().await;
        self.awaiting_field.counting.store(false, Ordering::SeqCst);
        let is_past_limit =
            self.awaiting_field.bytes.load(Ordering::SeqCst) > self.awaiting_field.most_bytes;
        next.map_err(|_| {
            if !is_past_limit {
                return bad_request("malformed multipart body");
            }
            bad_request(format!(
                "the multipart body runs {} bytes without reaching a field",
                self.awaiting_field.most_bytes
            ))
        })
    }
}

impl<S: Send + Sync> FromRequest<S> for UploadMultipart {
    type Rejection = axum::extract::multipart::MultipartRejection;

    async fn from_request(request: Request, _state: &S) -> Result<Self, Self::Rejection> {
        Self::with_limit_awaiting_field(request, MAX_BYTES_AWAITING_FIELD).await
    }
}

#[derive(Debug, Serialize)]
pub struct UploadResponse {
    #[serde(flatten)]
    pub asset: Asset,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<Uuid>,
}

fn bad_request(message: impl Into<String>) -> UploadError {
    (StatusCode::BAD_REQUEST, message.into())
}

fn server_error(message: impl Into<String>) -> UploadError {
    (StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

pub(crate) fn lowercase_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase()
}

pub(crate) fn slash_separated(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn refuse_damaged_scan(file: &Path) -> Result<(), String> {
    if !matches!(lowercase_extension(file).as_str(), "las" | "laz") {
        return Ok(());
    }
    let mut opened = std::io::BufReader::new(
        std::fs::File::open(file).map_err(|error| format!("could not be read: {error}"))?,
    );
    match tiletopia_ingest::las_reader::check_extended_records(&mut opened) {
        Err(IngestError::PointCloudRefused(reason)) => Err(reason),
        // other errors fail the tiling job
        _ => Ok(()),
    }
}

pub(crate) async fn prepare_input(
    state: &AppState,
    input_path: &Path,
    asset_dir: &Path,
    detected_type: AssetType,
    imagery_form: ImageryForm,
) -> Result<PreparedUpload, String> {
    let extension = lowercase_extension(input_path);
    let is_photo_set = photogrammetry::is_photo_set(input_path);
    let _build_slot = if imagery::takes_imagery_form(&extension) || is_photo_set {
        Some(state.build_slots.take().await)
    } else {
        None
    };
    let input_path = input_path.to_path_buf();
    let asset_dir = asset_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        if is_photo_set {
            photogrammetry::check_photo_set(&input_path)?;
        }
        if detected_type == AssetType::PointCloud {
            main_files(&input_path)
                .map_err(|error| error.to_string())?
                .iter()
                .try_for_each(|file| refuse_damaged_scan(file))?;
        }
        imagery::prepare_upload(&input_path, &asset_dir, detected_type, &imagery_form)
    })
    .await
    .expect("imagery preparation task panicked")
}

/// Handle multipart file upload.
pub async fn upload_asset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: UploadMultipart,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<UploadResponse>), UploadError> {
    // the route sits behind require_editor, so a valid token is always present
    let claims = users::claims_from_headers(&headers).map_err(|status| (status, String::new()))?;

    let claim = state.storage.claim_for_body(&claims.sub, &headers).await?;
    let upload_dir = UploadDir::new(&state.data_dir)
        .await
        .map_err(|_| server_error("could not create the upload directory"))?;
    let fields = read_fields(&mut multipart, upload_dir.path(), &claim).await?;
    run_past_disconnect(store_upload(state, claims, upload_dir, fields, claim)).await
}

async fn store_upload(
    state: Arc<AppState>,
    claims: Claims,
    upload_dir: UploadDir,
    fields: UploadFields,
    claim: Arc<StorageClaim>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<UploadResponse>), UploadError> {
    let UploadFields {
        name,
        world_file,
        bounds,
        requested_asset_type,
        style,
        streamed_path,
        longitude,
        latitude,
        height,
        rotation,
        crs,
        mesh_compression,
        texture_compression,
        units,
        photogrammetry_preset,
        base_asset_id,
        carries_ids,
        voxel_options,
        height_reference,
    } = fields;

    let base_asset = match &base_asset_id {
        Some(base_asset_id) => {
            Some(model_versions::checked_base_asset(&state, &claims, base_asset_id).await?)
        }
        None => None,
    };

    if longitude.is_some() != latitude.is_some() {
        return Err(bad_request(
            "longitude and latitude place a model together, so one without the other is refused",
        ));
    }

    if height.is_some() && longitude.is_none() {
        return Err(bad_request(
            "height is the height of the longitude and latitude, so without them it is refused",
        ));
    }

    if rotation.is_some() && longitude.is_none() {
        return Err(bad_request(
            "rotation turns a model at its longitude and latitude, so without them it is refused",
        ));
    }

    let Some(streamed_path) = streamed_path else {
        return Err(bad_request("no file field in the upload"));
    };
    let asset_name = name.unwrap_or_else(|| "unnamed".into());

    let zipped_extension = if lowercase_extension(Path::new(&asset_name)) == "zip" {
        let zip_path = streamed_path.clone();
        tokio::task::spawn_blocking(move || source_sets::zipped_source_extension(&zip_path))
            .await
            .expect("zip listing task panicked")
            .map_err(|reason| bad_request(format!("{asset_name}: {reason}")))?
    } else {
        None
    };
    let source_name = match &zipped_extension {
        Some(extension) => format!("source.{extension}"),
        None => asset_name.clone(),
    };
    let Some(detected_type) = detect_asset_type(&source_name) else {
        return Err(bad_request(format!(
            "{asset_name}: unrecognised extension. accepted extensions are {ACCEPTED_EXTENSIONS}"
        )));
    };
    if base_asset.is_some() && detected_type != AssetType::Model {
        return Err(bad_request(format!(
            "{asset_name}: base_asset_id applies to a model upload"
        )));
    }

    let imagery_form = ImageryForm {
        world_file,
        bounds,
        crs: crs.clone(),
        asset_type: requested_asset_type,
        style,
    };
    let extension = lowercase_extension(Path::new(&source_name));
    if zipped_extension.is_none()
        && let Some(reason) = source_sets::needs_its_other_files(&extension)
    {
        return Err(bad_request(format!(
            "{asset_name}: {reason}, so upload all of it as one zip"
        )));
    }
    if longitude.is_some() && tiler_for(&extension) == Ok(Tiler::Vector) {
        return Err(bad_request(format!(
            "{asset_name}: longitude and latitude place a model, and a vector file has coordinates of its own"
        )));
    }
    let is_photo_set = photogrammetry::is_photo_set(Path::new(&source_name));
    if let Some(refusal) = photo_set_refusal(
        &state,
        is_photo_set,
        &PhotoSetForm {
            places_a_model: longitude.is_some() || crs.is_some(),
            texture_compression,
            photogrammetry_preset,
        },
    ) {
        return Err(bad_request(format!("{asset_name}: {refusal}")));
    }
    let converted_from = ConvertedFrom::of_extension(&extension);
    let tiles_natively = matches!(tiler_for(&extension), Ok(Tiler::Native { .. }));
    if crs.is_some() && tiles_natively {
        if let Some(converted_from) = converted_from.filter(|from| *from != ConvertedFrom::Dgn) {
            return Err(bad_request(format!(
                "{asset_name}: crs does not apply to a {} file, which is placed by longitude and latitude",
                converted_from.program()
            )));
        }
        if extension == "ifc" || extension == "ifczip" {
            return Err(bad_request(format!(
                "{asset_name}: crs does not apply to an IFC, which is placed by its map conversion or by longitude and latitude"
            )));
        }
        if longitude.is_some() || latitude.is_some() {
            return Err(bad_request(format!(
                "{asset_name}: crs already places the mesh, so longitude and latitude do not apply"
            )));
        }
    }
    if texture_compression != TextureCompression::None && !tiles_natively {
        return Err(bad_request(format!(
            "{asset_name}: texture_compression applies to meshes the native tiler takes"
        )));
    }
    if detected_type == AssetType::PointCloud {
        PointCompression::try_from(mesh_compression)
            .map_err(|reason| bad_request(format!("{asset_name}: mesh_compression: {reason}")))?;
    }
    if rotation.is_some() && extension != "ifc" && extension != "ifczip" {
        return Err(bad_request(format!(
            "{asset_name}: rotation applies to ifc and ifczip uploads"
        )));
    }
    if carries_ids && extension != "ifc" && extension != "ifczip" {
        return Err(bad_request(format!(
            "{asset_name}: ids applies to ifc and ifczip uploads"
        )));
    }
    let is_voxels = detected_type == AssetType::Voxels;
    if !voxel_options.is_default() && !is_voxels {
        return Err(bad_request(format!(
            "{asset_name}: voxel_variables and time_step apply to nc and nc4 uploads"
        )));
    }
    if units.is_some()
        && !is_drawing(&extension)
        && converted_from != Some(ConvertedFrom::Navisworks)
    {
        return Err(bad_request(format!(
            "{asset_name}: units applies to dxf, dwg, nwc and nwd uploads"
        )));
    }
    let chooses_hosting = hosted_documents::may_host(&extension)
        && imagery_form.world_file.is_none()
        && imagery_form.bounds.is_none()
        && imagery_form.style.is_none();
    if imagery_form.places_a_raster()
        && !imagery::takes_imagery_form(&extension)
        && !chooses_hosting
    {
        return Err(bad_request(format!(
            "{asset_name}: world_file, bounds, style and asset_type apply to tif, tiff, asc, flt, img, jpg, jpeg, png, jp2 and j2k uploads, and asset_type also to kml, kmz, geojson, json and topojson uploads"
        )));
    }

    let input_path = upload_dir.path().join("input").join(&asset_name);
    let size_bytes = finish_input(&streamed_path, &input_path).await?;

    let input_path = if extension == "ifczip" {
        let zip_path = input_path;
        let scratch_dir = upload_dir.path().join("ifczip_unpacked");
        let unpack_claim = Arc::clone(&claim);
        let unpacked = tokio::task::spawn_blocking(move || {
            unpack_single_ifc(&zip_path, &scratch_dir, &unpack_claim)
        })
        .await
        .expect("IFC zip unpack task panicked");
        unpacked.map_err(|failure| refused_upload(&asset_name, failure))?
    } else if zipped_extension.is_some() {
        let zip_path = input_path;
        let scratch_dir = upload_dir.path().join("zip_unpacked");
        let unpack_claim = Arc::clone(&claim);
        let unpacked = tokio::task::spawn_blocking(move || {
            source_sets::unpack_sources(&zip_path, &scratch_dir, &unpack_claim)
        })
        .await
        .expect("source zip unpack task panicked");
        unpacked.map_err(|failure| refused_upload(&asset_name, failure))?
    } else {
        input_path
    };

    let earlier_jobs = match &base_asset {
        Some(base_asset) if tiles_natively => state
            .db
            .list_jobs_for_asset(base_asset.id)
            .await
            .map_err(|_| server_error("could not read the earlier version"))?,
        _ => Vec::new(),
    };
    let mut unit_name = units.map(|unit| unit.name.to_string());
    if converted_from == Some(ConvertedFrom::Navisworks) {
        let most_job_bytes = state.job_queue.most_bytes_of_a_job();
        let checked = match (&unit_name, &base_asset) {
            (None, Some(_)) => {
                let earlier_units = earlier_jobs
                    .iter()
                    .find_map(|job| job.placement.units.as_deref());
                navisworks::units_of_version(&input_path, earlier_units, most_job_bytes).await
            }
            _ => navisworks::check_file(&input_path, unit_name.as_deref(), most_job_bytes)
                .await
                .map(|()| unit_name),
        };
        unit_name = checked.map_err(|failure| match failure {
            AssetFailure::UploadedData(reason) => bad_request(format!("{asset_name}: {reason}")),
            failure => {
                tracing::error!("checking a Navisworks upload failed: {failure}");
                server_error("this server could not read the Navisworks file")
            }
        })?;
    }

    if converted_from == Some(ConvertedFrom::Revit) {
        let revit_path = input_path.clone();
        tokio::task::spawn_blocking(move || revit::check_file(&revit_path))
            .await
            .expect("Revit file check task panicked")
            .map_err(|reason| bad_request(format!("{asset_name}: {reason}")))?;
    }

    if converted_from == Some(ConvertedFrom::Dgn) {
        let dgn_path = input_path.clone();
        tokio::task::spawn_blocking(move || dgn::check_file(&dgn_path))
            .await
            .expect("DGN file check task panicked")
            .map_err(|reason| bad_request(format!("{asset_name}: {reason}")))?;
    }

    if is_drawing(&extension) {
        let drawing_path = input_path.clone();
        let checked = tokio::task::spawn_blocking(move || {
            tiletopia_ingest::dxf_reader::drawing_unit(&drawing_path, JOB_BUDGET_BYTES, units)
        })
        .await
        .expect("drawing unit check task panicked");
        checked.map_err(|reason| bad_request(format!("{asset_name}: {reason}")))?;
    }

    let takes_crs = match converted_from {
        Some(converted_from) => converted_from == ConvertedFrom::Dgn,
        None => extension != "ifc" && extension != "ifczip",
    };
    let earlier_place = earlier_jobs
        .into_iter()
        .map(|job| job.placement)
        .find(|earlier| earlier.position().is_some() || (takes_crs && earlier.crs.is_some()))
        .filter(|_| longitude.is_none() && crs.is_none());
    let (longitude, latitude, ellipsoid_height, rotation, crs) = match earlier_place {
        Some(earlier) => (
            earlier.longitude,
            earlier.latitude,
            earlier.ellipsoid_height,
            earlier.source_options.x_axis_from_east_degrees,
            earlier.crs,
        ),
        None => (longitude, latitude, height, rotation, crs),
    };
    let placement = ModelPlacement {
        longitude,
        latitude,
        ellipsoid_height,
        crs,
        units: unit_name,
        source_options: SourceOptions {
            height_reference,
            x_axis_from_east_degrees: rotation,
            ..SourceOptions::default()
        },
    };
    if is_voxels {
        voxel_options
            .write_beside(&input_path)
            .map_err(|_| server_error("could not store the voxel options"))?;
        let (netcdf_path, placement) = (input_path.clone(), placement.clone());
        tokio::task::spawn_blocking(move || {
            voxels::check_file(&netcdf_path, &voxel_options, &placement)
        })
        .await
        .expect("netCDF check task panicked")
        .map_err(|reason| bad_request(format!("{asset_name}: {reason}")))?;
    }

    let PreparedUpload {
        asset_type,
        tiles_ready,
    } = prepare_input(
        &state,
        &input_path,
        upload_dir.path(),
        detected_type,
        imagery_form,
    )
    .await
    .map_err(|reason| bad_request(format!("{asset_name}: {reason}")))?;
    if let Some(height_reference) = height_reference {
        let is_scan = asset_type == AssetType::PointCloud
            && !splat_reader::is_splat_capture(&input_path)
                .map_err(|error| bad_request(format!("{asset_name}: {error}")))?;
        if asset_type != AssetType::Terrain && !is_scan {
            return Err(bad_request(format!(
                "{asset_name}: height_reference applies to elevation and point cloud uploads"
            )));
        }
        if !is_scan
            && height_reference == HeightReference::MeanSeaLevel
            && let Some(missing) = state.global_terrain.missing_configuration()
        {
            return Err(bad_request(format!(
                "height_reference mean_sea_level takes the geoid of global terrain: {missing}"
            )));
        }
    }

    let owner_id = model_versions::owner_of_upload(base_asset.as_ref(), claims.sub);
    let stored_bytes = bytes_below(upload_dir.path()).await?;
    let claim = claim.charged_to(owner_id.as_deref(), stored_bytes).await?;

    let id = Uuid::new_v4();
    let asset_dir = state.data_dir.join(id.to_string());
    upload_dir
        .move_to(&asset_dir)
        .await
        .map_err(|_| server_error("could not store the uploaded file"))?;

    let asset = Asset {
        id,
        name: asset_name,
        asset_type,
        status: if tiles_ready {
            AssetStatus::Ready
        } else {
            AssetStatus::Uploading
        },
        created_at: jiff::Timestamp::now(),
        tile_count: 0,
        size_bytes,
        description: String::new(),
        tags: vec![],
        owner_id,
        tile_access: TileAccess::private(),
        converted_from: None,
    };

    if state.db.create_asset(&asset).await.is_err() {
        return Err(discard(&asset_dir, server_error("could not store the asset")).await);
    }
    if let Some(base_asset) = &base_asset
        && let Err(error) = model_versions::add_version(&state.db, asset.id, base_asset.id).await
    {
        tracing::error!("recording asset {} as a version failed: {error}", asset.id);
        if let Err(error) = state.db.delete_asset(asset.id).await {
            tracing::error!("removing asset {} failed: {error}", asset.id);
        }
        return Err(discard(&asset_dir, server_error("could not record the new version")).await);
    }
    measure(&state.db, &state.data_dir, MeasuredFiles::Asset(asset.id)).await;
    drop(claim);

    let job_id = if !tiles_ready {
        let job = state
            .job_queue
            .submit(
                asset.id,
                stored_input_path(
                    input_path
                        .file_name()
                        .expect("an input path ends in the checked asset name"),
                ),
                placement,
                mesh_compression,
                texture_compression,
                photogrammetry_preset.unwrap_or_default(),
            )
            .await
            .map_err(|_| server_error("could not queue the tiling job"))?;
        Some(job.id)
    } else {
        None
    };

    tracing::info!("Uploaded asset {} ({} bytes)", asset.id, size_bytes);
    tracing::info!("metric: assets_uploaded");

    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(asset.id.to_string())),
        Json(UploadResponse { asset, job_id }),
    ))
}

fn refused_upload(asset_name: &str, failure: AssetFailure) -> UploadError {
    match failure {
        AssetFailure::StorageFull(reason) => (StatusCode::INSUFFICIENT_STORAGE, reason),
        failure => bad_request(format!("{asset_name}: {failure}")),
    }
}

struct PhotoSetForm {
    places_a_model: bool,
    texture_compression: TextureCompression,
    photogrammetry_preset: Option<PhotogrammetryPreset>,
}

fn photo_set_refusal(state: &AppState, is_photo_set: bool, form: &PhotoSetForm) -> Option<String> {
    if !is_photo_set {
        return form
            .photogrammetry_preset
            .map(|_| "photogrammetry_preset applies to zip photo sets".to_string());
    }
    if !state.job_queue.reconstructs_photo_sets() {
        return Some(format!(
            "{NODE_ODM_URL_ENV} is not set, so there is no NodeODM to reconstruct a photo set"
        ));
    }
    if form.places_a_model {
        return Some(
            "a photo set is placed by its photos' EXIF GPS, so longitude, latitude and crs are refused"
                .to_string(),
        );
    }
    if form.texture_compression == TextureCompression::Ktx2 {
        // mesh_tiler holds a PNG crop of a texture page for every tile before it encodes any KTX2
        return Some(
            "texture_compression ktx2 is refused on a photo set, which tiles with none".to_string(),
        );
    }
    None
}

/// The upload's fields, with the file itself already streamed to disk.
struct UploadFields {
    name: Option<String>,
    world_file: Option<String>,
    bounds: Option<String>,
    requested_asset_type: Option<String>,
    style: Option<RasterStyle>,
    streamed_path: Option<PathBuf>,
    longitude: Option<f64>,
    latitude: Option<f64>,
    height: Option<f64>,
    rotation: Option<f64>,
    crs: Option<String>,
    mesh_compression: MeshCompression,
    texture_compression: TextureCompression,
    units: Option<DrawingUnit>,
    photogrammetry_preset: Option<PhotogrammetryPreset>,
    base_asset_id: Option<String>,
    carries_ids: bool,
    voxel_options: VoxelOptions,
    height_reference: Option<HeightReference>,
}

async fn read_fields(
    multipart: &mut UploadMultipart,
    asset_dir: &Path,
    claim: &StorageClaim,
) -> Result<UploadFields, UploadError> {
    let mut fields = UploadFields {
        name: None,
        world_file: None,
        bounds: None,
        requested_asset_type: None,
        style: None,
        streamed_path: None,
        longitude: None,
        latitude: None,
        height: None,
        rotation: None,
        crs: None,
        mesh_compression: MeshCompression::Meshopt,
        texture_compression: TextureCompression::None,
        units: None,
        photogrammetry_preset: None,
        base_asset_id: None,
        carries_ids: false,
        voxel_options: VoxelOptions::default(),
        height_reference: None,
    };

    while let Some(mut field) = multipart.next_field().await? {
        let field_name = field.name().unwrap_or("").to_string();
        match field_name.as_str() {
            "name" => {
                let name = read_text_field(&mut field, "name", MAX_TEXT_FIELD_BYTES).await?;
                fields.name = Some(checked_file_name(&name)?);
            }
            "world_file" => {
                fields.world_file =
                    Some(read_text_field(&mut field, "world_file", MAX_TEXT_FIELD_BYTES).await?);
            }
            "bounds" => {
                fields.bounds =
                    Some(read_text_field(&mut field, "bounds", MAX_TEXT_FIELD_BYTES).await?);
            }
            "asset_type" => {
                fields.requested_asset_type =
                    Some(read_text_field(&mut field, "asset_type", MAX_TEXT_FIELD_BYTES).await?);
            }
            "style" => {
                let text = read_text_field(&mut field, "style", MAX_TEXT_FIELD_BYTES).await?;
                fields.style = Some(RasterStyle::parse(&text).map_err(bad_request)?);
            }
            "longitude" => fields.longitude = Some(read_degrees(&mut field, "longitude").await?),
            "latitude" => fields.latitude = Some(read_degrees(&mut field, "latitude").await?),
            "height" => {
                let text = read_text_field(&mut field, "height", MAX_TEXT_FIELD_BYTES).await?;
                let height = text
                    .trim()
                    .parse()
                    .ok()
                    .filter(|height: &f64| height.is_finite());
                fields.height = Some(height.ok_or_else(|| {
                    bad_request(format!(
                        "height {text}: expected metres above the WGS84 ellipsoid"
                    ))
                })?);
            }
            "rotation" => {
                let degrees = read_degrees(&mut field, "rotation").await?;
                if !degrees.is_finite() {
                    return Err(bad_request(
                        "rotation: expected degrees counter-clockwise from east to the x axis",
                    ));
                }
                fields.rotation = Some(degrees);
            }
            "crs" => {
                fields.crs = Some(read_text_field(&mut field, "crs", MAX_TEXT_FIELD_BYTES).await?);
            }
            "mesh_compression" => {
                let text =
                    read_text_field(&mut field, "mesh_compression", MAX_TEXT_FIELD_BYTES).await?;
                fields.mesh_compression = parse_mesh_compression(&text)?;
            }
            "units" => {
                let text = read_text_field(&mut field, "units", MAX_TEXT_FIELD_BYTES).await?;
                fields.units = Some(
                    DrawingUnit::named(text.trim())
                        .map_err(|reason| bad_request(reason.to_string()))?,
                );
            }
            "texture_compression" => {
                let text = read_text_field(&mut field, "texture_compression", MAX_TEXT_FIELD_BYTES)
                    .await?;
                fields.texture_compression = match text.trim() {
                    "none" => TextureCompression::None,
                    "ktx2" => TextureCompression::Ktx2,
                    other => {
                        return Err(bad_request(format!(
                            "texture_compression {other}: accepted values are ktx2 and none"
                        )));
                    }
                };
            }
            "base_asset_id" => {
                fields.base_asset_id =
                    Some(read_text_field(&mut field, "base_asset_id", MAX_TEXT_FIELD_BYTES).await?);
            }
            "voxel_variables" => {
                let text =
                    read_text_field(&mut field, "voxel_variables", MAX_TEXT_FIELD_BYTES).await?;
                let names = text.split(',').map(|name| name.trim().to_string());
                fields.voxel_options.variables = Some(names.collect());
            }
            "time_step" => {
                let text = read_text_field(&mut field, "time_step", MAX_TEXT_FIELD_BYTES).await?;
                fields.voxel_options.time_step = text.trim().parse().map_err(|_| {
                    bad_request(format!(
                        "time_step {text}: expected a number counted from 0"
                    ))
                })?;
            }
            "height_reference" => {
                let text =
                    read_text_field(&mut field, "height_reference", MAX_TEXT_FIELD_BYTES).await?;
                fields.height_reference = Some(match text.trim() {
                    "mean_sea_level" => HeightReference::MeanSeaLevel,
                    "wgs84" => HeightReference::Wgs84,
                    other => {
                        return Err(bad_request(format!(
                            "height_reference {other}: accepted values are mean_sea_level and wgs84"
                        )));
                    }
                });
            }
            "photogrammetry_preset" => {
                let text =
                    read_text_field(&mut field, "photogrammetry_preset", MAX_TEXT_FIELD_BYTES)
                        .await?;
                fields.photogrammetry_preset = Some(parse_photogrammetry_preset(&text)?);
            }
            "file" => {
                let file_name = checked_file_name(field.file_name().unwrap_or("upload"))?;
                if fields.name.is_none() {
                    fields.name = Some(file_name.clone());
                }
                // the bytes land before a `name` field that may still be coming
                // can rename them
                let path = asset_dir.join("input").join(&file_name);
                write_field(&mut field, &path, claim).await?;
                fields.streamed_path = Some(path);
            }
            "ids" => {
                if fields.carries_ids {
                    return Err(bad_request("the upload has more than one ids field"));
                }
                let file_name = field
                    .file_name()
                    .map(|name| name.to_string())
                    .ok_or_else(|| bad_request("the ids field has no file name"))?;
                let file_name = checked_file_name(&file_name)?;
                if lowercase_extension(Path::new(&file_name)) != "ids" {
                    return Err(bad_request(format!("{file_name} is not an .ids file")));
                }
                let mut specification = Vec::new();
                while let Some(chunk) = field
                    .chunk()
                    .await
                    .map_err(|_| bad_request("could not read the ids field"))?
                {
                    if specification.len() + chunk.len() > MOST_IDS_UPLOAD_BYTES {
                        return Err(bad_request("the IDS file is longer than 16 MiB"));
                    }
                    specification.extend_from_slice(&chunk);
                }
                claim.make_room_for_more(specification.len() as u64).await?;
                let ids_dir = asset_dir.join(IDS_DIR);
                tokio::fs::create_dir_all(&ids_dir)
                    .await
                    .map_err(|_| server_error("could not create the upload directory"))?;
                tokio::fs::write(ids_dir.join(STORED_IDS_FILE), &specification)
                    .await
                    .map_err(|_| server_error("could not write the uploaded file"))?;
                tokio::fs::write(ids_dir.join(FILE_NAME_FILE), &file_name)
                    .await
                    .map_err(|_| server_error("could not write the uploaded file"))?;
                fields.carries_ids = true;
            }
            _ => {}
        }
    }

    Ok(fields)
}

pub(crate) async fn read_text_field(
    field: &mut axum::extract::multipart::Field<'_>,
    field_name: &str,
    most_bytes: usize,
) -> Result<String, UploadError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|_| bad_request(format!("could not read {field_name}")))?
    {
        if bytes.len() + chunk.len() > most_bytes {
            return Err(bad_request(format!(
                "{field_name} is longer than {most_bytes} bytes"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| bad_request(format!("{field_name} is not text")))
}

fn parse_mesh_compression(text: &str) -> Result<MeshCompression, UploadError> {
    serde_json::from_value(serde_json::json!(text)).map_err(|_| {
        bad_request(format!(
            "mesh_compression {text}: accepted values are draco, meshopt, quantization and none"
        ))
    })
}

fn parse_photogrammetry_preset(text: &str) -> Result<PhotogrammetryPreset, UploadError> {
    serde_json::from_value(serde_json::json!(text)).map_err(|_| {
        bad_request(format!(
            "photogrammetry_preset {text}: accepted values are fast, default and high_quality"
        ))
    })
}

/// Both the multipart filename and the `name` field become a component of the
/// path the upload writes to, so a name that is anything but one file name is
/// refused rather than followed out of the asset directory.
pub(crate) fn checked_file_name(name: &str) -> Result<String, UploadError> {
    let is_one_component =
        !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\']);
    if !is_one_component {
        return Err(bad_request(format!(
            "{name}: a name is one file name, not a path"
        )));
    }
    Ok(name.to_string())
}

/// Stream one multipart field to `path`. The whole point of an upload route is
/// a file too big to hold in memory, so the bytes go straight to disk.
pub(crate) async fn write_field(
    field: &mut axum::extract::multipart::Field<'_>,
    path: &Path,
    claim: &StorageClaim,
) -> Result<(), UploadError> {
    use tokio::io::AsyncWriteExt;

    tokio::fs::create_dir_all(path.parent().unwrap_or(path))
        .await
        .map_err(|_| server_error("could not create the upload directory"))?;
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(|_| server_error("could not create the uploaded file"))?;

    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|_| bad_request("could not read the uploaded file"))?
    {
        claim.make_room_for_more(chunk.len() as u64).await?;
        file.write_all(&chunk)
            .await
            .map_err(|_| server_error("could not write the uploaded file"))?;
    }
    file.flush()
        .await
        .map_err(|_| server_error("could not write the uploaded file"))?;
    Ok(())
}

/// Move the streamed file to the name the upload settled on and report how many
/// bytes it holds.
async fn finish_input(streamed_path: &Path, input_path: &Path) -> Result<u64, UploadError> {
    if streamed_path != input_path {
        tokio::fs::rename(streamed_path, input_path)
            .await
            .map_err(|_| server_error("could not write the uploaded file"))?;
    }
    let metadata = tokio::fs::metadata(input_path)
        .await
        .map_err(|_| server_error("could not write the uploaded file"))?;
    Ok(metadata.len())
}

fn unpack_single_ifc(
    zip_path: &Path,
    scratch_dir: &Path,
    claim: &StorageClaim,
) -> Result<PathBuf, AssetFailure> {
    let unpacked = unpack_zip(zip_path, scratch_dir, |bytes| {
        Ok(claim.make_room_for_more_blocking(bytes)?)
    })?;
    let ifc_entries: Vec<&PathBuf> = unpacked
        .relative_paths
        .iter()
        .filter(|path| lowercase_extension(path) == "ifc")
        .collect();
    let [ifc_entry] = ifc_entries.as_slice() else {
        return Err(AssetFailure::UploadedData(format!(
            "an ifczip holds one .ifc, this one holds {}",
            ifc_entries.len()
        )));
    };
    let ifc_path = zip_path.with_extension("ifc");
    std::fs::rename(scratch_dir.join(ifc_entry), &ifc_path)
        .map_err(|e| format!("could not write {}: {e}", ifc_path.display()))?;
    std::fs::remove_dir_all(scratch_dir)
        .map_err(|e| format!("could not remove {}: {e}", scratch_dir.display()))?;
    std::fs::remove_file(zip_path)
        .map_err(|e| format!("could not remove {}: {e}", zip_path.display()))?;
    Ok(ifc_path)
}

async fn discard(asset_dir: &Path, error: UploadError) -> UploadError {
    let _ = tokio::fs::remove_dir_all(asset_dir).await;
    error
}

async fn read_degrees(
    field: &mut axum::extract::multipart::Field<'_>,
    name: &str,
) -> Result<f64, UploadError> {
    let text = read_text_field(field, name, MAX_TEXT_FIELD_BYTES).await?;
    text.trim()
        .parse()
        .map_err(|_| bad_request(format!("{name} is not a number: {text}")))
}

pub(crate) fn detect_asset_type(name: &str) -> Option<AssetType> {
    let ext = lowercase_extension(Path::new(name));
    match ext.as_str() {
        "las" | "laz" | "e57" | "ply" | "spz" => Some(AssetType::PointCloud),
        "tif" | "tiff" | "hgt" | "dt0" | "dt1" | "dt2" | "asc" | "flt" | "img" => {
            Some(AssetType::Terrain)
        }
        "gltf" | "glb" | "obj" | "fbx" | "ifc" | "ifczip" | "dae" | "dxf" | "dwg" | "zip" => {
            Some(AssetType::Model)
        }
        extension if ConvertedFrom::of_extension(extension).is_some() => Some(AssetType::Model),
        extension if is_landxml(extension) => Some(AssetType::Model),
        "geojson" | "json" | "topojson" | "gpkg" | "kml" | "kmz" | "gml" | "shp" | "gdb" => {
            Some(AssetType::Vector)
        }
        "jpg" | "jpeg" | "png" | "jp2" | "j2k" => Some(AssetType::Imagery),
        "czml" => Some(AssetType::Czml),
        _ if voxels::VOXEL_EXTENSIONS.contains(&ext.as_str()) => Some(AssetType::Voxels),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::Request;

    use crate::user_storage::claim_in;

    const FIELD_HEAD: &[u8] = b"--bound\r\nContent-Disposition: form-data; name=\"crs\"\r\n\r\n";

    async fn multipart_of(body: Body) -> Multipart {
        let request = Request::builder()
            .header("content-type", "multipart/form-data; boundary=bound")
            .body(body)
            .unwrap();
        Multipart::from_request(request, &()).await.unwrap()
    }

    #[tokio::test]
    async fn a_text_field_past_the_cap_is_refused_before_the_rest_of_the_body_is_read() {
        const VALUE_FRAMES: usize = 1000;
        let frames_pulled = Arc::new(AtomicUsize::new(0));
        let pulled_by_body = Arc::clone(&frames_pulled);
        let value_frames = futures::stream::iter(0..VALUE_FRAMES).then(move |_| {
            let pulled_by_body = Arc::clone(&pulled_by_body);
            async move {
                pulled_by_body.fetch_add(1, Ordering::SeqCst);
                // multer's stream buffer pulls frames until one is pending, as hyper's body is between reads
                tokio::task::yield_now().await;
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"12345678"))
            }
        });
        let frames = futures::stream::once(async {
            Ok::<Bytes, std::io::Error>(Bytes::from_static(FIELD_HEAD))
        })
        .chain(value_frames);
        let mut multipart = multipart_of(Body::from_stream(frames)).await;
        let mut field = multipart.next_field().await.unwrap().unwrap();

        let refusal = read_text_field(&mut field, "crs", 16).await.unwrap_err();

        assert_eq!(refusal.0, StatusCode::BAD_REQUEST);
        assert!(
            refusal.1.contains("crs is longer than 16 bytes"),
            "{}",
            refusal.1
        );
        assert!(frames_pulled.load(Ordering::SeqCst) < VALUE_FRAMES);
    }

    static FILLER_FRAME: [u8; 256] = [b'x'; 256];

    fn counted_filler_body(
        head: &'static [u8],
        filler_frames: usize,
        tail: &'static [u8],
    ) -> (Body, Arc<AtomicUsize>) {
        let frames_pulled = Arc::new(AtomicUsize::new(0));
        let pulled_by_body = Arc::clone(&frames_pulled);
        let filler = futures::stream::iter(0..filler_frames).then(move |_| {
            let pulled_by_body = Arc::clone(&pulled_by_body);
            async move {
                pulled_by_body.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok::<Bytes, std::io::Error>(Bytes::from_static(&FILLER_FRAME))
            }
        });
        let frames =
            futures::stream::once(
                async move { Ok::<Bytes, std::io::Error>(Bytes::from_static(head)) },
            )
            .chain(filler)
            .chain(futures::stream::once(async move {
                Ok::<Bytes, std::io::Error>(Bytes::from_static(tail))
            }));
        (Body::from_stream(frames), frames_pulled)
    }

    async fn multipart_limited_to(body: Body, most_bytes: usize) -> UploadMultipart {
        let request = Request::builder()
            .header("content-type", "multipart/form-data; boundary=bound")
            .body(body)
            .unwrap();
        UploadMultipart::with_limit_awaiting_field(request, most_bytes)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_body_with_no_boundary_or_no_blank_line_is_refused_after_a_bounded_number_of_frames()
    {
        const FILLER_FRAMES: usize = 1000;
        let headers_with_no_blank_line: &[u8] =
            b"--bound\r\nContent-Disposition: form-data; name=\"crs\"";
        for head in [b"".as_slice(), headers_with_no_blank_line] {
            let (body, frames_pulled) = counted_filler_body(head, FILLER_FRAMES, b"");
            let mut multipart = multipart_limited_to(body, 1024).await;

            let refusal = multipart.next_field().await.unwrap_err();

            assert_eq!(refusal.0, StatusCode::BAD_REQUEST);
            assert!(
                refusal.1.contains("without reaching a field"),
                "{}",
                refusal.1
            );
            assert!(frames_pulled.load(Ordering::SeqCst) <= 1024 / FILLER_FRAME.len() + 2);
        }
    }

    #[tokio::test]
    async fn field_data_past_the_limit_is_not_counted_as_awaiting_a_field() {
        let (body, _) = counted_filler_body(FIELD_HEAD, 8, b"\r\n--bound--\r\n");
        let mut multipart = multipart_limited_to(body, 1024).await;

        let mut field = multipart.next_field().await.unwrap().unwrap();
        let text = read_text_field(&mut field, "crs", 4096).await.unwrap();
        drop(field);

        assert_eq!(text.len(), 8 * FILLER_FRAME.len());
        assert!(multipart.next_field().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn an_ids_field_past_the_cap_is_refused_before_it_is_written() {
        use axum::extract::DefaultBodyLimit;
        use tower::{Layer, ServiceExt};

        let head = b"--bound\r\nContent-Disposition: form-data; name=\"ids\"; filename=\"walls.ids\"\r\n\r\n";
        let filler = vec![b'x'; MOST_IDS_UPLOAD_BYTES + 1];
        let body = [
            head.as_slice(),
            filler.as_slice(),
            b"\r\n--bound--\r\n".as_slice(),
        ]
        .concat();
        let body_length = body.len();
        let request = Request::builder()
            .header("content-type", "multipart/form-data; boundary=bound")
            .body(Body::from(body))
            .unwrap();
        // axum's Multipart reads at most 2 MB unless a DefaultBodyLimit layer saw the request
        let request = DefaultBodyLimit::disable()
            .layer(tower::service_fn(|request: Request<Body>| async move {
                Ok::<_, std::convert::Infallible>(request)
            }))
            .oneshot(request)
            .await
            .unwrap();
        let mut multipart = UploadMultipart::with_limit_awaiting_field(request, body_length)
            .await
            .unwrap();
        let asset_dir = tempfile::tempdir().unwrap();

        let claim = claim_in(asset_dir.path()).await;
        let Err(refusal) = read_fields(&mut multipart, asset_dir.path(), &claim).await else {
            panic!("an ids field past 16 MiB was accepted");
        };

        assert_eq!(refusal.0, StatusCode::BAD_REQUEST);
        assert!(refusal.1.contains("16 MiB"), "{}", refusal.1);
        assert!(!asset_dir.path().join(IDS_DIR).exists());
    }

    #[tokio::test]
    async fn a_base_asset_id_past_the_cap_is_refused() {
        let head = b"--bound\r\nContent-Disposition: form-data; name=\"base_asset_id\"\r\n\r\n";
        let filler = vec![b'x'; MAX_TEXT_FIELD_BYTES + 1];
        let body = [
            head.as_slice(),
            filler.as_slice(),
            b"\r\n--bound--\r\n".as_slice(),
        ]
        .concat();
        let mut multipart = multipart_limited_to(Body::from(body), MAX_BYTES_AWAITING_FIELD).await;
        let upload_dir = tempfile::tempdir().unwrap();

        let claim = claim_in(upload_dir.path()).await;
        let Err(refusal) = read_fields(&mut multipart, upload_dir.path(), &claim).await else {
            panic!("a base_asset_id past 64 KiB was accepted");
        };

        assert_eq!(refusal.0, StatusCode::BAD_REQUEST);
        assert!(
            refusal.1.contains("base_asset_id is longer than"),
            "{}",
            refusal.1
        );
    }

    #[tokio::test]
    async fn a_text_field_at_the_cap_is_read_whole() {
        let body = [FIELD_HEAD, b"EPSG:4326\r\n--bound--\r\n".as_slice()].concat();
        let mut multipart = multipart_of(Body::from(body)).await;
        let mut field = multipart.next_field().await.unwrap().unwrap();

        assert_eq!(
            read_text_field(&mut field, "crs", 9).await.unwrap(),
            "EPSG:4326"
        );
    }

    #[test]
    fn every_accepted_extension_maps_to_its_asset_type() {
        for ext in ["las", "laz", "e57", "ply", "spz"] {
            assert_eq!(
                detect_asset_type(&format!("a.{ext}")),
                Some(AssetType::PointCloud)
            );
        }
        for ext in [
            "tif", "tiff", "hgt", "dt0", "dt1", "dt2", "asc", "flt", "img",
        ] {
            assert_eq!(
                detect_asset_type(&format!("a.{ext}")),
                Some(AssetType::Terrain)
            );
        }
        for ext in [
            "gltf", "glb", "obj", "fbx", "ifc", "ifczip", "rvt", "nwc", "nwd", "dgn", "dae", "dxf",
            "dwg", "zip", "xml", "landxml",
        ] {
            assert_eq!(
                detect_asset_type(&format!("a.{ext}")),
                Some(AssetType::Model)
            );
        }
        for ext in [
            "geojson", "json", "topojson", "gpkg", "kml", "kmz", "gml", "shp", "gdb",
        ] {
            assert_eq!(
                detect_asset_type(&format!("a.{ext}")),
                Some(AssetType::Vector)
            );
        }
        for ext in ["jpg", "jpeg", "png", "jp2", "j2k"] {
            assert_eq!(
                detect_asset_type(&format!("a.{ext}")),
                Some(AssetType::Imagery)
            );
        }
        assert_eq!(detect_asset_type("a.czml"), Some(AssetType::Czml));
        for ext in ["nc", "nc4"] {
            assert_eq!(
                detect_asset_type(&format!("a.{ext}")),
                Some(AssetType::Voxels)
            );
        }
    }

    #[test]
    fn an_unknown_extension_is_no_asset_type_at_all() {
        assert_eq!(detect_asset_type("notes.txt"), None);
        assert_eq!(detect_asset_type("no-extension"), None);
    }

    #[test]
    fn a_file_named_zip_with_no_dot_is_neither_a_photo_set_nor_an_upload() {
        assert_eq!(detect_asset_type("zip"), None);
        assert!(!photogrammetry::is_photo_set(Path::new("zip")));
        assert!(photogrammetry::is_photo_set(Path::new("survey.ZIP")));
    }

    #[test]
    fn a_name_that_is_a_path_is_refused() {
        for name in [
            "../evil.glb",
            "../../evil.glb",
            "a/b.glb",
            "..\\evil.glb",
            "/etc/evil.glb",
            "..",
            ".",
            "",
        ] {
            assert!(checked_file_name(name).is_err(), "{name} should be refused");
        }
    }

    #[test]
    fn a_plain_file_name_passes_through_unchanged() {
        for name in ["site.glb", "a..b.glb", "...glb", "café tile.tif"] {
            assert_eq!(checked_file_name(name).unwrap(), name);
        }
    }

    #[test]
    fn mesh_compression_names_parse_and_anything_else_is_refused() {
        assert_eq!(
            parse_mesh_compression("draco").unwrap(),
            MeshCompression::Draco
        );
        assert_eq!(
            parse_mesh_compression("meshopt").unwrap(),
            MeshCompression::Meshopt
        );
        assert_eq!(
            parse_mesh_compression("none").unwrap(),
            MeshCompression::None
        );
        for refused in ["gzip", "Draco", "", " none"] {
            assert_eq!(
                parse_mesh_compression(refused).unwrap_err().0,
                StatusCode::BAD_REQUEST
            );
        }
    }
}
