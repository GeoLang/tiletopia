use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    Extension,
    extract::{Path as RoutePath, State},
    http::StatusCode,
    response::Json,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_core::point_cloud_tiler::PointCompression;
use tiletopia_ingest::crs_detect::parse_crs_definition;
use tiletopia_ingest::dxf_reader::{drawing_unit, is_drawing};
use tiletopia_ingest::splat_reader::{self, is_splat_capture};
use uuid::Uuid;

use crate::asset_details::MOST_ATTRIBUTION_CHARS;
use crate::asset_failure::AssetFailure;
use crate::asset_tiles::TileAccess;
use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::base_terrain::{TerrainBundle, no_tiles_to_read};
use crate::db::{Database, ModelPlacement};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::imagery::{ImageryForm, MOST_MERGED_RASTERS, PreparedUpload};
use crate::ion_compat::{AssetReader, IonAsset, IonError, ion_error, resolve_asset, to_ion_asset};
use crate::ion_s3_endpoint::{StoredFile, has_unfinished_join, stored_files};
use crate::job_queue::{MERGED_FILES_LIST, list_main_files, stored_input_path};
use crate::past_disconnect::run_past_disconnect;
use crate::photogrammetry::PhotogrammetryPreset;
use crate::reality_capture::CAPTURE_FILE;
use crate::s3_import::{
    AssetFrom, MOST_WAITING_IMPORTS_PER_OWNER, S3Import, opened_import, run_import,
    waiting_imports_of,
};
use crate::source_options::{BaseTerrain, HeightReference, SourceOptions};
use crate::source_sets::with_geodatabases_as_one_file;
use crate::story_content::check_length;
use crate::tilings::{live_tiling, refuse_replaced_tiling};
use crate::upload::{lowercase_extension, slash_separated};
use crate::user_storage::{AssetGrowth, MeasuredFiles, StorageClaim, measure};
use crate::users::to_hex;
use crate::voxels::{VOXEL_EXTENSIONS, VoxelOptions, check_file};
use crate::zip_unpack::unpack_zip;
use crate::{AppState, Asset, AssetStatus, AssetType, model_versions, upload};

// s3 sdks address a bucket whose name is no valid hostname path-style
pub const UPLOAD_BUCKET: &str = "tiletopia_ion_uploads";

// cesium ion's upload credentials last 12 hours
const CREDENTIAL_LIFETIME_SECONDS: i64 = 12 * 60 * 60;

// 16 assets at MAX_UPLOAD_BYTES come to 64 GiB staged per editor
pub const MOST_ASSETS_AWAITING_FILES_PER_OWNER: i64 = 16;

// zips name up to 10,000 entries, and each name can run to the 4 KiB of a path
const MOST_NAMED_FILES: usize = 20;

const STAGING_DIR: &str = "ion_upload";
const PARTS_DIR: &str = "ion_upload_parts";
const UNPACK_DIR: &str = "ion_upload_unpacked";

const MESH_OPTIONS: &[&str] = &["position", "geometryCompression", "textureFormat"];
const CITYGML_OPTIONS: &[&str] = &[
    "position",
    "geometryCompression",
    "textureFormat",
    "disableColors",
    "disableTextures",
    "clampToTerrain",
    BASE_TERRAIN_OPTION,
];
const TERRAIN_OPTIONS: &[&str] = &[
    "heightReference",
    "toMeters",
    BASE_TERRAIN_OPTION,
    "waterMask",
];
const BASE_TERRAIN_OPTION: &str = "baseTerrainId";
const POINT_CLOUD_SOURCE_TYPE: &str = "POINT_CLOUD";
const CAPTURE_SOURCE_TYPE: &str = "3D_CAPTURE";
const CAPTURE_OPTIONS: &[&str] = &[
    "position",
    "inputCrs",
    "geometryCompression",
    "textureFormat",
];
const BIM_CAD_SOURCE_TYPE: &str = "BIM_CAD";
const BIM_CAD_OPTIONS: &[&str] = &[
    "position",
    "inputCrs",
    "geometryCompression",
    "textureFormat",
    BASE_ASSET_OPTION,
    EXISTING_FILE_OPTION,
];
const BASE_ASSET_OPTION: &str = "baseAssetId";
const EXISTING_FILE_OPTION: &str = "existingFileBehavior";

struct IonSource {
    source_type: &'static str,
    ion_type: &'static str,
    asset_type: AssetType,
    extensions: &'static [&'static str],
    options: &'static [&'static str],
}

