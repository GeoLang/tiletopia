use axum::{
    Router,
    extract::{FromRequestParts, OriginalUri, Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    middleware,
    response::{IntoResponse, Json, Response},
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::json;
use sqlx::SqliteConnection;
use std::sync::Arc;
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use crate::auth::LinkedElementRead;
use crate::converted_models::ConvertedFrom;
use crate::converted_models::refuse_converted;
use crate::dxf_export::mesh_source;
use crate::edits::{lock_asset_for_edit, replace_file};
use crate::element_query::{parse_aggregation_keys, parse_filter, parse_group_by, parse_search};
use crate::element_store::{
    self, DistinctPropertyValues, EditableProperty, ElementPropertyView, LoadedProperty,
    MAX_GROUPS, MAX_TREE_CHILDREN, PropertyStoreError, RowWindow, aggregate_elements,
    aggregate_groups, count_element_groups, get_element, has_property, list_elements,
    list_property_names, list_property_values, load_property, open_store, property_index_status,
    search_elements, store_edited_property, tree_children, tree_path,
};
use crate::ion_compat::{AssetReader, IonError, resolve_asset};
use crate::model_versions::versions_newest_first;
use crate::{
    AppState, Asset, AssetStatus, auth, may_modify_asset, navisworks, past_disconnect, users,
};
use std::path::PathBuf;
use tiletopia_ingest::ifc_property_write::{
    MAX_TEXT_BYTES, PropertyLiteral, PropertyWriteError, rewrite_property,
};

const ROOT_NODE_KEY: &str = "root";
const DEFAULT_TOP: i64 = 100;
const MAX_TOP: i64 = 1000;
const DEFAULT_PROPERTY_LIMIT: i64 = 1000;
const MAX_PROPERTY_LIMIT: i64 = 1000;

// every open store runs on its own sqlite worker thread
static OPEN_STORE_SLOTS: Semaphore = Semaphore::const_new(16);

// ion serves some asset routes without /v1, and cesiumjs calls /ecef and /snap that way
pub(crate) const ION_PATH_PREFIXES: [&str; 2] = ["/v1", ""];

fn property_routes() -> Router<Arc<AppState>> {
    ION_PATH_PREFIXES
        .into_iter()
        .fold(Router::new(), |routes, prefix| {
            let path = format!("{prefix}/assets/{{id}}/elements/properties");
            routes
                .route(&path, get(properties))
                .route(&format!("{path}/values"), get(typed_property_values))
                .route(&format!("{path}/{{property_name}}"), get(property_values))
        })
}

pub fn element_routes() -> Router<Arc<AppState>> {
    property_routes()
        .route("/v1/assets/{id}/elements", get(list))
        .route("/v1/assets/{id}/elements/search", get(search))
        .route("/v1/assets/{id}/elements/aggregate", get(aggregate))
        .route(
            "/v1/assets/{id}/elements/property-index",
            get(property_index),
        )
        .route("/v1/assets/{id}/elements/source", get(source))
        .route("/v1/assets/{id}/elements/{element_id}", get(get_one))
        .route(
            "/v1/assets/{id}/elements/{element_id}/properties",
            put(update_property).layer(middleware::from_fn(users::require_editor)),
        )
        .route("/v1/assets/{id}/tree/children", get(children))
        .route("/v1/assets/{id}/tree/parents", get(parents))
}

pub(crate) fn element_error(
    status: StatusCode,
    code: &str,
    message: impl Into<String>,
) -> IonError {
    (
        status,
        Json(json!({ "code": code, "message": message.into() })),
    )
}

pub(crate) fn element_not_found(asset_id: &str, element_id: &str) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "ELEMENT_NOT_FOUND",
        format!("asset {asset_id} has no element {element_id}"),
    )
}

pub(crate) fn invalid_parameter(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "INVALID_PARAMETER", message)
}

pub(crate) fn server_failure(message: &str, error: impl std::fmt::Display) -> IonError {
    tracing::error!("{message}: {error}");
    element_error(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL_ERROR", message)
}

fn internal_error(context: &str, error: impl std::fmt::Display) -> IonError {
    tracing::error!("{context}: {error}");
    element_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "the element store could not be read",
    )
}

