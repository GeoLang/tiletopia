//! Vector tilesets: an uploaded vector file, a manby build of it into one
//! PMTiles archive, and the martin source that serves the archive.
//!
//! A build runs for minutes, so the upload answers 202 and a worker picks the
//! row up. The archive is an explicit snapshot: nothing rebuilds on its own,
//! and re-uploading makes a new one.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::asset_tiles::TileKey;
use crate::audit::AuditedResource;
use crate::db::{Database, TilesetRecord, TilesetStatus};
use crate::limited_process::{ProcessFailure, ProcessLimits, run_limited};
use crate::map_tiles::martin_backend::MartinTileBackend;
use crate::past_disconnect::run_past_disconnect;
use crate::scratch_files::UploadDir;
use crate::user_storage::{StorageClaim, UserStorage, bytes_below, directory_bytes, file_bytes};
use crate::{AppState, auth, users};

/// Directory the built archives live in. Unset puts them under
/// `<data-dir>/tilesets`. Kept apart from `TILETOPIA_PMTILES_DIR`, which is
/// scanned wholesale at startup: these archives re-register from the registry.
pub const TILESET_DIR_ENV: &str = "TILETOPIA_TILESET_DIR";

/// How long one manby run may take before it is killed.
pub const BUILD_TIMEOUT_ENV: &str = "TILETOPIA_TILESET_TIMEOUT_SECS";

/// Private memory the build may take.
pub const MEMORY_LIMIT_ENV: &str = "TILETOPIA_TILESET_MEMORY_MB";

/// Largest single file the build may write, the archive included.
pub const DISK_LIMIT_ENV: &str = "TILETOPIA_TILESET_DISK_MB";

const DEFAULT_TIMEOUT_SECS: u64 = 3600;
const DEFAULT_MEMORY_MB: u64 = 8192;
const DEFAULT_DISK_MB: u64 = 20_480;

const BYTES_PER_MEGABYTE: u64 = 1024 * 1024;

/// Longest name an upload may give a tileset. It is a label in a list, and the
/// registry hands it back on every read.
pub const MAX_NAME_CHARS: usize = 200;

const MANBY: &str = "manby";

/// Extensions manby reads, longest first so `.geojson.gz` is not read as
/// `.geojson`.
const ACCEPTED_EXTENSIONS: [&str; 4] = [".geojson.gz", ".geojson", ".fgb", ".csv"];

/// How often the worker looks for a queued build.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The 202 answer to an upload: the job that will build the archive, and the
/// registry row it is building. One build per archive, so the job id is the
/// tileset id and `GET /api/v1/tilesets/{id}` is what a client polls.
#[derive(Debug, Serialize)]
pub struct UploadResponse {
    pub job_id: Uuid,
    pub tileset: TilesetRecord,
}

type RouteError = (StatusCode, String);

fn bad_request(message: impl Into<String>) -> RouteError {
    (StatusCode::BAD_REQUEST, message.into())
}

