use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Extension, Router,
    extract::{Path as RoutePath, Request, State},
    http::{HeaderValue, StatusCode, Uri, header},
    middleware,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use tokio::sync::Semaphore;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::asset_clip::{
    ClipFormat, ClipSource, TerrainHeights, clip_source_of_tileset, uploaded_terrain, write_clip,
};
use crate::asset_files::{HostedFiles, has_hosted_files, hosted_files, zip_files};
use crate::audit::AuditedResource;
use crate::clip_area::ClipArea;
use crate::cut_limits::CutPlace;
use crate::db::Database;
use crate::elements::{element_error, invalid_parameter, readable_asset, server_failure};
use crate::ion_account::{ItemList, Page, QueryParameters};
use crate::ion_compat::{AssetReader, IonError};
use crate::ion_upload::remove_dir_if_present;
use crate::tilings::refuse_replaced_tiling;
use crate::{AppState, Asset, AssetType, users};

const ARCHIVES_DIR: &str = "ion_archives";
const STAGING_DIR: &str = "staging";

// a zip reads and writes the whole asset on the disk sqlite and the tilers use
static ARCHIVE_SLOTS: Semaphore = Semaphore::const_new(1);

const MOST_UNFINISHED_ARCHIVES_PER_OWNER: i64 = 16;
// 16 archives of an upload at MAX_UPLOAD_BYTES come to 64 GiB
const MOST_ARCHIVE_BYTES_PER_OWNER: u64 = 64 * 1024 * 1024 * 1024;

const BYTES_BETWEEN_PROGRESS_WRITES: u64 = 64 * 1024 * 1024;

const MOST_NAME_BYTES: usize = 255;

const DELETED_ARCHIVE_ERROR: &str = "the archive was deleted while it was written";

