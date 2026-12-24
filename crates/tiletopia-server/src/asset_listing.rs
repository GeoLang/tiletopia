use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Json};
use serde::Deserialize;

use crate::api_keys::Scope;
use crate::asset_details::MOST_ATTRIBUTION_CHARS;
use crate::ion_account::{
    ItemList, Page, QueryParameters, bad_request, database_failed, parsed_body,
};
use crate::ion_compat::{
    AssetReader, IonError, ion_error, ion_status, map_asset_type, resolve_asset, to_ion_asset,
};
use crate::labels::{Label, labels_by_asset};
use crate::{AppState, Asset};

const STATUSES: [&str; 6] = [
    "AWAITING_FILES",
    "NOT_STARTED",
    "IN_PROGRESS",
    "COMPLETE",
    "ERROR",
    "DATA_ERROR",
];
const TYPES: [&str; 7] = [
    "3DTILES", "GLTF", "IMAGERY", "TERRAIN", "KML", "CZML", "GEOJSON",
];
const MAX_NAME_CHARS: usize = 255;
const MAX_DESCRIPTION_CHARS: usize = 20_000;

struct ListedAsset {
    asset: Asset,
    ion_id: i64,
    attribution: String,
    status: String,
    ion_type: String,
    awaiting_files: bool,
    creator: String,
    labels: Vec<Label>,
}

impl ListedAsset {
    fn has_keyword(&self, keyword: &str) -> bool {
        self.asset.name.to_lowercase().contains(keyword)
            || self.asset.description.to_lowercase().contains(keyword)
            || self.attribution.to_lowercase().contains(keyword)
            || self
                .labels
                .iter()
                .any(|label| label.name.to_lowercase().contains(keyword))
    }
}

type AssetOrder = fn(&ListedAsset, &ListedAsset) -> Ordering;

fn asset_order(sort_by: Option<&str>) -> Result<AssetOrder, IonError> {
    Ok(match sort_by {
        None | Some("ID" | "id") => |a, b| a.ion_id.cmp(&b.ion_id),
        Some("NAME") => |a, b| {
            a.asset
                .name
                .to_lowercase()
                .cmp(&b.asset.name.to_lowercase())
        },
        Some("DESCRIPTION") => |a, b| a.asset.description.cmp(&b.asset.description),
        Some("BYTES") => |a, b| a.asset.size_bytes.cmp(&b.asset.size_bytes),
        Some("TYPE") => |a, b| a.ion_type.cmp(&b.ion_type),
        Some("STATUS") => |a, b| a.status.cmp(&b.status),
        Some("DATE_ADDED") => |a, b| a.asset.created_at.cmp(&b.asset.created_at),
        Some("CREATOR") => |a, b| a.creator.cmp(&b.creator),
        Some(other) => {
            return Err(bad_request(format!(
                "sortBy {other}: accepted values are ID, NAME, DESCRIPTION, BYTES, TYPE, STATUS, DATE_ADDED and CREATOR"
            )));
        }
    })
}

fn accepted<'a>(
    parameters: &'a QueryParameters,
    name: &str,
    accepted: &[&str],
) -> Result<Vec<&'a str>, IonError> {
    let values: Vec<&str> = parameters.all(name).collect();
    match values.iter().find(|value| !accepted.contains(value)) {
        None => Ok(values),
        Some(other) => Err(bad_request(format!(
            "{name} {other}: accepted values are {}",
            accepted.join(", ")
        ))),
    }
}

fn may_list(reader: &AssetReader, asset: &Asset, ion_id: i64) -> bool {
    let lists_nothing = match reader {
        AssetReader::User(_) => false,
        // assets:limited-list alone lists the assets the token names
        AssetReader::Key(caller) => {
            let grant = &caller.key.grant;
            !grant.allows(Scope::AssetsList) && grant.asset_ids.is_none()
        }
    };
    !lists_nothing && reader.may_view(asset, ion_id)
}