static ION_SOURCES: [IonSource; 14] = [
    IonSource {
        source_type: POINT_CLOUD_SOURCE_TYPE,
        ion_type: "3DTILES",
        asset_type: AssetType::PointCloud,
        extensions: &["las", "laz", "e57", "ply", "spz"],
        options: &[
            "inputCrs",
            "position",
            "geometryCompression",
            "gaussianSplats",
        ],
    },
    IonSource {
        source_type: "3D_MODEL",
        ion_type: "3DTILES",
        asset_type: AssetType::Model,
        extensions: &["gltf", "glb", "obj", "fbx", "dae"],
        options: MESH_OPTIONS,
    },
    IonSource {
        source_type: CAPTURE_SOURCE_TYPE,
        ion_type: "3DTILES",
        asset_type: AssetType::Model,
        extensions: &["gltf", "glb", "obj", "dae"],
        options: CAPTURE_OPTIONS,
    },
    IonSource {
        source_type: BIM_CAD_SOURCE_TYPE,
        ion_type: "3DTILES",
        asset_type: AssetType::Model,
        extensions: &["ifc", "gltf", "glb", "obj", "dxf", "dwg"],
        options: BIM_CAD_OPTIONS,
    },
    IonSource {
        source_type: "CITYGML",
        ion_type: "3DTILES",
        asset_type: AssetType::Model,
        extensions: &["gml"],
        options: CITYGML_OPTIONS,
    },
    IonSource {
        source_type: "KML",
        ion_type: "3DTILES",
        asset_type: AssetType::Vector,
        extensions: &["kml", "kmz"],
        options: &[BASE_TERRAIN_OPTION],
    },
    IonSource {
        source_type: "VECTOR_DATA",
        ion_type: "3DTILES",
        asset_type: AssetType::Vector,
        extensions: &[
            "geojson", "json", "topojson", "gpkg", "shp", "gdb", "kml", "kmz",
        ],
        options: &[],
    },
    // ion's name for VECTOR_DATA before 2026-08-31
    IonSource {
        source_type: "GEOJSON",
        ion_type: "3DTILES",
        asset_type: AssetType::Vector,
        extensions: &["geojson", "json", "topojson"],
        options: &[],
    },
    IonSource {
        source_type: "KML",
        ion_type: "KML",
        asset_type: AssetType::Kml,
        extensions: &["kml", "kmz"],
        options: &[],
    },
    IonSource {
        source_type: "CZML",
        ion_type: "CZML",
        asset_type: AssetType::Czml,
        extensions: &["czml"],
        options: &[],
    },
    IonSource {
        source_type: "GEOJSON",
        ion_type: "GEOJSON",
        asset_type: AssetType::Geojson,
        extensions: &["geojson", "json", "topojson"],
        options: &[],
    },
    // ion's REST description names no sourceType for its voxel tiler
    IonSource {
        source_type: "NETCDF",
        ion_type: "3DTILES",
        asset_type: AssetType::Voxels,
        extensions: VOXEL_EXTENSIONS,
        options: &["inputCrs", "position"],
    },
    IonSource {
        source_type: "RASTER_IMAGERY",
        ion_type: "IMAGERY",
        asset_type: AssetType::Imagery,
        // jpeg, png and j2k carry no georeference and ion's options have no way to send one
        extensions: &["tif", "tiff", "jp2", "asc", "flt", "img"],
        options: &[],
    },
    IonSource {
        source_type: "RASTER_TERRAIN",
        ion_type: "TERRAIN",
        asset_type: AssetType::Terrain,
        extensions: &[
            "tif", "tiff", "hgt", "dt0", "dt1", "dt2", "asc", "flt", "img",
        ],
        options: TERRAIN_OPTIONS,
    },
];

