use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Json;
use axum::routing::{get, post};
use axum::{Extension, Router, middleware};
use geoplumb_server::image_periods::{
    DownloadToken, FoundImage, FoundPeriods, ImageCollection, ImagePeriodLimits,
    ImagePeriodRequest, ImageSearch, PeriodStatistic, PlannedFile, image_measures, write_result,
};
pub use geoplumb_server::image_periods::{ImageCollections, PeriodPlan};
use reqwest::{Client, Url};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::asset_failure::AssetFailure;
use crate::asset_files::{disk_for_new_files, refuse_full_disk};
use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::db::ModelPlacement;
use crate::past_disconnect::run_past_disconnect;
use crate::raster_ops::{
    BusyUsers, LONGEST_ESTIMATED_RUN, NewResult, OnlyTurnOfUser, Refusal, ResultGrid, StartedOp,
    StoredJob, StoredWork, checked_name, refuse_other_systems, submit,
};
use crate::tiling_output::JobProgress;
use crate::user_storage::StorageClaim;
use crate::{AppState, AssetType, users};

pub(crate) const IMAGE_PERIOD_FORMAT: &str = "image-period";
pub(crate) const MOST_DOWNLOADS_AT_ONCE: usize = 3;
const MOST_DOWNLOAD_BYTES: u64 = 1 << 30;
const LONGEST_DOWNLOAD: Duration = Duration::from_secs(15 * 60);

const COLLECTIONS_VAR: &str = "TILETOPIA_IMAGE_COLLECTIONS";

pub fn collections_from_env() -> Result<ImageCollections, String> {
    match std::env::var(COLLECTIONS_VAR) {
        Err(_) => Ok(ImageCollections::built_in()),
        Ok(path) if path.is_empty() => Ok(ImageCollections::default()),
        Ok(path) => std::fs::read_to_string(&path)
            .map_err(|error| error.to_string())
            .and_then(|json| ImageCollections::parse(&json))
            .map_err(|error| format!("{COLLECTIONS_VAR} {path}: {error}")),
    }
}

pub fn image_period_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/image-periods", get(list_choices))
        .merge(
            Router::new()
                .route("/api/v1/image-periods", post(start_period))
                .layer(middleware::from_fn(users::require_editor)),
        )
}

async fn list_choices(State(state): State<Arc<AppState>>) -> Json<Value> {
    let collections: Vec<Value> = state
        .image_collections
        .all()
        .iter()
        .map(|collection| {
            let measures: Vec<&str> = image_measures()
                .iter()
                .filter(|measure| collection.has_bands_of(measure))
                .map(|measure| measure.kind.as_str())
                .collect();
            json!({
                "id": collection.id,
                "title": collection.title,
                "credit": collection.credit,
                "cell_size": collection.cell_size_metres,
                "measures": measures,
                "has_clouds": collection.clear_cells.is_some(),
                "note_for_trends": collection.note_for_trends,
            })
        })
        .collect();
    let statistics: Vec<Value> = PeriodStatistic::ALL
        .iter()
        .map(|(kind, title)| json!({ "kind": kind, "title": title }))
        .collect();
    Json(json!({
        "collections": collections,
        "measures": image_measures(),
        "statistics": statistics,
    }))
}

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        // an archive could send the server to an address in its own network
        .redirect(reqwest::redirect::Policy::none())
        .referer(false)
        .build()
        .expect("rustls http client")
});

struct ArchiveError {
    can_pass: bool,
    reason: String,
}

fn archive_error(error: reqwest::Error) -> ArchiveError {
    // the url can have a token in it
    ArchiveError {
        can_pass: true,
        reason: error.without_url().to_string(),
    }
}

fn answered(status: reqwest::StatusCode) -> ArchiveError {
    ArchiveError {
        can_pass: status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS,
        reason: format!("it answered {status}"),
    }
}

async fn retried<T, Attempt>(attempt: impl Fn() -> Attempt) -> Result<T, String>
where
    Attempt: Future<Output = Result<T, ArchiveError>>,
{
    const MOST_ATTEMPTS: u32 = 3;
    let mut attempts = 1;
    loop {
        match attempt().await {
            Ok(answer) => return Ok(answer),
            Err(error) if error.can_pass && attempts < MOST_ATTEMPTS => {
                tokio::time::sleep(Duration::from_millis(500) * attempts).await;
                attempts += 1;
            }
            Err(error) => return Err(error.reason),
        }
    }
}

