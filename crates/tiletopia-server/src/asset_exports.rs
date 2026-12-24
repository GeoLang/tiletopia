use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::{
    Extension, Router,
    extract::{Path as RoutePath, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware,
    response::{IntoResponse, Json},
    routing::{get, post},
};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::asset_files::{AssetFile, HostedFiles, has_hosted_files, hosted_files};
use crate::audit::AuditedResource;
use crate::db::Database;
use crate::elements::{element_error, invalid_parameter, readable_asset, server_failure};
use crate::ion_account::{ItemList, Page, QueryParameters};
use crate::ion_compat::{AssetReader, IonError};
use crate::s3_client::{AwsCredentials, BucketAddress, S3Bucket, has_relative_step};
use crate::scratch_files::UploadDir;
use crate::tilings::refuse_replaced_tiling;
use crate::{AppState, Asset, users};

static EXPORT_SLOTS: Semaphore = Semaphore::const_new(2);

const MOST_UNFINISHED_EXPORTS_PER_ASSET: i64 = 4;

// every request has a time limit, and a slow bucket could still hold a slot through a million of them
const LONGEST_EXPORT: Duration = Duration::from_secs(12 * 3600);

const FILES_UPLOADED_AT_ONCE: usize = 8;

const BYTES_BETWEEN_PROGRESS_WRITES: u64 = 8 * 1024 * 1024;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

pub(crate) async fn create_table(db: &Database) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS asset_exports (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            asset_id TEXT NOT NULL,
            created_by TEXT NOT NULL,
            destination TEXT NOT NULL,
            status TEXT NOT NULL,
            bytes_exported INTEGER NOT NULL DEFAULT 0,
            date_added TEXT NOT NULL,
            error TEXT
        )",
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

pub fn asset_export_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/assets/{id}/exports", get(list_exports))
        .route("/v1/assets/{id}/exports/{export_id}", get(get_export))
        .merge(
            Router::new()
                .route("/v1/assets/{id}/exports", post(create_export))
                .layer(middleware::from_fn(users::require_editor)),
        )
}

#[derive(Deserialize)]
struct CreateExportRequest {
    // ion's export example names it format and its schema type
    #[serde(rename = "type", alias = "format")]
    service: String,
    #[serde(flatten)]
    address: BucketAddress,
    prefix: Option<String>,
    #[serde(flatten)]
    credentials: AwsCredentials,
}

fn export_from(row: &SqliteRow, asset_ion_id: i64) -> Result<Value, sqlx::Error> {
    let destination: String = row.try_get("destination")?;
    let destination: Value =
        serde_json::from_str(&destination).map_err(|error| sqlx::Error::Decode(error.into()))?;
    let mut metadata = json!({
        "id": row.try_get::<i64, _>("id")?,
        "assetId": asset_ion_id,
        "status": row.try_get::<String, _>("status")?,
        "bytesExported": row.try_get::<i64, _>("bytes_exported")?,
        "dateAdded": row.try_get::<String, _>("date_added")?,
        "to": destination,
    });
    if let Some(error) = row.try_get::<Option<String>, _>("error")? {
        metadata["error"] = json!(error);
    }
    Ok(metadata)
}

fn lookup_failed(error: sqlx::Error) -> IonError {
    server_failure("the export could not be read", error)
}

