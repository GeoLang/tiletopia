use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Json, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::get;
use serde::Serialize;
use uuid::Uuid;

use crate::asset_failure::AssetFailure;
use crate::db::Database;
use crate::elements::element_error;
use crate::ion_compat::IonError;
use crate::raster_ops::Refusal;
use crate::tiling_output::tiling_dir;
use crate::{AppState, Asset, bcf, change_reports, image_periods, raw_scenes, story_images, users};

pub const STORAGE_LIMIT_ENV: &str = "TILETOPIA_STORAGE_LIMIT_GIB";

const MEBIBYTE: u64 = 1 << 20;
const GIBIBYTE: u64 = 1 << 30;
pub const DEFAULT_STORAGE_LIMIT_BYTES: u64 = 10 * GIBIBYTE;

pub fn storage_limit_from_env() -> Result<u64, String> {
    storage_limit(std::env::var(STORAGE_LIMIT_ENV).ok().as_deref())
}

fn storage_limit(setting: Option<&str>) -> Result<u64, String> {
    // compose files pass an unset variable on as an empty one
    let Some(setting) = setting.map(str::trim).filter(|setting| !setting.is_empty()) else {
        return Ok(DEFAULT_STORAGE_LIMIT_BYTES);
    };
    setting
        .parse::<u64>()
        .ok()
        .filter(|gibibytes| *gibibytes > 0)
        .and_then(|gibibytes| gibibytes.checked_mul(GIBIBYTE))
        // sqlite's whole numbers are signed
        .filter(|bytes| i64::try_from(*bytes).is_ok())
        .ok_or_else(|| format!("{STORAGE_LIMIT_ENV}={setting} is not a whole number of GiB from 1"))
}

fn readable_bytes(bytes: u64) -> String {
    match bytes {
        GIBIBYTE.. => format!("{:.2} GiB", bytes as f64 / GIBIBYTE as f64),
        MEBIBYTE.. => format!("{:.1} MiB", bytes as f64 / MEBIBYTE as f64),
        _ => format!("{bytes} bytes"),
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum StorageError {
    #[error(
        "{} of your {} of storage are used, so this does not fit. Delete assets or results you no longer need, then try again",
        readable_bytes(*used_bytes),
        readable_bytes(*limit_bytes)
    )]
    Full { used_bytes: u64, limit_bytes: u64 },
    #[error("the used storage could not be read")]
    Unreadable,
}

impl StorageError {
    fn unreadable(error: impl std::fmt::Display) -> Self {
        tracing::error!("reading the used storage failed: {error}");
        Self::Unreadable
    }

    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::Full { .. } => StatusCode::INSUFFICIENT_STORAGE,
            Self::Unreadable => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<StorageError> for (StatusCode, String) {
    fn from(error: StorageError) -> Self {
        (error.status(), error.to_string())
    }
}

impl From<StorageError> for Refusal {
    fn from(error: StorageError) -> Self {
        Refusal::new(error.status(), error.to_string())
    }
}

impl From<StorageError> for IonError {
    fn from(error: StorageError) -> Self {
        element_error(error.status(), "STORAGE_LIMIT", error.to_string())
    }
}

impl From<StorageError> for AssetFailure {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::Full { .. } => Self::StorageFull(error.to_string()),
            StorageError::Unreadable => Self::Server(error.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum MeasuredFiles {
    Asset(Uuid),
    BcfOfBaseAsset(Uuid),
    ChangeReport(Uuid),
    Story(Uuid),
}

impl MeasuredFiles {
    fn kind(self) -> &'static str {
        match self {
            Self::Asset(_) => "asset",
            Self::BcfOfBaseAsset(_) => "bcf",
            Self::ChangeReport(_) => "change_report",
            Self::Story(_) => "story",
        }
    }

    fn id(self) -> Uuid {
        match self {
            Self::Asset(id)
            | Self::BcfOfBaseAsset(id)
            | Self::ChangeReport(id)
            | Self::Story(id) => id,
        }
    }

    fn bytes_on_disk(self, data_dir: &Path) -> std::io::Result<u64> {
        match self {
            Self::Asset(id) => asset_bytes(&data_dir.join(id.to_string())),
            Self::BcfOfBaseAsset(id) => directory_bytes(&bcf::files_dir(data_dir, id), &[]),
            Self::ChangeReport(id) => file_bytes(&change_reports::report_path(data_dir, id)),
            Self::Story(id) => directory_bytes(&story_images::images_dir(data_dir, id), &[]),
        }
    }
}

fn unless_gone(read: std::io::Result<u64>) -> std::io::Result<u64> {
    match read {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        read => read,
    }
}

pub(crate) fn file_bytes(path: &Path) -> std::io::Result<u64> {
    unless_gone(std::fs::metadata(path).map(|metadata| metadata.len()))
}

pub(crate) fn directory_bytes(directory: &Path, left_out: &[PathBuf]) -> std::io::Result<u64> {
    let mut total = 0;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        if left_out.contains(&current) {
            continue;
        }
        let entries = match std::fs::read_dir(&current) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            } else {
                total += unless_gone(entry.metadata().map(|metadata| metadata.len()))?;
            }
        }
    }
    Ok(total)
}

