//! Stories API — persistent CRUD endpoints for narrated 3D presentations.
//!
//! Stores stories in SQLite, supports public sharing via share tokens.

use axum::{
    Extension, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::Json,
    routing::{get, post, put},
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

use crate::AppState;
use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::story_content::{Slide, check_story};
use crate::story_sharing::{generate_share_token, story_presentation_routes};
use crate::{story_images, users};

const MOST_STORY_BYTES: usize = 1024 * 1024;

type StoryError = (StatusCode, String);

/// A persistent story (narrated 3D presentation).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Story {
    pub id: Uuid,
    pub title: String,
    pub description: String,
    /// The token subject that created the story.
    pub author_id: Option<String>,
    pub slides: Vec<Slide>,
    pub is_public: bool,
    pub share_token: Option<String>,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub created_at: Timestamp,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub updated_at: Timestamp,
}

// ─── Request / Response types ────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CreateStoryRequest {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub slides: Vec<Slide>,
    #[serde(default)]
    pub is_public: bool,
}

#[derive(Debug, Deserialize)]
pub struct UpdateStoryRequest {
    pub title: Option<String>,
    pub description: Option<String>,
    pub slides: Option<Vec<Slide>>,
    pub is_public: Option<bool>,
    pub expected_updated_at: Option<Timestamp>,
}

// ─── Routes ──────────────────────────────────────────────────────────────────

pub fn story_routes() -> Router<Arc<AppState>> {
    let reads = Router::new()
        .route("/api/v1/stories", get(list_stories))
        .route("/api/v1/stories/{id}", get(get_story))
        .merge(story_presentation_routes());
    let writes = Router::new()
        .route("/api/v1/stories", post(create_story))
        .route(
            "/api/v1/stories/{id}",
            put(update_story).delete(delete_story),
        )
        .layer(DefaultBodyLimit::max(MOST_STORY_BYTES))
        .merge(story_images::story_image_write_routes())
        .layer(middleware::from_fn(users::require_editor));
    reads.merge(writes)
}

pub(crate) fn may_modify(claims: &Claims, story: &Story) -> bool {
    claims.can_admin() || story.author_id.as_deref() == Some(claims.sub.as_str())
}

pub(crate) fn may_read(claims: &Claims, story: &Story) -> bool {
    story.is_public || may_modify(claims, story)
}

async fn list_stories(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<Story>>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let stories = state
        .db
        .list_stories()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .into_iter()
        .filter(|story| may_read(&claims, story))
        .collect();
    Ok(Json(stories))
}

async fn create_story(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateStoryRequest>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<Story>), StoryError> {
    let claims = users::claims_from_headers(&headers).map_err(without_message)?;
    check_story(&req.title, &req.description, &req.slides)
        .map_err(|problem| (StatusCode::BAD_REQUEST, problem))?;

    let now = Timestamp::now();
    let story = Story {
        id: Uuid::new_v4(),
        title: req.title,
        description: req.description,
        author_id: Some(claims.sub),
        slides: req.slides,
        is_public: req.is_public,
        share_token: req.is_public.then(generate_share_token),
        created_at: now,
        updated_at: now,
    };

    state.db.create_story(&story).await.map_err(server_error)?;

    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(story.id.to_string())),
        Json(story),
    ))
}

fn without_message(status: StatusCode) -> StoryError {
    (status, String::new())
}

fn server_error(error: sqlx::Error) -> StoryError {
    tracing::error!("a story query failed: {error}");
    without_message(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn get_story(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Story>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    state
        .db
        .get_story(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .filter(|story| may_read(&claims, story))
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn update_story(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<UpdateStoryRequest>,
) -> Result<Json<Story>, StoryError> {
    let claims = users::claims_from_headers(&headers).map_err(without_message)?;
    let mut story = state
        .db
        .get_story(id)
        .await
        .map_err(server_error)?
        .ok_or_else(|| without_message(StatusCode::NOT_FOUND))?;
    if !may_modify(&claims, &story) {
        return Err(without_message(StatusCode::FORBIDDEN));
    }
    if req
        .expected_updated_at
        .is_some_and(|expected| expected != story.updated_at)
    {
        return Err((
            StatusCode::CONFLICT,
            "the story was changed after it was loaded".to_string(),
        ));
    }

    if let Some(title) = req.title {
        story.title = title;
    }
    if let Some(description) = req.description {
        story.description = description;
    }
    if let Some(slides) = req.slides {
        story.slides = slides;
    }
    check_story(&story.title, &story.description, &story.slides)
        .map_err(|problem| (StatusCode::BAD_REQUEST, problem))?;
    if let Some(is_public) = req.is_public {
        story.is_public = is_public;
        story.share_token =
            is_public.then(|| story.share_token.unwrap_or_else(generate_share_token));
    }
    story.updated_at = Timestamp::now();

    state.db.update_story(&story).await.map_err(server_error)?;

    Ok(Json(story))
}

async fn delete_story(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let story = state
        .db
        .get_story(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if !may_modify(&claims, &story) {
        return Err(StatusCode::FORBIDDEN);
    }
    state
        .db
        .delete_story(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    story_images::delete_images_of(&state.data_dir, id).await;
    Ok(StatusCode::NO_CONTENT)
}