async fn read_json(url: &str) -> Result<Value, String> {
    // one search result is about 40 KB
    const MOST_JSON_BYTES: usize = 32 << 20;
    let body = retried(|| async {
        let mut response = CLIENT.get(url).send().await.map_err(archive_error)?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(answered(response.status()));
        }
        let mut body = Vec::new();
        while let Some(part) = response.chunk().await.map_err(archive_error)? {
            if body.len() + part.len() > MOST_JSON_BYTES {
                return Err(ArchiveError {
                    can_pass: false,
                    reason: "its answer is too long".to_string(),
                });
            }
            body.extend_from_slice(&part);
        }
        Ok(body)
    })
    .await?;
    serde_json::from_slice(&body).map_err(|error| format!("its answer is not JSON: {error}"))
}

// adds the query that opens the files of an archive with tokens
struct FileAccess {
    storage_host: String,
    query: String,
}

impl FileAccess {
    async fn of(collection: &ImageCollection) -> Result<Option<FileAccess>, String> {
        let Some(DownloadToken { url, storage_host }) = &collection.token else {
            return Ok(None);
        };
        let answer = read_json(url).await?;
        let query = answer["token"]
            .as_str()
            .ok_or("it gave no token for its files")?;
        Ok(Some(FileAccess {
            storage_host: storage_host.clone(),
            query: query.to_string(),
        }))
    }
}

fn opened_with(access: Option<&FileAccess>, url: &str) -> Result<Url, String> {
    let mut opened = Url::parse(url).map_err(|error| format!("a file has no url: {error}"))?;
    if let Some(access) = access
        && opened.host_str() == Some(access.storage_host.as_str())
    {
        opened.set_query(Some(&access.query));
    }
    Ok(opened)
}

async fn range_of(url: &Url, first: u64, length: u64) -> Result<reqwest::Response, ArchiveError> {
    let last = first + length - 1;
    let response = CLIENT
        .get(url.clone())
        .header(header::RANGE.as_str(), format!("bytes={first}-{last}"))
        .send()
        .await
        .map_err(archive_error)?;
    match response.status() {
        reqwest::StatusCode::PARTIAL_CONTENT => Ok(response),
        status => Err(answered(status)),
    }
}

const START_BYTES: u64 = 32 << 10;
const LONG_START_BYTES: u64 = 1 << 20;

async fn start_of_file(url: &Url) -> Result<Vec<u8>, String> {
    let read = |length| {
        retried(move || async move {
            let mut response = range_of(url, 0, length).await?;
            let mut start = Vec::new();
            while let Some(part) = response.chunk().await.map_err(archive_error)? {
                start.extend_from_slice(&part);
                if start.len() as u64 >= length {
                    break;
                }
            }
            Ok(start)
        })
    };
    let mut length = START_BYTES;
    loop {
        let start = read(length).await?;
        if geoplumb_server::image_periods::has_whole_header(&start) || length >= LONG_START_BYTES {
            return Ok(start);
        }
        length *= 2;
    }
}

const LONGEST_SEARCH: Duration = Duration::from_secs(30);
const MOST_SEARCHES_AT_ONCE: usize = 4;
static SEARCHES: Semaphore = Semaphore::const_new(MOST_SEARCHES_AT_ONCE);
static SEARCHING_USERS: BusyUsers = BusyUsers::new(BTreeSet::new());

async fn images_of_search(
    search: &ImageSearch,
    first_page: String,
    most_pages: usize,
) -> Result<Vec<FoundImage>, Refusal> {
    let mut images = Vec::new();
    let mut next = Some(first_page);
    for _ in 0..most_pages {
        let Some(url) = next else { return Ok(images) };
        let answer = read_json(&url).await.map_err(no_answer)?;
        let page = search.read_page(&answer).map_err(no_answer)?;
        images.extend(page.images);
        next = page.next;
    }
    match next {
        None => Ok(images),
        Some(_) => Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "there are too many images of this place in these days: choose fewer days or a smaller region",
        )),
    }
}