pub(crate) fn store_error(error: sqlx::Error) -> IonError {
    // sqlite answers SQLITE_INTERRUPT, code 9, when the progress handler stops a statement
    let was_stopped = error
        .as_database_error()
        .and_then(|database_error| database_error.code())
        .is_some_and(|code| code == "9");
    if was_stopped {
        return element_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "QUERY_TOO_EXPENSIVE",
            "the query ran for more than 10 seconds and was stopped",
        );
    }
    internal_error("element store query failed", error)
}

pub(crate) struct ReadableStore {
    pub(crate) connection: SqliteConnection,
    slot: SemaphorePermit<'static>,
}

pub(crate) async fn run_past_disconnect<T, Statements>(
    store: ReadableStore,
    statements: impl FnOnce(SqliteConnection) -> Statements,
) -> Result<T, IonError>
where
    T: Send + 'static,
    Statements: Future<Output = Result<T, IonError>> + Send + 'static,
{
    let statements = statements(store.connection);
    let slot = store.slot;
    // sqlx-sqlite notices a dropped caller only between rows
    tokio::spawn(async move {
        let outcome = statements.await;
        drop(slot);
        outcome
    })
    .await
    .map_err(|error| internal_error("element store task failed", error))?
}

pub(crate) fn unauthorized(status: StatusCode) -> IonError {
    element_error(
        status,
        "UNAUTHORIZED",
        "element routes need Authorization: Bearer <token>",
    )
}

pub(crate) async fn permitted_asset(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    permits: fn(&auth::Claims, Option<&str>) -> bool,
) -> Result<(Asset, i64), IonError> {
    let claims = users::claims_from_headers(headers).map_err(unauthorized)?;
    find_asset(state, id, |asset, _| {
        permits(&claims, asset.owner_id.as_deref())
    })
    .await
}

pub(crate) enum ElementReader {
    Caller(AssetReader),
    Link(LinkedElementRead),
}