pub(crate) async fn bytes_below(directory: &Path) -> Result<u64, StorageError> {
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || directory_bytes(&directory, &[]))
        .await
        .map_err(StorageError::unreadable)?
        .map_err(StorageError::unreadable)
}

fn asset_bytes(asset_dir: &Path) -> std::io::Result<u64> {
    // the tiles of a running job are in its claim, and downloaded satellite images are sparse files
    let left_out = [tiling_dir(asset_dir), image_periods::images_dir(asset_dir)];
    Ok(directory_bytes(asset_dir, &left_out)? + image_periods::downloaded_bytes(asset_dir)?)
}

pub(crate) async fn create_tables(db: &Database) -> Result<(), sqlx::Error> {
    for statement in [
        "CREATE TABLE IF NOT EXISTS measured_files (
            kind TEXT NOT NULL,
            id TEXT NOT NULL,
            bytes INTEGER NOT NULL,
            PRIMARY KEY (kind, id)
        )",
        "CREATE INDEX IF NOT EXISTS assets_owner ON assets(owner_id)",
        "CREATE INDEX IF NOT EXISTS tilings_asset ON tilings(asset_id)",
        "CREATE VIEW IF NOT EXISTS stored_files AS
            SELECT assets.owner_id AS owner_id, assets.id AS asset_id, measured_files.bytes AS bytes
                FROM assets JOIN measured_files
                ON measured_files.kind = 'asset' AND measured_files.id = assets.id
            UNION ALL SELECT assets.owner_id, assets.id, tilings.bytes
                FROM assets JOIN tilings ON tilings.asset_id = assets.id
            UNION ALL SELECT assets.owner_id, assets.id, measured_files.bytes
                FROM change_reports JOIN assets ON assets.id = change_reports.to_asset_id
                JOIN measured_files
                ON measured_files.kind = 'change_report' AND measured_files.id = change_reports.id
            UNION ALL SELECT (
                    SELECT assets.owner_id FROM assets
                    WHERE assets.id = measured_files.id OR assets.id IN (
                        SELECT asset_id FROM asset_versions WHERE base_asset_id = measured_files.id
                    )
                    LIMIT 1
                ), NULL, measured_files.bytes
                FROM measured_files WHERE measured_files.kind = 'bcf'
            UNION ALL SELECT stories.author_id, NULL, measured_files.bytes
                FROM stories JOIN measured_files
                ON measured_files.kind = 'story' AND measured_files.id = stories.id
            UNION ALL SELECT owner_id, NULL, bytes_archived
                FROM ion_archives WHERE status = 'COMPLETE'
            UNION ALL SELECT owner_id, NULL, size_bytes FROM tilesets",
    ] {
        sqlx::query(statement).execute(&db.pool).await?;
    }
    Ok(())
}

// two measurements of one directory at once can write the older size last
static MEASURING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn record_bytes(
    db: &Database,
    files: MeasuredFiles,
    read_bytes: impl FnOnce() -> std::io::Result<u64> + Send + 'static,
) {
    let _measuring = MEASURING.lock().await;
    let recorded = async {
        let bytes = tokio::task::spawn_blocking(read_bytes)
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        sqlx::query("INSERT OR REPLACE INTO measured_files (kind, id, bytes) VALUES (?, ?, ?)")
            .bind(files.kind())
            .bind(files.id().to_string())
            .bind(bytes as i64)
            .execute(&db.pool)
            .await
            .map_err(|error| error.to_string())
    };
    if let Err(error) = recorded.await {
        tracing::error!("recording the size of {files:?} failed, the next start does it: {error}");
    }
}

pub(crate) async fn measure(db: &Database, data_dir: &Path, files: MeasuredFiles) {
    let data_dir = data_dir.to_path_buf();
    record_bytes(db, files, move || files.bytes_on_disk(&data_dir)).await;
}