fn server_error(message: impl Into<String>) -> RouteError {
    (StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

/// Where the built archives sit.
pub fn tileset_dir(data_dir: &Path) -> PathBuf {
    std::env::var(TILESET_DIR_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir.join("tilesets"))
}

/// The uploaded file and manby's scratch space for one build, removed once
/// the build reaches a terminal state.
fn build_dir(data_dir: &Path, id: Uuid) -> PathBuf {
    data_dir.join("tileset_builds").join(id.to_string())
}

/// What manby is told to spill into, which is where the file-size limit
/// bites rather than the volume filling up.
fn temporary_dir(build_dir: &Path) -> PathBuf {
    build_dir.join("tmp")
}

/// Which of the accepted extensions this filename ends in.
fn accepted_extension(filename: &str) -> Option<&'static str> {
    let lower = filename.to_lowercase();
    ACCEPTED_EXTENSIONS
        .into_iter()
        .find(|extension| lower.ends_with(extension))
}

/// The layer name inside the archive: the filename with its extension taken
/// off, cut down to what a layer name may hold. manby would derive its own
/// from the input path, which is this server's scratch filename rather than
/// anything the uploader would recognise.
fn layer_name(filename: &str, extension: &str) -> String {
    let stem = &filename[..filename.len().saturating_sub(extension.len())];
    let stem = stem.rsplit(['/', '\\']).next().unwrap_or(stem);
    let cleaned: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim_matches('_').to_string();
    if cleaned.is_empty() {
        "layer".to_string()
    } else {
        cleaned
    }
}

// manby reserves address space for every thread, over 4 GB with 48 threads on a file of two points
const BUILD_THREADS: &str = "--threads=8";
// manby's default is half of the machine's memory, which can be more than MEMORY_LIMIT_ENV
const BUILD_MEMORY_BUDGET: &str = "--memory-budget=1G";

/// The exact manby run for this build, recorded in the registry as it is.
/// `-zg` picks a maxzoom from the spacing of the features and
/// `--drop-densest-as-needed` thins a tile that comes out too large, which
/// together keep an unseen upload from producing tiles no client can load.
fn manby_argv(input: &Path, output: &Path, layer: &str, temporary_dir: &Path) -> Vec<String> {
    // manby warns about a work directory that does not start with a slash, and
    // the data directory the server was started with may well be relative
    let path = |p: &Path| {
        std::path::absolute(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .into_owned()
    };
    vec![
        MANBY.to_string(),
        "-o".to_string(),
        path(output),
        "-l".to_string(),
        layer.to_string(),
        "-zg".to_string(),
        "--drop-densest-as-needed".to_string(),
        BUILD_THREADS.to_string(),
        BUILD_MEMORY_BUDGET.to_string(),
        "--temporary-directory".to_string(),
        path(temporary_dir),
        path(input),
    ]
}

/// The manby version string, or `None` when the binary is not on `PATH`.
/// Tests that need a real build skip on `None`.
pub fn manby_version() -> Option<String> {
    let output = std::process::Command::new(MANBY)
        .arg("--version")
        .output()
        .ok()?;
    // manby prints its version on stderr
    Some(String::from_utf8_lossy(&output.stderr).trim().to_string())
}

/// Bytes in `megabytes`, refusing a value too large to count in bytes rather
/// than wrapping to a small limit.
fn megabytes_to_bytes(name: &str, megabytes: u64) -> Result<u64, String> {
    megabytes.checked_mul(BYTES_PER_MEGABYTE).ok_or_else(|| {
        let most = u64::MAX / BYTES_PER_MEGABYTE;
        format!("{name}={megabytes} is more megabytes than fit in a byte count, the most is {most}")
    })
}

/// The limits the environment asks for, each falling back to its default
/// when unset or unreadable. `Err` refuses startup.
fn limits_from_env() -> Result<ProcessLimits, String> {
    let number = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(default)
    };
    Ok(ProcessLimits {
        timeout: Duration::from_secs(number(BUILD_TIMEOUT_ENV, DEFAULT_TIMEOUT_SECS)),
        memory_bytes: megabytes_to_bytes(
            MEMORY_LIMIT_ENV,
            number(MEMORY_LIMIT_ENV, DEFAULT_MEMORY_MB),
        )?,
        file_bytes: megabytes_to_bytes(DISK_LIMIT_ENV, number(DISK_LIMIT_ENV, DEFAULT_DISK_MB))?,
    })
}

/// The tileset the worker is building right now, held by the worker and by the
/// delete route so a delete can stop the build it would otherwise wait out.
/// One build runs at a time, so one slot covers it.
#[derive(Clone, Default)]
pub struct CurrentBuild(Arc<Mutex<Option<(Uuid, CancellationToken)>>>);

impl CurrentBuild {
    pub fn new() -> Self {
        Self::default()
    }

    /// Which tileset is being built, `None` between builds.
    pub fn building(&self) -> Option<Uuid> {
        self.0.lock().unwrap().as_ref().map(|(id, _)| *id)
    }

    /// Take the slot for this build, handing back the token its child watches.
    fn take(&self, id: Uuid) -> CancellationToken {
        let token = CancellationToken::new();
        *self.0.lock().unwrap() = Some((id, token.clone()));
        token
    }

    fn release(&self) {
        *self.0.lock().unwrap() = None;
    }

    /// Stop the running build when it is this tileset's, otherwise do nothing.
    pub fn cancel(&self, id: Uuid) {
        if let Some((building, token)) = self.0.lock().unwrap().as_ref()
            && *building == id
        {
            token.cancel();
        }
    }
}

/// Run one manby build. `Ok` means the archive is written.
async fn run_manby(
    argv: &[String],
    limits: ProcessLimits,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let mut command = tokio::process::Command::new(&argv[0]);
    command.args(&argv[1..]);
    run_limited(command, limits, cancellation)
        .await
        .map_err(|failure| match failure {
            ProcessFailure::NotStarted(error) => format!("could not run {MANBY}: {error}"),
            ProcessFailure::Cancelled => {
                format!("{MANBY} was killed because the tileset was deleted")
            }
            ProcessFailure::TimedOut { stderr } => {
                let seconds = limits.timeout.as_secs();
                format!("{MANBY} was killed after {seconds} seconds: {stderr}")
            }
            ProcessFailure::Exited { status, stderr } => format!("{MANBY} {status}: {stderr}"),
        })
}

/// Builds queued archives one at a time and registers each finished one with
/// the martin backend.
pub struct TilesetBuilder {
    db: Arc<Database>,
    data_dir: PathBuf,
    tileset_dir: PathBuf,
    backend: MartinTileBackend,
    current_build: CurrentBuild,
    storage: Arc<UserStorage>,
    limits: ProcessLimits,
}

impl TilesetBuilder {
    /// `Err` when the environment asks for a limit that cannot be counted in
    /// bytes, which refuses startup.
    pub fn new(
        db: Arc<Database>,
        data_dir: PathBuf,
        tileset_dir: PathBuf,
        backend: MartinTileBackend,
        current_build: CurrentBuild,
        storage: Arc<UserStorage>,
    ) -> Result<Self, String> {
        Ok(Self {
            db,
            data_dir,
            tileset_dir,
            backend,
            current_build,
            storage,
            limits: limits_from_env()?,
        })
    }

    /// Start the background worker loop.
    pub fn start(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match self.db.claim_tileset_build().await {
                    Ok(Some(tileset)) => self.build(tileset).await,
                    Ok(None) => tokio::time::sleep(POLL_INTERVAL).await,
                    Err(e) => {
                        tracing::error!("could not poll the tileset build queue: {e}");
                        tokio::time::sleep(POLL_INTERVAL).await;
                    }
                }
            }
        })
    }

    /// Build one archive and write the outcome back to the registry.
    pub async fn build(&self, mut tileset: TilesetRecord) {
        let scratch = build_dir(&self.data_dir, tileset.id);
        let archive = self.tileset_dir.join(&tileset.object_key);
        let cancellation = self.current_build.take(tileset.id);
        let claim = self.storage.claim(&tileset.owner_id);
        let outcome = self
            .build_archive(&tileset, &scratch, &archive, &cancellation, &claim)
            .await;
        self.current_build.release();
        let _ = tokio::fs::remove_dir_all(&scratch).await;

        tileset.built_at = Some(jiff::Timestamp::now());
        match outcome {
            Ok(size_bytes) => {
                tileset.status = TilesetStatus::Ready;
                tileset.size_bytes = size_bytes;
                tracing::info!(
                    "tileset {} serves at /martin/{} ({size_bytes} bytes)",
                    tileset.id,
                    tileset.source_id
                );
            }
            Err(error) => {
                let _ = tokio::fs::remove_file(&archive).await;
                tileset.status = TilesetStatus::Failed;
                tileset.size_bytes = 0;
                tracing::error!("tileset {} failed: {error}", tileset.id);
                tileset.error = Some(error);
            }
        }
        match self.db.finish_tileset(&tileset).await {
            // a delete that landed mid-build took the row, so the archive this
            // run just wrote and registered has nothing naming it
            Ok(0) => {
                self.backend.remove_source(&tileset.source_id).await;
                let _ = tokio::fs::remove_file(&archive).await;
                tracing::info!("tileset {} was deleted while it was building", tileset.id);
            }
            Ok(_) => {}
            Err(e) => tracing::error!("could not record tileset {}: {e}", tileset.id),
        }
    }

    /// Run the build and register the archive, reporting its size.
    async fn build_archive(
        &self,
        tileset: &TilesetRecord,
        scratch: &Path,
        archive: &Path,
        cancellation: &CancellationToken,
        claim: &StorageClaim,
    ) -> Result<u64, String> {
        tokio::fs::create_dir_all(temporary_dir(scratch))
            .await
            .map_err(|e| format!("could not make the build's work directory: {e}"))?;
        tokio::fs::create_dir_all(&self.tileset_dir)
            .await
            .map_err(|e| format!("could not make the tileset directory: {e}"))?;

        // manby exits rather than write over an archive, so a build the
        // last run was killed in the middle of would never get past this
        let _ = tokio::fs::remove_file(archive).await;

        let written = {
            let (scratch, archive) = (scratch.to_path_buf(), archive.to_path_buf());
            let input_bytes = tileset.size_bytes;
            move || {
                let bytes = directory_bytes(&scratch, &[])? + file_bytes(&archive)?;
                Ok(bytes.saturating_sub(input_bytes))
            }
        };
        let stop = cancellation.child_token();
        let mut build = std::pin::pin!(run_manby(&tileset.argv, self.limits, &stop));
        tokio::select! {
            built = &mut build => built?,
            full = claim.outgrown_by(written) => {
                stop.cancel();
                // the files are deleted next, and manby writes them until it has ended
                let _ = build.await;
                return Err(full.to_string());
            }
        }

        let size_bytes = tokio::fs::metadata(archive)
            .await
            .map_err(|e| format!("{MANBY} wrote no archive: {e}"))?
            .len();
        claim
            .make_room(size_bytes)
            .await
            .map_err(|error| error.to_string())?;

        self.backend
            .add_pmtiles(&tileset.source_id, archive)
            .await?;
        Ok(size_bytes)
    }
}

