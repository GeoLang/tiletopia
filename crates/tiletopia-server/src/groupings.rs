use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::Json,
    routing::{get, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::element_query::{ElementFilter, parse_filter};
use crate::element_store::{ElementQuantities, has_element_column, quantities_per_filter};
use crate::elements::{
    ElementReader, element_error, open_store_of_asset, permitted_asset, run_past_disconnect,
    server_failure, store_error, viewable_asset,
};
use crate::ion_compat::IonError;
use crate::model_versions::base_asset_id_of;
use crate::{AppState, may_modify_asset, users};

const MOST_NAME_CHARACTERS: usize = 200;
const MOST_GROUPS: usize = 100;
const MOST_GROUPINGS_PER_MODEL: i64 = 100;
// a longer list of filters can pass the 32766 parameters sqlite allows in one statement
const MOST_GROUPING_CHARACTERS: usize = 65_536;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuantityGroup {
    name: String,
    filter: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grouping {
    name: String,
    groups: Vec<QuantityGroup>,
}

pub fn grouping_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/v1/assets/{id}/groupings/{grouping_id}",
            put(put_grouping)
                .delete(delete_grouping)
                .layer(middleware::from_fn(users::require_editor)),
        )
        .route("/v1/assets/{id}/groupings", get(list_groupings))
        .route(
            "/v1/assets/{id}/groupings/{grouping_id}/quantities",
            get(quantities),
        )
}

fn grouping_refusal(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "INVALID_GROUPING", message)
}

fn no_grouping(grouping_id: &str) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "GROUPING_NOT_FOUND",
        format!("no grouping {grouping_id} on this model"),
    )
}

fn read_failure(error: sqlx::Error) -> IonError {
    server_failure("the groupings could not be read", error)
}

fn write_failure(error: sqlx::Error) -> IonError {
    server_failure("the grouping could not be written", error)
}

fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > MOST_NAME_CHARACTERS {
        return Err(format!(
            "{what} needs a name of 1 to {MOST_NAME_CHARACTERS} characters"
        ));
    }
    Ok(())
}

fn filters_of(grouping: &Grouping) -> Result<Vec<ElementFilter>, String> {
    grouping
        .groups
        .iter()
        .map(|group| {
            parse_filter(&group.filter.to_string())
                .map_err(|message| format!("the filter of {:?}: {message}", group.name))
        })
        .collect()
}

fn check_grouping(grouping: &Grouping) -> Result<(), String> {
    check_name("a grouping", &grouping.name)?;
    if grouping.groups.is_empty() || grouping.groups.len() > MOST_GROUPS {
        return Err(format!("a grouping has 1 to {MOST_GROUPS} groups"));
    }
    let mut names = HashSet::new();
    for group in &grouping.groups {
        check_name("a group", &group.name)?;
        if !names.insert(&group.name) {
            return Err(format!("two groups are named {:?}", group.name));
        }
    }
    filters_of(grouping).map(drop)
}

async fn stored_grouping(
    state: &AppState,
    base_asset_id: Uuid,
    grouping_id: &str,
) -> Result<Grouping, IonError> {
    let text: String = sqlx::query_scalar(
        "SELECT grouping FROM quantity_groupings WHERE base_asset_id = ? AND grouping_id = ?",
    )
    .bind(base_asset_id.to_string())
    .bind(grouping_id)
    .fetch_optional(&state.db.pool)
    .await
    .map_err(read_failure)?
    .ok_or_else(|| no_grouping(grouping_id))?;
    parsed(&text).map_err(read_failure)
}

fn parsed(text: &str) -> Result<Grouping, sqlx::Error> {
    serde_json::from_str(text).map_err(|error| sqlx::Error::Decode(Box::new(error)))
}