const ACCEPTED_TYPES: &str = "3DTILES, IMAGERY, TERRAIN, KML, CZML and GEOJSON";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IonTiling {
    pub source_type: String,
    pub ion_type: String,
    pub placement: ModelPlacement,
    pub mesh_compression: MeshCompression,
    pub texture_compression: TextureCompression,
    pub gaussian_splats: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct IonUpload {
    pub asset_id: Uuid,
    pub access_key: String,
    pub secret_access_key: String,
    pub session_token: String,
    pub expires_at: Timestamp,
    pub tiling: IonTiling,
}

pub(crate) fn upload_prefix(asset_id: Uuid) -> String {
    format!("sources/{asset_id}/")
}

pub(crate) fn staging_dir(data_dir: &Path, asset_id: Uuid) -> PathBuf {
    data_dir.join(asset_id.to_string()).join(STAGING_DIR)
}

pub(crate) fn parts_dir(data_dir: &Path, asset_id: Uuid) -> PathBuf {
    data_dir.join(asset_id.to_string()).join(PARTS_DIR)
}

#[derive(Deserialize)]
pub(crate) struct CreateIonAssetRequest {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(rename = "type")]
    asset_type: Option<String>,
    options: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default)]
    attribution: String,
    from: Option<AssetFrom>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IonSourceOptions {
    position: Option<[f64; 3]>,
    input_crs: Option<String>,
    geometry_compression: Option<String>,
    texture_format: Option<String>,
    gaussian_splats: Option<bool>,
    #[serde(default)]
    disable_colors: bool,
    #[serde(default)]
    disable_textures: bool,
    #[serde(default)]
    clamp_to_terrain: bool,
    base_terrain_id: Option<i64>,
    height_reference: Option<HeightReference>,
    to_meters: Option<f64>,
    water_mask: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UploadLocation {
    endpoint: String,
    bucket: &'static str,
    prefix: String,
    access_key: String,
    secret_access_key: String,
    session_token: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct OnComplete {
    method: &'static str,
    url: String,
    fields: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreatedIonAsset {
    asset_metadata: IonAsset,
    #[serde(skip_serializing_if = "Option::is_none")]
    upload_location: Option<UploadLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_complete: Option<OnComplete>,
}

fn bad_request(message: impl Into<String>) -> IonError {
    ion_error(StatusCode::BAD_REQUEST, message)
}

fn source_named(source_type: &str, ion_type: &str) -> Option<&'static IonSource> {
    ION_SOURCES
        .iter()
        .find(|source| source.source_type == source_type && source.ion_type == ion_type)
}

fn accepted_sources() -> String {
    ION_SOURCES
        .iter()
        .map(|source| format!("{} for {}", source.source_type, source.ion_type))
        .collect::<Vec<_>>()
        .join(", ")
}

struct RequestedSource {
    source: &'static IonSource,
    tiling: IonTiling,
    base_terrain_ion_id: Option<i64>,
}

fn requested_source(request: &CreateIonAssetRequest) -> Result<RequestedSource, IonError> {
    let ion_type = match request.asset_type.as_deref() {
        Some(ion_type @ ("3DTILES" | "IMAGERY" | "TERRAIN" | "KML" | "CZML" | "GEOJSON")) => {
            ion_type
        }
        Some(other) => {
            return Err(bad_request(format!(
                "type {other}: accepted types are {ACCEPTED_TYPES}"
            )));
        }
        None => {
            return Err(bad_request(format!(
                "type is required: accepted types are {ACCEPTED_TYPES}"
            )));
        }
    };

    check_length("attribution", &request.attribution, MOST_ATTRIBUTION_CHARS)
        .map_err(bad_request)?;

    let mut options = request.options.clone().unwrap_or_default();
    let source_type = match options.remove("sourceType") {
        Some(serde_json::Value::String(source_type)) => source_type,
        _ => {
            return Err(bad_request(format!(
                "options.sourceType is required: accepted values are {}",
                accepted_sources()
            )));
        }
    };
    let made_types: Vec<&str> = ION_SOURCES
        .iter()
        .filter(|source| source.source_type == source_type)
        .map(|source| source.ion_type)
        .collect();
    if made_types.is_empty() {
        return Err(bad_request(format!(
            "sourceType {source_type}: accepted values are {}",
            accepted_sources()
        )));
    }
    let source = source_named(&source_type, ion_type).ok_or_else(|| {
        bad_request(format!(
            "sourceType {source_type} makes a {} asset, not {ion_type}",
            made_types.join(" or ")
        ))
    })?;

    let unsupported: Vec<&str> = options
        .keys()
        .map(String::as_str)
        .filter(|name| !source.options.iter().any(|option| option == name))
        .collect();
    if !unsupported.is_empty() {
        let applied = match source.options {
            [] => "none".to_string(),
            names => names.join(", "),
        };
        return Err(bad_request(format!(
            "options {} are not applied by this server, so they are refused: the options it applies to {source_type} are {applied}",
            unsupported.join(", ")
        )));
    }

    let options: IonSourceOptions = serde_json::from_value(serde_json::Value::Object(options))
        .map_err(|error| bad_request(format!("options: {error}")))?;
    let base_terrain_ion_id = options.base_terrain_id;
    if base_terrain_ion_id.is_some()
        && source.options.contains(&"clampToTerrain")
        && !options.clamp_to_terrain
    {
        return Err(bad_request(format!(
            "{BASE_TERRAIN_OPTION} applies only alongside clampToTerrain true"
        )));
    }
    Ok(RequestedSource {
        source,
        tiling: tiling_settings(source, options)?,
        base_terrain_ion_id,
    })
}

async fn checked_base_terrain(
    state: &AppState,
    caller: &AssetReader,
    ion_id: i64,
) -> Result<BaseTerrain, IonError> {
    let named = ion_id.to_string();
    if state.global_terrain.is_named_by_ion_id(&named) {
        return match state.global_terrain.missing_configuration() {
            Some(missing) => Err(bad_request(format!(
                "{BASE_TERRAIN_OPTION} {ion_id}: {missing}"
            ))),
            None => Ok(BaseTerrain::Global),
        };
    }
    let (asset, _) = resolve_asset(state, &named)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "asset lookup failed"))?
        .filter(|(asset, ion_id)| caller.may_view(asset, *ion_id))
        .ok_or_else(|| {
            ion_error(
                StatusCode::NOT_FOUND,
                format!("{BASE_TERRAIN_OPTION}: no asset {ion_id}"),
            )
        })?;
    if asset.asset_type != AssetType::Terrain {
        return Err(bad_request(format!(
            "{BASE_TERRAIN_OPTION} {ion_id}: the asset is no terrain"
        )));
    }
    let refused = |reason: String| bad_request(format!("{BASE_TERRAIN_OPTION} {ion_id}: {reason}"));
    let tiling = live_tiling(&state.db, &state.data_dir, asset.id)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "asset lookup failed"))?
        .ok_or_else(|| refused(no_tiles_to_read(asset.id)))?;
    let opened = tiling.clone();
    let checked = tokio::task::spawn_blocking(move || TerrainBundle::open(&opened).map(drop))
        .await
        .expect("base terrain check task panicked");
    refuse_replaced_tiling(&state.db, Some(&tiling))
        .await
        .and(checked)
        .map_err(refused)?;
    Ok(BaseTerrain::Asset(asset.id))
}