async fn search_images(search: ImageSearch) -> Result<FoundPeriods, Refusal> {
    use futures::{StreamExt, TryStreamExt};
    const MOST_PAGES_OF_A_PERIOD: usize = 4;
    const MOST_PAGES_OF_A_SEARCH: usize = 20;
    const SEARCHES_OF_A_RUN_AT_ONCE: usize = 3;
    let urls = search.urls();
    let periods_in_a_search = search.periods().len() / urls.len();
    let most_pages = (MOST_PAGES_OF_A_PERIOD * periods_in_a_search).min(MOST_PAGES_OF_A_SEARCH);
    let searches: Vec<_> = urls
        .into_iter()
        .map(|url| images_of_search(&search, url, most_pages))
        .collect();
    let images = futures::stream::iter(searches)
        .buffer_unordered(SEARCHES_OF_A_RUN_AT_ONCE)
        .try_concat()
        .await?;
    search
        .found(images)
        .map_err(|reason| Refusal::new(StatusCode::BAD_REQUEST, reason))
}

fn no_answer(reason: String) -> Refusal {
    tracing::warn!("an image archive could not be used: {reason}");
    Refusal::new(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("the image archive could not be used, try again later: {reason}"),
    )
}

async fn planned(search: ImageSearch, limits: ImagePeriodLimits) -> Result<PeriodPlan, Refusal> {
    let collection = search.collection().clone();
    let found = search_images(search).await?;
    let access = FileAccess::of(&collection).await.map_err(no_answer)?;
    let starts = futures::future::try_join_all(
        found
            .sample()
            .files()
            .map(|file| async { start_of_file(&opened_with(access.as_ref(), &file.url)?).await }),
    )
    .await
    .map_err(no_answer)?;
    tokio::task::spawn_blocking(move || found.planned(&starts, limits))
        .await
        .map_err(|error| Refusal::server("the images could not be checked", error))?
        .map_err(Refusal::from)
}

#[derive(Debug, Serialize)]
struct StartedPeriod {
    #[serde(flatten)]
    op: StartedOp,
    download_bytes: u64,
}

async fn start_period(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<StartedPeriod>), Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    refuse_other_systems()?;
    let bad_request = |reason: String| Refusal::new(StatusCode::BAD_REQUEST, reason);
    let Json(mut body) = body.map_err(|rejection| bad_request(rejection.body_text()))?;
    let name = body
        .as_object_mut()
        .and_then(|fields| fields.remove("name"))
        .filter(|name| !name.is_null())
        .map(serde_json::from_value::<String>)
        .transpose()
        .map_err(|error| bad_request(format!("name: {error}")))?
        .map(checked_name)
        .transpose()?;
    let request: ImagePeriodRequest =
        serde_json::from_value(body).map_err(|error| bad_request(error.to_string()))?;
    let search = ImageSearch::new(request, &state.image_collections).map_err(bad_request)?;
    refuse_full_disk(&state.data_dir)
        .map_err(|reason| Refusal::new(StatusCode::INSUFFICIENT_STORAGE, reason))?;
    let started = run_past_disconnect(plan_and_submit(state, claims, name, search)).await?;
    let audited = AuditedResource(started.op.asset.id.to_string());
    Ok((StatusCode::ACCEPTED, Extension(audited), Json(started)))
}

async fn plan_and_submit(
    state: Arc<AppState>,
    claims: Claims,
    name: Option<String>,
    search: ImageSearch,
) -> Result<StartedPeriod, Refusal> {
    let _turn = OnlyTurnOfUser::take(&SEARCHING_USERS, &claims.sub).ok_or_else(|| {
        Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            "images for another of your requests are being searched, run this one after that",
        )
    })?;
    let title = search.title();
    let limits = ImagePeriodLimits {
        memory_bytes: state.job_queue.most_bytes_of_a_job(),
        download_bytes: MOST_DOWNLOAD_BYTES,
        time: LONGEST_ESTIMATED_RUN,
    };
    let work = async {
        let _slot = SEARCHES
            .acquire()
            .await
            .expect("the search semaphore is never closed");
        planned(search, limits).await
    };
    let plan = tokio::time::timeout(LONGEST_SEARCH, work)
        .await
        .map_err(|_| {
            no_answer(format!(
                "it took more than {} seconds",
                LONGEST_SEARCH.as_secs()
            ))
        })??;
    let download_bytes = plan.download_bytes;
    let result = NewResult {
        name: name.unwrap_or_else(|| title.clone()),
        description: title,
        asset_type: AssetType::Imagery,
        grid: Some(ResultGrid {
            crs: format!("EPSG:{}", plan.epsg),
            cell_size: plan.grid.pixel_size,
            columns: plan.grid.cols,
            rows: plan.grid.rows,
        }),
        placement: ModelPlacement::default(),
        stored: StoredJob {
            memory_bytes: plan.memory_bytes,
            work: StoredWork::ImagePeriod(Box::new(plan)),
        },
    };
    Ok(StartedPeriod {
        op: submit(state, claims.sub, result).await?,
        download_bytes,
    })
}

