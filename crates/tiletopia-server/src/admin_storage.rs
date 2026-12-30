use std::collections::BTreeMap;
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
    #[sqlx(skip)]
    size_bytes: u64,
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
    let used_bytes = state
        .storage
        .used_bytes_by_owner()
        .await
        .map_err(|error| error.status())?;
    storage(&state.db, used_bytes)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::error!("reading the storage totals failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

async fn storage(
    db: &Database,
    used_bytes: BTreeMap<Option<String>, u64>,
) -> Result<Storage, sqlx::Error> {
    let mut owners: Vec<OwnerStorage> = sqlx::query_as(
        "SELECT owners.owner_id, users.email,
            (SELECT COUNT(*) FROM assets WHERE assets.owner_id IS owners.owner_id) AS asset_count
         FROM (SELECT DISTINCT value AS owner_id FROM json_each(?)) AS owners
         LEFT JOIN users ON users.id = owners.owner_id",
    )
    .bind(serde_json::json!(used_bytes.keys().collect::<Vec<_>>()).to_string())
    .fetch_all(&db.pool)
    .await?;
    for owner in &mut owners {
        owner.size_bytes = used_bytes[&owner.owner_id];
    }
    owners.sort_by_key(|owner| std::cmp::Reverse(owner.size_bytes));
    let largest_assets = sqlx::query_as(
        "SELECT assets.id, assets.name, assets.asset_type, assets.owner_id, users.email,
            COALESCE(SUM(stored_files.bytes), 0) AS size_bytes
         FROM assets LEFT JOIN users ON users.id = assets.owner_id
         LEFT JOIN stored_files ON stored_files.asset_id = assets.id
         GROUP BY assets.id ORDER BY size_bytes DESC, assets.id LIMIT ?",
    )
    .bind(MOST_ASSETS_LISTED)
    .fetch_all(&db.pool)
    .await?;
    Ok(Storage {
        owners,
        largest_assets,
    })
}