fn tiling_settings(source: &IonSource, options: IonSourceOptions) -> Result<IonTiling, IonError> {
    let (longitude, latitude, ellipsoid_height) = match options.position {
        None => (None, None, None),
        Some([longitude, latitude, height]) => {
            let on_the_globe = (-180.0..=180.0).contains(&longitude)
                && (-90.0..=90.0).contains(&latitude)
                && height.is_finite();
            if !on_the_globe {
                return Err(bad_request(format!(
                    "position [{longitude}, {latitude}, {height}]: expected longitude, latitude and height in EPSG:4326 degrees and metres"
                )));
            }
            (Some(longitude), Some(latitude), Some(height))
        }
    };

    if let Some(crs) = &options.input_crs {
        parse_crs_definition(crs).map_err(|reason| bad_request(format!("inputCrs {reason}")))?;
    }
    if let Some(factor) = options.to_meters
        && !(factor.is_finite() && factor > 0.0)
    {
        return Err(bad_request(format!(
            "toMeters {factor}: expected a factor above 0"
        )));
    }
    if [CAPTURE_SOURCE_TYPE, BIM_CAD_SOURCE_TYPE].contains(&source.source_type)
        && options.input_crs.is_some()
        && options.position.is_some()
    {
        return Err(bad_request(
            "inputCrs already places the model, so position does not apply",
        ));
    }

    let is_point_cloud = source.source_type == POINT_CLOUD_SOURCE_TYPE;
    // ion compresses with DRACO when geometryCompression is left out, and gltf has no Draco points
    let default_mesh_compression = if is_point_cloud {
        MeshCompression::Meshopt
    } else if source.options.contains(&"geometryCompression") {
        MeshCompression::Draco
    } else {
        MeshCompression::None
    };
    let mesh_compression = match options.geometry_compression.as_deref() {
        None => default_mesh_compression,
        Some("NONE") => MeshCompression::None,
        Some("DRACO") => MeshCompression::Draco,
        Some("MESHOPT") => MeshCompression::Meshopt,
        Some("QUANTIZATION") => MeshCompression::Quantization,
        Some(other) => {
            return Err(bad_request(format!(
                "geometryCompression {other}: accepted values are NONE, DRACO, MESHOPT and QUANTIZATION"
            )));
        }
    };
    if is_point_cloud {
        PointCompression::try_from(mesh_compression)
            .map_err(|reason| bad_request(format!("geometryCompression: {reason}")))?;
    }
    let texture_compression = match options.texture_format.as_deref() {
        None | Some("AUTO") => TextureCompression::None,
        Some("KTX2") => TextureCompression::Ktx2,
        Some(other) => {
            return Err(bad_request(format!(
                "textureFormat {other}: accepted values are AUTO and KTX2"
            )));
        }
    };

    Ok(IonTiling {
        source_type: source.source_type.to_string(),
        ion_type: source.ion_type.to_string(),
        placement: ModelPlacement {
            longitude,
            latitude,
            ellipsoid_height,
            units: None,
            source_options: SourceOptions {
                base_terrain: None,
                clamps_to_terrain: options.clamp_to_terrain,
                height_reference: options.height_reference,
                metres_per_height_unit: options.to_meters,
                water_at_sea_level: options.water_mask,
                crs_overrides_the_files: options.input_crs.is_some(),
                ignores_colors: options.disable_colors,
                ignores_textures: options.disable_textures,
                x_axis_from_east_degrees: None,
            },
            crs: options.input_crs,
        },
        mesh_compression,
        texture_compression,
        gaussian_splats: options.gaussian_splats,
    })
}

pub(crate) fn random_hex(byte_count: usize) -> String {
    use rand::TryRngCore;

    let mut bytes = vec![0u8; byte_count];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .expect("the OS random source is readable");
    to_hex(&bytes)
}

fn requested_base_ion_id(request: &CreateIonAssetRequest) -> Result<Option<i64>, IonError> {
    let Some(options) = &request.options else {
        return Ok(None);
    };
    let Some(base_asset_id) = options.get(BASE_ASSET_OPTION) else {
        return match options.get(EXISTING_FILE_OPTION) {
            Some(_) => Err(bad_request(format!(
                "{EXISTING_FILE_OPTION} applies only alongside {BASE_ASSET_OPTION}"
            ))),
            None => Ok(None),
        };
    };
    let base_ion_id = base_asset_id
        .as_i64()
        .ok_or_else(|| bad_request(format!("{BASE_ASSET_OPTION} takes an Ion asset id")))?;
    // every version keeps its own files on disk, which is ion's only accepted value
    if options
        .get(EXISTING_FILE_OPTION)
        .and_then(|value| value.as_str())
        != Some("KEEP")
    {
        return Err(bad_request(format!(
            "{EXISTING_FILE_OPTION} is required alongside {BASE_ASSET_OPTION} and must be KEEP"
        )));
    }
    Ok(Some(base_ion_id))
}

pub(crate) fn refuse_limited_token(caller: &AssetReader) -> Result<(), IonError> {
    if let AssetReader::Key(key_caller) = caller
        && key_caller.key.grant.asset_ids.is_some()
    {
        return Err(ion_error(
            StatusCode::FORBIDDEN,
            "this token is limited to the assets in its assetIds, so it creates none",
        ));
    }
    Ok(())
}

pub(crate) async fn create_asset(
    State(state): State<Arc<AppState>>,
    caller: AssetReader,
    Json(request): Json<CreateIonAssetRequest>,
) -> Result<
    (
        StatusCode,
        Extension<AuditedResource>,
        Json<CreatedIonAsset>,
    ),
    IonError,