async fn list_groupings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT grouping_id, grouping FROM quantity_groupings WHERE base_asset_id = ? ORDER BY rowid",
    )
    .bind(base_asset_id.to_string())
    .fetch_all(&state.db.pool)
    .await
    .map_err(read_failure)?;
    let mut items = Vec::with_capacity(rows.len());
    for (grouping_id, text) in rows {
        let grouping = parsed(&text).map_err(read_failure)?;
        items.push(json!({
            "id": grouping_id,
            "name": grouping.name,
            "groups": grouping.groups,
        }));
    }
    Ok(Json(json!({ "items": items })))
}

async fn put_grouping(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<Grouping>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let grouping_id = Uuid::try_parse(&grouping_id)
        .map_err(|_| grouping_refusal(format!("{grouping_id:?} is not a UUID")))?
        .to_string();
    let Json(grouping) = body.map_err(|rejection| grouping_refusal(rejection.body_text()))?;
    check_grouping(&grouping).map_err(grouping_refusal)?;
    let text = json!(grouping).to_string();
    if text.chars().count() > MOST_GROUPING_CHARACTERS {
        return Err(grouping_refusal(format!(
            "the groups and their filters have more than {MOST_GROUPING_CHARACTERS} characters"
        )));
    }

    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?
        .to_string();
    // sqlite answers a deferred transaction's first write with SQLITE_BUSY while another connection writes, without waiting
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(write_failure)?;
    let others: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM quantity_groupings WHERE base_asset_id = ? AND grouping_id <> ?",
    )
    .bind(&base_asset_id)
    .bind(&grouping_id)
    .fetch_one(&mut *transaction)
    .await
    .map_err(read_failure)?;
    if others >= MOST_GROUPINGS_PER_MODEL {
        return Err(grouping_refusal(format!(
            "a model has up to {MOST_GROUPINGS_PER_MODEL} groupings"
        )));
    }
    sqlx::query(
        "INSERT INTO quantity_groupings (base_asset_id, grouping_id, grouping) VALUES (?, ?, ?) \
         ON CONFLICT (base_asset_id, grouping_id) DO UPDATE SET grouping = excluded.grouping",
    )
    .bind(&base_asset_id)
    .bind(&grouping_id)
    .bind(text)
    .execute(&mut *transaction)
    .await
    .map_err(write_failure)?;
    transaction.commit().await.map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_grouping(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    let deleted =
        sqlx::query("DELETE FROM quantity_groupings WHERE base_asset_id = ? AND grouping_id = ?")
            .bind(base_asset_id.to_string())
            .bind(&grouping_id)
            .execute(&state.db.pool)
            .await
            .map_err(write_failure)?
            .rows_affected();
    if deleted == 0 {
        return Err(no_grouping(&grouping_id));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn named_quantities(name: &str, quantities: &ElementQuantities) -> serde_json::Value {
    let mut body = json!(quantities);
    body["name"] = json!(name);
    body
}

async fn quantities(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    let grouping = stored_grouping(&state, base_asset_id, &grouping_id).await?;
    let filters = filters_of(&grouping).map_err(grouping_refusal)?;

    let store = open_store_of_asset(&state, &asset, &id).await?;
    run_past_disconnect(store, move |mut connection| async move {
        if !has_element_column(&mut connection, "cubic_metres")
            .await
            .map_err(store_error)?
        {
            return Err(element_error(
                StatusCode::CONFLICT,
                "ELEMENT_STORE_OUTDATED",
                format!("asset {id} was tiled before volumes were stored: tile it again"),
            ));
        }
        let quantities = quantities_per_filter(&mut connection, &filters)
            .await
            .map_err(store_error)?;
        let groups: Vec<serde_json::Value> = grouping
            .groups
            .iter()
            .zip(&quantities.per_filter)
            .map(|(group, quantities)| named_quantities(&group.name, quantities))
            .collect();
        Ok(Json(json!({
            "name": grouping.name,
            "groups": groups,
            "notGrouped": quantities.unmatched,
        })))
    })
    .await
}