pub async fn measure_all(db: &Database, data_dir: &Path) -> Result<(), String> {
    let describe = |error: sqlx::Error| format!("measuring the stored files failed: {error}");
    let mut measured = Vec::new();
    for (query, files) in [
        (
            "SELECT id FROM assets",
            MeasuredFiles::Asset as fn(Uuid) -> MeasuredFiles,
        ),
        (
            "SELECT base_asset_id FROM bcf_topics UNION SELECT base_asset_id FROM asset_versions",
            MeasuredFiles::BcfOfBaseAsset,
        ),
        ("SELECT id FROM change_reports", MeasuredFiles::ChangeReport),
        ("SELECT id FROM stories", MeasuredFiles::Story),
    ] {
        let ids: Vec<String> = sqlx::query_scalar(query)
            .fetch_all(&db.pool)
            .await
            .map_err(describe)?;
        for id in ids {
            measured.push(files(crate::db::parse_uuid(&id).map_err(describe)?));
        }
    }
    let data_dir = data_dir.to_path_buf();
    let sizes = tokio::task::spawn_blocking(move || {
        measured
            .into_iter()
            .map(|files| Ok((files, files.bytes_on_disk(&data_dir)?)))
            .collect::<std::io::Result<Vec<_>>>()
    })
    .await
    .map_err(|error| format!("measuring the stored files stopped: {error}"))?
    .map_err(|error| format!("measuring the stored files failed: {error}"))?;

    let mut transaction = db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(describe)?;
    sqlx::query("DELETE FROM measured_files")
        .execute(&mut *transaction)
        .await
        .map_err(describe)?;
    for (files, bytes) in sizes.into_iter().filter(|(_, bytes)| *bytes > 0) {
        sqlx::query("INSERT INTO measured_files (kind, id, bytes) VALUES (?, ?, ?)")
            .bind(files.kind())
            .bind(files.id().to_string())
            .bind(bytes as i64)
            .execute(&mut *transaction)
            .await
            .map_err(describe)?;
    }
    transaction.commit().await.map_err(describe)
}

#[derive(Default)]
struct ClaimsOfOwner {
    // two claims that read the free bytes at once both fit in them
    growing: tokio::sync::Mutex<()>,
    bytes: AtomicU64,
}

pub struct UserStorage {
    db: Arc<Database>,
    data_dir: PathBuf,
    limit_bytes: u64,
    claims: Mutex<HashMap<String, Arc<ClaimsOfOwner>>>,
}

impl UserStorage {
    pub fn new(db: Arc<Database>, data_dir: PathBuf, limit_bytes: u64) -> Self {
        Self {
            db,
            data_dir,
            limit_bytes,
            claims: Mutex::default(),
        }
    }

    pub(crate) fn limit_bytes(&self) -> u64 {
        self.limit_bytes
    }

    fn claims_of(&self, owner: &str) -> Arc<ClaimsOfOwner> {
        let mut claims = self.claims.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(claims.entry(owner.to_string()).or_default())
    }

    async fn stored_bytes(&self, owner: &str) -> Result<u64, StorageError> {
        let recorded: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(bytes), 0) FROM stored_files WHERE owner_id = ?",
        )
        .bind(owner)
        .fetch_one(&self.db.pool)
        .await
        .map_err(StorageError::unreadable)?;
        let (data_dir, owner) = (self.data_dir.clone(), owner.to_string());
        let scenes = tokio::task::spawn_blocking(move || {
            raw_scenes::bytes_by_owner(&data_dir, Some(&owner))
        })
        .await
        .map_err(StorageError::unreadable)?
        .map_err(StorageError::unreadable)?;
        Ok(recorded as u64 + scenes.values().sum::<u64>())
    }

    pub(crate) async fn used_bytes(&self, owner: &str) -> Result<u64, StorageError> {
        // claims end after their bytes are recorded, so reading them second misses a claim that ends in between
        let claimed = self.claims_of(owner).bytes.load(Ordering::SeqCst);
        Ok(self.stored_bytes(owner).await? + claimed)
    }

    pub(crate) async fn used_bytes_by_owner(
        &self,
    ) -> Result<BTreeMap<Option<String>, u64>, StorageError> {
        let recorded: Vec<(Option<String>, i64)> =
            sqlx::query_as("SELECT owner_id, SUM(bytes) FROM stored_files GROUP BY owner_id")
                .fetch_all(&self.db.pool)
                .await
                .map_err(StorageError::unreadable)?;
        let data_dir = self.data_dir.clone();
        let scenes =
            tokio::task::spawn_blocking(move || raw_scenes::bytes_by_owner(&data_dir, None))
                .await
                .map_err(StorageError::unreadable)?
                .map_err(StorageError::unreadable)?;
        let mut used: BTreeMap<Option<String>, u64> = recorded
            .into_iter()
            .map(|(owner, bytes)| (owner, bytes as u64))
            .collect();
        for (owner, bytes) in scenes {
            *used.entry(Some(owner)).or_default() += bytes;
        }
        Ok(used)
    }

    pub(crate) async fn refuse_when_full(&self, owner: &str) -> Result<(), StorageError> {
        let used_bytes = self.used_bytes(owner).await?;
        if used_bytes < self.limit_bytes {
            return Ok(());
        }
        Err(StorageError::Full {
            used_bytes,
            limit_bytes: self.limit_bytes,
        })
    }

    pub fn claim(self: &Arc<Self>, owner: &str) -> Arc<StorageClaim> {
        Arc::new(StorageClaim {
            storage: Arc::clone(self),
            owner: owner.to_string(),
            claims_of_owner: self.claims_of(owner),
            bytes: AtomicU64::new(0),
            received_bytes: AtomicU64::new(0),
        })
    }

    pub(crate) async fn claim_for_body(
        self: &Arc<Self>,
        owner: &str,
        headers: &HeaderMap,
    ) -> Result<Arc<StorageClaim>, StorageError> {
        let claim = self.claim(owner);
        let body_bytes = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|length| length.to_str().ok())
            .and_then(|length| length.parse().ok());
        // bodies without a length are claimed as they arrive
        claim.make_room(body_bytes.unwrap_or(1)).await?;
        Ok(claim)
    }
}

