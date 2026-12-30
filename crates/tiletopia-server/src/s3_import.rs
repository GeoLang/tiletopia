use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::db::{JobRecord, JobStatus};
use crate::ion_s3_endpoint::stays_in_its_upload;
use crate::ion_upload::{IonTiling, staging_dir, tile_staged_files};
use crate::s3_client::{AwsCredentials, BucketAddress, S3Bucket, S3Object};
use crate::upload::MAX_UPLOAD_BYTES;
use crate::user_storage::{MeasuredFiles, StorageClaim, measure};
use crate::zip_unpack::MOST_ZIP_ENTRIES;
use crate::{AppState, Asset, AssetStatus};

static IMPORT_SLOTS: Semaphore = Semaphore::const_new(2);

pub(crate) const MOST_WAITING_IMPORTS_PER_OWNER: i64 = 16;

// 4 GiB at 256 KiB a second take 4.6 hours
const LONGEST_DOWNLOAD: Duration = Duration::from_secs(6 * 3600);

const MOST_PREFIXES: usize = 100;

#[derive(Deserialize)]
pub(crate) struct AssetFrom {
    #[serde(rename = "type")]
    service: String,
    #[serde(flatten)]
    address: Option<BucketAddress>,
    credentials: Option<AwsCredentials>,
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    prefixes: Vec<String>,
}

pub(crate) struct S3Import {
    bucket: S3Bucket,
    keys: Vec<String>,
    prefixes: Vec<String>,
}

pub(crate) async fn opened_import(state: &AppState, from: AssetFrom) -> Result<S3Import, String> {
    if from.service != "S3" {
        return Err(format!(
            "from.type {}: this server imports from S3 only",
            from.service
        ));
    }
    let (Some(address), Some(credentials)) = (from.address, from.credentials) else {
        return Err("from takes bucket and credentials".to_string());
    };
    if from.keys.is_empty() && from.prefixes.is_empty() {
        return Err("from takes at least one of keys and prefixes".to_string());
    }
    if from.keys.len() > MOST_ZIP_ENTRIES || from.prefixes.len() > MOST_PREFIXES {
        return Err(format!(
            "from takes up to {MOST_ZIP_ENTRIES} keys and {MOST_PREFIXES} prefixes"
        ));
    }
    let bucket = S3Bucket::open(&address, credentials, state.s3_private_hosts)
        .await
        .map_err(|error| format!("from: {error}"))?;
    Ok(S3Import {
        bucket,
        keys: from.keys,
        prefixes: from.prefixes,
    })
}

pub(crate) async fn waiting_imports_of(
    state: &AppState,
    owner_id: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM assets WHERE owner_id = ? AND status = 'uploading' \
         AND id NOT IN (SELECT asset_id FROM jobs) \
         AND id NOT IN (SELECT asset_id FROM ion_uploads)",
    )
    .bind(owner_id)
    .fetch_one(&state.db.pool)
    .await
}

fn shared_directory(objects: &[S3Object]) -> &str {
    let directory_of = |key: &'_ str| key.rfind('/').map_or(0, |slash| slash + 1);
    let Some(first) = objects.first() else {
        return "";
    };
    let mut shared = &first.key[..directory_of(&first.key)];
    for object in &objects[1..] {
        while !object.key.starts_with(shared) {
            shared = &shared[..directory_of(shared.trim_end_matches('/'))];
        }
    }
    shared
}

fn bytes_of_all(objects: &[S3Object]) -> u64 {
    // the caller's S3 server states the sizes, and a plain sum wraps to a small total
    objects
        .iter()
        .fold(0, |total, object| total.saturating_add(object.bytes))
}

async fn listed_objects(import: &S3Import) -> Result<Vec<S3Object>, String> {
    let mut objects: Vec<S3Object> = Vec::new();
    for key in &import.keys {
        let bytes = import.bucket.object_bytes(key).await?;
        objects.push(S3Object {
            key: key.clone(),
            bytes,
        });
    }
    for prefix in &import.prefixes {
        let listed = import.bucket.list(prefix, MOST_ZIP_ENTRIES).await?;
        // s3 consoles store an empty object with a trailing slash for a folder
        objects.extend(
            listed
                .into_iter()
                .filter(|object| !object.key.ends_with('/')),
        );
    }
    objects.sort_by(|first, second| first.key.cmp(&second.key));
    objects.dedup_by(|second, first| first.key == second.key);
    if objects.is_empty() {
        return Err("the prefixes match no object".to_string());
    }
    if objects.len() > MOST_ZIP_ENTRIES {
        return Err(format!(
            "{} objects match, and {MOST_ZIP_ENTRIES} is the most of one import",
            objects.len()
        ));
    }
    let total_bytes = bytes_of_all(&objects);
    if total_bytes > MAX_UPLOAD_BYTES as u64 {
        return Err(format!(
            "the objects hold {total_bytes} bytes, and {MAX_UPLOAD_BYTES} is the most of one import"
        ));
    }
    Ok(objects)
}

