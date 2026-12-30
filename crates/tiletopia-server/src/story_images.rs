use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use axum::{Extension, Router};
use image::ImageFormat;
use serde::Serialize;
use uuid::Uuid;

use crate::audit::AuditedResource;
use crate::stories_api::{Story, may_modify};
use crate::user_storage::{MeasuredFiles, measure};
use crate::{AppState, users};

const IMAGE_ROOT: &str = "story_images";
const MOST_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const MOST_IMAGE_SIDE_PIXELS: u32 = 8192;
const MOST_IMAGES_PER_STORY: usize = 200;
// an undo in the editor can bring back an image that no saved slide shows
const UNUSED_IMAGE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Serialize)]
struct StoredImage {
    image_id: Uuid,
}

pub(crate) fn story_image_write_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/stories/{id}/images", post(upload_image))
        .layer(DefaultBodyLimit::max(MOST_IMAGE_BYTES))
}

pub(crate) fn images_dir(data_dir: &FilePath, story_id: Uuid) -> PathBuf {
    data_dir.join(IMAGE_ROOT).join(story_id.to_string())
}

fn web_format(bytes: &[u8]) -> Option<ImageFormat> {
    image::guess_format(bytes).ok().filter(|format| {
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
        )
    })
}

fn check_image(bytes: &[u8]) -> Result<(), String> {
    let format = web_format(bytes).ok_or("the image has to be a PNG, JPEG or WebP file")?;
    let (width, height) = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|error| format!("the image does not parse: {error}"))?;
    if width.max(height) > MOST_IMAGE_SIDE_PIXELS {
        return Err(format!(
            "the image is {width}x{height}, at most {MOST_IMAGE_SIDE_PIXELS} pixels a side are stored"
        ));
    }
    Ok(())
}

async fn upload_image(
    State(state): State<Arc<AppState>>,
    Path(story_id): Path<Uuid>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<StoredImage>), (StatusCode, String)> {
    let claims = users::claims_from_headers(&headers).map_err(|status| (status, String::new()))?;
    let story = state
        .db
        .get_story(story_id)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?
        .ok_or((StatusCode::NOT_FOUND, String::new()))?;
    if !may_modify(&claims, &story) {
        return Err((StatusCode::FORBIDDEN, String::new()));
    }
    check_image(&bytes).map_err(|problem| (StatusCode::BAD_REQUEST, problem))?;

    let disk_failure = |error: std::io::Error| {
        tracing::error!("storing an image of story {story_id} failed: {error}");
        (StatusCode::INTERNAL_SERVER_ERROR, String::new())
    };
    let directory = images_dir(&state.data_dir, story_id);
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(disk_failure)?;
    let stored = remove_unused_images(&directory, &story)
        .await
        .map_err(disk_failure)?;
    if stored >= MOST_IMAGES_PER_STORY {
        return Err((
            StatusCode::CONFLICT,
            format!("a story has {MOST_IMAGES_PER_STORY} images at most"),
        ));
    }

    let claim = state
        .storage
        .claim(story.author_id.as_deref().unwrap_or(&claims.sub));
    claim.make_room(bytes.len() as u64).await?;
    let image_id = Uuid::new_v4();
    tokio::fs::write(directory.join(image_id.to_string()), &bytes)
        .await
        .map_err(disk_failure)?;
    measure(&state.db, &state.data_dir, MeasuredFiles::Story(story_id)).await;
    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(image_id.to_string())),
        Json(StoredImage { image_id }),
    ))
}

async fn remove_unused_images(directory: &FilePath, story: &Story) -> std::io::Result<usize> {
    let used: HashSet<String> = story
        .slides
        .iter()
        .flat_map(|slide| slide.image_ids())
        .map(|image_id| image_id.to_string())
        .collect();
    let mut kept = 0;
    let mut entries = tokio::fs::read_dir(directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        let is_used = entry
            .file_name()
            .to_str()
            .is_some_and(|name| used.contains(name));
        let written = entry.metadata().await?.modified()?;
        let is_old = SystemTime::now()
            .duration_since(written)
            .is_ok_and(|age| age > UNUSED_IMAGE_LIFETIME);
        if is_old && !is_used {
            tokio::fs::remove_file(entry.path()).await?;
        } else {
            kept += 1;
        }
    }
    Ok(kept)
}

pub(crate) async fn image_response(
    data_dir: &FilePath,
    story_id: Uuid,
    image_id: Uuid,
) -> Result<Response, StatusCode> {
    let path = images_dir(data_dir, story_id).join(image_id.to_string());
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            _ => {
                tracing::error!("reading {} failed: {error}", path.display());
                StatusCode::INTERNAL_SERVER_ERROR
            }
        })?;
    let format = web_format(&bytes).ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((
        [
            (header::CONTENT_TYPE, format.to_mime_type()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; sandbox",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

pub(crate) async fn delete_images_of(data_dir: &FilePath, story_id: Uuid) {
    let directory = images_dir(data_dir, story_id);
    if let Err(error) = tokio::fs::remove_dir_all(&directory).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!("deleting {} failed: {error}", directory.display());
    }
}