const MOST_BYTES_CLAIMED_AHEAD: u64 = 16 * MEBIBYTE;

pub struct StorageClaim {
    storage: Arc<UserStorage>,
    owner: String,
    claims_of_owner: Arc<ClaimsOfOwner>,
    bytes: AtomicU64,
    received_bytes: AtomicU64,
}

impl std::fmt::Debug for StorageClaim {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "StorageClaim({:?})", self.bytes)
    }
}

impl StorageClaim {
    pub(crate) async fn make_room(&self, bytes: u64) -> Result<(), StorageError> {
        if bytes <= self.bytes.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _growing = self.claims_of_owner.growing.lock().await;
        let claimed = self.bytes.load(Ordering::SeqCst);
        let missing = bytes.saturating_sub(claimed);
        let used_bytes = self.storage.used_bytes(&self.owner).await?;
        let limit_bytes = self.storage.limit_bytes;
        let free = limit_bytes.saturating_sub(used_bytes);
        if missing > free {
            return Err(StorageError::Full {
                used_bytes: used_bytes.saturating_sub(claimed),
                limit_bytes,
            });
        }
        let growth = missing.max(MOST_BYTES_CLAIMED_AHEAD.min(free / 2));
        self.claims_of_owner
            .bytes
            .fetch_add(growth, Ordering::SeqCst);
        self.bytes.fetch_add(growth, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) async fn make_room_for_more(&self, more_bytes: u64) -> Result<(), StorageError> {
        let received = self.received_bytes.fetch_add(more_bytes, Ordering::SeqCst) + more_bytes;
        self.make_room(received).await
    }

    pub(crate) fn make_room_for_more_blocking(&self, more_bytes: u64) -> Result<(), StorageError> {
        tokio::runtime::Handle::current().block_on(self.make_room_for_more(more_bytes))
    }

    pub(crate) async fn charged_to(
        self: Arc<Self>,
        owner: Option<&str>,
        bytes: u64,
    ) -> Result<Arc<Self>, StorageError> {
        let claim = match owner {
            Some(owner) if owner != self.owner => self.storage.claim(owner),
            _ => self,
        };
        claim.make_room(bytes).await?;
        Ok(claim)
    }

    pub(crate) async fn outgrown_by(
        &self,
        measured: impl Fn() -> std::io::Result<u64> + Clone + Send + 'static,
    ) -> StorageError {
        const LEAST_PAUSE: Duration = Duration::from_secs(1);
        let mut pause = LEAST_PAUSE;
        loop {
            tokio::time::sleep(pause).await;
            let started = Instant::now();
            match tokio::task::spawn_blocking(measured.clone()).await {
                Ok(Ok(bytes)) => match self.make_room(bytes).await {
                    Err(full @ StorageError::Full { .. }) => return full,
                    Err(StorageError::Unreadable) | Ok(()) => {}
                },
                Ok(Err(error)) => tracing::warn!("measuring a result failed: {error}"),
                Err(error) => tracing::warn!("measuring a result stopped: {error}"),
            }
            // a tiling can have a million files, and reading their sizes takes the disk
            pause = LEAST_PAUSE.max(started.elapsed() * 20);
        }
    }
}

impl Drop for StorageClaim {
    fn drop(&mut self) {
        let bytes = self.bytes.load(Ordering::SeqCst);
        self.claims_of_owner
            .bytes
            .fetch_sub(bytes, Ordering::SeqCst);
    }
}

pub(crate) struct AssetGrowth {
    claim: Arc<StorageClaim>,
    asset_dir: PathBuf,
    recorded_bytes: u64,
}

impl AssetGrowth {
    pub(crate) async fn of(
        storage: &Arc<UserStorage>,
        asset: &Asset,
    ) -> Result<Self, StorageError> {
        let recorded: Option<i64> =
            sqlx::query_scalar("SELECT bytes FROM measured_files WHERE kind = ? AND id = ?")
                .bind(MeasuredFiles::Asset(asset.id).kind())
                .bind(asset.id.to_string())
                .fetch_optional(&storage.db.pool)
                .await
                .map_err(StorageError::unreadable)?;
        Ok(Self {
            claim: storage.claim(asset.owner_id.as_deref().unwrap_or_default()),
            asset_dir: storage.data_dir.join(asset.id.to_string()),
            recorded_bytes: recorded.unwrap_or(0) as u64,
        })
    }

