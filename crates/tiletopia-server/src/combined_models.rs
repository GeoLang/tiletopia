use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    middleware,
    response::Json,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::asset_tiles::{TileKey, presented_tile_keys};
use crate::elements::{
    ElementReader, element_error, permitted_asset, server_failure, unauthorized,
};
use crate::groupings::check_name;
use crate::ion_compat::IonError;
use crate::model_versions::base_asset_id_of;
use crate::saved_on::SavedOn;
use crate::{AppState, AssetType, may_modify_asset, may_view_asset, users};

const MOST_MODELS: usize = 50;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CombinedModel {
    name: String,
    model_ids: Vec<Uuid>,
}

pub fn combined_model_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/combined-models/{id}",
            put(put_combined_model)
                .delete(delete_combined_model)
                .layer(middleware::from_fn(users::require_editor)),
        )
        .route("/api/v1/combined-models", get(list_combined_models))
}

fn refusal(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "INVALID_COMBINED_MODEL", message)
}

fn not_found(id: Uuid) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "COMBINED_MODEL_NOT_FOUND",
        format!("no combined model {id}"),
    )
}

fn read_failure(error: sqlx::Error) -> IonError {
    server_failure("the combined models could not be read", error)
}

fn write_failure(error: sqlx::Error) -> IonError {
    server_failure("the combined model could not be written", error)
}

#[derive(sqlx::FromRow)]
struct ListedCombinedModel {
    id: String,
    name: String,
    owner_id: String,
}

#[derive(sqlx::FromRow)]
struct NewestModel {
    combined_model_id: String,
    base_asset_id: String,
    asset_id: Option<String>,
    name: Option<String>,
    owner_id: Option<String>,
    tile_key: Option<String>,
}

pub(crate) struct OpenedModel {
    base_asset_id: String,
    pub(crate) asset_id: Uuid,
    name: String,
    tile_key: TileKey,
}

pub(crate) struct OpenedCombinedModel {
    id: String,
    name: String,
    pub(crate) models: Vec<OpenedModel>,
}

#[derive(sqlx::FromRow)]
struct ReadyVersion {
    id: String,
    name: String,
    model_count: i64,
    base_asset_id: String,
    asset_id: String,
    asset_name: String,
    tile_key: String,
}

pub(crate) async fn combined_models_opened_by(
    state: &AppState,
    presented_keys: &[String],
    id: Option<Uuid>,
) -> Result<Vec<OpenedCombinedModel>, sqlx::Error> {
    if presented_keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut versions: Vec<ReadyVersion> = sqlx::query_as(
        "SELECT c.id, c.name, m.base_asset_id, a.id AS asset_id, a.name AS asset_name, a.tile_key, \
             (SELECT COUNT(*) FROM combined_model_members WHERE combined_model_id = c.id) AS model_count \
         FROM combined_models c \
         JOIN combined_model_members m ON m.combined_model_id = c.id \
         JOIN assets a ON a.status = 'ready' AND (a.id = m.base_asset_id OR a.id IN \
             (SELECT asset_id FROM asset_versions WHERE base_asset_id = m.base_asset_id)) \
         LEFT JOIN asset_versions v ON v.asset_id = a.id \
         WHERE ?1 IS NULL OR c.id = ?1 \
         ORDER BY c.name, c.id, m.position, v.version_number DESC",
    )
    .bind(id.map(|id| id.to_string()))
    .fetch_all(&state.db.pool)
    .await?;
    versions.retain(|version| TileKey::stored(version.tile_key.clone()).is_one_of(presented_keys));
    versions.dedup_by(|older, newer| {
        older.id == newer.id && older.base_asset_id == newer.base_asset_id
    });
    versions
        .chunk_by(|one, next| one.id == next.id)
        .filter(|models| models.len() as i64 == models[0].model_count)
        .map(|models| {
            Ok(OpenedCombinedModel {
                id: models[0].id.clone(),
                name: models[0].name.clone(),
                models: models.iter().map(opened_model).collect::<Result<_, _>>()?,
            })
        })
        .collect()
}

fn opened_model(version: &ReadyVersion) -> Result<OpenedModel, sqlx::Error> {
    let asset_id =
        Uuid::parse_str(&version.asset_id).map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    Ok(OpenedModel {
        base_asset_id: version.base_asset_id.clone(),
        asset_id,
        name: version.asset_name.clone(),
        tile_key: TileKey::stored(version.tile_key.clone()),
    })
}