impl ElementReader {
    fn may_view(&self, asset: &Asset, ion_id: i64) -> bool {
        match self {
            Self::Caller(caller) => caller.may_view(asset, ion_id),
            Self::Link(link) => link.asset_ids.contains(&asset.id),
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ElementReader {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, StatusCode> {
        match parts.extensions.get::<LinkedElementRead>() {
            Some(link) => Ok(Self::Link(link.clone())),
            None => AssetReader::from_request_parts(parts, state)
                .await
                .map(Self::Caller),
        }
    }
}

pub(crate) async fn readable_asset(
    state: &AppState,
    reader: &AssetReader,
    id: &str,
) -> Result<(Asset, i64), IonError> {
    find_asset(state, id, |asset, ion_id| reader.may_view(asset, ion_id)).await
}

async fn find_asset(
    state: &AppState,
    id: &str,
    permits: impl Fn(&Asset, i64) -> bool,
) -> Result<(Asset, i64), IonError> {
    let resolved = resolve_asset(state, id)
        .await
        .map_err(|error| internal_error("asset lookup failed", error))?;
    // TODO: hidden and missing assets answer alike here, but the open GET /v1/assets lists every ion id
    let Some((asset, ion_id)) = resolved.filter(|(asset, ion_id)| permits(asset, *ion_id)) else {
        return Err(element_error(
            StatusCode::NOT_FOUND,
            "ResourceNotFound",
            format!("no asset {id}"),
        ));
    };
    Ok((asset, ion_id))
}

pub(crate) async fn viewable_asset(
    state: &AppState,
    reader: Result<ElementReader, StatusCode>,
    id: &str,
) -> Result<Asset, IonError> {
    let reader = reader.map_err(unauthorized)?;
    let (asset, _) = find_asset(state, id, |asset, ion_id| reader.may_view(asset, ion_id)).await?;
    Ok(asset)
}

pub(crate) async fn newest_viewable_version(
    state: &AppState,
    reader: &ElementReader,
    base_asset_id: Uuid,
) -> Result<Asset, IonError> {
    let lookup_failed = |error| internal_error("model version lookup failed", error);
    let mut asset_ids: Vec<Uuid> = versions_newest_first(&state.db, base_asset_id)
        .await
        .map_err(lookup_failed)?
        .into_iter()
        .map(|version| version.asset_id)
        .collect();
    if asset_ids.is_empty() {
        asset_ids.push(base_asset_id);
    }
    for asset_id in asset_ids {
        let found = state
            .db
            .get_asset_with_ion_id(asset_id)
            .await
            .map_err(lookup_failed)?;
        let asset_dir = state.data_dir.join(asset_id.to_string());
        let is_tiled = element_store::store_path(&asset_dir).is_file();
        if let Some((asset, _)) =
            found.filter(|(asset, ion_id)| is_tiled && reader.may_view(asset, *ion_id))
        {
            return Ok(asset);
        }
    }
    Err(element_error(
        StatusCode::NOT_FOUND,
        "ResourceNotFound",
        format!("no tiled version of model {base_asset_id}"),
    ))
}

pub(crate) async fn open_readable_store(
    state: &AppState,
    reader: Result<ElementReader, StatusCode>,
    id: &str,
) -> Result<ReadableStore, IonError> {
    let asset = viewable_asset(state, reader, id).await?;
    open_store_of_asset(state, &asset, id).await
}

pub(crate) async fn open_store_of_asset(
    state: &AppState,
    asset: &Asset,
    id: &str,
) -> Result<ReadableStore, IonError> {
    let slot = OPEN_STORE_SLOTS
        .acquire()
        .await
        .map_err(|error| internal_error("element store slot failed", error))?;
    let asset_dir = state.data_dir.join(asset.id.to_string());
    let connection = open_store(&asset_dir)
        .await
        .map_err(store_error)?
        .ok_or_else(|| no_element_store(id, &asset.status))?;
    Ok(ReadableStore { connection, slot })
}

pub(crate) fn no_element_store(id: &str, status: &AssetStatus) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "ASSET_HAS_NO_ELEMENT_STORE",
        format!(
            "asset {id} has no element store: only an IFC model or a LandXML file gets one, when its tiling job finishes, and its status is {:?}",
            status
        ),
    )
}

pub(crate) fn bounded_integer(
    name: &str,
    raw: Option<&str>,
    default: i64,
    maximum: i64,
) -> Result<i64, IonError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    raw.parse::<i64>()
        .ok()
        .filter(|value| (1..=maximum).contains(value))
        .ok_or_else(|| invalid_parameter(format!("{name} takes an integer from 1 to {maximum}")))
}

pub(crate) fn continuation_position(raw: Option<&str>) -> Result<i64, IonError> {
    let Some(raw) = raw else {
        return Ok(0);
    };
    raw.parse::<i64>()
        .ok()
        .filter(|position| *position >= 0)
        .ok_or_else(|| invalid_parameter("continuationToken is not one this server issued"))
}

fn filter_from(raw: Option<&str>) -> Result<crate::element_query::ElementFilter, IonError> {
    parse_filter(raw.unwrap_or("{}"))
        .map_err(|message| element_error(StatusCode::BAD_REQUEST, "INVALID_FILTER", message))
}

#[derive(Debug, Deserialize)]
struct ListParameters {
    filter: Option<String>,
    top: Option<String>,
    #[serde(rename = "continuationToken")]
    continuation_token: Option<String>,
}

async fn list(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    Query(parameters): Query<ListParameters>,
) -> Result<Json<serde_json::Value>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let filter = filter_from(parameters.filter.as_deref())?;
    let top = bounded_integer("top", parameters.top.as_deref(), DEFAULT_TOP, MAX_TOP)?;
    let after_row = continuation_position(parameters.continuation_token.as_deref())?;

    run_past_disconnect(store, move |mut connection| async move {
        let page = list_elements(&mut connection, &filter, after_row, top)
            .await
            .map_err(store_error)?;
        let mut body = json!({ "items": page.items, "total": page.total });
        if let Some(next) = page.next_after_row {
            body["continuationToken"] = json!(next.to_string());
        }
        Ok::<_, IonError>(Json(body))
    })
    .await
}