> {
    refuse_limited_token(&caller)?;
    let claims = caller.claims().clone();

    let RequestedSource {
        source,
        mut tiling,
        base_terrain_ion_id,
    } = requested_source(&request)?;
    let options = &mut tiling.placement.source_options;
    if let Some(ion_id) = base_terrain_ion_id {
        options.base_terrain = Some(checked_base_terrain(&state, &caller, ion_id).await?);
    }
    if options.height_reference == Some(HeightReference::MeanSeaLevel)
        && let Some(missing) = state.global_terrain.missing_configuration()
    {
        return Err(bad_request(format!(
            "heightReference MEAN_SEA_LEVEL takes the geoid of global terrain: {missing}"
        )));
    }
    let base_asset = match requested_base_ion_id(&request)? {
        Some(base_ion_id) => Some(
            model_versions::checked_base_asset(&state, &claims, &base_ion_id.to_string())
                .await
                .map_err(|(status, message)| ion_error(status, message))?,
        ),
        None => None,
    };

    let owner_id = model_versions::owner_of_upload(base_asset.as_ref(), claims.sub.clone());
    state
        .storage
        .refuse_when_full(owner_id.as_deref().unwrap_or_default())
        .await?;

    let import = match request.from {
        Some(from) => Some(requested_import(&state, from, &claims).await?),
        None => None,
    };

    let asset = Asset {
        id: Uuid::new_v4(),
        name: request.name,
        asset_type: source.asset_type.clone(),
        status: AssetStatus::Uploading,
        created_at: Timestamp::now(),
        tile_count: 0,
        size_bytes: 0,
        description: request.description,
        tags: Vec::new(),
        owner_id,
        tile_access: TileAccess::private(),
        converted_from: None,
    };
    let ion_id = state.db.create_asset(&asset).await.map_err(|_| {
        ion_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not store the asset",
        )
    })?;
    state
        .db
        .set_asset_attribution(asset.id, &request.attribution)
        .await
        .map_err(|_| {
            ion_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not store the attribution",
            )
        })?;
    if let Some(base_asset) = &base_asset
        && let Err(error) = model_versions::add_version(&state.db, asset.id, base_asset.id).await
    {
        tracing::error!("recording asset {} as a version failed: {error}", asset.id);
        if let Err(error) = state.db.delete_asset(asset.id).await {
            tracing::error!("removing asset {} failed: {error}", asset.id);
        }
        return Err(ion_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not record the new version",
        ));
    }

    if let Some(import) = import {
        let audited = AuditedResource(asset.id.to_string());
        let asset_metadata =
            to_ion_asset(&asset, ion_id, request.attribution, false, None, Vec::new());
        tokio::spawn(run_import(Arc::clone(&state), asset, import, tiling));
        return Ok((
            StatusCode::OK,
            Extension(audited),
            Json(CreatedIonAsset {
                asset_metadata,
                upload_location: None,
                on_complete: None,
            }),
        ));
    }

    // AWS access key ids are 20 upper case characters and secret keys 40
    let upload = IonUpload {
        asset_id: asset.id,
        access_key: format!("TT{}", random_hex(9).to_uppercase()),
        secret_access_key: random_hex(20),
        session_token: random_hex(32),
        expires_at: asset.created_at + jiff::SignedDuration::from_secs(CREDENTIAL_LIFETIME_SECONDS),
        tiling,
    };
    let refusal = match state.db.create_ion_upload(&upload).await {
        Ok(true) => None,
        Ok(false) => Some(ion_error(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "one editor has {MOST_ASSETS_AWAITING_FILES_PER_OWNER} assets awaiting files at most: call uploadComplete on one or wait for it to expire"
            ),
        )),
        Err(error) => {
            tracing::error!(
                "storing the upload credentials of asset {} failed: {error}",
                asset.id
            );
            Some(ion_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not store the upload credentials",
            ))
        }
    };
    if let Some(refusal) = refusal {
        if let Err(error) = state.db.delete_asset(asset.id).await {
            tracing::error!(
                "removing asset {} without credentials failed: {error}",
                asset.id
            );
        }
        return Err(refusal);
    }

    let base_url = &state.ion_base_url;
    // ion's openapi spec answers this call with 200
    Ok((
        StatusCode::OK,
        Extension(AuditedResource(asset.id.to_string())),
        Json(CreatedIonAsset {
            asset_metadata: to_ion_asset(
                &asset,
                ion_id,
                request.attribution,
                true,
                None,
                Vec::new(),
            ),
            upload_location: Some(UploadLocation {
                endpoint: base_url.clone(),
                bucket: UPLOAD_BUCKET,
                prefix: upload_prefix(asset.id),
                access_key: upload.access_key,
                secret_access_key: upload.secret_access_key,
                session_token: upload.session_token,
            }),
            on_complete: Some(OnComplete {
                method: "POST",
                url: format!("{base_url}/v1/assets/{ion_id}/uploadComplete"),
                fields: serde_json::Map::new(),
            }),
        }),
    ))
}

async fn requested_import(
    state: &AppState,
    from: AssetFrom,
    claims: &Claims,
) -> Result<S3Import, IonError> {
    let waiting = waiting_imports_of(state, &claims.sub)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "import lookup failed"))?;
    if waiting >= MOST_WAITING_IMPORTS_PER_OWNER {
        return Err(ion_error(
            StatusCode::TOO_MANY_REQUESTS,
            format!("one editor has {MOST_WAITING_IMPORTS_PER_OWNER} unfinished imports at most"),
        ));
    }
    opened_import(state, from).await.map_err(bad_request)
}

async fn staged_files(staging: &Path) -> Result<Vec<StoredFile>, IonError> {
    let mut files = stored_files(staging).await.map_err(|error| {
        tracing::error!("reading {} failed: {error}", staging.display());
        ion_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not read the uploaded files",
        )
    })?;
    files.sort_by(|first, second| first.path.cmp(&second.path));
    Ok(files)
}

pub(crate) async fn remove_dir_if_present(path: &Path) -> Result<(), String> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("removing {} failed: {error}", path.display())),
    }
}

pub(crate) async fn record_failed_upload(state: &AppState, mut asset: Asset, status: AssetStatus) {
    asset.status = status;
    if let Err(error) = state.db.update_asset(&asset).await {
        tracing::error!("setting asset {} to error failed: {error}", asset.id);
    }
    if let Err(error) = remove_dir_if_present(&state.data_dir.join(asset.id.to_string())).await {
        tracing::error!("{error}");
    }
    measure(&state.db, &state.data_dir, MeasuredFiles::Asset(asset.id)).await;
}

async fn fail_upload(state: &AppState, asset: Asset, answer: IonError) -> IonError {
    record_failed_upload(state, asset, AssetStatus::Error).await;
    answer
}

