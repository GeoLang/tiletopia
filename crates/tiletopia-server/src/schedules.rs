use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection};
use axum::{
    Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::Json,
    routing::{get, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::element_query::{ElementFilter, parse_filter};
use crate::element_store::{elements_with_property, shaped_elements};
use crate::elements::{
    ElementReader, element_error, open_store_of_asset, permitted_asset, run_past_disconnect,
    server_failure, store_error, viewable_asset,
};
use crate::groupings::check_name;
use crate::ion_compat::IonError;
use crate::saved_on::{SavedOn, TableNames};
use crate::schedule_files::{ScheduleTask, read_schedule};
use crate::{AppState, Asset, may_modify_asset, users};

pub(crate) const MOST_SCHEDULE_BYTES: usize = 50 * 1024 * 1024;
const MOST_LINK_FILTERS: usize = 100;
const MOST_LINK_CHARACTERS: usize = 65_536;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TaskFilter {
    task_id: String,
    filter: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct ScheduleLinks {
    task_code_property: Option<String>,
    filters: Vec<TaskFilter>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScheduleUpload {
    pub(crate) file_name: String,
}

pub fn schedule_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/v1/assets/{id}/schedule",
            put(put_schedule)
                .delete(delete_schedule)
                .layer(DefaultBodyLimit::max(MOST_SCHEDULE_BYTES))
                .layer(middleware::from_fn(users::require_editor))
                .get(schedule),
        )
        .route(
            "/v1/assets/{id}/schedule/links",
            put(put_links).layer(middleware::from_fn(users::require_editor)),
        )
        .route("/v1/assets/{id}/schedule/elements", get(linked_elements))
}

fn schedule_refusal(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "INVALID_SCHEDULE", message)
}

fn links_refusal(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "INVALID_SCHEDULE_LINKS", message)
}

fn no_schedule() -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "SCHEDULE_NOT_FOUND",
        "no schedule is saved here",
    )
}

fn read_failure(error: sqlx::Error) -> IonError {
    server_failure("the schedule could not be read", error)
}

fn write_failure(error: sqlx::Error) -> IonError {
    server_failure("the schedule could not be written", error)
}

fn undecodable(error: serde_json::Error) -> IonError {
    read_failure(sqlx::Error::Decode(Box::new(error)))
}

fn filters_of(links: &ScheduleLinks) -> Result<Vec<ElementFilter>, String> {
    links
        .filters
        .iter()
        .map(|link| {
            parse_filter(&link.filter.to_string())
                .map_err(|message| format!("the filter of task {:?}: {message}", link.task_id))
        })
        .collect()
}

fn check_links(links: &ScheduleLinks) -> Result<(), String> {
    if let Some(property) = &links.task_code_property {
        check_name("the task code property", property)?;
    }
    if links.filters.len() > MOST_LINK_FILTERS {
        return Err(format!("a schedule has up to {MOST_LINK_FILTERS} filters"));
    }
    filters_of(links).map(drop)
}

const SCHEDULE_TABLES: TableNames = TableNames {
    of_models: "schedules",
    of_combined_models: "combined_schedules",
};
const LINK_TABLES: TableNames = TableNames {
    of_models: "schedule_links",
    of_combined_models: "combined_schedule_links",
};

async fn stored_tasks(
    state: &AppState,
    owner: SavedOn,
) -> Result<Option<(String, Vec<ScheduleTask>)>, IonError> {
    let (table, id_column) = (owner.table(SCHEDULE_TABLES), owner.id_column());
    let row: Option<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT file_name, tasks FROM {table} WHERE {id_column} = ?"
    )))
    .bind(owner.id())
    .fetch_optional(&state.db.pool)
    .await
    .map_err(read_failure)?;
    row.map(|(file_name, tasks)| {
        let tasks = serde_json::from_str(&tasks).map_err(undecodable)?;
        Ok((file_name, tasks))
    })
    .transpose()
}