fn opened_item(combined: &OpenedCombinedModel) -> serde_json::Value {
    let models: Vec<serde_json::Value> = combined
        .models
        .iter()
        .map(|model| {
            json!({
                "baseAssetId": model.base_asset_id,
                "newest": { "id": model.asset_id, "name": model.name, "tileKey": model.tile_key },
                "otherVersionIds": [],
            })
        })
        .collect();
    json!({ "id": combined.id, "name": combined.name, "models": models })
}

async fn list_combined_models(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, IonError> {
    let presented_keys = presented_tile_keys(&uri);
    if !presented_keys.is_empty() {
        let opened = combined_models_opened_by(&state, &presented_keys, None)
            .await
            .map_err(read_failure)?;
        let items: Vec<serde_json::Value> = opened.iter().map(opened_item).collect();
        return Ok(Json(json!({ "items": items })));
    }
    let claims = users::claims_from_headers(&headers).map_err(unauthorized)?;
    let combined: Vec<ListedCombinedModel> =
        sqlx::query_as("SELECT id, name, owner_id FROM combined_models ORDER BY name, id")
            .fetch_all(&state.db.pool)
            .await
            .map_err(read_failure)?;
    let members: Vec<NewestModel> = sqlx::query_as(
        "SELECT m.combined_model_id, m.base_asset_id, a.id AS asset_id, a.name, a.owner_id, a.tile_key \
         FROM combined_model_members m LEFT JOIN assets a ON a.id = ( \
             SELECT candidate.id FROM assets candidate \
             LEFT JOIN asset_versions v ON v.asset_id = candidate.id \
             WHERE candidate.status = 'ready' AND (candidate.id = m.base_asset_id OR candidate.id IN \
                 (SELECT asset_id FROM asset_versions WHERE base_asset_id = m.base_asset_id)) \
             ORDER BY v.version_number DESC LIMIT 1) \
         ORDER BY m.position",
    )
    .fetch_all(&state.db.pool)
    .await
    .map_err(read_failure)?;
    let versions: Vec<(String, String)> = sqlx::query_as(
        "SELECT base_asset_id, asset_id FROM asset_versions \
         WHERE base_asset_id IN (SELECT base_asset_id FROM combined_model_members)",
    )
    .fetch_all(&state.db.pool)
    .await
    .map_err(read_failure)?;

    let items: Vec<serde_json::Value> = combined
        .iter()
        .filter(|combined| may_view_asset(&claims, Some(&combined.owner_id)))
        .map(|combined| {
            let models: Vec<serde_json::Value> = members
                .iter()
                .filter(|member| member.combined_model_id == combined.id)
                .map(|member| {
                    let newest = member
                        .asset_id
                        .as_ref()
                        .filter(|_| may_view_asset(&claims, member.owner_id.as_deref()))
                        .map(|asset_id| {
                            json!({ "id": asset_id, "name": member.name, "tileKey": member.tile_key })
                        });
                    let other_version_ids: Vec<&String> = versions
                        .iter()
                        .filter(|(base_asset_id, asset_id)| {
                            *base_asset_id == member.base_asset_id
                                && Some(asset_id) != member.asset_id.as_ref()
                        })
                        .map(|(_, asset_id)| asset_id)
                        .collect();
                    json!({
                        "baseAssetId": member.base_asset_id,
                        "newest": newest,
                        "otherVersionIds": other_version_ids,
                    })
                })
                .collect();
            json!({ "id": combined.id, "name": combined.name, "models": models })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

async fn put_combined_model(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<CombinedModel>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let claims = users::claims_from_headers(&headers).map_err(unauthorized)?;
    let Json(combined) = body.map_err(|rejection| refusal(rejection.body_text()))?;
    check_name("a combined model", &combined.name).map_err(refusal)?;
    if combined.model_ids.is_empty() || combined.model_ids.len() > MOST_MODELS {
        return Err(refusal(format!(
            "a combined model has 1 to {MOST_MODELS} models"
        )));
    }

    let mut base_asset_ids = Vec::with_capacity(combined.model_ids.len());
    let mut known = HashSet::new();
    for model_id in &combined.model_ids {
        let (asset, _) =
            permitted_asset(&state, &headers, &model_id.to_string(), may_view_asset).await?;
        if asset.asset_type != AssetType::Model {
            return Err(refusal(format!("{} is not a model", asset.name)));
        }
        let base_asset_id = base_asset_id_of(&state.db, asset.id)
            .await
            .map_err(read_failure)?;
        if !known.insert(base_asset_id) {
            return Err(refusal(format!("{} is listed twice", asset.name)));
        }
        base_asset_ids.push(base_asset_id);
    }

    // sqlite answers a deferred transaction's first write with SQLITE_BUSY while another connection writes, without waiting
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(write_failure)?;
    let owner_id: Option<String> =
        sqlx::query_scalar("SELECT owner_id FROM combined_models WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(read_failure)?;
    if owner_id.is_some_and(|owner_id| !may_modify_asset(&claims, Some(&owner_id))) {
        return Err(not_found(id));
    }
    sqlx::query(
        "INSERT INTO combined_models (id, name, owner_id) VALUES (?, ?, ?) \
         ON CONFLICT (id) DO UPDATE SET name = excluded.name",
    )
    .bind(id.to_string())
    .bind(&combined.name)
    .bind(&claims.sub)
    .execute(&mut *transaction)
    .await
    .map_err(write_failure)?;
    sqlx::query("DELETE FROM combined_model_members WHERE combined_model_id = ?")
        .bind(id.to_string())
        .execute(&mut *transaction)
        .await
        .map_err(write_failure)?;
    for (position, base_asset_id) in base_asset_ids.iter().enumerate() {
        sqlx::query(
            "INSERT INTO combined_model_members (combined_model_id, base_asset_id, position) \
             VALUES (?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(base_asset_id.to_string())
        .bind(position as i64)
        .execute(&mut *transaction)
        .await
        .map_err(write_failure)?;
    }
    transaction.commit().await.map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_combined_model(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let claims = users::claims_from_headers(&headers).map_err(unauthorized)?;
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(write_failure)?;
    let owner_id: Option<String> =
        sqlx::query_scalar("SELECT owner_id FROM combined_models WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *transaction)
            .await
            .map_err(read_failure)?;
    if !owner_id.is_some_and(|owner_id| may_modify_asset(&claims, Some(&owner_id))) {
        return Err(not_found(id));
    }
    for statement in [
        "DELETE FROM combined_model_groupings WHERE combined_model_id = ?",
        "DELETE FROM combined_schedules WHERE combined_model_id = ?",
        "DELETE FROM combined_schedule_links WHERE combined_model_id = ?",
        "DELETE FROM combined_model_members WHERE combined_model_id = ?",
        "DELETE FROM combined_models WHERE id = ?",
    ] {
        sqlx::query(statement)
            .bind(id.to_string())
            .execute(&mut *transaction)
            .await
            .map_err(write_failure)?;
    }
    transaction.commit().await.map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn permitted_combined_model(
    state: &AppState,
    id: Uuid,
    permits: impl Fn(&str) -> bool,
) -> Result<SavedOn, IonError> {
    let owner_id: Option<String> =
        sqlx::query_scalar("SELECT owner_id FROM combined_models WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&state.db.pool)
            .await
            .map_err(read_failure)?;
    owner_id
        .filter(|owner_id| permits(owner_id))
        .map(|_| SavedOn::CombinedModel { id })
        .ok_or_else(|| not_found(id))
}

pub(crate) struct CombinedMembers {
    pub(crate) base_asset_ids: Vec<Uuid>,
    pub(crate) reader: ElementReader,
}

pub(crate) async fn open_combined_model(
    state: &AppState,
    id: Uuid,
    reader: Result<ElementReader, StatusCode>,
) -> Result<(SavedOn, CombinedMembers), IonError> {
    let reader = reader.map_err(unauthorized)?;
    let owner = match &reader {
        ElementReader::Caller(caller) => {
            let permits = |owner_id: &str| caller.may_view_made_of(owner_id, &[]);
            permitted_combined_model(state, id, permits).await?
        }
        ElementReader::Link(_) => SavedOn::CombinedModel { id },
    };
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT base_asset_id FROM combined_model_members \
         WHERE combined_model_id = ? ORDER BY position",
    )
    .bind(id.to_string())
    .fetch_all(&state.db.pool)
    .await
    .map_err(read_failure)?;
    let base_asset_ids = texts
        .iter()
        .map(|text| Uuid::parse_str(text))
        .collect::<Result<_, _>>()
        .map_err(|error| read_failure(sqlx::Error::Decode(Box::new(error))))?;
    let members = CombinedMembers {
        base_asset_ids,
        reader,
    };
    Ok((owner, members))
}

pub(crate) fn message_of_refusal((status, Json(body)): IonError) -> Result<String, IonError> {
    match body["message"].as_str() {
        Some(message) if status.is_client_error() => Ok(message.to_string()),
        _ => Err((status, Json(body))),
    }
}