async fn refuse_upload(state: &AppState, asset: Asset, failure: AssetFailure) -> IonError {
    record_failed_upload(state, asset, failure.asset_status()).await;
    let status = match failure {
        AssetFailure::StorageFull(_) => StatusCode::INSUFFICIENT_STORAGE,
        _ => StatusCode::BAD_REQUEST,
    };
    ion_error(status, failure.to_string())
}

pub(crate) fn named_files<P: AsRef<Path>>(paths: &[P]) -> String {
    let mut names: Vec<String> = paths
        .iter()
        .take(MOST_NAMED_FILES)
        .map(|path| slash_separated(path.as_ref()))
        .collect();
    if paths.len() > MOST_NAMED_FILES {
        names.push(format!("and {} more", paths.len() - MOST_NAMED_FILES));
    }
    names.join(", ")
}

struct SourceFiles {
    directory: PathBuf,
    relative_paths: Vec<PathBuf>,
    total_bytes: u64,
}

fn is_zip_archive(path: &Path) -> bool {
    // ifc's ifcZIP container is a plain zip around one .ifc
    matches!(lowercase_extension(path).as_str(), "zip" | "ifczip")
}

async fn gather_source_files(
    staged: &[StoredFile],
    staging: &Path,
    unpack_dir: &Path,
    claim: Arc<StorageClaim>,
) -> Result<SourceFiles, AssetFailure> {
    if let [staged_file] = staged
        && is_zip_archive(&staged_file.path)
    {
        let zip_name = staged_file
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let zip_path = staged_file.path.clone();
        let destination = unpack_dir.to_path_buf();
        let unpacked = tokio::task::spawn_blocking(move || {
            unpack_zip(&zip_path, &destination, |bytes| {
                Ok(claim.make_room_for_more_blocking(bytes)?)
            })
        })
        .await
        .expect("zip unpacking task panicked")
        .map_err(|failure| failure.prefixed(zip_name))?;
        return Ok(SourceFiles {
            directory: unpack_dir.to_path_buf(),
            relative_paths: unpacked.relative_paths,
            total_bytes: unpacked.total_bytes,
        });
    }

    let relative_paths: Vec<PathBuf> = staged
        .iter()
        .map(|file| {
            file.path
                .strip_prefix(staging)
                .expect("staged files are below the staging directory")
                .to_path_buf()
        })
        .collect();
    if relative_paths.iter().any(|path| is_zip_archive(path)) {
        return Err(AssetFailure::UploadedData(format!(
            "{} files were uploaded ({}): a zip must be the only file of its asset",
            relative_paths.len(),
            named_files(&relative_paths)
        )));
    }
    Ok(SourceFiles {
        directory: staging.to_path_buf(),
        relative_paths,
        total_bytes: staged.iter().map(|file| file.bytes).sum(),
    })
}

fn main_source_files<'a>(
    source: &IonSource,
    relative_paths: &'a [PathBuf],
) -> Result<Vec<&'a Path>, String> {
    let mut main_files: Vec<&Path> = relative_paths
        .iter()
        .map(PathBuf::as_path)
        .filter(|path| {
            let extension = lowercase_extension(path);
            source
                .extensions
                .iter()
                .any(|accepted| *accepted == extension)
        })
        .collect();
    main_files.sort();
    let accepted = source.extensions.join(", ");
    if main_files.is_empty() {
        return Err(format!(
            "{}: {} takes {accepted}",
            named_files(relative_paths),
            source.source_type
        ));
    }
    if main_files.len() == 1 {
        return Ok(main_files);
    }
    if matches!(
        source.asset_type,
        AssetType::Kml | AssetType::Geojson | AssetType::Czml
    ) {
        return Err(format!(
            "{} source files were uploaded ({}): a hosted document is one file",
            main_files.len(),
            named_files(&main_files)
        ));
    }
    if source.asset_type == AssetType::Imagery && main_files.len() > MOST_MERGED_RASTERS {
        return Err(format!(
            "{} source files were uploaded ({}): an imagery asset merges at most {MOST_MERGED_RASTERS}",
            main_files.len(),
            named_files(&main_files)
        ));
    }
    if main_files
        .iter()
        .any(|path| lowercase_extension(path) == "ifc")
    {
        return Err(format!(
            "{} source files were uploaded ({}): an IFC has an element store of its own, so it must be the only model of its asset",
            main_files.len(),
            named_files(&main_files)
        ));
    }
    Ok(main_files)
}

fn check_main_file(
    source: &IonSource,
    main_path: &Path,
    tiling: &IonTiling,
    is_merged: bool,
) -> Result<(), AssetFailure> {
    if is_drawing(&lowercase_extension(main_path)) {
        drawing_unit(main_path, JOB_BUDGET_BYTES, None).map_err(|error| {
            AssetFailure::UploadedData(format!(
                "{error}. The units field is on POST /api/v1/assets, and ion's BIM_CAD options have none"
            ))
        })?;
    }
    if source.asset_type == AssetType::Voxels {
        return check_file(main_path, &VoxelOptions::default(), &tiling.placement)
            .map_err(AssetFailure::UploadedData);
    }
    if source.asset_type != AssetType::PointCloud {
        return Ok(());
    }

    let is_splat = is_splat_capture(main_path)?;
    if is_splat && is_merged {
        return Err(AssetFailure::UploadedData(
            "a Gaussian splat capture must be the only source file of its asset".to_string(),
        ));
    }
    let has_position = tiling.placement.longitude.is_some();
    if tiling
        .gaussian_splats
        .is_some_and(|expected| expected != is_splat)
    {
        let found = if is_splat { "is" } else { "is not" };
        return Err(AssetFailure::UploadedData(format!(
            "options.gaussianSplats is {}, and the file {found} a Gaussian splat capture",
            !is_splat
        )));
    }
    if is_splat && !has_position && !splat_reader::may_have_georeference(main_path)? {
        return Err(AssetFailure::UploadedData(
            "the Gaussian splat capture has no georeference of its own, so POINT_CLOUD needs options.position"
                .to_string(),
        ));
    }
    Ok(())
}