async fn get_one(
    State(state): State<Arc<AppState>>,
    Path((id, element_id)): Path<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<element_store::ElementDetails>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    run_past_disconnect(store, move |mut connection| async move {
        get_element(&mut connection, &element_id)
            .await
            .map_err(store_error)?
            .map(Json)
            .ok_or_else(|| element_not_found(&id, &element_id))
    })
    .await
}

#[derive(Debug, Deserialize)]
struct SearchParameters {
    search: Option<String>,
    #[serde(rename = "continuationToken")]
    continuation_token: Option<String>,
}

async fn search(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    Query(parameters): Query<SearchParameters>,
) -> Result<Json<serde_json::Value>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let search_text = parameters
        .search
        .as_deref()
        .ok_or_else(|| invalid_parameter("search is required"))?;
    let fts_query = parse_search(search_text)
        .map_err(|message| element_error(StatusCode::BAD_REQUEST, "INVALID_SEARCH", message))?;
    let offset = continuation_position(parameters.continuation_token.as_deref())?;

    run_past_disconnect(store, move |mut connection| async move {
        let page = search_elements(&mut connection, &fts_query, offset)
            .await
            .map_err(store_error)?;
        let mut body = json!({ "total": page.total, "items": page.items });
        if let Some(next) = page.next_offset {
            body["continuationToken"] = json!(next.to_string());
        }
        Ok::<_, IonError>(Json(body))
    })
    .await
}

#[derive(Debug, Deserialize)]
struct AggregateParameters {
    filter: Option<String>,
    aggregations: Option<String>,
    #[serde(rename = "groupBy")]
    group_by: Option<String>,
}

async fn aggregate(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    Query(parameters): Query<AggregateParameters>,
) -> Result<Json<serde_json::Value>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let filter = filter_from(parameters.filter.as_deref())?;
    let group_by = parameters
        .group_by
        .as_deref()
        .map(parse_group_by)
        .transpose()
        .map_err(invalid_parameter)?;
    let keys = match parameters.aggregations.as_deref() {
        Some(raw) => parse_aggregation_keys(raw).map_err(invalid_parameter)?,
        None if group_by.is_some() => Vec::new(),
        None => {
            return Err(invalid_parameter(
                "aggregations is required without groupBy",
            ));
        }
    };

    run_past_disconnect(store, move |mut connection| async move {
        let (total, aggregations) = aggregate_elements(&mut connection, &filter, &keys)
            .await
            .map_err(store_error)?;
        let mut body = json!({ "total": total, "aggregations": aggregations });
        if let Some(group_by) = group_by {
            let group_rows = count_element_groups(&mut connection, &filter, &group_by)
                .await
                .map_err(store_error)?;
            if group_rows.len() > MAX_GROUPS {
                return Err(element_error(
                    StatusCode::BAD_REQUEST,
                    "GROUP_LIMIT_EXCEEDED",
                    format!("groupBy found more than {MAX_GROUPS} distinct values"),
                ));
            }
            let groups = aggregate_groups(&mut connection, &filter, &group_by, &group_rows, &keys)
                .await
                .map_err(store_error)?;
            body["groups"] = json!(groups);
        }
        Ok::<_, IonError>(Json(body))
    })
    .await
}

#[derive(Debug, Deserialize)]
struct PageParameters {
    limit: Option<String>,
    page: Option<String>,
    top: Option<String>,
    #[serde(rename = "continuationToken")]
    continuation_token: Option<String>,
}

// ion's openapi.yaml pages properties by number, and cesiumjs follows a continuationToken
enum PropertyPage {
    Numbered { limit: i64, page: i64 },
    AfterToken { top: i64, offset: i64 },
}

impl PropertyPage {
    fn parsed(parameters: &PageParameters) -> Result<Self, IonError> {
        if parameters.top.is_some() || parameters.continuation_token.is_some() {
            return Ok(Self::AfterToken {
                top: bounded_integer("top", parameters.top.as_deref(), DEFAULT_TOP, MAX_TOP)?,
                offset: continuation_position(parameters.continuation_token.as_deref())?,
            });
        }
        Ok(Self::Numbered {
            limit: bounded_integer(
                "limit",
                parameters.limit.as_deref(),
                DEFAULT_PROPERTY_LIMIT,
                MAX_PROPERTY_LIMIT,
            )?,
            page: bounded_integer(
                "page",
                parameters.page.as_deref(),
                1,
                i64::MAX / MAX_PROPERTY_LIMIT,
            )?,
        })
    }

