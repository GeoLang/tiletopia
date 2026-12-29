use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{Json, Response},
    routing::{get, put},
};
use serde_json::json;
use uuid::Uuid;

use crate::combined_models::{not_found, read_failure};
use crate::elements::{ElementReader, newest_viewable_version, unauthorized};
use crate::groupings::{
    CSV_HEADER, Grouping, GroupingOwner, csv_response, push_csv_row, push_rows_of_asset,
    quantities_of_asset, remove_grouping, save_grouping, saved_groupings, stored_grouping,
};
use crate::ion_compat::{AssetReader, IonError};
use crate::{AppState, may_modify_asset, may_view_asset, users};

pub fn combined_quantity_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/combined-models/{id}/groupings",
            get(list_groupings),
        )
        .route(
            "/api/v1/combined-models/{id}/groupings/{grouping_id}",
            put(put_grouping)
                .delete(delete_grouping)
                .layer(middleware::from_fn(users::require_editor)),
        )
        .route(
            "/api/v1/combined-models/{id}/groupings/{grouping_id}/quantities",
            get(quantities),
        )
        .route(
            "/api/v1/combined-models/{id}/groupings/{grouping_id}/quantities.csv",
            get(quantities_csv),
        )
}

async fn permitted_combined_model(
    state: &AppState,
    id: Uuid,
    permits: impl Fn(&str) -> bool,
) -> Result<GroupingOwner, IonError> {
    let owner_id: Option<String> =
        sqlx::query_scalar("SELECT owner_id FROM combined_models WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&state.db.pool)
            .await
            .map_err(read_failure)?;
    owner_id
        .filter(|owner_id| permits(owner_id))
        .map(|_| GroupingOwner::CombinedModel { id })
        .ok_or_else(|| not_found(id))
}

async fn list_groupings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, IonError> {
    let claims = users::claims_from_headers(&headers).map_err(unauthorized)?;
    let permits = |owner_id: &str| may_view_asset(&claims, Some(owner_id));
    let owner = permitted_combined_model(&state, id, permits).await?;
    let items = saved_groupings(&state, owner).await?;
    Ok(Json(json!({ "items": items })))
}

async fn put_grouping(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(Uuid, String)>,
    headers: HeaderMap,
    body: Result<Json<Grouping>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let claims = users::claims_from_headers(&headers).map_err(unauthorized)?;
    let permits = |owner_id: &str| may_modify_asset(&claims, Some(owner_id));
    let owner = permitted_combined_model(&state, id, permits).await?;
    save_grouping(&state, owner, &grouping_id, body).await
}

async fn delete_grouping(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(Uuid, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let claims = users::claims_from_headers(&headers).map_err(unauthorized)?;
    let permits = |owner_id: &str| may_modify_asset(&claims, Some(owner_id));
    let owner = permitted_combined_model(&state, id, permits).await?;
    remove_grouping(&state, owner, &grouping_id).await
}

struct CombinedGrouping {
    grouping: Grouping,
    base_asset_ids: Vec<Uuid>,
    reader: ElementReader,
}

async fn open_combined_grouping(
    state: &AppState,
    id: Uuid,
    grouping_id: &str,
    reader: Result<AssetReader, StatusCode>,
) -> Result<CombinedGrouping, IonError> {
    let reader = reader.map_err(unauthorized)?;
    let permits = |owner_id: &str| reader.may_view_made_of(owner_id, &[]);
    let owner = permitted_combined_model(state, id, permits).await?;
    let grouping = stored_grouping(state, owner, grouping_id).await?;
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
    Ok(CombinedGrouping {
        grouping,
        base_asset_ids,
        reader: ElementReader::Caller(reader),
    })
}

fn message_of_refusal((status, Json(body)): IonError) -> Result<String, IonError> {
    match body["message"].as_str() {
        Some(message) if status.is_client_error() => Ok(message.to_string()),
        _ => Err((status, Json(body))),
    }
}

async fn quantities(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(Uuid, String)>,
    reader: Result<AssetReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let combined = open_combined_grouping(&state, id, &grouping_id, reader).await?;
    let mut models = Vec::with_capacity(combined.base_asset_ids.len());
    for base_asset_id in combined.base_asset_ids {
        let mut name = None;
        let measured = async {
            let asset = newest_viewable_version(&state, &combined.reader, base_asset_id).await?;
            name = Some(asset.name.clone());
            quantities_of_asset(&state, &asset, &combined.grouping).await
        }
        .await;
        let (quantities, not_measured_because) = match measured {
            Ok(quantities) => (Some(quantities), None),
            Err(error) => (None, Some(message_of_refusal(error)?)),
        };
        models.push(json!({
            "baseAssetId": base_asset_id,
            "name": name,
            "quantities": quantities,
            "notMeasuredBecause": not_measured_because,
        }));
    }
    Ok(Json(json!({ "models": models })))
}

async fn quantities_csv(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(Uuid, String)>,
    reader: Result<AssetReader, StatusCode>,
) -> Result<Response, IonError> {
    let combined = open_combined_grouping(&state, id, &grouping_id, reader).await?;
    let mut csv = format!("model,model_id,{CSV_HEADER}");
    for base_asset_id in combined.base_asset_ids {
        let model_id = base_asset_id.to_string();
        let mut name = String::new();
        let measured = async {
            let asset = newest_viewable_version(&state, &combined.reader, base_asset_id).await?;
            name.clone_from(&asset.name);
            let leading_fields = [asset.name.as_str(), &model_id];
            push_rows_of_asset(
                &state,
                &asset,
                &combined.grouping,
                &leading_fields,
                &mut csv,
            )
            .await
        }
        .await;
        if let Err(error) = measured {
            message_of_refusal(error)?;
            push_csv_row(
                &mut csv,
                [
                    &name,
                    &model_id,
                    "",
                    "",
                    "",
                    "",
                    "Not measured",
                    "",
                    "",
                    "",
                    "",
                ],
            );
        }
    }
    Ok(csv_response(csv))
}
