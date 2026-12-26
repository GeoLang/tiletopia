use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{IntoResponse, Json, Response},
    routing::{get, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::element_query::{ElementFilter, parse_filter};
use crate::element_store::{MaterialPart, MeasuredElement, has_element_column, measured_elements};
use crate::elements::{
    ElementReader, ReadableStore, element_error, newest_viewable_version, open_store_of_asset,
    permitted_asset, run_past_disconnect, server_failure, store_error, viewable_asset,
};
use crate::ion_compat::IonError;
use crate::model_versions::base_asset_id_of;
use crate::revit::refuse_converted;
use crate::{AppState, Asset, may_modify_asset, may_view_asset, users};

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
        .route(
            "/v1/assets/{id}/carbon-factors",
            put(put_carbon_factors)
                .layer(middleware::from_fn(users::require_editor))
                .get(carbon_factors),
        )
        .route("/v1/assets/{id}/groupings", get(list_groupings))
        .route(
            "/v1/assets/{id}/groupings/{grouping_id}/quantities",
            get(quantities),
        )
        .route(
            "/v1/assets/{id}/groupings/{grouping_id}/quantities.csv",
            get(quantities_csv),
        )
        .route(
            "/v1/assets/{id}/groupings/{grouping_id}/newest-quantities.csv",
            get(newest_quantities_csv),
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

pub(crate) fn check_name(what: &str, name: &str) -> Result<(), String> {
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
    Ok(Json(
        json!({ "baseAssetId": base_asset_id, "items": items }),
    ))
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

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ElementQuantities {
    elements: i64,
    elements_without_volume: i64,
    cubic_metres: f64,
    cubic_metres_with_factor: f64,
    kg_co2e: f64,
}

impl ElementQuantities {
    fn add(&mut self, element: &MeasuredElement, factors: &HashMap<String, f64>) {
        self.elements += 1;
        let Some(cubic_metres) = element.cubic_metres else {
            self.elements_without_volume += 1;
            return;
        };
        self.cubic_metres += cubic_metres;
        for part in material_shares(&element.materials) {
            let Some(factor) = part.factor(factors) else {
                continue;
            };
            let part_cubic_metres = cubic_metres * part.share.unwrap_or(1.0);
            self.cubic_metres_with_factor += part_cubic_metres;
            self.kg_co2e += part_cubic_metres * factor;
        }
    }
}

fn named_quantities(name: &str, quantities: &ElementQuantities) -> serde_json::Value {
    let mut body = json!(quantities);
    body["name"] = json!(name);
    body
}

struct GroupedModel {
    grouping: Grouping,
    factors: HashMap<String, f64>,
    filters: Vec<ElementFilter>,
    store: ReadableStore,
}

async fn open_grouped_model(
    state: &AppState,
    asset: &Asset,
    grouping_id: &str,
) -> Result<GroupedModel, IonError> {
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    let grouping = stored_grouping(state, base_asset_id, grouping_id).await?;
    let filters = filters_of(&grouping).map_err(grouping_refusal)?;
    let factors = stored_factors(state, base_asset_id)
        .await?
        .into_iter()
        .map(|factor| (factor.material, factor.kg_co2e_per_cubic_metre))
        .collect();
    let store = open_measured_store(state, asset).await?;
    Ok(GroupedModel {
        grouping,
        factors,
        filters,
        store,
    })
}

async fn open_measured_store(state: &AppState, asset: &Asset) -> Result<ReadableStore, IonError> {
    refuse_converted(asset, "its quantities are not measured")?;
    let id = asset.id.to_string();
    let mut store = open_store_of_asset(state, asset, &id).await?;
    if !has_element_column(&mut store.connection, "cubic_metres")
        .await
        .map_err(store_error)?
    {
        return Err(element_error(
            StatusCode::CONFLICT,
            "ELEMENT_STORE_OUTDATED",
            format!("asset {id} was tiled before volumes were stored: tile it again"),
        ));
    }
    Ok(store)
}

async fn read_measured_elements(
    store: ReadableStore,
    filters: Vec<ElementFilter>,
) -> Result<Vec<MeasuredElement>, IonError> {
    run_past_disconnect(store, move |mut connection| async move {
        measured_elements(&mut connection, &filters)
            .await
            .map_err(store_error)
    })
    .await
}

async fn quantities(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let GroupedModel {
        grouping,
        factors,
        filters,
        store,
    } = open_grouped_model(&state, &asset, &grouping_id).await?;
    let mut per_group = vec![ElementQuantities::default(); grouping.groups.len()];
    let mut not_grouped = ElementQuantities::default();
    for element in read_measured_elements(store, filters).await? {
        match element.filter_position {
            Some(position) => per_group[position].add(&element, &factors),
            None => not_grouped.add(&element, &factors),
        }
    }
    let groups: Vec<serde_json::Value> = grouping
        .groups
        .iter()
        .zip(&per_group)
        .map(|(group, quantities)| named_quantities(&group.name, quantities))
        .collect();
    Ok(Json(json!({
        "name": grouping.name,
        "groups": groups,
        "notGrouped": not_grouped,
        "hasCarbonFactors": !factors.is_empty(),
    })))
}

const CSV_HEADER: &str =
    "element_id,name,class,storey,group,material,material_share,volume_m3,kg_co2e\r\n";

fn push_csv_row(csv: &mut String, fields: [&str; 9]) {
    for (position, field) in fields.into_iter().enumerate() {
        if position > 0 {
            csv.push(',');
        }
        if field.contains(['"', ',', '\r', '\n']) {
            csv.push('"');
            csv.push_str(&field.replace('"', "\"\""));
            csv.push('"');
        } else {
            csv.push_str(field);
        }
    }
    csv.push_str("\r\n");
}

struct MaterialShare {
    material: String,
    share: Option<f64>,
}

impl MaterialShare {
    fn factor(&self, factors: &HashMap<String, f64>) -> Option<f64> {
        self.share
            .and_then(|_| factors.get(&self.material).copied())
    }
}

fn material_shares(materials: &BTreeMap<u32, MaterialPart>) -> Vec<MaterialShare> {
    let parts: Vec<&MaterialPart> = materials.values().collect();
    let shares_by = |size_of: fn(&&MaterialPart) -> Option<f64>| -> Option<Vec<f64>> {
        let sizes: Vec<f64> = parts.iter().map(size_of).collect::<Option<_>>()?;
        let total: f64 = sizes.iter().sum();
        let is_usable = total > 0.0 && sizes.iter().all(|size| *size >= 0.0);
        is_usable.then(|| sizes.iter().map(|size| size / total).collect())
    };
    let shares = match parts.len() {
        0 | 1 => Some(vec![1.0]),
        _ => shares_by(|part| part.thickness).or_else(|| shares_by(|part| part.fraction)),
    };
    let mut names: Vec<String> = parts
        .into_iter()
        .map(|part| part.name.clone().unwrap_or_default())
        .collect();
    if names.is_empty() {
        names.push(String::new());
    }
    match shares {
        Some(shares) => names
            .into_iter()
            .zip(shares)
            .map(|(material, share)| MaterialShare {
                material,
                share: Some(share),
            })
            .collect(),
        None => vec![MaterialShare {
            material: names.join("; "),
            share: None,
        }],
    }
}

fn push_element(
    csv: &mut String,
    group: &str,
    element: &MeasuredElement,
    factors: &HashMap<String, f64>,
) {
    let number_text = |number: Option<f64>| number.map(|number| number.to_string());
    for part in material_shares(&element.materials) {
        let cubic_metres = element
            .cubic_metres
            .map(|cubic_metres| cubic_metres * part.share.unwrap_or(1.0));
        let kg_co2e = cubic_metres
            .zip(part.factor(factors))
            .map(|(cubic_metres, factor)| cubic_metres * factor);
        push_csv_row(
            csv,
            [
                &element.global_id,
                element.name.as_deref().unwrap_or_default(),
                &element.class,
                element.storey.as_deref().unwrap_or_default(),
                group,
                &part.material,
                &number_text(part.share).unwrap_or_default(),
                &number_text(cubic_metres).unwrap_or_default(),
                &number_text(kg_co2e).unwrap_or_default(),
            ],
        );
    }
}

async fn quantities_csv(
    State(state): State<Arc<AppState>>,
    Path((id, grouping_id)): Path<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Response, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    csv_of_asset(&state, &asset, &grouping_id).await
}

async fn newest_quantities_csv(
    State(state): State<Arc<AppState>>,
    Path((base_asset_id, grouping_id)): Path<(Uuid, String)>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Response, IonError> {
    let asset = newest_viewable_version(&state, reader, base_asset_id).await?;
    csv_of_asset(&state, &asset, &grouping_id).await
}

async fn csv_of_asset(
    state: &AppState,
    asset: &Asset,
    grouping_id: &str,
) -> Result<Response, IonError> {
    let GroupedModel {
        grouping,
        factors,
        filters,
        store,
    } = open_grouped_model(state, asset, grouping_id).await?;
    let mut csv = CSV_HEADER.to_string();
    for element in read_measured_elements(store, filters).await? {
        let group = element
            .filter_position
            .map_or("Not grouped", |position| &grouping.groups[position].name);
        push_element(&mut csv, group, &element, &factors);
    }
    Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], csv).into_response())
}

const MOST_CARBON_FACTORS: usize = 5000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CarbonFactor {
    material: String,
    kg_co2e_per_cubic_metre: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CarbonFactors {
    factors: Vec<CarbonFactor>,
}

fn check_factors(factors: &[CarbonFactor]) -> Result<(), String> {
    if factors.len() > MOST_CARBON_FACTORS {
        return Err(format!(
            "a model has up to {MOST_CARBON_FACTORS} carbon factors"
        ));
    }
    let mut materials = HashSet::new();
    for factor in factors {
        if factor.material.trim().is_empty() {
            return Err("a carbon factor needs a material name".to_string());
        }
        if !materials.insert(&factor.material) {
            return Err(format!("two factors are for {:?}", factor.material));
        }
    }
    Ok(())
}

async fn stored_factors(
    state: &AppState,
    base_asset_id: Uuid,
) -> Result<Vec<CarbonFactor>, IonError> {
    let text: Option<String> =
        sqlx::query_scalar("SELECT factors FROM carbon_factors WHERE base_asset_id = ?")
            .bind(base_asset_id.to_string())
            .fetch_optional(&state.db.pool)
            .await
            .map_err(read_failure)?;
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&text).map_err(|error| read_failure(sqlx::Error::Decode(Box::new(error))))
}

async fn carbon_factors(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_view_asset).await?;
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    let factors = stored_factors(&state, base_asset_id).await?;
    let store = open_measured_store(&state, &asset).await?;
    let mut cubic_metres_by_material: BTreeMap<String, f64> = BTreeMap::new();
    for element in read_measured_elements(store, Vec::new()).await? {
        for part in material_shares(&element.materials) {
            let (Some(share), false) = (part.share, part.material.is_empty()) else {
                continue;
            };
            *cubic_metres_by_material.entry(part.material).or_default() +=
                element.cubic_metres.unwrap_or_default() * share;
        }
    }
    let materials: Vec<serde_json::Value> = cubic_metres_by_material
        .into_iter()
        .map(
            |(material, cubic_metres)| json!({ "material": material, "cubicMetres": cubic_metres }),
        )
        .collect();
    Ok(Json(json!({ "factors": factors, "materials": materials })))
}

async fn put_carbon_factors(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<CarbonFactors>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let refusal =
        |message: String| element_error(StatusCode::BAD_REQUEST, "INVALID_CARBON_FACTORS", message);
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let Json(CarbonFactors { factors }) =
        body.map_err(|rejection| refusal(rejection.body_text()))?;
    check_factors(&factors).map_err(refusal)?;
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    sqlx::query(
        "INSERT INTO carbon_factors (base_asset_id, factors) VALUES (?, ?) \
         ON CONFLICT (base_asset_id) DO UPDATE SET factors = excluded.factors",
    )
    .bind(base_asset_id.to_string())
    .bind(json!(factors).to_string())
    .execute(&state.db.pool)
    .await
    .map_err(|error| server_failure("the carbon factors could not be written", error))?;
    Ok(StatusCode::NO_CONTENT)
}