    fn rows(&self) -> RowWindow {
        match *self {
            Self::Numbered { limit, page } => RowWindow {
                limit,
                offset: (page - 1) * limit,
            },
            Self::AfterToken { top, offset } => RowWindow { limit: top, offset },
        }
    }

    fn answer(
        &self,
        state: &AppState,
        path: &str,
        items: Vec<serde_json::Value>,
        total: i64,
    ) -> Result<Response, IonError> {
        let RowWindow { limit, offset } = self.rows();
        let has_more = offset.saturating_add(limit) < total;
        let mut body = json!({ "items": items, "total": total });
        let Self::Numbered { page, .. } = *self else {
            if has_more {
                body["continuationToken"] = json!((offset + limit).to_string());
            }
            return Ok(Json(body).into_response());
        };

        let page_link = |target: i64, relation: &str| {
            format!(
                "<{}{path}?limit={limit}&page={target}>; rel=\"{relation}\"",
                state.ion_base_url
            )
        };
        let mut links = Vec::new();
        if page > 1 {
            links.push(page_link(page - 1, "prev"));
        }
        if has_more {
            links.push(page_link(page + 1, "next"));
        }
        let mut response = Json(body).into_response();
        if !links.is_empty() {
            let value = HeaderValue::from_str(&links.join(", "))
                .map_err(|error| internal_error("property link header failed", error))?;
            response.headers_mut().insert(header::LINK, value);
        }
        Ok(response)
    }
}

async fn properties(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    OriginalUri(uri): OriginalUri,
    Query(parameters): Query<PageParameters>,
) -> Result<Response, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let page = PropertyPage::parsed(&parameters)?;
    let window = page.rows();
    let (names, total) = run_past_disconnect(store, move |mut connection| async move {
        list_property_names(&mut connection, window)
            .await
            .map_err(store_error)
    })
    .await?;
    let items = names
        .into_iter()
        .map(|property| {
            // the yaml's field is name, and cesiumjs reads propertyKey
            json!({ "name": property.name, "propertyKey": property.name, "type": property.value_type })
        })
        .collect();
    page.answer(&state, uri.path(), items, total)
}

async fn values_page(
    store: ReadableStore,
    property_key: String,
    distinct: DistinctPropertyValues,
    window: RowWindow,
) -> Result<(Vec<ElementPropertyView>, i64), IonError> {
    run_past_disconnect(store, move |mut connection| async move {
        let (values, total) =
            list_property_values(&mut connection, &property_key, distinct, window)
                .await
                .map_err(store_error)?;
        if total == 0
            && !has_property(&mut connection, &property_key)
                .await
                .map_err(store_error)?
        {
            return Err(invalid_parameter(format!(
                "no element has the property {property_key}"
            )));
        }
        Ok((values, total))
    })
    .await
}

async fn property_values(
    State(state): State<Arc<AppState>>,
    Path((id, property_name)): Path<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
    OriginalUri(uri): OriginalUri,
    Query(parameters): Query<PageParameters>,
) -> Result<Response, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let page = PropertyPage::parsed(&parameters)?;
    let distinct = DistinctPropertyValues::OfEveryType;
    let (values, total) = values_page(store, property_name, distinct, page.rows()).await?;
    let items = values.into_iter().map(|view| view.value).collect();
    page.answer(&state, uri.path(), items, total)
}

#[derive(Debug, Deserialize)]
struct TypedValuesParameters {
    #[serde(rename = "propertyKey")]
    property_key: Option<String>,
    #[serde(rename = "type")]
    value_type: Option<String>,
    top: Option<String>,
    #[serde(rename = "continuationToken")]
    continuation_token: Option<String>,
}

