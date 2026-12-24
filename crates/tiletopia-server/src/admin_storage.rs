use std::sync::Arc;

use axum::Router;
use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::get;
use serde::Serialize;
use sqlx::FromRow;

use crate::db::Database;
use crate::{AppState, users};

const MOST_ASSETS_LISTED: i64 = 500;

#[derive(Debug, Serialize, FromRow)]
struct OwnerStorage {
    owner_id: Option<String>,
    email: Option<String>,
    asset_count: i64,
    size_bytes: i64,
}

#[derive(Debug, Serialize, FromRow)]
struct AssetStorage {
    id: String,
    name: String,
    asset_type: String,
    owner_id: Option<String>,
    email: Option<String>,
    size_bytes: i64,
}

#[derive(Debug, Serialize)]
struct Storage {
    owners: Vec<OwnerStorage>,
    largest_assets: Vec<AssetStorage>,
}

pub fn admin_storage_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/admin/storage", get(get_storage))
        .layer(middleware::from_fn(users::require_admin))
}

async fn get_storage(State(state): State<Arc<AppState>>) -> Result<Json<Storage>, StatusCode> {
    storage(&state.db).await.map(Json).map_err(|error| {
        tracing::error!("reading the storage totals failed: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

async fn storage(db: &Database) -> Result<Storage, sqlx::Error> {
    let owners = sqlx::query_as(
        "SELECT assets.owner_id, users.email, COUNT(*) AS asset_count, SUM(assets.size_bytes) AS size_bytes
         FROM assets LEFT JOIN users ON users.id = assets.owner_id
         GROUP BY assets.owner_id ORDER BY size_bytes DESC",
    )
    .fetch_all(&db.pool)
    .await?;
    let largest_assets = sqlx::query_as(
        "SELECT assets.id, assets.name, assets.asset_type, assets.owner_id, users.email, assets.size_bytes
         FROM assets LEFT JOIN users ON users.id = assets.owner_id
         ORDER BY assets.size_bytes DESC, assets.id LIMIT ?",
    )
    .bind(MOST_ASSETS_LISTED)
    .fetch_all(&db.pool)
    .await?;
    Ok(Storage {
        owners,
        largest_assets,
    })
}