    pub(crate) fn claim(&self) -> Arc<StorageClaim> {
        Arc::clone(&self.claim)
    }

    fn measured(&self) -> impl Fn() -> std::io::Result<u64> + Clone + Send + 'static {
        let (asset_dir, recorded_bytes) = (self.asset_dir.clone(), self.recorded_bytes);
        move || {
            let bytes = asset_bytes(&asset_dir)? + directory_bytes(&tiling_dir(&asset_dir), &[])?;
            Ok(bytes.saturating_sub(recorded_bytes))
        }
    }

    pub(crate) async fn make_room(&self) -> Result<(), StorageError> {
        let grown_by = tokio::task::spawn_blocking(self.measured())
            .await
            .map_err(StorageError::unreadable)?
            .map_err(StorageError::unreadable)?;
        self.claim.make_room(grown_by).await
    }

    pub(crate) async fn outgrown(&self) -> StorageError {
        self.claim.outgrown_by(self.measured()).await
    }
}

#[derive(Debug, Serialize)]
struct StorageOfUser {
    used_bytes: u64,
    limit_bytes: u64,
}

pub(crate) fn user_storage_routes() -> Router<Arc<AppState>> {
    Router::new().route("/api/v1/storage", get(get_storage))
}

async fn get_storage(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<StorageOfUser>, (StatusCode, String)> {
    let claims = users::claims_from_headers(&headers).map_err(|status| (status, String::new()))?;
    Ok(Json(StorageOfUser {
        used_bytes: state.storage.used_bytes(&claims.sub).await?,
        limit_bytes: state.storage.limit_bytes(),
    }))
}

#[cfg(test)]
pub(crate) async fn storage_in(data_dir: &Path, limit_bytes: u64) -> Arc<UserStorage> {
    let db_url = format!(
        "sqlite://{}?mode=rwc",
        data_dir.join("storage.db").display()
    );
    let db = Database::new(&db_url).await.unwrap();
    db.migrate().await.unwrap();
    Arc::new(UserStorage::new(
        Arc::new(db),
        data_dir.to_path_buf(),
        limit_bytes,
    ))
}

#[cfg(test)]
pub(crate) async fn claim_in(data_dir: &Path) -> Arc<StorageClaim> {
    storage_in(data_dir, DEFAULT_STORAGE_LIMIT_BYTES)
        .await
        .claim("editor")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_is_a_whole_number_of_gib_and_10_by_default() {
        assert_eq!(storage_limit(None), Ok(10 << 30));
        assert_eq!(storage_limit(Some("")), Ok(10 << 30));
        assert_eq!(storage_limit(Some("250")), Ok(250 << 30));
        for refused in ["0", "-1", "1.5", "10GiB", "99999999999"] {
            assert!(storage_limit(Some(refused)).is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn claims_made_at_once_share_the_free_bytes_and_give_them_back() {
        let dir = tempfile::tempdir().unwrap();
        let storage = storage_in(dir.path(), 100).await;
        let (first, second) = (storage.claim("editor"), storage.claim("editor"));

        let (first_fits, second_fits) = tokio::join!(first.make_room(60), second.make_room(60));

        assert_ne!(first_fits.is_ok(), second_fits.is_ok());
        assert!(storage.claim("somebody else").make_room(100).await.is_ok());
        drop((first, second));
        assert_eq!(storage.used_bytes("editor").await, Ok(0));
        assert!(storage.claim("editor").make_room(100).await.is_ok());
    }
}