async fn stored_links(state: &AppState, owner: SavedOn) -> Result<ScheduleLinks, IonError> {
    let (table, id_column) = (owner.table(LINK_TABLES), owner.id_column());
    let text: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT links FROM {table} WHERE {id_column} = ?"
    )))
    .bind(owner.id())
    .fetch_optional(&state.db.pool)
    .await
    .map_err(read_failure)?;
    match text {
        Some(text) => serde_json::from_str(&text).map_err(undecodable),
        None => Ok(ScheduleLinks::default()),
    }
}

async fn owner_of_asset(state: &AppState, asset: &Asset) -> Result<SavedOn, IonError> {
    SavedOn::model_of(state, asset).await.map_err(read_failure)
}

pub(crate) async fn saved_schedule(
    state: &AppState,
    owner: SavedOn,
) -> Result<Json<serde_json::Value>, IonError> {
    let schedule = stored_tasks(state, owner)
        .await?
        .map(|(file_name, tasks)| json!({ "fileName": file_name, "tasks": tasks }));
    let links = stored_links(state, owner).await?;
    Ok(Json(json!({ "schedule": schedule, "links": links })))
}

async fn schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let owner = owner_of_asset(&state, &asset).await?;
    saved_schedule(&state, owner).await
}

pub(crate) async fn save_schedule(
    state: &AppState,
    owner: SavedOn,
    file_name: &str,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, IonError> {
    check_name("the schedule file", file_name).map_err(schedule_refusal)?;
    let file = body.map_err(|rejection| {
        element_error(
            rejection.status(),
            "INVALID_SCHEDULE",
            rejection.body_text(),
        )
    })?;
    let tasks = tokio::task::spawn_blocking(move || read_schedule(&file))
        .await
        .map_err(|error| server_failure("the schedule reader failed", error))?
        .map_err(schedule_refusal)?;
    let (table, id_column) = (owner.table(SCHEDULE_TABLES), owner.id_column());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} ({id_column}, file_name, tasks) VALUES (?, ?, ?) \
         ON CONFLICT ({id_column}) DO UPDATE SET file_name = excluded.file_name, tasks = excluded.tasks"
    )))
    .bind(owner.id())
    .bind(file_name)
    .bind(json!(tasks).to_string())
    .execute(&state.db.pool)
    .await
    .map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(ScheduleUpload { file_name }): Query<ScheduleUpload>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let owner = owner_of_asset(&state, &asset).await?;
    save_schedule(&state, owner, &file_name, body).await
}

pub(crate) async fn remove_schedule(
    state: &AppState,
    owner: SavedOn,
) -> Result<StatusCode, IonError> {
    let (table, id_column) = (owner.table(SCHEDULE_TABLES), owner.id_column());
    let deleted = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM {table} WHERE {id_column} = ?"
    )))
    .bind(owner.id())
    .execute(&state.db.pool)
    .await
    .map_err(write_failure)?
    .rows_affected();
    if deleted == 0 {
        return Err(no_schedule());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let owner = owner_of_asset(&state, &asset).await?;
    remove_schedule(&state, owner).await
}

pub(crate) async fn save_links(
    state: &AppState,
    owner: SavedOn,
    body: Result<Json<ScheduleLinks>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let Json(links) = body.map_err(|rejection| links_refusal(rejection.body_text()))?;
    check_links(&links).map_err(links_refusal)?;
    let text = json!(links).to_string();
    if text.chars().count() > MOST_LINK_CHARACTERS {
        return Err(links_refusal(format!(
            "the links have more than {MOST_LINK_CHARACTERS} characters"
        )));
    }
    let (table, id_column) = (owner.table(LINK_TABLES), owner.id_column());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO {table} ({id_column}, links) VALUES (?, ?) \
         ON CONFLICT ({id_column}) DO UPDATE SET links = excluded.links"
    )))
    .bind(owner.id())
    .bind(text)
    .execute(&state.db.pool)
    .await
    .map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_links(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<ScheduleLinks>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let owner = owner_of_asset(&state, &asset).await?;
    save_links(&state, owner, body).await
}

pub(crate) struct LinkedSchedule {
    tasks: Vec<ScheduleTask>,
    links: ScheduleLinks,
    filters: Vec<ElementFilter>,
}

