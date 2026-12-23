use std::collections::HashMap;
use std::sync::Arc;

use axum::Extension;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Json};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

use crate::asset_listing::modifiable_asset;
use crate::audit::AuditedResource;
use crate::db::Database;
use crate::ion_account::{
    ItemList, Page, QueryParameters, bad_request, database_failed, parsed_body,
};
use crate::ion_compat::{AssetReader, IonError, ion_error};
use crate::{AppState, Asset};

const MAX_NAME_CHARS: usize = 120;
const MOST_LABELS_PER_ACCOUNT: i64 = 1000;
const MOST_LABEL_IDS: usize = 1000;

pub(crate) async fn create_tables(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    for statement in [
        "CREATE TABLE IF NOT EXISTS labels (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            owner_id TEXT NOT NULL,
            name TEXT NOT NULL,
            color TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS asset_labels (
            asset_id TEXT NOT NULL REFERENCES assets(id),
            label_id INTEGER NOT NULL REFERENCES labels(id),
            PRIMARY KEY (asset_id, label_id)
        ) WITHOUT ROWID",
    ] {
        sqlx::query(statement).execute(pool).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Label {
    pub id: i64,
    pub name: String,
    pub color: String,
}

fn row_to_label(row: &sqlx::sqlite::SqliteRow) -> Label {
    Label {
        id: row.get("id"),
        name: row.get("name"),
        color: row.get("color"),
    }
}

pub(crate) async fn labels_by_asset(
    db: &Database,
) -> Result<HashMap<Uuid, Vec<Label>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT asset_id, id, name, color FROM asset_labels
         JOIN labels ON labels.id = asset_labels.label_id ORDER BY id",
    )
    .fetch_all(&db.pool)
    .await?;
    let mut by_asset: HashMap<Uuid, Vec<Label>> = HashMap::new();
    for row in &rows {
        let asset_id: String = row.get("asset_id");
        let asset_id =
            Uuid::parse_str(&asset_id).map_err(|error| sqlx::Error::Decode(error.into()))?;
        by_asset
            .entry(asset_id)
            .or_default()
            .push(row_to_label(row));
    }
    Ok(by_asset)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewLabel {
    name: String,
    color: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LabelChange {
    name: Option<String>,
    color: Option<String>,
}

fn check_name(name: &str) -> Result<(), IonError> {
    if name.trim().is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(bad_request(format!(
            "name takes 1 to {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(())
}

fn check_color(color: &str) -> Result<(), IonError> {
    let is_css_hex = color.strip_prefix('#').is_some_and(|digits| {
        matches!(digits.len(), 3 | 6) && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if !is_css_hex {
        return Err(bad_request("color takes a CSS hex string such as #404040"));
    }
    Ok(())
}

fn no_label(id: &str) -> IonError {
    ion_error(StatusCode::NOT_FOUND, format!("no label {id}"))
}

async fn owned_label(state: &AppState, owner_id: &str, id: &str) -> Result<Label, IonError> {
    let label_id: i64 = id.parse().map_err(|_| no_label(id))?;
    let row = sqlx::query("SELECT id, name, color FROM labels WHERE id = ? AND owner_id = ?")
        .bind(label_id)
        .bind(owner_id)
        .fetch_optional(&state.db.pool)
        .await
        .map_err(database_failed)?;
    row.map(|row| row_to_label(&row))
        .ok_or_else(|| no_label(id))
}

#[derive(Serialize)]
struct CountedLabel {
    #[serde(flatten)]
    label: Label,
    assets: i64,
    stories: i64,
}

pub(crate) async fn list(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    caller: AssetReader,
) -> Result<impl IntoResponse, IonError> {
    let parameters = QueryParameters::from_uri(&uri)?;
    let page = Page::requested(&parameters)?;
    let search = parameters.one("search").unwrap_or_default().to_lowercase();
    let rows = sqlx::query(
        "SELECT id, name, color,
             (SELECT COUNT(*) FROM asset_labels WHERE label_id = labels.id) AS assets
         FROM labels WHERE owner_id = ? ORDER BY id",
    )
    .bind(&caller.claims().sub)
    .fetch_all(&state.db.pool)
    .await
    .map_err(database_failed)?;
    let labels: Vec<CountedLabel> = rows
        .iter()
        .map(|row| CountedLabel {
            label: row_to_label(row),
            assets: row.get("assets"),
            // stories have no labels on this server
            stories: 0,
        })
        .filter(|counted| counted.label.name.to_lowercase().contains(&search))
        .collect();
    let (items, has_next) = page.of(labels);
    Ok((
        page.links(&state, uri.path(), &parameters, has_next),
        Json(ItemList { items }),
    ))
}

pub(crate) async fn create(
    State(state): State<Arc<AppState>>,
    caller: AssetReader,
    body: Result<Json<NewLabel>, JsonRejection>,
) -> Result<(Extension<AuditedResource>, Json<Label>), IonError> {
    let label = parsed_body(body)?;
    check_name(&label.name)?;
    check_color(&label.color)?;
    let row = sqlx::query(
        "INSERT INTO labels (owner_id, name, color)
         SELECT ?1, ?2, ?3 WHERE (SELECT COUNT(*) FROM labels WHERE owner_id = ?1) < ?4
         RETURNING id, name, color",
    )
    .bind(&caller.claims().sub)
    .bind(&label.name)
    .bind(&label.color)
    .bind(MOST_LABELS_PER_ACCOUNT)
    .fetch_optional(&state.db.pool)
    .await
    .map_err(database_failed)?
    .ok_or_else(|| {
        bad_request(format!(
            "an account has {MOST_LABELS_PER_ACCOUNT} labels at most"
        ))
    })?;
    let label = row_to_label(&row);
    Ok((
        Extension(AuditedResource(label.id.to_string())),
        Json(label),
    ))
}

pub(crate) async fn change(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: AssetReader,
    body: Result<Json<LabelChange>, JsonRejection>,
) -> Result<Json<Label>, IonError> {
    let owner_id = &caller.claims().sub;
    let mut label = owned_label(&state, owner_id, &id).await?;
    let change = parsed_body(body)?;
    if change.name.is_none() && change.color.is_none() {
        return Err(bad_request("send name, color or both"));
    }
    if let Some(name) = change.name {
        check_name(&name)?;
        label.name = name;
    }
    if let Some(color) = change.color {
        check_color(&color)?;
        label.color = color;
    }
    sqlx::query("UPDATE labels SET name = ?, color = ? WHERE id = ? AND owner_id = ?")
        .bind(&label.name)
        .bind(&label.color)
        .bind(label.id)
        .bind(owner_id)
        .execute(&state.db.pool)
        .await
        .map_err(database_failed)?;
    Ok(Json(label))
}

pub(crate) async fn delete(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: AssetReader,
) -> Result<StatusCode, IonError> {
    let label = owned_label(&state, &caller.claims().sub, &id).await?;
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(database_failed)?;
    for statement in [
        "DELETE FROM asset_labels WHERE label_id = ?",
        "DELETE FROM labels WHERE id = ?",
    ] {
        sqlx::query(statement)
            .bind(label.id)
            .execute(&mut *transaction)
            .await
            .map_err(database_failed)?;
    }
    transaction.commit().await.map_err(database_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct LabelIds {
    label_ids: Vec<i64>,
}

fn checked_label_ids(body: Result<Json<LabelIds>, JsonRejection>) -> Result<Vec<i64>, IonError> {
    let label_ids = parsed_body(body)?.label_ids;
    if label_ids.len() > MOST_LABEL_IDS {
        return Err(bad_request(format!(
            "labelIds takes {MOST_LABEL_IDS} ids at most"
        )));
    }
    Ok(label_ids)
}

async fn remove_all(state: &AppState, asset: &Asset) -> Result<StatusCode, IonError> {
    sqlx::query("DELETE FROM asset_labels WHERE asset_id = ?")
        .bind(asset.id.to_string())
        .execute(&state.db.pool)
        .await
        .map_err(database_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn add_to_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Result<AssetReader, StatusCode>,
    body: Result<Json<LabelIds>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = modifiable_asset(&state, caller, &id).await?;
    let label_ids = checked_label_ids(body)?;
    // ion's LabelIds schema: an empty array removes all labels from the asset
    if label_ids.is_empty() {
        return remove_all(&state, &asset).await;
    }
    let owner_id = asset.owner_id.as_deref().unwrap_or_default();
    for label_id in &label_ids {
        owned_label(&state, owner_id, &label_id.to_string()).await?;
    }
    sqlx::query(
        "INSERT OR IGNORE INTO asset_labels (asset_id, label_id)
         SELECT ?, id FROM labels WHERE owner_id = ? AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(asset.id.to_string())
    .bind(owner_id)
    .bind(serde_json::json!(label_ids).to_string())
    .execute(&state.db.pool)
    .await
    .map_err(database_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn remove_from_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Result<AssetReader, StatusCode>,
    body: Result<Json<LabelIds>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = modifiable_asset(&state, caller, &id).await?;
    let label_ids = checked_label_ids(body)?;
    if label_ids.is_empty() {
        return remove_all(&state, &asset).await;
    }
    sqlx::query(
        "DELETE FROM asset_labels
         WHERE asset_id = ? AND label_id IN (SELECT value FROM json_each(?))",
    )
    .bind(asset.id.to_string())
    .bind(serde_json::json!(label_ids).to_string())
    .execute(&state.db.pool)
    .await
    .map_err(database_failed)?;
    Ok(StatusCode::NO_CONTENT)
}
