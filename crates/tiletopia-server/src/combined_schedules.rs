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
use serde_json::json;
use uuid::Uuid;

use crate::combined_models::{message_of_refusal, open_combined_model, permitted_combined_model};
use crate::elements::{ElementReader, newest_viewable_version, unauthorized};
use crate::ion_compat::IonError;
use crate::saved_on::SavedOn;
use crate::schedules::{
    MOST_SCHEDULE_BYTES, ScheduleLinks, ScheduleUpload, link_elements, remove_schedule, save_links,
    save_schedule, saved_schedule, stored_linked_schedule,
};
use crate::{AppState, may_modify_asset, users};

pub fn combined_schedule_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/combined-models/{id}/schedule",
            put(put_schedule)
                .delete(delete_schedule)
                .layer(DefaultBodyLimit::max(MOST_SCHEDULE_BYTES))
                .layer(middleware::from_fn(users::require_editor))
                .get(schedule),
        )
        .route(
            "/api/v1/combined-models/{id}/schedule/links",
            put(put_links).layer(middleware::from_fn(users::require_editor)),
        )
        .route(
            "/api/v1/combined-models/{id}/schedule/elements",
            get(linked_elements),
        )
}

async fn changeable(state: &AppState, headers: &HeaderMap, id: Uuid) -> Result<SavedOn, IonError> {
    let claims = users::claims_from_headers(headers).map_err(unauthorized)?;
    let permits = |owner_id: &str| may_modify_asset(&claims, Some(owner_id));
    permitted_combined_model(state, id, permits).await
}

async fn schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let (owner, _) = open_combined_model(&state, id, reader).await?;
    saved_schedule(&state, owner).await
}

async fn put_schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    Query(ScheduleUpload { file_name }): Query<ScheduleUpload>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<StatusCode, IonError> {
    let owner = changeable(&state, &headers, id).await?;
    save_schedule(&state, owner, &file_name, body).await
}

async fn delete_schedule(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let owner = changeable(&state, &headers, id).await?;
    remove_schedule(&state, owner).await
}

async fn put_links(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    body: Result<Json<ScheduleLinks>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let owner = changeable(&state, &headers, id).await?;
    save_links(&state, owner, body).await
}

async fn linked_elements(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let (owner, members) = open_combined_model(&state, id, reader).await?;
    let schedule = stored_linked_schedule(&state, owner).await?;
    let mut models = Vec::with_capacity(members.base_asset_ids.len());
    let mut linked_by_model = Vec::with_capacity(members.base_asset_ids.len());
    for base_asset_id in members.base_asset_ids {
        let mut asset_id = None;
        let mut name = None;
        let linked = async {
            let asset = newest_viewable_version(&state, &members.reader, base_asset_id).await?;
            asset_id = Some(asset.id);
            name = Some(asset.name.clone());
            link_elements(&state, &asset, &schedule).await
        }
        .await;
        let (linked, not_linked_because) = match linked {
            Ok(linked) => (Some(linked), None),
            Err(error) => (None, Some(message_of_refusal(error)?)),
        };
        models.push(json!({
            "baseAssetId": base_asset_id,
            "assetId": asset_id,
            "name": name,
            "linked": linked,
            "notLinkedBecause": not_linked_because,
        }));
        linked_by_model.extend(linked);
    }
    let every_linked: Vec<_> = linked_by_model.iter().collect();
    Ok(Json(json!({
        "models": models,
        "tasksWithoutElements": schedule.tasks_without_elements(&every_linked),
        "missingTaskIds": schedule.missing_task_ids(),
    })))
}