async fn list_exports(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
    uri: Uri,
) -> Result<impl IntoResponse, IonError> {
    let (asset, asset_ion_id) = readable_asset(&state, &caller, &id).await?;
    let parameters = QueryParameters::from_uri(&uri)?;
    let page = Page::requested(&parameters)?;
    let exports = sqlx::query("SELECT * FROM asset_exports WHERE asset_id = ? ORDER BY id")
        .bind(asset.id.to_string())
        .fetch_all(&state.db.pool)
        .await
        .map_err(lookup_failed)?
        .iter()
        .map(|row| export_from(row, asset_ion_id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(lookup_failed)?;
    let (items, has_next) = page.of(exports);
    let links = page.links(&state, uri.path(), &parameters, has_next);
    Ok((links, Json(ItemList { items })))
}

async fn get_export(
    State(state): State<Arc<AppState>>,
    RoutePath((id, export_id)): RoutePath<(String, String)>,
    caller: AssetReader,
) -> Result<Json<Value>, IonError> {
    let (asset, asset_ion_id) = readable_asset(&state, &caller, &id).await?;
    let row = sqlx::query("SELECT * FROM asset_exports WHERE id = ? AND asset_id = ?")
        .bind(&export_id)
        .bind(asset.id.to_string())
        .fetch_optional(&state.db.pool)
        .await
        .map_err(lookup_failed)?
        .ok_or_else(|| {
            element_error(
                StatusCode::NOT_FOUND,
                "ResourceNotFound",
                format!("no export {export_id} of asset {id}"),
            )
        })?;
    export_from(&row, asset_ion_id)
        .map(Json)
        .map_err(lookup_failed)
}

fn checked_prefix(prefix: Option<String>) -> Result<String, IonError> {
    let prefix = prefix.unwrap_or_default();
    // ion's examples write the bucket root as "/"
    let prefix = prefix.trim_matches('/').to_string();
    if prefix.len() > 512 || has_relative_step(&prefix) {
        return Err(invalid_parameter(
            "prefix takes up to 512 bytes and no . or .. step",
        ));
    }
    Ok(prefix)
}

async fn create_export(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    caller: AssetReader,
    body: Result<Json<CreateExportRequest>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<Value>), IonError> {
    let (asset, asset_ion_id) = readable_asset(&state, &caller, &id).await?;
    let Json(request) = body.map_err(|rejection| invalid_parameter(rejection.body_text()))?;
    if request.service != "S3" {
        return Err(invalid_parameter(format!(
            "type {}: this server exports to S3 only",
            request.service
        )));
    }
    if !has_hosted_files(&asset) {
        return Err(element_error(
            StatusCode::BAD_REQUEST,
            "ASSET_NOT_EXPORTABLE",
            format!(
                "asset {id} is {:?}, and only a complete asset is exported",
                asset.status
            ),
        ));
    }
    let prefix = checked_prefix(request.prefix)?;
    let mut destination = json!({
        "type": "S3",
        "bucket": request.address.bucket,
        "prefix": prefix,
    });
    for (name, value) in [
        ("endpoint", &request.address.endpoint),
        ("region", &request.address.region),
    ] {
        if let Some(value) = value {
            destination[name] = json!(value);
        }
    }
    let bucket = S3Bucket::open(
        &request.address,
        request.credentials,
        state.s3_private_hosts,
    )
    .await
    .map_err(invalid_parameter)?;

    let create_failed =
        |error: sqlx::Error| server_failure("the export could not be created", error);
    let row = sqlx::query(
        "INSERT INTO asset_exports (asset_id, destination, status, date_added, created_by) \
         SELECT ?1, ?2, 'QUEUED', ?3, ?5 \
         WHERE (SELECT COUNT(*) FROM asset_exports WHERE asset_id = ?1 \
                AND status IN ('QUEUED', 'IN_PROGRESS')) < ?4 \
         RETURNING *",
    )
    .bind(asset.id.to_string())
    .bind(destination.to_string())
    .bind(crate::rfc3339::format(jiff::Timestamp::now()))
    .bind(MOST_UNFINISHED_EXPORTS_PER_ASSET)
    .bind(&caller.claims().sub)
    .fetch_optional(&state.db.pool)
    .await
    .map_err(create_failed)?
    .ok_or_else(|| {
        element_error(
            StatusCode::TOO_MANY_REQUESTS,
            "TOO_MANY_EXPORTS",
            format!("{MOST_UNFINISHED_EXPORTS_PER_ASSET} unfinished exports of one asset is the most at once"),
        )
    })?;
    let metadata = export_from(&row, asset_ion_id).map_err(create_failed)?;
    let export_id: i64 = row.try_get("id").map_err(create_failed)?;
    tokio::spawn(run_export(
        Arc::clone(&state),
        ExportTask {
            export_id,
            asset,
            bucket,
            prefix,
        },
    ));
    // ion's openapi spec answers this call with 200
    Ok((
        StatusCode::OK,
        Extension(AuditedResource(export_id.to_string())),
        Json(metadata),
    ))
}

struct ExportTask {
    export_id: i64,
    asset: Asset,
    bucket: S3Bucket,
    prefix: String,
}

async fn write_status(
    db: &Database,
    export_id: i64,
    status: &str,
    bytes_exported: u64,
    error: Option<&str>,
) -> Result<(), String> {
    let written = sqlx::query(
        "UPDATE asset_exports SET status = ?, bytes_exported = ?, error = ? \
         WHERE id = ? AND status IN ('QUEUED', 'IN_PROGRESS')",
    )
    .bind(status)
    .bind(bytes_exported as i64)
    .bind(error)
    .bind(export_id)
    .execute(&db.pool)
    .await
    .map_err(|error| format!("writing the export status failed: {error}"))?;
    match written.rows_affected() {
        0 => Err("the export was ended, its asset or its account is gone".to_string()),
        _ => Ok(()),
    }
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or_default() {
        "json" | "czml" => "application/json",
        "geojson" => "application/geo+json",
        "kml" => "application/vnd.google-earth.kml+xml",
        "kmz" => "application/vnd.google-earth.kmz",
        "glb" => "model/gltf-binary",
        "png" => "image/png",
        "xml" => "application/xml",
        "terrain" => "application/vnd.quantized-mesh",
        _ => "application/octet-stream",
    }
}

async fn object_headers(file: &AssetFile) -> std::io::Result<HeaderMap> {
    let mut start = [0; 2];
    let mut opened = tokio::fs::File::open(&file.path).await?;
    let is_gzip = opened.read(&mut start).await? == start.len() && start == GZIP_MAGIC;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(&file.name)),
    );
    if is_gzip {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    Ok(headers)
}

async fn upload_file(task: &ExportTask, file: AssetFile) -> Result<u64, String> {
    let key = match task.prefix.as_str() {
        "" => file.name.clone(),
        prefix => format!("{prefix}/{}", file.name),
    };
    let headers = object_headers(&file)
        .await
        .map_err(|error| format!("{}: {error}", file.name))?;
    task.bucket
        .upload(&key, &file.path, file.bytes, headers)
        .await?;
    Ok(file.bytes)
}

async fn upload_files(
    state: &AppState,
    task: &ExportTask,
    files: Vec<AssetFile>,
    bytes_exported: &AtomicU64,
) -> Result<(), String> {
    // a viewer reads the root document first, so it is stored after every file it names
    let (roots, others): (Vec<AssetFile>, Vec<AssetFile>) =
        files.into_iter().partition(|file| !file.name.contains('/'));
    let mut reported = 0;
    for group in [others, roots] {
        let mut uploads =
            futures::stream::iter(group.into_iter().map(|file| upload_file(task, file)))
                .buffer_unordered(FILES_UPLOADED_AT_ONCE);
        while let Some(uploaded) = uploads.next().await {
            let bytes = uploaded?;
            let total = bytes_exported.fetch_add(bytes, Ordering::Relaxed) + bytes;
            if total - reported >= BYTES_BETWEEN_PROGRESS_WRITES {
                reported = total;
                write_status(&state.db, task.export_id, "IN_PROGRESS", total, None).await?;
            }
        }
    }
    Ok(())
}

async fn copy_asset(
    state: &AppState,
    task: &ExportTask,
    bytes_exported: &AtomicU64,
) -> Result<(), String> {
    write_status(&state.db, task.export_id, "IN_PROGRESS", 0, None).await?;
    let staging = UploadDir::new(&state.data_dir)
        .await
        .map_err(|error| format!("creating the staging directory failed: {error}"))?;
    let HostedFiles { files, tiling } = hosted_files(state, &task.asset, staging.path()).await?;
    let uploaded = upload_files(state, task, files, bytes_exported).await;
    refuse_replaced_tiling(&state.db, tiling.as_ref()).await?;
    uploaded
}

async fn run_export(state: Arc<AppState>, task: ExportTask) {
    let _slot = EXPORT_SLOTS
        .acquire()
        .await
        .expect("the export semaphore is never closed");
    let bytes_exported = AtomicU64::new(0);
    let copy = copy_asset(&state, &task, &bytes_exported);
    let outcome = tokio::time::timeout(LONGEST_EXPORT, copy)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "the export took over {} hours",
                LONGEST_EXPORT.as_secs() / 3600
            ))
        });
    let (status, error) = match &outcome {
        Ok(()) => ("COMPLETE", None),
        Err(reason) => {
            tracing::warn!("export {} failed: {reason}", task.export_id);
            ("ERROR", Some(reason.as_str()))
        }
    };
    let bytes = bytes_exported.load(Ordering::Relaxed);
    if let Err(error) = write_status(&state.db, task.export_id, status, bytes, error).await {
        tracing::warn!("export {}: {error}", task.export_id);
    }
}

pub async fn fail_interrupted_exports(db: &Database) -> Result<(), String> {
    // credentials are held in memory only, so an interrupted export cannot carry on
    sqlx::query(
        "UPDATE asset_exports SET status = 'ERROR', \
         error = 'the server restarted during this export, send it again' \
         WHERE status IN ('QUEUED', 'IN_PROGRESS')",
    )
    .execute(&db.pool)
    .await
    .map_err(|error| format!("failing the interrupted exports failed: {error}"))?;
    Ok(())
}