pub(crate) async fn stored_linked_schedule(
    state: &AppState,
    owner: SavedOn,
) -> Result<LinkedSchedule, IonError> {
    let (_, tasks) = stored_tasks(state, owner).await?.ok_or_else(no_schedule)?;
    let links = stored_links(state, owner).await?;
    let filters = filters_of(&links).map_err(links_refusal)?;
    Ok(LinkedSchedule {
        tasks,
        links,
        filters,
    })
}

impl LinkedSchedule {
    pub(crate) fn tasks_without_elements(&self, linked: &[&LinkedElements]) -> Vec<&str> {
        self.tasks
            .iter()
            .map(|task| task.id.as_str())
            .filter(|id| {
                linked
                    .iter()
                    .all(|elements| !elements.elements_by_task.contains_key(*id))
            })
            .collect()
    }

    pub(crate) fn missing_task_ids(&self) -> Vec<&str> {
        let known: HashSet<&str> = self.tasks.iter().map(|task| task.id.as_str()).collect();
        let missing: BTreeSet<&str> = self
            .links
            .filters
            .iter()
            .map(|link| link.task_id.as_str())
            // new schedules can lack a task that a filter was made for
            .filter(|id| !known.contains(id))
            .collect();
        missing.into_iter().collect()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LinkedElements {
    elements_by_task: BTreeMap<String, Vec<String>>,
    elements_without_task: Vec<String>,
}

pub(crate) async fn link_elements(
    state: &AppState,
    asset: &Asset,
    schedule: &LinkedSchedule,
) -> Result<LinkedElements, IonError> {
    let property = schedule.links.task_code_property.clone();
    let filters = schedule.filters.clone();
    let store = open_store_of_asset(state, asset, &asset.id.to_string()).await?;
    let (elements, codes, filtered) =
        run_past_disconnect(store, move |mut connection| async move {
            let elements = shaped_elements(&mut connection, None)
                .await
                .map_err(store_error)?;
            let codes = match property {
                Some(property) => elements_with_property(&mut connection, &property)
                    .await
                    .map_err(store_error)?,
                None => Vec::new(),
            };
            let mut filtered = Vec::with_capacity(filters.len());
            for filter in &filters {
                filtered.push(
                    shaped_elements(&mut connection, Some(filter))
                        .await
                        .map_err(store_error)?,
                );
            }
            Ok((elements, codes, filtered))
        })
        .await?;

    let mut ids_by_code: HashMap<String, Vec<String>> = HashMap::new();
    for element in codes {
        ids_by_code
            .entry(element.value)
            .or_default()
            .push(element.id);
    }
    let mut ids_by_task: HashMap<&str, Vec<String>> = HashMap::new();
    for (link, elements) in schedule.links.filters.iter().zip(filtered) {
        ids_by_task
            .entry(&link.task_id)
            .or_default()
            .extend(elements.into_iter().map(|element| element.id));
    }

    let mut linked: HashSet<String> = HashSet::new();
    let mut elements_by_task = BTreeMap::new();
    for task in &schedule.tasks {
        let mut ids = ids_by_code.get(&task.code).cloned().unwrap_or_default();
        ids.extend(ids_by_task.remove(task.id.as_str()).unwrap_or_default());
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            continue;
        }
        linked.extend(ids.iter().cloned());
        elements_by_task.insert(task.id.clone(), ids);
    }
    let elements_without_task = elements
        .into_iter()
        .map(|element| element.id)
        .filter(|id| !linked.contains(id))
        .collect();
    Ok(LinkedElements {
        elements_by_task,
        elements_without_task,
    })
}

async fn linked_elements(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let owner = owner_of_asset(&state, &asset).await?;
    let schedule = stored_linked_schedule(&state, owner).await?;
    let linked = link_elements(&state, &asset, &schedule).await?;
    let mut body = json!(linked);
    body["tasksWithoutElements"] = json!(schedule.tasks_without_elements(&[&linked]));
    body["missingTaskIds"] = json!(schedule.missing_task_ids());
    Ok(Json(body))
}
