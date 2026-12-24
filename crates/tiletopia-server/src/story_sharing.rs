use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use serde::Serialize;
use uuid::Uuid;

use crate::asset_details::attribution_html;
use crate::asset_tiles::TileKey;
use crate::auth::Claims;
use crate::hosted_documents::document_path;
use crate::stories_api::{Story, may_read};
use crate::story_content::Slide;
use crate::story_images::image_response;
use crate::{AppState, Asset, AssetType, may_view_asset, users};

const SHARE_TOKEN_CHARS: usize = 32;
// loaders.gl adds the tileset url's query to a tile url that already has it, so the token can be there twice
const MOST_SHARE_TOKENS_READ: usize = 2;

pub(crate) fn generate_share_token() -> String {
    Uuid::new_v4().simple().to_string()
}

#[derive(Debug, Serialize)]
struct PresentedStory {
    title: String,
    description: String,
    slides: Vec<Slide>,
    assets: Vec<PresentedAsset>,
}

#[derive(Debug, Serialize)]
struct PresentedAsset {
    id: Uuid,
    name: String,
    asset_type: AssetType,
    attribution_html: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    document_path: Option<String>,
    tile_key: TileKey,
}

pub(crate) fn story_presentation_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/stories/share/{token}", get(get_shared_story))
        .route(
            "/api/v1/stories/share/{token}/images/{image_id}",
            get(get_shared_image),
        )
        .route("/api/v1/stories/{id}/presentation", get(get_presentation))
        .route("/api/v1/stories/{id}/images/{image_id}", get(get_image))
}

async fn author_claims(state: &AppState, story: &Story) -> Result<Option<Claims>, sqlx::Error> {
    match &story.author_id {
        Some(author) => users::claims_of_stored_subject(&state.db, author)
            .await
            .map(Some),
        None => Ok(None),
    }
}

fn shows(story: &Story, asset_id: Uuid) -> bool {
    story
        .slides
        .iter()
        .flat_map(|slide| &slide.assets)
        .any(|shown| shown.id == asset_id)
}

pub(crate) async fn story_key_for(
    state: &AppState,
    asset: &Asset,
    presented: &[String],
) -> Result<Option<TileKey>, sqlx::Error> {
    let share_tokens = presented
        .iter()
        .filter(|token| token.len() == SHARE_TOKEN_CHARS)
        .take(MOST_SHARE_TOKENS_READ);
    for token in share_tokens {
        let Some(story) = state.db.get_story_by_share_token(token).await? else {
            continue;
        };
        // any uuid can be written into a slide, so the author has to have access to the asset
        if shows(&story, asset.id)
            && author_claims(state, &story)
                .await?
                .is_some_and(|author| may_view_asset(&author, asset.owner_id.as_deref()))
        {
            return Ok(Some(TileKey::stored(token.clone())));
        }
    }
    Ok(None)
}

async fn present(
    state: &AppState,
    story: Story,
    reader: Option<&Claims>,
    key_for: impl Fn(&Asset) -> TileKey,
) -> Result<Json<PresentedStory>, sqlx::Error> {
    let asset_ids: BTreeSet<Uuid> = story
        .slides
        .iter()
        .flat_map(|slide| &slide.assets)
        .map(|asset| asset.id)
        .collect();
    let mut assets = Vec::new();
    for asset_id in asset_ids {
        let Some(asset) = state.db.get_asset(asset_id).await? else {
            continue;
        };
        if !reader.is_some_and(|reader| may_view_asset(reader, asset.owner_id.as_deref())) {
            continue;
        }
        let attribution = state.db.asset_attribution(asset_id).await?;
        assets.push(PresentedAsset {
            id: asset.id,
            tile_key: key_for(&asset),
            document_path: document_path(&state.data_dir, asset.id, &asset.asset_type),
            name: asset.name,
            asset_type: asset.asset_type,
            attribution_html: attribution_html(&attribution),
        });
    }
    Ok(Json(PresentedStory {
        title: story.title,
        description: story.description,
        slides: story.slides,
        assets,
    }))
}

fn server_error(error: sqlx::Error) -> StatusCode {
    tracing::error!("a story query failed: {error}");
    StatusCode::INTERNAL_SERVER_ERROR
}

fn uncached(answer: impl IntoResponse) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], answer).into_response()
}

async fn shared_story(state: &AppState, token: &str) -> Result<Story, StatusCode> {
    state
        .db
        .get_story_by_share_token(token)
        .await
        .map_err(server_error)?
        .ok_or(StatusCode::NOT_FOUND)
}

async fn get_shared_story(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Result<Response, StatusCode> {
    let story = shared_story(&state, &token).await?;
    let author = author_claims(&state, &story).await.map_err(server_error)?;
    present(&state, story, author.as_ref(), |_| {
        TileKey::stored(token.clone())
    })
    .await
    .map(uncached)
    .map_err(server_error)
}

async fn get_shared_image(
    State(state): State<Arc<AppState>>,
    Path((token, image_id)): Path<(String, Uuid)>,
) -> Result<Response, StatusCode> {
    let story = shared_story(&state, &token).await?;
    image_response(&state.data_dir, story.id, image_id).await
}

async fn readable_story(state: &AppState, id: Uuid, claims: &Claims) -> Result<Story, StatusCode> {
    state
        .db
        .get_story(id)
        .await
        .map_err(server_error)?
        .filter(|story| may_read(claims, story))
        .ok_or(StatusCode::NOT_FOUND)
}

async fn get_presentation(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let story = readable_story(&state, id, &claims).await?;
    present(&state, story, Some(&claims), |asset| {
        asset.tile_access.tile_key.clone()
    })
    .await
    .map(uncached)
    .map_err(server_error)
}

async fn get_image(
    State(state): State<Arc<AppState>>,
    Path((id, image_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let story = readable_story(&state, id, &claims).await?;
    image_response(&state.data_dir, story.id, image_id).await
}