async fn typed_property_values(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    OriginalUri(uri): OriginalUri,
    Query(parameters): Query<TypedValuesParameters>,
) -> Result<Response, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let property_key = parameters
        .property_key
        .ok_or_else(|| invalid_parameter("propertyKey is required"))?;
    let distinct = match parameters.value_type.as_deref() {
        Some("string") => DistinctPropertyValues::Texts,
        Some("number") => DistinctPropertyValues::NumbersWithUnits,
        Some("boolean") => DistinctPropertyValues::Booleans,
        _ => {
            return Err(invalid_parameter(
                "type is required, one of string, number and boolean",
            ));
        }
    };
    let page = PropertyPage::AfterToken {
        top: bounded_integer("top", parameters.top.as_deref(), DEFAULT_TOP, MAX_TOP)?,
        offset: continuation_position(parameters.continuation_token.as_deref())?,
    };
    let (values, total) = values_page(store, property_key, distinct, page.rows()).await?;
    let items = values.into_iter().map(|view| json!(view)).collect();
    page.answer(&state, uri.path(), items, total)
}

async fn property_index(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<element_store::PropertyIndexStatus>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    run_past_disconnect(store, |mut connection| async move {
        property_index_status(&mut connection)
            .await
            .map(Json)
            .map_err(store_error)
    })
    .await
}

async fn source(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let viewpoints = match asset.converted_from {
        Some(ConvertedFrom::Navisworks) => {
            navisworks::saved_viewpoints(&state.data_dir.join(asset.id.to_string()))
                .await
                .map_err(|error| server_failure("the viewpoints could not be read", error))?
        }
        Some(ConvertedFrom::Revit | ConvertedFrom::Dgn) | None => json!([]),
    };
    Ok(Json(
        json!({ "convertedFrom": asset.converted_from, "viewpoints": viewpoints }),
    ))
}

#[derive(Debug, Deserialize)]
struct ChildrenParameters {
    #[serde(rename = "nodeKey")]
    node_key: Option<String>,
}

async fn children(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    Query(parameters): Query<ChildrenParameters>,
) -> Result<Json<serde_json::Value>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    run_past_disconnect(store, move |mut connection| async move {
        let parent = parameters
            .node_key
            .as_deref()
            .filter(|key| *key != ROOT_NODE_KEY);
        let nodes = tree_children(&mut connection, parent)
            .await
            .map_err(store_error)?
            .ok_or_else(|| invalid_parameter("nodeKey names no node in this asset"))?;
        if nodes.len() > MAX_TREE_CHILDREN {
            return Err(element_error(
                StatusCode::BAD_REQUEST,
                "TREE_LIMIT_EXCEEDED",
                format!("this node has more than {MAX_TREE_CHILDREN} children"),
            ));
        }
        Ok::<_, IonError>(Json(json!({ "nodes": nodes })))
    })
    .await
}

#[derive(Debug, Deserialize)]
struct ParentsParameters {
    #[serde(rename = "elementId")]
    element_id: Option<String>,
}

async fn parents(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<ElementReader, StatusCode>,
    Query(parameters): Query<ParentsParameters>,
) -> Result<Json<serde_json::Value>, IonError> {
    let store = open_readable_store(&state, reader, &id).await?;
    let element_id = parameters
        .element_id
        .ok_or_else(|| invalid_parameter("elementId is required"))?;
    run_past_disconnect(store, move |mut connection| async move {
        let path = tree_path(&mut connection, &element_id)
            .await
            .map_err(store_error)?;
        if path.is_empty() {
            return Err(element_not_found(&id, &element_id));
        }
        Ok::<_, IonError>(Json(json!({ "path": path })))
    })
    .await
}

#[derive(Debug, Deserialize)]
struct PropertyUpdate {
    key: String,
    value: serde_json::Value,
}