pub(crate) async fn upload_complete(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
) -> Result<StatusCode, IonError> {
    run_past_disconnect(finish_upload(state, id, caller)).await
}

async fn finish_upload(
    state: Arc<AppState>,
    id: String,
    caller: AssetReader,
) -> Result<StatusCode, IonError> {
    let (asset, _) = resolve_asset(&state, &id)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "asset lookup failed"))?
        .filter(|(asset, ion_id)| caller.may_modify(asset, *ion_id))
        .ok_or_else(|| ion_error(StatusCode::NOT_FOUND, format!("no asset {id}")))?;

    let not_awaiting_files = || {
        ion_error(
            StatusCode::CONFLICT,
            format!(
                "asset {id} is not awaiting files, its status is {:?}",
                asset.status
            ),
        )
    };
    let awaiting = state
        .db
        .asset_ids_awaiting_files()
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "upload lookup failed"))?;
    if !awaiting.contains(&asset.id) {
        return Err(not_awaiting_files());
    }

    let unfinished_join = has_unfinished_join(&parts_dir(&state.data_dir, asset.id))
        .await
        .map_err(|error| {
            tracing::error!("reading the multipart uploads of asset {id} failed: {error}");
            ion_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read the uploaded files",
            )
        })?;
    if unfinished_join {
        return Err(ion_error(
            StatusCode::CONFLICT,
            format!(
                "asset {id} has a multipart upload whose parts are not joined yet: wait for the CompleteMultipartUpload body, or send CompleteMultipartUpload again if its connection was cut, then call uploadComplete"
            ),
        ));
    }

    let staged = staged_files(&staging_dir(&state.data_dir, asset.id)).await?;
    if staged.is_empty() {
        return Err(bad_request(format!(
            "no file has been uploaded to s3://{UPLOAD_BUCKET}/{}: put the source file there, then call uploadComplete",
            upload_prefix(asset.id)
        )));
    }

    let upload = state
        .db
        .take_ion_upload(asset.id)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "upload lookup failed"))?
        .ok_or_else(not_awaiting_files)?;
    tile_staged_files(&state, asset, upload.tiling).await
}