async fn download_objects(
    import: &S3Import,
    staging: &Path,
    claim: &StorageClaim,
) -> Result<(), String> {
    let objects = listed_objects(import).await?;
    claim
        .make_room(bytes_of_all(&objects))
        .await
        .map_err(|error| error.to_string())?;
    let directory_length = shared_directory(&objects).len();
    for object in &objects {
        let relative_key = &object.key[directory_length..];
        if !stays_in_its_upload(relative_key) {
            return Err(format!(
                "{}: a key with an empty, . or .. step or a backslash is not imported",
                object.key
            ));
        }
        import
            .bucket
            .download(object, &staging.join(relative_key))
            .await?;
    }
    Ok(())
}

pub(crate) async fn run_import(
    state: Arc<AppState>,
    asset: Asset,
    import: S3Import,
    tiling: IonTiling,
) {
    let _slot = IMPORT_SLOTS
        .acquire()
        .await
        .expect("the import semaphore is never closed");
    let asset_id = asset.id;
    let staging = staging_dir(&state.data_dir, asset_id);
    let claim = state
        .storage
        .claim(asset.owner_id.as_deref().unwrap_or_default());
    let download = download_objects(&import, &staging, &claim);
    let downloaded = tokio::time::timeout(LONGEST_DOWNLOAD, download)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "the download took over {} hours",
                LONGEST_DOWNLOAD.as_secs() / 3600
            ))
        });
    measure(&state.db, &state.data_dir, MeasuredFiles::Asset(asset_id)).await;
    drop(claim);
    let failure = match downloaded {
        Err(reason) => {
            crate::ion_upload::record_failed_upload(&state, asset, AssetStatus::Error).await;
            Some(reason)
        }
        Ok(()) => match state.db.get_asset(asset_id).await {
            Ok(Some(asset)) => {
                tile_staged_files(&state, asset, tiling)
                    .await
                    .err()
                    .map(|(_, answer)| {
                        answer["message"]
                            .as_str()
                            .unwrap_or("the import failed")
                            .to_string()
                    })
            }
            Ok(None) => {
                let asset_dir = state.data_dir.join(asset_id.to_string());
                if let Err(error) = crate::ion_upload::remove_dir_if_present(&asset_dir).await {
                    tracing::error!("{error}");
                }
                None
            }
            Err(error) => {
                crate::ion_upload::record_failed_upload(&state, asset, AssetStatus::Error).await;
                Some(format!("reading the asset failed: {error}"))
            }
        },
    };
    if let Some(reason) = failure {
        tracing::warn!("the S3 import of asset {asset_id} failed: {reason}");
        if let Err(error) = state
            .db
            .create_job(&failed_import_job(asset_id, reason))
            .await
        {
            tracing::error!("recording the failed import of asset {asset_id} failed: {error}");
        }
    }
}

// GET /api/v1/assets/{id}/jobs is where an uploader reads why an asset failed
fn failed_import_job(asset_id: Uuid, reason: String) -> JobRecord {
    let now = jiff::Timestamp::now();
    JobRecord {
        id: Uuid::new_v4(),
        asset_id,
        status: JobStatus::Failed,
        progress: 0.0,
        input_path: String::new(),
        output_format: "s3-import".to_string(),
        created_at: now,
        started_at: Some(now),
        completed_at: Some(now),
        error: Some(reason),
        points_processed: 0,
        tiles_written: 0,
        placement: Default::default(),
        mesh_compression: Default::default(),
        texture_compression: Default::default(),
        photogrammetry_preset: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(keys: &[&str]) -> String {
        let objects: Vec<S3Object> = keys
            .iter()
            .map(|key| S3Object {
                key: key.to_string(),
                bytes: 0,
            })
            .collect();
        shared_directory(&objects).to_string()
    }

    #[test]
    fn the_shared_directory_ends_at_a_slash_and_never_inside_a_name() {
        assert_eq!(shared(&["survey/roof.obj"]), "survey/");
        assert_eq!(
            shared(&["survey/roof.obj", "survey/textures/wall.png"]),
            "survey/"
        );
        assert_eq!(shared(&["a/scan-1/x.las", "a/scan-2/x.las"]), "a/");
        assert_eq!(shared(&["cloud.las", "a/cloud.las"]), "");
        assert_eq!(shared(&["ab/x", "abc/x"]), "");
    }

    #[test]
    fn sizes_past_the_largest_number_do_not_add_up_to_a_small_total() {
        let objects = [u64::MAX, 2].map(|bytes| S3Object {
            key: String::new(),
            bytes,
        });
        assert_eq!(bytes_of_all(&objects), u64::MAX);
    }
}