pub(crate) async fn create_table(db: &Database) -> Result<(), sqlx::Error> {
    // AUTOINCREMENT never gives a deleted archive's id to a new one
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS ion_archives (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            owner_id TEXT NOT NULL,
            name TEXT NOT NULL,
            asset_ids TEXT NOT NULL,
            format TEXT NOT NULL,
            clip TEXT,
            status TEXT NOT NULL,
            bytes_archived INTEGER NOT NULL DEFAULT 0,
            date_added TEXT NOT NULL,
            error TEXT
        )",
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

pub fn archive_routes() -> Router<Arc<AppState>> {
    let write_routes = Router::new()
        .route("/v1/archives", post(create_archive))
        .route(
            "/v1/archives/{id}",
            axum::routing::patch(rename_archive).delete(delete_archive),
        )
        .route("/v1/assets/{id}/archives", post(create_asset_archive))
        .route(
            "/v1/assets/{id}/archives/{archive_id}",
            axum::routing::delete(delete_asset_archive),
        )
        .layer(middleware::from_fn(users::require_editor));

    Router::new()
        .route("/v1/archives", get(list_archives))
        .route("/v1/archives/{id}", get(get_archive))
        .route("/v1/archives/{id}/download", get(download_archive))
        .route("/v1/assets/{id}/archives", get(list_asset_archives))
        .route(
            "/v1/assets/{id}/archives/{archive_id}",
            get(get_asset_archive),
        )
        .route(
            "/v1/assets/{id}/archives/{archive_id}/download",
            get(download_asset_archive),
        )
        .merge(write_routes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ArchiveStatus {
    NotStarted,
    InProgress,
    Complete,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ArchiveFormat {
    Zip,
    Tileset,
    Gltf,
}

impl ArchiveFormat {
    fn file_name(self) -> &'static str {
        match self {
            Self::Zip | Self::Tileset => "archive.zip",
            Self::Gltf => "archive.glb",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ClipRegion {
    ClipRegion([f64; 4]),
    ClipPolygon(PolygonGeometry),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolygonGeometry {
    #[serde(rename = "type")]
    geometry_type: PolygonType,
    coordinates: Vec<Vec<[f64; 2]>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum PolygonType {
    Polygon,
}

impl ClipRegion {
    fn area(&self) -> Result<ClipArea, IonError> {
        match self {
            Self::ClipRegion(rectangle) => ClipArea::from_rectangle_radians(*rectangle),
            Self::ClipPolygon(polygon) => ClipArea::from_polygon_degrees(&polygon.coordinates),
        }
        .map_err(invalid_parameter)
    }

    fn archive_type(&self) -> &'static str {
        match self {
            Self::ClipRegion(_) => "CLIP_LATITUDE_LONGITUDE_RECTANGLE",
            Self::ClipPolygon(_) => "CLIP_POLYGON",
        }
    }
}

#[derive(Debug, Clone)]
struct Archive {
    id: i64,
    owner_id: String,
    name: String,
    asset_ids: Vec<i64>,
    format: ArchiveFormat,
    clip: Option<ClipRegion>,
    status: ArchiveStatus,
    bytes_archived: u64,
    date_added: String,
    error: Option<String>,
}

fn stored_text(value: &impl Serialize) -> String {
    match serde_json::to_value(value).expect("a unit enum variant serializes") {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

fn from_stored_text<T: serde::de::DeserializeOwned>(text: String) -> Result<T, sqlx::Error> {
    serde_json::from_value(Value::String(text)).map_err(|error| sqlx::Error::Decode(error.into()))
}

fn from_stored_json<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, sqlx::Error> {
    serde_json::from_str(text).map_err(|error| sqlx::Error::Decode(error.into()))
}

fn archive_from(row: &SqliteRow) -> Result<Archive, sqlx::Error> {
    Ok(Archive {
        id: row.try_get("id")?,
        owner_id: row.try_get("owner_id")?,
        name: row.try_get("name")?,
        asset_ids: from_stored_json(row.try_get("asset_ids")?)?,
        format: from_stored_text(row.try_get("format")?)?,
        clip: row
            .try_get::<Option<String>, _>("clip")?
            .map(|clip| from_stored_json(&clip))
            .transpose()?,
        status: from_stored_text(row.try_get("status")?)?,
        bytes_archived: row.try_get::<i64, _>("bytes_archived")? as u64,
        date_added: row.try_get("date_added")?,
        error: row.try_get("error")?,
    })
}

async fn archive_by_id(db: &Database, id: i64) -> Result<Option<Archive>, sqlx::Error> {
    let row = sqlx::query("SELECT * FROM ion_archives WHERE id = ?")
        .bind(id)
        .fetch_optional(&db.pool)
        .await?;
    row.as_ref().map(archive_from).transpose()
}

async fn archives_visible_to(
    db: &Database,
    caller: &AssetReader,
) -> Result<Vec<Archive>, sqlx::Error> {
    let claims = caller.claims();
    let rows = sqlx::query("SELECT * FROM ion_archives WHERE ?1 OR owner_id = ?2 ORDER BY id")
        .bind(claims.can_admin())
        .bind(&claims.sub)
        .fetch_all(&db.pool)
        .await?;
    let mut archives = rows
        .iter()
        .map(archive_from)
        .collect::<Result<Vec<_>, _>>()?;
    archives.retain(|archive| caller.may_view_made_of(&archive.owner_id, &archive.asset_ids));
    Ok(archives)
}

async fn write_status(
    db: &Database,
    id: i64,
    status: ArchiveStatus,
    bytes_archived: u64,
    error: Option<&str>,
) -> Result<(), String> {
    let written = sqlx::query(
        "UPDATE ion_archives SET status = ?, bytes_archived = ?, error = ? WHERE id = ?",
    )
    .bind(stored_text(&status))
    .bind(bytes_archived as i64)
    .bind(error)
    .bind(id)
    .execute(&db.pool)
    .await
    .map_err(|error| format!("writing the status of archive {id} failed: {error}"))?;
    match written.rows_affected() {
        0 => Err(DELETED_ARCHIVE_ERROR.to_string()),
        _ => Ok(()),
    }
}

fn archive_dir(data_dir: &Path, id: i64) -> PathBuf {
    data_dir.join(ARCHIVES_DIR).join(id.to_string())
}

fn archive_metadata(archive: &Archive) -> Value {
    let mut metadata = json!({
        "id": archive.id,
        "name": archive.name,
        "assetIds": archive.asset_ids,
        "format": archive.format,
        "type": archive.clip.as_ref().map_or("FULL", ClipRegion::archive_type),
        "status": archive.status,
        "bytesArchived": archive.bytes_archived,
        "dateAdded": archive.date_added,
    });
    match &archive.clip {
        Some(ClipRegion::ClipRegion(rectangle)) => metadata["clipRegion"] = json!(rectangle),
        Some(ClipRegion::ClipPolygon(polygon)) => metadata["clipPolygon"] = json!(polygon),
        None => {}
    }
    if let Some(error) = &archive.error {
        metadata["error"] = json!(error);
    }
    metadata
}

fn asset_archive_metadata(archive: &Archive, asset_ion_id: i64) -> Value {
    json!({
        "id": archive.id,
        "assetId": asset_ion_id,
        "format": archive.format,
        "status": archive.status,
        "bytesArchived": archive.bytes_archived,
    })
}

fn lookup_failed(error: sqlx::Error) -> IonError {
    server_failure("the archive could not be read", error)
}

fn no_archive(id: &str) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "ResourceNotFound",
        format!("no archive {id}"),
    )
}

async fn visible_archive(
    state: &AppState,
    caller: &AssetReader,
    id: &str,
) -> Result<Archive, IonError> {
    let archive_id: i64 = id.parse().map_err(|_| no_archive(id))?;
    archive_by_id(&state.db, archive_id)
        .await
        .map_err(lookup_failed)?
        .filter(|archive| caller.may_view_made_of(&archive.owner_id, &archive.asset_ids))
        .ok_or_else(|| no_archive(id))
}

struct AssetArchive {
    archive: Archive,
    asset_ion_id: i64,
}

async fn visible_asset_archive(
    state: &AppState,
    caller: &AssetReader,
    asset_id: &str,
    archive_id: &str,
) -> Result<AssetArchive, IonError> {
    let (_, asset_ion_id) = readable_asset(state, caller, asset_id).await?;
    let archive = visible_archive(state, caller, archive_id).await?;
    if archive.clip.is_some() || archive.asset_ids != [asset_ion_id] {
        return Err(no_archive(archive_id));
    }
    Ok(AssetArchive {
        archive,
        asset_ion_id,
    })
}

async fn retain_named(
    db: &Database,
    archives: &mut Vec<Archive>,
    keywords: &[String],
) -> Result<(), sqlx::Error> {
    if keywords.is_empty() {
        return Ok(());
    }
    let asset_names: std::collections::HashMap<i64, String> = db
        .list_assets_with_ion_ids()
        .await?
        .into_iter()
        .map(|(asset, ion_id)| (ion_id, asset.name.to_lowercase()))
        .collect();
    archives.retain(|archive| {
        let archive_name = archive.name.to_lowercase();
        keywords.iter().all(|keyword| {
            archive_name.contains(keyword)
                || archive.asset_ids.iter().any(|asset_id| {
                    asset_names
                        .get(asset_id)
                        .is_some_and(|name| name.contains(keyword))
                })
        })
    });
    Ok(())
}

async fn list_archives(
    State(state): State<Arc<AppState>>,
    caller: AssetReader,
    uri: Uri,
) -> Result<impl IntoResponse, IonError> {
    let parameters = QueryParameters::from_uri(&uri)?;
    let page = Page::requested(&parameters)?;
    let mut archives = archives_visible_to(&state.db, &caller)
        .await
        .map_err(lookup_failed)?;
    if let Some(asset_id) = parameters.one("assetId") {
        let asset_id: i64 = asset_id
            .parse()
            .map_err(|_| invalid_parameter("assetId takes an asset id"))?;
        archives.retain(|archive| archive.asset_ids.contains(&asset_id));
    }
    if let Some(clipped) = parameters.one("clipped") {
        let clipped: bool = clipped
            .parse()
            .map_err(|_| invalid_parameter("clipped takes true or false"))?;
        archives.retain(|archive| archive.clip.is_some() == clipped);
    }
    retain_named(&state.db, &mut archives, &parameters.keywords())
        .await
        .map_err(lookup_failed)?;
    match parameters.one("sortBy") {
        None | Some("ID" | "DATE_ADDED") => {}
        Some("BYTES") => archives.sort_by_key(|archive| archive.bytes_archived),
        Some("STATUS") => archives.sort_by_key(|archive| archive.status),
        Some(other) => {
            return Err(invalid_parameter(format!(
                "sortBy {other}: accepted values are ID, BYTES, STATUS and DATE_ADDED"
            )));
        }
    }
    if parameters.descending()? {
        archives.reverse();
    }
    let (archives, has_next) = page.of(archives);
    let links = page.links(&state, uri.path(), &parameters, has_next);
    let items: Vec<Value> = archives.iter().map(archive_metadata).collect();
    Ok((links, Json(ItemList { items })))
}

async fn get_archive(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
) -> Result<Json<Value>, IonError> {
    let archive = visible_archive(&state, &caller, &id).await?;
    Ok(Json(archive_metadata(&archive)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateArchiveRequest {
    asset_ids: Vec<i64>,
    #[serde(rename = "type")]
    archive_type: String,
    format: ArchiveFormat,
    name: Option<String>,
    clip_region: Option<[f64; 4]>,
    clip_polygon: Option<PolygonGeometry>,
}

enum ArchiveContent {
    Full(Box<Asset>),
    Clip {
        source: ClipSource,
        area: ClipArea,
        format: ClipFormat,
    },
}

struct NewArchive {
    name: String,
    asset_ids: Vec<i64>,
    format: ArchiveFormat,
    clip: Option<ClipRegion>,
    content: ArchiveContent,
}

fn checked_name(name: Option<String>) -> Result<String, IonError> {
    name.filter(|name| !name.trim().is_empty() && name.len() <= MOST_NAME_BYTES)
        .ok_or_else(|| {
            invalid_parameter(format!("name is required, up to {MOST_NAME_BYTES} bytes"))
        })
}

fn full_archive(asset: Asset, ion_id: i64, format: ArchiveFormat) -> Result<NewArchive, IonError> {
    if format != ArchiveFormat::Zip {
        return Err(invalid_parameter("a FULL archive takes format ZIP only"));
    }
    if !has_hosted_files(&asset) {
        return Err(element_error(
            StatusCode::BAD_REQUEST,
            "ASSET_NOT_ARCHIVABLE",
            format!(
                "asset {ion_id} is {:?}, and only a complete asset is archived",
                asset.status
            ),
        ));
    }
    Ok(NewArchive {
        name: asset.name.clone(),
        asset_ids: vec![ion_id],
        format,
        clip: None,
        content: ArchiveContent::Full(Box::new(asset)),
    })
}

async fn draped_terrain(
    state: &AppState,
    caller: &AssetReader,
    asset_ids: [i64; 2],
) -> Result<ClipSource, IonError> {
    let mut heights = None;
    let mut imagery_asset_id = None;
    for ion_id in asset_ids {
        let id = ion_id.to_string();
        if state.global_terrain.is_named_by_ion_id(&id) {
            if !caller.may_view_made_of(&caller.claims().sub, &[ion_id]) {
                return Err(element_error(
                    StatusCode::NOT_FOUND,
                    "ResourceNotFound",
                    format!("no asset {id}"),
                ));
            }
            if let Some(missing) = state.global_terrain.missing_configuration() {
                return Err(element_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "GLOBAL_TERRAIN_UNAVAILABLE",
                    missing,
                ));
            }
            heights = Some(TerrainHeights::Global);
            continue;
        }
        let (asset, _) = readable_asset(state, caller, &id).await?;
        match asset.asset_type {
            AssetType::Terrain => heights = Some(uploaded_terrain(state, &asset).await?),
            AssetType::Imagery if has_hosted_files(&asset) => imagery_asset_id = Some(asset.id),
            _ => {}
        }
    }
    match (heights, imagery_asset_id) {
        (Some(heights), Some(imagery_asset_id)) => Ok(ClipSource::DrapedTerrain {
            heights,
            imagery_asset_id,
        }),
        _ => Err(invalid_parameter(
            "a clip of two assets takes one complete TERRAIN and one complete IMAGERY asset",
        )),
    }
}

async fn requested_archive(
    state: &AppState,
    caller: &AssetReader,
    request: CreateArchiveRequest,
) -> Result<NewArchive, IonError> {
    let clip = match (
        request.archive_type.as_str(),
        request.clip_region,
        request.clip_polygon,
    ) {
        ("FULL", None, None) => {
            let [asset_id] = request.asset_ids[..] else {
                return Err(invalid_parameter("a FULL archive takes one asset id"));
            };
            if request.name.is_some() {
                return Err(invalid_parameter(
                    "a FULL archive takes its asset's name, so name is refused",
                ));
            }
            let (asset, ion_id) = readable_asset(state, caller, &asset_id.to_string()).await?;
            return full_archive(asset, ion_id, request.format);
        }
        ("CLIP_LATITUDE_LONGITUDE_RECTANGLE", Some(rectangle), None) => {
            ClipRegion::ClipRegion(rectangle)
        }
        ("CLIP_POLYGON", None, Some(polygon)) => ClipRegion::ClipPolygon(polygon),
        ("FULL" | "CLIP_LATITUDE_LONGITUDE_RECTANGLE" | "CLIP_POLYGON", _, _) => {
            return Err(invalid_parameter(
                "FULL takes no region, CLIP_LATITUDE_LONGITUDE_RECTANGLE takes clipRegion and CLIP_POLYGON takes clipPolygon",
            ));
        }
        (other, _, _) => {
            return Err(invalid_parameter(format!(
                "type {other}: accepted values are FULL, CLIP_LATITUDE_LONGITUDE_RECTANGLE and CLIP_POLYGON"
            )));
        }
    };
    let area = clip.area()?;
    let name = checked_name(request.name)?;
    let format = match request.format {
        ArchiveFormat::Tileset => ClipFormat::Tileset,
        ArchiveFormat::Gltf => ClipFormat::Gltf,
        ArchiveFormat::Zip => {
            return Err(invalid_parameter("a clip takes format TILESET or GLTF"));
        }
    };
    let source = match request.asset_ids[..] {
        [asset_id] => {
            let (asset, _) = readable_asset(state, caller, &asset_id.to_string()).await?;
            clip_source_of_tileset(state, &asset, format).await?
        }
        [first, second] => draped_terrain(state, caller, [first, second]).await?,
        _ => {
            return Err(invalid_parameter(
                "a clip takes one 3D Tiles asset, or a TERRAIN and IMAGERY pair",
            ));
        }
    };
    Ok(NewArchive {
        name,
        asset_ids: request.asset_ids,
        format: request.format,
        clip: Some(clip),
        content: ArchiveContent::Clip {
            source,
            area,
            format,
        },
    })
}

async fn bytes_archived_by(db: &Database, owner_id: &str) -> Result<u64, sqlx::Error> {
    let bytes: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(bytes_archived), 0) FROM ion_archives WHERE owner_id = ?",
    )
    .bind(owner_id)
    .fetch_one(&db.pool)
    .await?;
    Ok(bytes as u64)
}

async fn start_archive(
    state: &Arc<AppState>,
    owner_id: String,
    new: NewArchive,
) -> Result<Archive, IonError> {
    let create_failed =
        |error: sqlx::Error| server_failure("the archive could not be created", error);
    let bytes_before = bytes_archived_by(&state.db, &owner_id)
        .await
        .map_err(create_failed)?;
    if bytes_before >= MOST_ARCHIVE_BYTES_PER_OWNER {
        return Err(element_error(
            StatusCode::PAYMENT_REQUIRED,
            "ARCHIVE_QUOTA_EXCEEDED",
            format!(
                "your archives take {bytes_before} bytes, and {MOST_ARCHIVE_BYTES_PER_OWNER} is the most: delete one first"
            ),
        ));
    }
    // sqlite holds its write lock across one statement, so two creates cannot both take the last place
    let row = sqlx::query(
        "INSERT INTO ion_archives (owner_id, name, asset_ids, format, clip, status, date_added) \
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 \
         WHERE (SELECT COUNT(*) FROM ion_archives WHERE owner_id = ?1 \
                AND status IN ('NOT_STARTED', 'IN_PROGRESS')) < ?8 \
         RETURNING *",
    )
    .bind(&owner_id)
    .bind(&new.name)
    .bind(json!(new.asset_ids).to_string())
    .bind(stored_text(&new.format))
    .bind(new.clip.as_ref().map(|clip| json!(clip).to_string()))
    .bind(stored_text(&ArchiveStatus::NotStarted))
    .bind(crate::rfc3339::format(jiff::Timestamp::now()))
    .bind(MOST_UNFINISHED_ARCHIVES_PER_OWNER)
    .fetch_optional(&state.db.pool)
    .await
    .map_err(create_failed)?;
    let Some(row) = row else {
        return Err(element_error(
            StatusCode::TOO_MANY_REQUESTS,
            "TOO_MANY_ARCHIVES",
            format!("{MOST_UNFINISHED_ARCHIVES_PER_OWNER} unfinished archives is the most at once"),
        ));
    };
    let archive = archive_from(&row).map_err(create_failed)?;
    tokio::spawn(run_archive(Arc::clone(state), archive.clone(), new.content));
    Ok(archive)
}

type CreatedArchive = (StatusCode, Extension<AuditedResource>, Json<Value>);

async fn create_archive(
    State(state): State<Arc<AppState>>,
    caller: AssetReader,
    body: Result<Json<CreateArchiveRequest>, JsonRejection>,
) -> Result<CreatedArchive, IonError> {
    let Json(request) = body.map_err(|rejection| invalid_parameter(rejection.body_text()))?;
    let new = requested_archive(&state, &caller, request).await?;
    let archive = start_archive(&state, caller.claims().sub.clone(), new).await?;
    // ion's openapi spec answers this call with 200
    Ok((
        StatusCode::OK,
        Extension(AuditedResource(archive.id.to_string())),
        Json(archive_metadata(&archive)),
    ))
}

async fn write_archive(
    state: &Arc<AppState>,
    archive: &Archive,
    content: ArchiveContent,
) -> Result<u64, String> {
    let directory = archive_dir(&state.data_dir, archive.id);
    let staging = directory.join(STAGING_DIR);
    let path = directory.join(archive.format.file_name());
    tokio::fs::create_dir_all(&staging)
        .await
        .map_err(|error| format!("creating the archive directory failed: {error}"))?;
    crate::asset_files::refuse_full_disk(&directory)?;
    write_status(&state.db, archive.id, ArchiveStatus::InProgress, 0, None).await?;

    let other_bytes = bytes_archived_by(&state.db, &archive.owner_id)
        .await
        .map_err(|error| format!("reading the archive sizes failed: {error}"))?;
    let most_bytes = MOST_ARCHIVE_BYTES_PER_OWNER.saturating_sub(other_bytes);
    let over_quota = || {
        format!(
            "your archives would take over {MOST_ARCHIVE_BYTES_PER_OWNER} bytes, delete one first"
        )
    };
    match content {
        ArchiveContent::Full(asset) => {
            let HostedFiles { files, tiling } = hosted_files(state, &asset, &staging).await?;
            if files.iter().map(|file| file.bytes).sum::<u64>() > most_bytes {
                return Err(over_quota());
            }
            let runtime = tokio::runtime::Handle::current();
            let db = Arc::clone(&state.db);
            let archive_id = archive.id;
            let zip_path = path.clone();
            let zipped = tokio::task::spawn_blocking(move || {
                let mut copied = 0;
                let mut reported = 0;
                let directory = zip_path.parent().unwrap_or(&zip_path);
                zip_files(&files, &zip_path, |bytes| {
                    copied += bytes;
                    if copied - reported < BYTES_BETWEEN_PROGRESS_WRITES {
                        return Ok(());
                    }
                    reported = copied;
                    crate::asset_files::refuse_full_disk(directory)?;
                    runtime.block_on(write_status(
                        &db,
                        archive_id,
                        ArchiveStatus::InProgress,
                        copied,
                        None,
                    ))
                })
            })
            .await
            .map_err(|error| format!("the archive stopped: {error}"))?;
            refuse_replaced_tiling(&state.db, tiling.as_ref()).await?;
            zipped?;
        }
        ArchiveContent::Clip {
            source,
            area,
            format,
        } => write_clip(
            Arc::clone(state),
            source,
            area,
            format,
            staging.clone(),
            path.clone(),
        )
        .await
        .map_err(|failure| failure.to_string())?,
    }
    remove_dir_if_present(&staging).await?;
    let bytes = tokio::fs::metadata(&path)
        .await
        .map_err(|error| format!("reading the archive failed: {error}"))?
        .len();
    if bytes > most_bytes {
        return Err(over_quota());
    }
    Ok(bytes)
}

async fn run_archive(state: Arc<AppState>, archive: Archive, content: ArchiveContent) {
    let outcome = match content {
        ArchiveContent::Full(_) => {
            let _slot = ARCHIVE_SLOTS
                .acquire()
                .await
                .expect("the archive semaphore is never closed");
            write_archive(&state, &archive, content).await
        }
        ArchiveContent::Clip { .. } => {
            let _place = CutPlace::of_owner(&archive.owner_id).await;
            write_archive(&state, &archive, content).await
        }
    };
    let recorded = match outcome {
        Ok(bytes) => {
            write_status(&state.db, archive.id, ArchiveStatus::Complete, bytes, None).await
        }
        Err(reason) => Err(reason),
    };
    let Err(reason) = recorded else {
        return;
    };
    tracing::warn!("archive {} failed: {reason}", archive.id);
    if let Err(error) = remove_dir_if_present(&archive_dir(&state.data_dir, archive.id)).await {
        tracing::error!("archive {}: {error}", archive.id);
    }
    if reason != DELETED_ARCHIVE_ERROR
        && let Err(error) = write_status(
            &state.db,
            archive.id,
            ArchiveStatus::Error,
            0,
            Some(&reason),
        )
        .await
    {
        tracing::error!("archive {}: {error}", archive.id);
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameRequest {
    name: String,
}

async fn rename_archive(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
    body: Result<Json<RenameRequest>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let Json(request) = body.map_err(|rejection| invalid_parameter(rejection.body_text()))?;
    let archive = visible_archive(&state, &caller, &id).await?;
    if archive.clip.is_none() {
        return Err(invalid_parameter(
            "only a clipped archive is renamed, a FULL archive has its asset's name",
        ));
    }
    let name = checked_name(Some(request.name))?;
    sqlx::query("UPDATE ion_archives SET name = ? WHERE id = ?")
        .bind(name)
        .bind(archive.id)
        .execute(&state.db.pool)
        .await
        .map_err(|error| server_failure("the archive could not be renamed", error))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_archive(db: &Database, data_dir: &Path, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM ion_archives WHERE id = ?")
        .bind(id)
        .execute(&db.pool)
        .await?;
    if let Err(error) = remove_dir_if_present(&archive_dir(data_dir, id)).await {
        tracing::error!("archive {id}: {error}");
    }
    Ok(())
}

async fn delete_archive(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
) -> Result<StatusCode, IonError> {
    let archive = visible_archive(&state, &caller, &id).await?;
    remove_archive(&state.db, &state.data_dir, archive.id)
        .await
        .map_err(|error| server_failure("the archive could not be deleted", error))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn archive_file_response(
    state: &AppState,
    archive: &Archive,
    request: Request,
) -> Result<Response, IonError> {
    if archive.status != ArchiveStatus::Complete {
        return Err(element_error(
            StatusCode::NOT_FOUND,
            "ARCHIVE_NOT_COMPLETE",
            format!(
                "archive {} is {}, and only a COMPLETE one is downloaded",
                archive.id,
                stored_text(&archive.status)
            ),
        ));
    }
    let file_name = archive.format.file_name();
    let path = archive_dir(&state.data_dir, archive.id).join(file_name);
    let extension = file_name.rsplit('.').next().unwrap_or_default();
    // ServeFile answers Range and If-Range requests
    let served = ServeFile::new(path)
        .try_call(request)
        .await
        .map_err(|error| server_failure("the archive file could not be read", error))?;
    let mut response = served.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    let disposition = format!(
        "attachment; filename=\"archive-{}.{extension}\"",
        archive.id
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).expect("an archive id and extension are ASCII"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

async fn download_archive(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
    request: Request,
) -> Result<Response, IonError> {
    let archive = visible_archive(&state, &caller, &id).await?;
    archive_file_response(&state, &archive, request).await
}

async fn list_asset_archives(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
) -> Result<Json<Value>, IonError> {
    let (_, asset_ion_id) = readable_asset(&state, &caller, &id).await?;
    let items: Vec<Value> = archives_visible_to(&state.db, &caller)
        .await
        .map_err(lookup_failed)?
        .iter()
        .filter(|archive| archive.clip.is_none() && archive.asset_ids == [asset_ion_id])
        .map(|archive| asset_archive_metadata(archive, asset_ion_id))
        .collect();
    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateAssetArchiveRequest {
    format: ArchiveFormat,
}

async fn create_asset_archive(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
    body: Result<Json<CreateAssetArchiveRequest>, JsonRejection>,
) -> Result<CreatedArchive, IonError> {
    let (asset, ion_id) = readable_asset(&state, &caller, &id).await?;
    let Json(request) = body.map_err(|rejection| invalid_parameter(rejection.body_text()))?;
    let new = full_archive(asset, ion_id, request.format)?;
    let archive = start_archive(&state, caller.claims().sub.clone(), new).await?;
    Ok((
        StatusCode::OK,
        Extension(AuditedResource(archive.id.to_string())),
        Json(asset_archive_metadata(&archive, ion_id)),
    ))
}

async fn get_asset_archive(
    State(state): State<Arc<AppState>>,
    RoutePath((id, archive_id)): RoutePath<(String, String)>,
    caller: AssetReader,
) -> Result<Json<Value>, IonError> {
    let AssetArchive {
        archive,
        asset_ion_id,
    } = visible_asset_archive(&state, &caller, &id, &archive_id).await?;
    Ok(Json(asset_archive_metadata(&archive, asset_ion_id)))
}

async fn delete_asset_archive(
    State(state): State<Arc<AppState>>,
    RoutePath((id, archive_id)): RoutePath<(String, String)>,
    caller: AssetReader,
) -> Result<StatusCode, IonError> {
    let found = visible_asset_archive(&state, &caller, &id, &archive_id).await?;
    remove_archive(&state.db, &state.data_dir, found.archive.id)
        .await
        .map_err(|error| server_failure("the archive could not be deleted", error))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn download_asset_archive(
    State(state): State<Arc<AppState>>,
    RoutePath((id, archive_id)): RoutePath<(String, String)>,
    caller: AssetReader,
    request: Request,
) -> Result<Response, IonError> {
    let found = visible_asset_archive(&state, &caller, &id, &archive_id).await?;
    archive_file_response(&state, &found.archive, request).await
}

pub(crate) async fn delete_archives_of_asset(
    db: &Database,
    data_dir: &Path,
    asset_id: Uuid,
) -> Result<(), sqlx::Error> {
    let archive_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT ion_archives.id FROM ion_archives, json_each(ion_archives.asset_ids) AS member \
         JOIN assets ON assets.ion_id = member.value WHERE assets.id = ?",
    )
    .bind(asset_id.to_string())
    .fetch_all(&db.pool)
    .await?;
    for archive_id in archive_ids {
        remove_archive(db, data_dir, archive_id).await?;
    }
    Ok(())
}

pub async fn recover_after_restart(db: &Database, data_dir: &Path) -> Result<(), String> {
    let interrupted: Vec<i64> = sqlx::query_scalar(
        "UPDATE ion_archives SET status = 'ERROR', bytes_archived = 0, \
         error = 'the server restarted while this archive was written, create it again' \
         WHERE status IN ('NOT_STARTED', 'IN_PROGRESS') RETURNING id",
    )
    .fetch_all(&db.pool)
    .await
    .map_err(|error| format!("failing the interrupted archives failed: {error}"))?;
    for archive_id in interrupted {
        remove_dir_if_present(&archive_dir(data_dir, archive_id)).await?;
    }
    remove_directories_without_rows(db, data_dir).await
}

async fn remove_directories_without_rows(db: &Database, data_dir: &Path) -> Result<(), String> {
    let read_failed = |error: std::io::Error| format!("reading {ARCHIVES_DIR} failed: {error}");
    let mut directories = match tokio::fs::read_dir(data_dir.join(ARCHIVES_DIR)).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        directories => directories.map_err(read_failed)?,
    };
    while let Some(directory) = directories.next_entry().await.map_err(read_failed)? {
        let Some(id) = directory
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i64>().ok())
        else {
            continue;
        };
        // a row is inserted before its directory is created, so a directory with none is a deleted archive's
        let has_row = archive_by_id(db, id)
            .await
            .map_err(|error| format!("reading archive {id} failed: {error}"))?
            .is_some();
        if !has_row {
            remove_dir_if_present(&directory.path()).await?;
        }
    }
    Ok(())
}

pub(crate) async fn remove_files_without_rows(state: &AppState) {
    if let Err(error) = remove_directories_without_rows(&state.db, &state.data_dir).await {
        tracing::error!("removing the files of deleted archives failed: {error}");
    }
}