pub(crate) async fn tile_staged_files(
    state: &AppState,
    asset: Asset,
    tiling: IonTiling,
) -> Result<StatusCode, IonError> {
    let Some(source) = source_named(&tiling.source_type, &tiling.ion_type) else {
        let answer = ion_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "sourceType {} is no longer taken by this server",
                tiling.source_type
            ),
        );
        return Err(fail_upload(state, asset, answer).await);
    };

    let asset_dir = state.data_dir.join(asset.id.to_string());
    let staging = staging_dir(&state.data_dir, asset.id);
    let unpack_dir = asset_dir.join(UNPACK_DIR);
    let staged = match staged_files(&staging).await {
        Ok(staged) => staged,
        Err(answer) => return Err(fail_upload(state, asset, answer).await),
    };
    let growth = match AssetGrowth::of(&state.storage, &asset).await {
        Ok(growth) => growth,
        Err(error) => return Err(fail_upload(state, asset, error.into()).await),
    };
    let gathered = gather_source_files(&staged, &staging, &unpack_dir, growth.claim());
    let sources = match gathered.await {
        Ok(sources) => sources,
        Err(failure) => return Err(refuse_upload(state, asset, failure).await),
    };
    let source_paths = with_geodatabases_as_one_file(sources.relative_paths);
    let main_files = match main_source_files(source, &source_paths) {
        Ok(main_files) => main_files,
        Err(reason) => {
            let failure = AssetFailure::UploadedData(reason);
            return Err(refuse_upload(state, asset, failure).await);
        }
    };
    let file_name = named_files(&main_files);

    let checked_files: Vec<PathBuf> = main_files.iter().map(|path| path.to_path_buf()).collect();
    let checked_directory = sources.directory.clone();
    let checked_tiling = tiling.clone();
    let checked = tokio::task::spawn_blocking(move || {
        checked_files.iter().try_for_each(|main_file| {
            check_main_file(
                source,
                &checked_directory.join(main_file),
                &checked_tiling,
                checked_files.len() > 1,
            )
            .map_err(|failure| failure.prefixed(slash_separated(main_file)))
        })
    })
    .await
    .expect("main file check task panicked");
    if let Err(failure) = checked {
        return Err(refuse_upload(state, asset, failure).await);
    }

    let is_capture = source.source_type == CAPTURE_SOURCE_TYPE
        && main_files.iter().all(|path| tiletopia_capture::takes(path));
    let main_path = if let [main_file] = main_files[..]
        && !is_capture
    {
        sources.directory.join(main_file)
    } else {
        let list_file = if is_capture {
            CAPTURE_FILE
        } else {
            MERGED_FILES_LIST
        };
        if let Err(failure) = list_main_files(&sources.directory, list_file, &main_files) {
            return Err(refuse_upload(state, asset, failure).await);
        }
        sources.directory.join(list_file)
    };
    // the mesh readers refuse a sidecar path that climbs out of the main file's directory
    let main_dir = main_path
        .parent()
        .expect("a main file has an extension, so it has a parent");
    let main_name = main_path
        .file_name()
        .expect("a main file has an extension, so it has a file name");
    let input_path = asset_dir.join("input").join(main_name);

    if let Err(error) = tokio::fs::rename(main_dir, asset_dir.join("input")).await {
        tracing::error!("moving {} failed: {error}", main_dir.display());
        let answer = ion_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{file_name}: could not be moved"),
        );
        return Err(fail_upload(state, asset, answer).await);
    }
    for dir in [staging, unpack_dir, parts_dir(&state.data_dir, asset.id)] {
        if let Err(error) = remove_dir_if_present(&dir).await {
            tracing::warn!("{error}");
        }
    }

    let imagery_form = ImageryForm {
        asset_type: match source.asset_type {
            AssetType::Imagery => Some("imagery".to_string()),
            AssetType::Terrain => Some("terrain".to_string()),
            AssetType::Kml => Some("kml".to_string()),
            AssetType::Geojson => Some("geojson".to_string()),
            _ => None,
        },
        ..ImageryForm::default()
    };
    let prepared = upload::prepare_input(
        state,
        &input_path,
        &asset_dir,
        source.asset_type.clone(),
        imagery_form,
    )
    .await;
    let PreparedUpload {
        asset_type,
        tiles_ready,
    } = match prepared {
        Ok(prepared) => prepared,
        Err(reason) => {
            let failure = AssetFailure::UploadedData(format!("{file_name}: {reason}"));
            return Err(refuse_upload(state, asset, failure).await);
        }
    };

    if let Err(error) = growth.make_room().await {
        return Err(refuse_upload(state, asset, error.into()).await);
    }
    measure(&state.db, &state.data_dir, MeasuredFiles::Asset(asset.id)).await;
    drop(growth);

    let mut asset = asset;
    asset.asset_type = asset_type;
    asset.size_bytes = sources.total_bytes;
    asset.status = if tiles_ready {
        AssetStatus::Ready
    } else {
        AssetStatus::Uploading
    };
    if state.db.update_asset(&asset).await.is_err() {
        let answer = ion_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not store the asset",
        );
        return Err(fail_upload(state, asset, answer).await);
    }

    if !tiles_ready {
        let submitted = state
            .job_queue
            .submit(
                asset.id,
                stored_input_path(main_name),
                tiling.placement,
                tiling.mesh_compression,
                tiling.texture_compression,
                PhotogrammetryPreset::default(),
            )
            .await;
        if let Err(error) = submitted {
            tracing::error!(
                "queueing the tiling job of asset {} failed: {error}",
                asset.id
            );
            let answer = ion_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not queue the tiling job",
            );
            return Err(fail_upload(state, asset, answer).await);
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn expire_abandoned_uploads(
    db: &Database,
    data_dir: &Path,
    now: Timestamp,
) -> Result<usize, String> {
    let expired = db
        .take_expired_ion_uploads(now)
        .await
        .map_err(|error| format!("reading the expired ion uploads failed: {error}"))?;
    let mut failures = Vec::new();
    for asset_id in &expired {
        let set_to_error = async {
            let Some(mut asset) = db.get_asset(*asset_id).await? else {
                return Ok(());
            };
            asset.status = AssetStatus::Error;
            db.update_asset(&asset).await
        }
        .await;
        if let Err(error) = set_to_error {
            failures.push(format!("setting asset {asset_id} to error failed: {error}"));
        }
        if let Err(error) = remove_dir_if_present(&data_dir.join(asset_id.to_string())).await {
            failures.push(error);
        }
        measure(db, data_dir, MeasuredFiles::Asset(*asset_id)).await;
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    Ok(expired.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_types_take_jp2_dxf_and_topojson_as_main_files() {
        for (source_type, ion_type, file) in [
            ("RASTER_IMAGERY", "IMAGERY", "ortho.jp2"),
            ("BIM_CAD", "3DTILES", "plan.dxf"),
            ("VECTOR_DATA", "3DTILES", "roads.topojson"),
            ("NETCDF", "3DTILES", "ocean.nc"),
        ] {
            let paths = [PathBuf::from(file)];
            assert_eq!(
                main_source_files(source_named(source_type, ion_type).unwrap(), &paths).unwrap(),
                [Path::new(file)]
            );
        }
    }

    #[test]
    fn a_j2k_is_refused_naming_the_file_and_what_raster_imagery_takes() {
        let paths = [PathBuf::from("ortho.j2k")];

        let error = main_source_files(source_named("RASTER_IMAGERY", "IMAGERY").unwrap(), &paths)
            .unwrap_err();

        assert!(error.contains("ortho.j2k"), "{error}");
        assert!(error.contains("jp2"), "{error}");
    }

    #[test]
    fn every_source_type_takes_several_main_files_except_ifc() {
        for (source_type, ion_type, files) in [
            ("POINT_CLOUD", "3DTILES", ["a.las", "b.laz"]),
            ("RASTER_IMAGERY", "IMAGERY", ["a.tif", "b.jp2"]),
            ("RASTER_TERRAIN", "TERRAIN", ["a.tif", "b.img"]),
            ("VECTOR_DATA", "3DTILES", ["a.shp", "b.kmz"]),
        ] {
            let paths = files.map(PathBuf::from);
            assert_eq!(
                main_source_files(source_named(source_type, ion_type).unwrap(), &paths).unwrap(),
                files.map(Path::new)
            );
        }
        let models = ["a.ifc", "b.ifc"].map(PathBuf::from);
        let error =
            main_source_files(source_named("BIM_CAD", "3DTILES").unwrap(), &models).unwrap_err();
        assert!(error.contains("IFC"), "{error}");
        let documents = ["a.kml", "b.kml"].map(PathBuf::from);
        let error = main_source_files(source_named("KML", "KML").unwrap(), &documents).unwrap_err();
        assert!(error.contains("one file"), "{error}");
    }
}
