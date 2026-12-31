use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::{Router, middleware};
use geoplumb::elements::{Geodatabase, write_filegdb_geopackage};

use crate::asset_failure::AssetFailure;
use crate::asset_files::refuse_full_disk;
use crate::past_disconnect::run_past_disconnect;
use crate::raster_ops::{BusyUsers, OnlyTurnOfUser, Refusal};
use crate::scratch_files::{UploadDir, download_and_remove};
use crate::source_sets::with_geodatabases_as_one_file;
use crate::upload::{MAX_TEXT_FIELD_BYTES, UploadMultipart, read_text_field, write_field};
use crate::user_storage::StorageClaim;
use crate::zip_unpack::unpack_zip;
use crate::{AppState, users};

// geoplumb reads a table of a geodatabase into memory whole
const MOST_GEODATABASE_BYTES: u64 = 512 << 20;
const MOST_LAYERS: usize = 1000;
const GEOPACKAGE_NAME: &str = "geodatabase.gpkg";

pub(crate) fn geodatabase_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/geodatabases/geopackage", post(convert))
        .layer(DefaultBodyLimit::max(MOST_GEODATABASE_BYTES as usize))
        .layer(middleware::from_fn(users::require_editor))
}

static CONVERTING_USERS: BusyUsers = Mutex::new(BTreeSet::new());

fn bad_request(reason: impl Into<String>) -> Refusal {
    Refusal::new(StatusCode::BAD_REQUEST, reason)
}

fn not_converted(error: impl std::fmt::Display) -> Refusal {
    Refusal::server("the geodatabase could not be converted", error)
}

async fn convert(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: UploadMultipart,
) -> Result<Response, Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    let turn = OnlyTurnOfUser::take(&CONVERTING_USERS, &claims.sub).ok_or_else(|| {
        Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            "another geodatabase of yours is being converted, send this one after it",
        )
    })?;
    refuse_full_disk(&state.data_dir)
        .map_err(|reason| Refusal::new(StatusCode::INSUFFICIENT_STORAGE, reason))?;
    let claim = state.storage.claim_for_body(&claims.sub, &headers).await?;
    let upload = UploadDir::new(&state.data_dir)
        .await
        .map_err(not_converted)?;
    let refused = |(status, reason): (StatusCode, String)| Refusal::new(status, reason);
    let zip_path = upload.path().join("geodatabase.zip");
    let mut has_file = false;
    let mut layers = BTreeSet::new();
    while let Some(mut field) = multipart.next_field().await.map_err(refused)? {
        match field.name() {
            Some("file") => {
                write_field(&mut field, &zip_path, &claim)
                    .await
                    .map_err(refused)?;
                has_file = true;
            }
            Some("layer") => {
                let layer = read_text_field(&mut field, "layer", MAX_TEXT_FIELD_BYTES)
                    .await
                    .map_err(refused)?;
                layers.insert(layer);
                if layers.len() > MOST_LAYERS {
                    return Err(bad_request(format!(
                        "at most {MOST_LAYERS} layers are converted in one request"
                    )));
                }
            }
            _ => {}
        }
    }
    if !has_file || layers.is_empty() {
        return Err(bad_request(
            "send the zipped geodatabase as file and each layer to convert as layer",
        ));
    }
    run_past_disconnect(async move {
        let _turn = turn;
        let _build_slot = state.build_slots.take().await;
        let scratch = upload.path().to_path_buf();
        let converted_in = scratch.join("converted");
        let output = converted_in.join(GEOPACKAGE_NAME);
        tokio::fs::create_dir_all(&converted_in)
            .await
            .map_err(not_converted)?;
        tokio::task::spawn_blocking(move || {
            write_geopackage(
                &zip_path,
                &scratch.join("unpacked"),
                &layers,
                &output,
                &claim,
            )
        })
        .await
        .map_err(not_converted)??;
        download_and_remove(
            &converted_in,
            GEOPACKAGE_NAME,
            "application/geopackage+sqlite3",
        )
        .await
        .map_err(not_converted)
    })
    .await
}

fn unpacked_geodatabase(
    zip_path: &Path,
    directory: &Path,
    claim: &StorageClaim,
) -> Result<PathBuf, Refusal> {
    let mut unpacked_bytes = 0;
    let unpacked = unpack_zip(zip_path, directory, |bytes| {
        unpacked_bytes += bytes;
        if unpacked_bytes > MOST_GEODATABASE_BYTES {
            return Err(AssetFailure::UploadedData(format!(
                "the geodatabase is larger than {} MiB, the most that is converted",
                MOST_GEODATABASE_BYTES >> 20
            )));
        }
        Ok(claim.make_room_for_more_blocking(bytes)?)
    })
    .map_err(|failure| match failure {
        AssetFailure::StorageFull(reason) => Refusal::new(StatusCode::INSUFFICIENT_STORAGE, reason),
        AssetFailure::UploadedData(reason) => bad_request(reason),
        failure => not_converted(failure),
    })?;
    let geodatabases: Vec<PathBuf> = with_geodatabases_as_one_file(unpacked.relative_paths)
        .into_iter()
        .filter(|path| directory.join(path).is_dir())
        .collect();
    match geodatabases.as_slice() {
        [geodatabase] => Ok(directory.join(geodatabase)),
        several => Err(bad_request(format!(
            "the zip has to have one .gdb folder, this one has {}",
            several.len()
        ))),
    }
}

fn write_geopackage(
    zip_path: &Path,
    directory: &Path,
    layers: &BTreeSet<String>,
    output: &Path,
    claim: &StorageClaim,
) -> Result<(), Refusal> {
    let path = unpacked_geodatabase(zip_path, directory, claim)?;
    let unread = |error: geoplumb::Error| {
        bad_request(
            error
                .to_string()
                .replace(&format!("{}: ", path.display()), ""),
        )
    };
    let geodatabase = Geodatabase::open(&path).map_err(unread)?;
    let listed = geodatabase.layers();
    let found: Vec<&String> = listed
        .iter()
        .filter(|name| layers.contains(*name))
        .collect();
    if found.is_empty() {
        return Err(bad_request(format!(
            "the geodatabase has none of the layers {}. It has {}",
            layers.iter().cloned().collect::<Vec<_>>().join(", "),
            listed.join(", ")
        )));
    }
    for layer in found {
        // one table at a time, so only one is in memory
        write_filegdb_geopackage(&geodatabase, &[layer], output).map_err(unread)?;
    }
    Ok(())
}