pub(crate) async fn list_assets(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    reader: Result<AssetReader, StatusCode>,
) -> Result<impl IntoResponse, IonError> {
    let reader = reader.map_err(|status| ion_error(status, "no valid token"))?;
    let parameters = QueryParameters::from_uri(&uri)?;
    let page = Page::requested(&parameters)?;
    let order = asset_order(parameters.one("sortBy"))?;
    let descending = parameters.descending()?;
    let statuses = accepted(&parameters, "status", &STATUSES)?;
    let types = accepted(&parameters, "type", &TYPES)?;
    let keywords = parameters.keywords();
    let label_ids = parameters
        .all("labelId")
        .map(|raw| {
            raw.parse::<i64>()
                .map_err(|_| bad_request(format!("labelId {raw} is not a label id")))
        })
        .collect::<Result<Vec<i64>, IonError>>()?;

    let db = &state.db;
    let assets = db
        .list_assets_with_ion_ids()
        .await
        .map_err(database_failed)?;
    let awaiting_files = db
        .asset_ids_awaiting_files()
        .await
        .map_err(database_failed)?;
    let running_job_progress = db.running_job_progress().await.map_err(database_failed)?;
    let mut labels = labels_by_asset(db).await.map_err(database_failed)?;
    let mut attributions = db.asset_attributions().await.map_err(database_failed)?;
    let creators: HashMap<String, String> = db
        .list_users()
        .await
        .map_err(database_failed)?
        .into_iter()
        .map(|user| (user.id.to_string(), user.name))
        .collect();

    let mut listed: Vec<ListedAsset> = assets
        .into_iter()
        .filter(|(asset, ion_id)| may_list(&reader, asset, *ion_id))
        .map(|(asset, ion_id)| {
            let awaiting_files = awaiting_files.contains(&asset.id);
            let creator = asset.owner_id.as_ref().and_then(|id| creators.get(id));
            ListedAsset {
                status: ion_status(&asset.status, awaiting_files),
                ion_type: map_asset_type(&asset.asset_type),
                creator: creator.cloned().unwrap_or_default(),
                labels: labels.remove(&asset.id).unwrap_or_default(),
                attribution: attributions.remove(&asset.id).unwrap_or_default(),
                awaiting_files,
                ion_id,
                asset,
            }
        })
        .filter(|listed| statuses.is_empty() || statuses.contains(&listed.status.as_str()))
        .filter(|listed| types.is_empty() || types.contains(&listed.ion_type.as_str()))
        .filter(|listed| {
            label_ids.is_empty()
                || listed
                    .labels
                    .iter()
                    .any(|label| label_ids.contains(&label.id))
        })
        .filter(|listed| keywords.iter().all(|keyword| listed.has_keyword(keyword)))
        .collect();
    listed.sort_by(|a, b| {
        let ordering = order(a, b).then(a.ion_id.cmp(&b.ion_id));
        if descending {
            ordering.reverse()
        } else {
            ordering
        }
    });

    let (listed, has_next) = page.of(listed);
    let items = listed
        .into_iter()
        .map(|listed| {
            to_ion_asset(
                &listed.asset,
                listed.ion_id,
                listed.attribution,
                listed.awaiting_files,
                running_job_progress.get(&listed.asset.id).copied(),
                listed.labels,
            )
        })
        .collect();
    Ok((
        page.links(&state, uri.path(), &parameters, has_next),
        Json(ItemList { items }),
    ))
}

pub(crate) async fn modifiable_asset(
    state: &AppState,
    caller: Result<AssetReader, StatusCode>,
    id: &str,
) -> Result<(Asset, AssetReader), IonError> {
    let caller = caller.map_err(|status| ion_error(status, "no valid token"))?;
    let (asset, _) = resolve_asset(state, id)
        .await
        .map_err(database_failed)?
        .filter(|(asset, ion_id)| caller.may_modify(asset, *ion_id))
        .ok_or_else(|| ion_error(StatusCode::NOT_FOUND, format!("no asset {id}")))?;
    Ok((asset, caller))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetChange {
    name: Option<String>,
    description: Option<String>,
    attribution: Option<String>,
}

pub(crate) async fn change_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Result<AssetReader, StatusCode>,
    body: Result<Json<AssetChange>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = modifiable_asset(&state, caller, &id).await?;
    let change = parsed_body(body)?;
    let too_long = |text: &Option<String>, most: usize| {
        text.as_ref()
            .is_some_and(|text| text.chars().count() > most)
    };
    if change
        .name
        .as_ref()
        .is_some_and(|name| name.trim().is_empty())
        || too_long(&change.name, MAX_NAME_CHARS)
    {
        return Err(bad_request(format!(
            "name takes 1 to {MAX_NAME_CHARS} characters"
        )));
    }
    if too_long(&change.description, MAX_DESCRIPTION_CHARS) {
        return Err(bad_request(format!(
            "description takes {MAX_DESCRIPTION_CHARS} characters at most"
        )));
    }
    if too_long(&change.attribution, MOST_ATTRIBUTION_CHARS) {
        return Err(bad_request(format!(
            "attribution takes {MOST_ATTRIBUTION_CHARS} characters at most"
        )));
    }
    // a tiling job writes the other columns of this row while it runs
    sqlx::query(
        "UPDATE assets SET name = COALESCE(?, name), description = COALESCE(?, description), attribution = COALESCE(?, attribution) WHERE id = ?",
    )
    .bind(change.name)
    .bind(change.description)
    .bind(change.attribution)
    .bind(asset.id.to_string())
    .execute(&state.db.pool)
    .await
    .map_err(database_failed)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn delete_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    caller: Result<AssetReader, StatusCode>,
) -> Result<StatusCode, IonError> {
    let (asset, caller) = modifiable_asset(&state, caller, &id).await?;
    crate::remove_asset(&state, &asset, &caller.claims().sub)
        .await
        .map_err(|status| ion_error(status, "deleting the asset failed"))
}