const IMAGES_DIRECTORY: &str = "images";

pub(crate) fn images_dir(asset_dir: &Path) -> PathBuf {
    asset_dir.join("input").join(IMAGES_DIRECTORY)
}

pub(crate) fn downloaded_bytes(asset_dir: &Path) -> std::io::Result<u64> {
    match std::fs::read_to_string(downloaded_mark(asset_dir)) {
        Ok(bytes) => bytes.parse().map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

fn downloaded_mark(asset_dir: &Path) -> PathBuf {
    images_dir(asset_dir).join("complete")
}

pub(crate) fn is_downloaded(asset_dir: &Path) -> bool {
    downloaded_mark(asset_dir).exists()
}

pub(crate) async fn remove_downloads(asset_dir: &Path) {
    let directory = images_dir(asset_dir);
    if let Err(error) = tokio::fs::remove_dir_all(&directory).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!("could not remove {}: {error}", directory.display());
    }
}

struct FileDownload {
    file: PlannedFile,
    url: Url,
    start: Vec<u8>,
    parts: Vec<(u64, u64)>,
}

// cogs have 8 bytes between two blocks, and one request is faster than two
fn joined_ranges(blocks: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    const MOST_BYTES_BETWEEN: u64 = 4096;
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (offset, length) in blocks {
        match joined.last_mut() {
            Some((first, so_far)) if offset <= *first + *so_far + MOST_BYTES_BETWEEN => {
                *so_far = (*so_far).max(offset + length - *first);
            }
            _ => joined.push((offset, length)),
        }
    }
    joined
}

const MOST_REQUESTS_AT_ONCE: usize = 8;

async fn planned_download(
    plan: &Arc<PeriodPlan>,
    access: Option<&FileAccess>,
    file: PlannedFile,
) -> Result<FileDownload, String> {
    let url = opened_with(access, &file.url)?;
    let start = start_of_file(&url).await?;
    let plan = Arc::clone(plan);
    tokio::task::spawn_blocking(move || {
        let parts = joined_ranges(plan.blocks(&file, &start)?);
        Ok(FileDownload {
            file,
            url,
            start,
            parts,
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

struct DownloadedBytes<'a> {
    so_far: AtomicU64,
    all: u64,
    progress: &'a JobProgress,
    cancellation: &'a CancellationToken,
}

impl DownloadedBytes<'_> {
    fn add(&self, bytes: u64) {
        let so_far = self.so_far.fetch_add(bytes, Ordering::Relaxed) + bytes;
        // a cancellation ends the whole download, not one file
        let _ = self
            .progress
            .report(so_far as f64 / self.all as f64, self.cancellation);
    }
}

async fn write_file(
    directory: &Path,
    download: &FileDownload,
    downloaded: &DownloadedBytes<'_>,
) -> Result<(), String> {
    let path = directory.join(&download.file.name);
    let unfinished = path.with_extension("part");
    let not_written = |error: std::io::Error| format!("an image could not be stored: {error}");
    let mut file = tokio::fs::File::create(&unfinished)
        .await
        .map_err(not_written)?;
    // the parts between the blocks stay empty, which takes no room on the disk
    file.write_all(&download.start).await.map_err(not_written)?;
    for (offset, length) in &download.parts {
        let mut attempts = 0;
        loop {
            attempts += 1;
            file.seek(SeekFrom::Start(*offset))
                .await
                .map_err(not_written)?;
            let mut written = 0;
            let fetched = async {
                let mut response = range_of(&download.url, *offset, *length).await?;
                while let Some(part) = response.chunk().await.map_err(archive_error)? {
                    let left = (*length - written) as usize;
                    let part = &part[..part.len().min(left)];
                    file.write_all(part).await.map_err(|error| ArchiveError {
                        can_pass: false,
                        reason: not_written(error),
                    })?;
                    written += part.len() as u64;
                }
                match written == *length {
                    true => Ok(()),
                    false => Err(ArchiveError {
                        can_pass: true,
                        reason: "an answer ended too early".to_string(),
                    }),
                }
            }
            .await;
            const MOST_ATTEMPTS: u32 = 3;
            match fetched {
                Ok(()) => break,
                Err(error) if error.can_pass && attempts < MOST_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(500) * attempts).await;
                }
                Err(error) => return Err(error.reason),
            }
        }
        downloaded.add(*length);
    }
    file.flush().await.map_err(not_written)?;
    tokio::fs::rename(&unfinished, &path)
        .await
        .map_err(not_written)
}

async fn download_all(
    data_dir: &Path,
    asset_dir: &Path,
    request_file: &Path,
    progress: &JobProgress,
    cancellation: &CancellationToken,
    claim: &StorageClaim,
) -> Result<(), AssetFailure> {
    use futures::{StreamExt, TryStreamExt};
    let StoredWork::ImagePeriod(plan) = StoredJob::read(request_file)?.work else {
        return Err("the request has no image period".to_string().into());
    };
    let plan = Arc::<PeriodPlan>::from(plan);
    let access = FileAccess::of(&plan.collection).await?;
    let directory = images_dir(asset_dir);
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|error| error.to_string())?;
    // a server that was restarted goes on with the files that are missing
    // rustc cannot show that a stream is Send when it maps with a closure that borrows, so the futures are collected
    let missing: Vec<_> = plan
        .files()
        .into_iter()
        .filter(|file| !directory.join(&file.name).exists())
        .map(|file| planned_download(&plan, access.as_ref(), file))
        .collect();
    let downloads: Vec<FileDownload> = futures::stream::iter(missing)
        .buffer_unordered(MOST_REQUESTS_AT_ONCE)
        .try_collect()
        .await?;
    let all_bytes: u64 = downloads
        .iter()
        .flat_map(|download| &download.parts)
        .map(|(_, length)| length)
        .sum();
    // the POST knows the size of one image only
    let most_bytes =
        (MOST_DOWNLOAD_BYTES + MOST_DOWNLOAD_BYTES / 2).min(disk_for_new_files(data_dir)?);
    if all_bytes > most_bytes {
        return Err(format!(
            "the images are {} MiB, and one run takes {} MiB here: choose a larger cell size, a smaller region or a shorter period",
            all_bytes.div_ceil(1 << 20),
            most_bytes >> 20
        )
        .into());
    }
    claim.make_room(all_bytes).await?;
    let downloaded = DownloadedBytes {
        so_far: AtomicU64::new(0),
        all: all_bytes,
        progress,
        cancellation,
    };
    let writes: Vec<_> = downloads
        .iter()
        .map(|download| write_file(&directory, download, &downloaded))
        .collect();
    futures::stream::iter(writes)
        .buffer_unordered(MOST_REQUESTS_AT_ONCE)
        .try_collect::<()>()
        .await?;
    refuse_full_disk(data_dir)?;
    tokio::fs::write(downloaded_mark(asset_dir), all_bytes.to_string())
        .await
        .map_err(|error| error.to_string().into())
}

pub(crate) async fn download(
    data_dir: &Path,
    asset_dir: &Path,
    request_file: &Path,
    progress: &JobProgress,
    cancellation: &CancellationToken,
    claim: &StorageClaim,
) -> Result<(), AssetFailure> {
    let work = download_all(
        data_dir,
        asset_dir,
        request_file,
        progress,
        cancellation,
        claim,
    );
    tokio::select! {
        () = cancellation.cancelled() => Err(AssetFailure::Cancelled),
        downloaded = tokio::time::timeout(LONGEST_DOWNLOAD, work) => {
            let reason = match downloaded {
                Ok(Ok(())) => return Ok(()),
                Ok(Err(full @ AssetFailure::StorageFull(_))) => return Err(full),
                Ok(Err(failure)) => failure.to_string(),
                Err(_) => format!("it took more than {} minutes", LONGEST_DOWNLOAD.as_secs() / 60),
            };
            Err(AssetFailure::Server(format!("the images could not be downloaded: {reason}")))
        }
    }
}

pub(crate) async fn write(
    plan: &PeriodPlan,
    request_file: &Path,
    file: &Path,
) -> Result<Value, String> {
    let images = request_file.with_file_name(IMAGES_DIRECTORY);
    let summary = write_result(plan, &images, file).await?;
    serde_json::to_value(summary).map_err(|error| error.to_string())
}