/// Register every archive the registry says is ready, so a restart serves what
/// the last run built. An archive that cannot be opened is logged and skipped,
/// the same as a hand-dropped one in the PMTiles directory.
pub async fn register_ready_tilesets(
    db: &Database,
    backend: &MartinTileBackend,
    tileset_dir: &Path,
) -> Result<(), String> {
    let ready = db
        .list_ready_tilesets()
        .await
        .map_err(|e| format!("could not read the tileset registry: {e}"))?;

    for tileset in ready {
        let archive = tileset_dir.join(&tileset.object_key);
        match backend.add_pmtiles(&tileset.source_id, &archive).await {
            Ok(()) => tracing::info!(
                "serving tileset '{}' from {}",
                tileset.source_id,
                archive.display()
            ),
            Err(e) => tracing::warn!("skipping tileset '{}': {e}", tileset.source_id),
        }
    }

    Ok(())
}

/// The `name` field, counted as it arrives so an oversized one is refused
/// rather than held and stored.
async fn read_name(field: &mut axum::extract::multipart::Field<'_>) -> Result<String, RouteError> {
    // the widest a character encodes to, so the byte count refuses only what the
    // character count would refuse too
    const MAX_NAME_BYTES: usize = MAX_NAME_CHARS * 4;
    let name = crate::upload::read_text_field(field, "name", MAX_NAME_BYTES).await?;
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(bad_request(format!(
            "name is longer than {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(name)
}

/// Whether these claims may modify this tileset. Every row has an owner, so
/// there is no legacy case to wave through.
fn may_modify(claims: &auth::Claims, tileset: &TilesetRecord) -> bool {
    claims.can_admin() || claims.sub == tileset.owner_id
}

async fn queue_build(
    state: Arc<AppState>,
    upload_dir: UploadDir,
    tileset: TilesetRecord,
    _claim: Arc<StorageClaim>,
) -> Result<TilesetRecord, RouteError> {
    let not_stored = |error: &dyn std::fmt::Display| {
        tracing::error!("storing tileset {} failed: {error}", tileset.id);
        server_error("could not store the tileset")
    };
    let scratch = build_dir(&state.data_dir, tileset.id);
    let builds = scratch.parent().expect("a build directory has a parent");
    tokio::fs::create_dir_all(builds)
        .await
        .map_err(|error| not_stored(&error))?;
    upload_dir
        .move_to(&scratch)
        .await
        .map_err(|error| not_stored(&error))?;
    if let Err(error) = state.db.create_tileset(&tileset).await {
        let _ = tokio::fs::remove_dir_all(&scratch).await;
        return Err(not_stored(&error));
    }
    Ok(tileset)
}

/// Take a vector file, write it aside, and queue the build that turns it into
/// a PMTiles archive.
pub async fn upload_tileset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: crate::upload::UploadMultipart,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<UploadResponse>), RouteError> {
    // the route sits behind require_editor, so a valid token is always present
    let owner_id = users::claims_from_headers(&headers)
        .map_err(|status| (status, String::new()))?
        .sub;
    let claim = state.storage.claim_for_body(&owner_id, &headers).await?;

    let upload_dir = UploadDir::new(&state.data_dir)
        .await
        .map_err(|_| server_error("could not create the upload directory"))?;
    let mut name = None;
    let mut source = None;

    while let Some(mut field) = multipart.next_field().await? {
        match field.name().unwrap_or("") {
            "name" => name = Some(read_name(&mut field).await?),
            "file" => {
                let original_filename = field.file_name().unwrap_or("upload").to_string();
                let extension = accepted_extension(&original_filename).ok_or_else(|| {
                    bad_request(format!(
                        "{original_filename}: a tileset is built from {}",
                        ACCEPTED_EXTENSIONS.join(", ")
                    ))
                })?;

                // the uploader's filename never becomes a path here, only the
                // extension manby reads the format from
                let input_name = format!("source{extension}");
                let input_path = upload_dir.path().join(&input_name);
                crate::upload::write_field(&mut field, &input_path, &claim).await?;
                source = Some((original_filename, extension, input_name));
            }
            _ => {}
        }
    }

    let Some((original_filename, extension, input_name)) = source else {
        return Err(bad_request("no file field in the upload"));
    };

    let input_bytes = bytes_below(upload_dir.path()).await?;
    let id = Uuid::new_v4();
    let scratch = build_dir(&state.data_dir, id);
    let layer_name = layer_name(&original_filename, extension);
    let object_key = format!("{id}.pmtiles");
    let archive = state.tileset_dir.join(&object_key);

    let tileset = TilesetRecord {
        id,
        name: name.unwrap_or_else(|| original_filename.clone()),
        status: TilesetStatus::Building,
        source_id: id.to_string(),
        object_key,
        original_filename,
        argv: manby_argv(
            &scratch.join(input_name),
            &archive,
            &layer_name,
            &temporary_dir(&scratch),
        ),
        layer_name,
        size_bytes: input_bytes,
        created_at: jiff::Timestamp::now(),
        started_at: None,
        built_at: None,
        error: None,
        owner_id,
        tile_key: TileKey::generate(),
    };

    let tileset = run_past_disconnect(queue_build(state, upload_dir, tileset, claim)).await?;

    Ok((
        StatusCode::ACCEPTED,
        Extension(AuditedResource(tileset.id.to_string())),
        Json(UploadResponse {
            job_id: tileset.id,
            tileset,
        }),
    ))
}

/// The caller's tilesets, newest first. Admins see every row.
pub async fn list_tilesets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<TilesetRecord>>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let tilesets = state
        .db
        .list_tilesets()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .into_iter()
        .filter(|tileset| may_modify(&claims, tileset))
        .collect();
    Ok(Json(tilesets))
}

pub async fn get_tileset(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<TilesetRecord>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    state
        .db
        .get_tileset(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .filter(|tileset| may_modify(&claims, tileset))
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Drop the archive, its registry row and its martin source together, so no
/// half of the pair outlives the other.
pub async fn delete_tileset(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let tileset = state
        .db
        .get_tileset(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !may_modify(&claims, &tileset) {
        return Err(StatusCode::FORBIDDEN);
    }

    state.martin_backend.remove_source(&tileset.source_id).await;
    let _ = tokio::fs::remove_file(state.tileset_dir.join(&tileset.object_key)).await;
    let _ = tokio::fs::remove_dir_all(build_dir(&state.data_dir, id)).await;
    state
        .db
        .delete_tileset(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // after the row is gone, so the killed build's finish_tileset cannot write
    // a status back onto a row this call is about to delete
    state.current_tileset_build.cancel(id);

    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_accepted_extension_is_recognised_case_insensitively() {
        assert_eq!(accepted_extension("roads.geojson"), Some(".geojson"));
        assert_eq!(accepted_extension("roads.GeoJSON"), Some(".geojson"));
        assert_eq!(accepted_extension("roads.geojson.gz"), Some(".geojson.gz"));
        assert_eq!(accepted_extension("roads.fgb"), Some(".fgb"));
        assert_eq!(accepted_extension("roads.csv"), Some(".csv"));
    }

    #[test]
    fn an_unaccepted_extension_is_none() {
        assert_eq!(accepted_extension("roads.shp"), None);
        assert_eq!(accepted_extension("roads.gpkg"), None);
        assert_eq!(accepted_extension("roads"), None);
    }

    #[test]
    fn the_layer_name_is_the_filename_stem_without_its_path_or_punctuation() {
        assert_eq!(layer_name("roads.geojson", ".geojson"), "roads");
        assert_eq!(
            layer_name("city roads.geojson.gz", ".geojson.gz"),
            "city_roads"
        );
        assert_eq!(layer_name("/tmp/sub dir/roads.fgb", ".fgb"), "roads");
        assert_eq!(layer_name("...csv", ".csv"), "layer");
    }

    // windows absolute() adds a drive prefix, and manby never runs there
    #[cfg(unix)]
    #[test]
    fn the_argv_names_the_output_the_layer_the_work_directory_and_the_input() {
        let argv = manby_argv(
            Path::new("/data/tileset_builds/abc/source.geojson"),
            Path::new("/data/tilesets/abc.pmtiles"),
            "roads",
            Path::new("/data/tileset_builds/abc/tmp"),
        );
        assert_eq!(
            argv,
            [
                "manby",
                "-o",
                "/data/tilesets/abc.pmtiles",
                "-l",
                "roads",
                "-zg",
                "--drop-densest-as-needed",
                "--threads=8",
                "--memory-budget=1G",
                "--temporary-directory",
                "/data/tileset_builds/abc/tmp",
                "/data/tileset_builds/abc/source.geojson",
            ]
        );
    }

    #[test]
    fn the_tileset_directory_falls_back_to_one_under_the_data_directory() {
        // the variable is read per call, so this only checks the unset default
        if std::env::var(TILESET_DIR_ENV).is_ok() {
            return;
        }
        assert_eq!(
            tileset_dir(Path::new("/data")),
            PathBuf::from("/data/tilesets")
        );
    }

    #[test]
    fn a_megabyte_count_that_does_not_fit_in_a_byte_count_is_refused() {
        assert_eq!(
            megabytes_to_bytes(MEMORY_LIMIT_ENV, DEFAULT_MEMORY_MB),
            Ok(DEFAULT_MEMORY_MB * 1024 * 1024)
        );

        let biggest = u64::MAX / BYTES_PER_MEGABYTE;
        assert!(megabytes_to_bytes(MEMORY_LIMIT_ENV, biggest).is_ok());

        let error = megabytes_to_bytes(MEMORY_LIMIT_ENV, biggest + 1).unwrap_err();
        assert!(error.contains(MEMORY_LIMIT_ENV), "{error}");
        assert!(megabytes_to_bytes(DISK_LIMIT_ENV, u64::MAX).is_err());
    }

    #[tokio::test]
    async fn a_build_that_outlives_its_timeout_is_killed_and_says_so() {
        let limits = ProcessLimits {
            timeout: Duration::from_millis(200),
            memory_bytes: DEFAULT_MEMORY_MB * 1024 * 1024,
            file_bytes: DEFAULT_DISK_MB * 1024 * 1024,
        };
        let argv = vec!["sleep".to_string(), "30".to_string()];

        let error = run_manby(&argv, limits, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.contains("killed after"), "{error}");
    }

    #[tokio::test]
    async fn a_child_that_exits_non_zero_reports_its_stderr() {
        let limits = ProcessLimits {
            timeout: Duration::from_secs(30),
            memory_bytes: DEFAULT_MEMORY_MB * 1024 * 1024,
            file_bytes: DEFAULT_DISK_MB * 1024 * 1024,
        };
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo refused on stderr >&2; exit 3".to_string(),
        ];

        let error = run_manby(&argv, limits, &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.contains("refused on stderr"), "{error}");
    }
}