async fn update_property(
    State(state): State<Arc<AppState>>,
    Path((id, element_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(update): Json<PropertyUpdate>,
) -> Result<Json<ElementPropertyView>, IonError> {
    if update.key.is_empty() {
        return Err(invalid_parameter("key is empty"));
    }
    if update.value.is_null() {
        return Err(invalid_parameter("a property value cannot be null"));
    }
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let (writes, asset) = lock_asset_for_edit(&state, asset.id, &id).await?;
    refuse_converted(&asset, "its properties are not edited")?;
    let slot = OPEN_STORE_SLOTS
        .acquire()
        .await
        .map_err(|error| internal_error("element store slot failed", error))?;
    let asset_dir = state.data_dir.join(asset.id.to_string());
    let mut connection = open_store(&asset_dir)
        .await
        .map_err(store_error)?
        .ok_or_else(|| no_element_store(&id, &asset.status))?;
    let loaded = load_property(&mut connection, &element_id, &update.key)
        .await
        .map_err(store_error)?;
    drop(connection);
    drop(slot);

    let found = match loaded {
        LoadedProperty::NoElement => {
            return Err(element_not_found(&id, &element_id));
        }
        LoadedProperty::NoProperty => {
            return Err(element_error(
                StatusCode::NOT_FOUND,
                "PROPERTY_NOT_FOUND",
                format!(
                    "asset {id} has no property {} on element {element_id}",
                    update.key
                ),
            ));
        }
        LoadedProperty::Found(found) => found,
    };
    let literal = stored_literal(&found, &update.key, &update.value)?;
    let (text, number, boolean) = columns_for(&literal);
    let express_id = u32::try_from(found.express_id).map_err(|_| ifc_element_gone(&element_id))?;
    let source = mesh_source(&state, &asset, &id).await?;
    if source.extension != "ifc" {
        return Err(element_error(
            StatusCode::CONFLICT,
            "SOURCE_IS_NOT_IFC",
            format!(
                "asset {id}'s source is a .{}, which has no IFC properties to change",
                source.extension
            ),
        ));
    }

    let path = PathBuf::from(source.job.input_path);
    let source_path = path.clone();
    let key = update.key.clone();
    let build_slot = state.elevation_store.build_slot().await;
    let rewritten = tokio::task::spawn_blocking(move || {
        let previous = std::fs::read(&source_path).map_err(WriteFailure::Io)?;
        let next = rewrite_property(&previous, express_id, &key, &literal)
            .map_err(WriteFailure::Refused)?;
        Ok::<_, WriteFailure>((previous, next))
    })
    .await
    .map_err(|error| server_failure("the property could not be written", error))?;
    let (previous, next) = match rewritten {
        Ok(rewritten) => rewritten,
        Err(WriteFailure::Io(error)) => {
            return Err(server_failure("the property could not be written", error));
        }
        Err(WriteFailure::Refused(error)) => {
            return Err(refused_property(&update.key, &element_id, error));
        }
    };
    past_disconnect::run_past_disconnect(async move {
        let _held = (writes, build_slot);
        replace_file(&path, &next)
            .await
            .map_err(|error| server_failure("the property could not be written", error))?;
        drop(next);

        match store_edited_property(
            &asset_dir,
            found.element_row,
            &update.key,
            text,
            number,
            boolean,
        )
        .await
        {
            Ok(view) => Ok(Json(view)),
            Err(error) => {
                if let Err(error) = replace_file(&path, &previous).await {
                    tracing::error!(
                        "the IFC could not be restored after the element store refused the edit: {error}"
                    );
                }
                Err(stored_property_failure(
                    &id,
                    &element_id,
                    &update.key,
                    error,
                ))
            }
        }
    })
    .await
}

fn stored_literal(
    property: &EditableProperty,
    key: &str,
    value: &serde_json::Value,
) -> Result<PropertyLiteral, IonError> {
    match (&property.text, property.number, property.boolean, value) {
        (Some(_), _, _, serde_json::Value::String(text)) => {
            if text.len() > MAX_TEXT_BYTES {
                return Err(invalid_parameter(format!(
                    "a property value is at most {MAX_TEXT_BYTES} bytes"
                )));
            }
            if text.chars().any(char::is_control) {
                return Err(invalid_parameter("the value contains a control character"));
            }
            Ok(PropertyLiteral::Text(text.clone()))
        }
        (None, Some(_), _, serde_json::Value::Number(number)) => {
            let number = number
                .as_f64()
                .filter(|number| number.is_finite())
                .ok_or_else(|| invalid_parameter("a property value must be a finite number"))?;
            Ok(PropertyLiteral::Number(number))
        }
        (None, None, Some(_), serde_json::Value::Bool(boolean)) => {
            Ok(PropertyLiteral::Boolean(*boolean))
        }
        _ => Err(element_error(
            StatusCode::BAD_REQUEST,
            "KIND_MISMATCH",
            format!("property {key} keeps the kind stored in the IFC"),
        )),
    }
}

fn columns_for(literal: &PropertyLiteral) -> (Option<String>, Option<f64>, Option<bool>) {
    match literal {
        PropertyLiteral::Text(text) => (Some(text.clone()), None, None),
        PropertyLiteral::Number(number) => (None, Some(*number), None),
        PropertyLiteral::Boolean(boolean) => (None, None, Some(*boolean)),
    }
}

enum WriteFailure {
    Io(std::io::Error),
    Refused(PropertyWriteError),
}

fn ifc_element_gone(element_id: &str) -> IonError {
    element_error(
        StatusCode::CONFLICT,
        "IFC_ELEMENT_GONE",
        format!("the IFC no longer contains element {element_id}"),
    )
}

fn refused_property(key: &str, element_id: &str, error: PropertyWriteError) -> IonError {
    let code = match error {
        PropertyWriteError::MissingElement => return ifc_element_gone(element_id),
        PropertyWriteError::ControlCharacter | PropertyWriteError::TextTooLong => {
            return invalid_parameter(error.reason(key));
        }
        PropertyWriteError::UnreadableEntity => {
            return server_failure(
                "the property could not be written",
                format!("{} on element {element_id}", error.reason(key)),
            );
        }
        PropertyWriteError::MissingProperty => "DERIVED_PROPERTY",
        PropertyWriteError::DefinedOnType => "DEFINED_ON_TYPE",
        PropertyWriteError::NotASingleValue => "NOT_A_SINGLE_VALUE",
        PropertyWriteError::KindMismatch => "KIND_MISMATCH",
        PropertyWriteError::IntegerValue => "INTEGER_VALUE",
        PropertyWriteError::EmptyNominal => "EMPTY_NOMINAL",
    };
    element_error(StatusCode::BAD_REQUEST, code, error.reason(key))
}

fn stored_property_failure(
    id: &str,
    element_id: &str,
    key: &str,
    error: PropertyStoreError,
) -> IonError {
    match error {
        PropertyStoreError::Missing => element_error(
            StatusCode::NOT_FOUND,
            "PROPERTY_NOT_FOUND",
            format!("asset {id} has no property {key} on element {element_id}"),
        ),
        PropertyStoreError::Database(error) => {
            server_failure("the element store could not be updated", error)
        }
        PropertyStoreError::Io(error) => {
            server_failure("the element store could not be updated", error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_SLOTS: Semaphore = Semaphore::const_new(1);

    #[tokio::test]
    async fn a_dropped_request_keeps_its_store_slot_until_its_statement_ends() {
        let asset_dir = tempfile::tempdir().unwrap();
        // sqlite reads a zero-length file as an empty database
        std::fs::File::create(element_store::store_path(asset_dir.path())).unwrap();
        let mut connection = open_store(asset_dir.path())
            .await
            .unwrap()
            .expect("a store");

        let (statement_started, statement_is_running) = tokio::sync::oneshot::channel();
        let (end_statement, statement_may_end) = std::sync::mpsc::channel::<()>();
        let mut statement_started = Some(statement_started);
        // sqlite calls this handler from inside the running statement
        connection
            .lock_handle()
            .await
            .unwrap()
            .set_progress_handler(1, move || {
                if let Some(started) = statement_started.take() {
                    let _ = started.send(());
                    let _ = statement_may_end.recv();
                }
                true
            });
        let store = ReadableStore {
            connection,
            slot: TEST_SLOTS.acquire().await.unwrap(),
        };

        let request = tokio::spawn(run_past_disconnect(store, |mut connection| async move {
            sqlx::query(
                "WITH RECURSIVE counter(value) AS \
                 (SELECT 1 UNION ALL SELECT value + 1 FROM counter WHERE value < 1000) \
                 SELECT COUNT(*) FROM counter",
            )
            .fetch_one(&mut connection)
            .await
            .map(drop)
            .map_err(store_error)
        }));
        statement_is_running.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());

        assert_eq!(TEST_SLOTS.available_permits(), 0);

        end_statement.send(()).unwrap();
        let _slot_after_the_statement = TEST_SLOTS.acquire().await.unwrap();
    }
}
