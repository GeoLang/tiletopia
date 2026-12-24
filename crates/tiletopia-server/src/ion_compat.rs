//! Cesium Ion REST API compatibility layer.
//!
//! Implements the subset of the Ion API that CesiumJS calls, so existing apps
//! using `Cesium.IonResource` can point at Tiletopia instead.

use axum::{
    Router,
    extract::{FromRequestParts, Path, State},
    http::{HeaderMap, StatusCode, request::Parts},
    middleware,
    response::Json,
    routing::{get, post},
};
use serde::Serialize;
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

use crate::api_keys::KeyCaller;
use crate::asset_details::attribution_html;
use crate::asset_files::has_hosted_files;
use crate::asset_listing;
use crate::asset_tiles::LinkKey;
use crate::auth::Claims;
use crate::db::Database;
use crate::global_terrain::GlobalTerrain;
use crate::labels::{self, Label};
use crate::osm_buildings::OsmBuildings;
use crate::world_imagery::WorldImagery;
use crate::{
    AppState, AssetType, czml, global_terrain, hosted_documents, imagery, ion_upload,
    may_modify_asset, may_view_asset, osm_buildings, tilings::live_tiling, users, world_imagery,
};

// ─── Ion-format response types ───────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub(crate) struct IonAsset {
    id: i64,
    #[serde(rename = "type")]
    asset_type: String,
    name: String,
    description: String,
    attribution: String,
    status: String,
    #[serde(rename = "percentComplete")]
    percent_complete: u8,
    #[serde(rename = "dateAdded")]
    date_added: String,
    bytes: u64,
    labels: Vec<Label>,
    archivable: bool,
    exportable: bool,
}

#[derive(Debug, Serialize)]
struct IonEndpoint {
    #[serde(rename = "type")]
    endpoint_type: String,
    url: String,
    #[serde(rename = "accessToken")]
    access_token: String,
    /// CesiumJS maps this without checking it is there when it builds the
    /// credits for a provider, so an endpoint missing it throws before the
    /// first tile is asked for.
    attributions: Vec<serde_json::Value>,
    #[serde(rename = "externalType", skip_serializing_if = "Option::is_none")]
    external_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<serde_json::Value>,
}

// ─── Routes ──────────────────────────────────────────────────────────────────

pub fn ion_compat_read_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/assets", get(asset_listing::list_assets))
        .route("/v1/assets/{id}", get(get_asset))
        .route("/v1/assets/{id}/endpoint", get(get_endpoint))
}

/// Mutating Ion-compat routes, behind the auth layer. Asset creation is an
/// Edit-tier write (editor or admin).
pub fn ion_compat_write_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/v1/assets",
            post(ion_upload::create_asset).layer(middleware::from_fn(users::require_editor)),
        )
        .route(
            "/v1/assets/{id}/uploadComplete",
            post(ion_upload::upload_complete).layer(middleware::from_fn(users::require_editor)),
        )
}

pub(crate) fn map_asset_type(asset_type: &AssetType) -> String {
    match asset_type {
        AssetType::PointCloud | AssetType::Model | AssetType::Vector | AssetType::Voxels => {
            "3DTILES".to_string()
        }
        AssetType::Terrain => "TERRAIN".to_string(),
        AssetType::Imagery => "IMAGERY".to_string(),
        AssetType::Czml => "CZML".to_string(),
        AssetType::Kml => "KML".to_string(),
        AssetType::Geojson => "GEOJSON".to_string(),
    }
}

pub(crate) fn ion_status(status: &crate::AssetStatus, awaiting_files: bool) -> String {
    match status {
        crate::AssetStatus::Ready => "COMPLETE".to_string(),
        crate::AssetStatus::Tiling => "IN_PROGRESS".to_string(),
        crate::AssetStatus::Uploading if awaiting_files => "AWAITING_FILES".to_string(),
        crate::AssetStatus::Uploading => "NOT_STARTED".to_string(),
        crate::AssetStatus::Error => "ERROR".to_string(),
        crate::AssetStatus::DataError => "DATA_ERROR".to_string(),
    }
}

fn percent_complete(status: &crate::AssetStatus, running_job_progress: Option<f64>) -> u8 {
    match status {
        crate::AssetStatus::Ready => 100,
        crate::AssetStatus::Tiling => {
            running_job_progress.map_or(0, |progress| (progress * 100.0) as u8)
        }
        crate::AssetStatus::Uploading => 0,
        crate::AssetStatus::Error | crate::AssetStatus::DataError => 0,
    }
}

pub(crate) fn to_ion_asset(
    asset: &crate::Asset,
    ion_id: i64,
    attribution: String,
    awaiting_files: bool,
    running_job_progress: Option<f64>,
    labels: Vec<Label>,
) -> IonAsset {
    IonAsset {
        id: ion_id,
        asset_type: map_asset_type(&asset.asset_type),
        name: asset.name.clone(),
        description: asset.description.clone(),
        attribution,
        status: ion_status(&asset.status, awaiting_files),
        percent_complete: percent_complete(&asset.status, running_job_progress),
        date_added: crate::rfc3339::format(asset.created_at),
        bytes: asset.size_bytes,
        labels,
        archivable: has_hosted_files(asset),
        exportable: has_hosted_files(asset),
    }
}

pub const ION_BASE_URL_VAR: &str = "TILETOPIA_ION_BASE_URL";

pub fn ion_base_url_from_env() -> Result<String, String> {
    checked_ion_base_url(std::env::var(ION_BASE_URL_VAR).ok().as_deref())
}

fn checked_ion_base_url(raw: Option<&str>) -> Result<String, String> {
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Err(format!(
            "{ION_BASE_URL_VAR} is not set, set it to the http or https origin clients reach this server at, such as https://tiles.example.com"
        ));
    };
    let url = reqwest::Url::parse(raw).map_err(|error| {
        format!(
            "{ION_BASE_URL_VAR} is {raw:?}: {error}, expected an http or https origin such as https://tiles.example.com"
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "{ION_BASE_URL_VAR} is {raw:?}, expected an http or https origin such as https://tiles.example.com"
        ));
    }
    let origin = url.origin().ascii_serialization();
    if raw != origin {
        return Err(format!(
            "{ION_BASE_URL_VAR} is {raw:?}, expected exactly {origin:?}: a path, query or trailing slash breaks S3 Signature V4 on the Ion upload route and the URLs joined to this value"
        ));
    }
    Ok(origin)
}

/// An Ion client only ever has the number it read off the asset list, and
/// `IonImageryProvider.fromAssetId` will not even accept anything else. Uuids
/// still resolve, so a link written against the native asset id keeps working.
pub(crate) async fn resolve_asset(
    state: &AppState,
    id: &str,
) -> Result<Option<(crate::Asset, i64)>, sqlx::Error> {
    if let Ok(ion_id) = id.parse::<i64>() {
        return state.db.get_asset_by_ion_id(ion_id).await;
    }
    let Ok(uuid) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    state.db.get_asset_with_ion_id(uuid).await
}

pub(crate) enum AssetReader {
    User(Claims),
    Key(Arc<KeyCaller>),
}

impl AssetReader {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Result<Self, StatusCode> {
        users::claims_from_headers(headers).map(Self::User)
    }

    pub(crate) fn may_view(&self, asset: &crate::Asset, ion_id: i64) -> bool {
        let owner_id = asset.owner_id.as_deref();
        match self {
            Self::User(claims) => may_view_asset(claims, owner_id),
            Self::Key(caller) => caller.may_open_asset(owner_id, ion_id),
        }
    }

    pub(crate) fn may_view_made_of(&self, owner_id: &str, ion_ids: &[i64]) -> bool {
        match self {
            Self::User(claims) => may_view_asset(claims, Some(owner_id)),
            Self::Key(caller) => caller.may_open_made_of(Some(owner_id), ion_ids),
        }
    }

    pub(crate) fn may_modify(&self, asset: &crate::Asset, ion_id: i64) -> bool {
        let owner_id = asset.owner_id.as_deref();
        match self {
            Self::User(claims) => may_modify_asset(claims, owner_id),
            Self::Key(caller) => caller.may_open_asset(owner_id, ion_id),
        }
    }

    pub(crate) fn claims(&self) -> &Claims {
        match self {
            Self::User(claims) => claims,
            Self::Key(caller) => &caller.claims,
        }
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AssetReader {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, StatusCode> {
        match parts.extensions.get::<Arc<KeyCaller>>() {
            Some(caller) => Ok(Self::Key(Arc::clone(caller))),
            None => Self::from_headers(&parts.headers),
        }
    }
}

// ─── Handlers ────────────────────────────────────────────────────────────────

async fn get_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: AssetReader,
) -> Result<Json<IonAsset>, StatusCode> {
    let (asset, ion_id) = resolve_asset(&state, &id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .filter(|(asset, ion_id)| reader.may_view(asset, *ion_id))
        .ok_or(StatusCode::NOT_FOUND)?;
    let awaiting_files = state
        .db
        .asset_ids_awaiting_files()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let running_job_progress = state
        .db
        .running_job_progress()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let labels = labels::labels_by_asset(&state.db)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .remove(&asset.id)
        .unwrap_or_default();
    let attribution = state
        .db
        .asset_attribution(asset.id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(to_ion_asset(
        &asset,
        ion_id,
        attribution,
        awaiting_files.contains(&asset.id),
        running_job_progress.get(&asset.id).copied(),
        labels,
    )))
}

/// Status plus a message, because the only thing a CesiumJS developer sees when
/// this call fails is the response body in the console.
pub(crate) type IonError = (StatusCode, Json<serde_json::Value>);

pub(crate) fn ion_error(status: StatusCode, message: impl Into<String>) -> IonError {
    (status, Json(json!({ "message": message.into() })))
}

async fn get_endpoint(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    reader: Result<AssetReader, StatusCode>,
) -> Result<Json<IonEndpoint>, IonError> {
    if state.global_terrain.is_named_by_ion_id(&id) {
        return global_terrain_endpoint(&state);
    }
    if state.global_terrain.bathymetry_is_named_by_ion_id(&id) {
        return global_bathymetry_endpoint(&state);
    }
    if state.osm_buildings.is_named_by_ion_id(&id) {
        return osm_buildings_endpoint(&state);
    }
    if let Some(imagery) = &state.world_imagery
        && imagery.is_named_by_ion_id(&id)
    {
        return Ok(Json(world_imagery_endpoint(imagery)));
    }
    let reader = reader.map_err(|status| {
        ion_error(
            status,
            "send a login token in an Authorization: Bearer header, or an access token with the assets:read scope in access_token",
        )
    })?;
    let (asset, _) = resolve_asset(&state, &id)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "asset lookup failed"))?
        .filter(|(asset, ion_id)| reader.may_view(asset, *ion_id))
        .ok_or_else(|| ion_error(StatusCode::NOT_FOUND, format!("no asset {id}")))?;

    let base_url = &state.ion_base_url;
    // the tile key of an asset outlives the token that asked for it, so token callers get their own token back
    let (link_key, access_token) = match &reader {
        AssetReader::User(_) => (asset.tile_access.link_key(), String::new()),
        AssetReader::Key(caller) => (LinkKey::none(), caller.presented.clone()),
    };
    let attribution = state
        .db
        .asset_attribution(asset.id)
        .await
        .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "asset lookup failed"))?;
    let attributions = if attribution.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "html": attribution_html(&attribution), "collapsible": false })]
    };
    let url = match asset.asset_type {
        // CesiumTerrainProvider appends layer.json to whatever url arrives
        // here, so it has to be the directory of a quantized-mesh bundle. A
        // tileset.json url does not even fail loudly: the 404 on layer.json is
        // read as a pre-metadata heightmap layer, and every tile 404s after.
        AssetType::Terrain => {
            let bundle = asset.id.to_string();
            let tiling = live_tiling(&state.db, &state.data_dir, asset.id)
                .await
                .map_err(|_| ion_error(StatusCode::INTERNAL_SERVER_ERROR, "asset lookup failed"))?;
            if tiling.is_none() {
                return Err(ion_error(
                    StatusCode::NOT_FOUND,
                    format!(
                        "terrain asset {bundle} has no terrain to serve, its status is {status:?}: GET /api/v1/assets/{bundle}/jobs reports its tiling job",
                        status = asset.status,
                    ),
                ));
            }
            format!("{base_url}/api/v1/terrain/bundles/{bundle}/")
        }
        // cesium reads an IMAGERY url with no externalType as a TMS root, and URL_TEMPLATE counts {y} from the north
        AssetType::Imagery => {
            let manifest = imagery::read_manifest(&state.data_dir, asset.id)
                .await
                .map_err(|reason| {
                    tracing::warn!("imagery manifest read failed: {reason}");
                    ion_error(StatusCode::INTERNAL_SERVER_ERROR, "imagery lookup failed")
                })?
                .ok_or_else(|| {
                    ion_error(
                        StatusCode::NOT_IMPLEMENTED,
                        format!(
                            "asset {id} is imagery with no tiles to serve: only a georeferenced GeoTIFF, JPEG or PNG upload is tiled"
                        ),
                    )
                })?;
            let template = format!("{base_url}{}", imagery::tile_template(asset.id));
            // cesiumjs sends no Authorization header with URL_TEMPLATE tiles
            let url = match &reader {
                AssetReader::User(_) => link_key.append_to(&template),
                AssetReader::Key(_) => format!("{template}?access_token={access_token}"),
            };
            let options = json!({
                "url": url,
                "maximumLevel": manifest.max_zoom,
                "rectangle": manifest.rectangle_radians(),
            });
            return Ok(Json(IonEndpoint {
                endpoint_type: map_asset_type(&asset.asset_type),
                url,
                access_token,
                attributions,
                external_type: Some("URL_TEMPLATE"),
                options: Some(options),
            }));
        }
        // CzmlDataSource.load reads the endpoint url as the CZML document itself
        AssetType::Czml => format!("{base_url}{}", czml::document_path(asset.id)),
        AssetType::Kml | AssetType::Geojson => {
            let path =
                hosted_documents::document_path(&state.data_dir, asset.id, &asset.asset_type)
                    .ok_or_else(|| {
                        ion_error(
                            StatusCode::NOT_FOUND,
                            format!(
                                "asset {id} has no document, its status is {:?}",
                                asset.status
                            ),
                        )
                    })?;
            format!("{base_url}{path}")
        }
        _ => format!("{base_url}/api/v1/assets/{}/tileset.json", asset.id),
    };

    Ok(Json(IonEndpoint {
        endpoint_type: map_asset_type(&asset.asset_type),
        url: link_key.append_to(&url),
        access_token,
        attributions,
        external_type: None,
        options: None,
    }))
}

pub(crate) fn ion_asset_id_setting(variable: &str) -> Result<Option<i64>, String> {
    crate::tile_cache::setting_text(variable)
        .map(|raw| {
            raw.parse::<i64>()
                .map_err(|_| format!("{variable} is {raw:?}, expected a whole number"))
        })
        .transpose()
}

pub fn fixed_ion_ids(
    global_terrain: &GlobalTerrain,
    osm_buildings: &OsmBuildings,
    world_imagery: Option<&WorldImagery>,
) -> Vec<(&'static str, i64)> {
    let layer_ids = [
        (
            global_terrain::ION_ASSET_ID_VAR,
            global_terrain.ion_asset_id(),
        ),
        (
            global_terrain::BATHYMETRY_ION_ASSET_ID_VAR,
            global_terrain.bathymetry_ion_asset_id(),
        ),
        (
            osm_buildings::ION_ASSET_ID_VAR,
            osm_buildings.ion_asset_id(),
        ),
    ];
    let imagery_ids = world_imagery
        .into_iter()
        .flat_map(|_| world_imagery::ION_ASSET_IDS)
        .map(|ion_id| (world_imagery::URL_VAR, ion_id));
    layer_ids
        .into_iter()
        .filter_map(|(variable, ion_id)| Some((variable, ion_id?)))
        .chain(imagery_ids)
        .collect()
}

pub async fn reserve_ion_ids(db: &Database, reservations: &[(&str, i64)]) -> Result<(), String> {
    let mut reserved: Vec<(&str, i64)> = Vec::new();
    for &(variable, ion_id) in reservations {
        if let Some((other, _)) = reserved.iter().find(|(_, taken)| *taken == ion_id) {
            return Err(format!(
                "{variable} and {other} are both {ion_id}: give each layer its own ion id"
            ));
        }
        let holder = db
            .get_asset_by_ion_id(ion_id)
            .await
            .map_err(|error| format!("reading the asset with ion id {ion_id} failed: {error}"))?;
        if let Some((asset, _)) = holder {
            return Err(format!(
                "{variable} needs ion id {ion_id}, and asset {} ({:?}) already holds it: give that asset another ion id or delete it, or change the variable",
                asset.id, asset.name
            ));
        }
        reserved.push((variable, ion_id));
    }
    let ion_ids: Vec<i64> = reserved.iter().map(|&(_, ion_id)| ion_id).collect();
    db.set_reserved_ion_ids(&ion_ids)
        .await
        .map_err(|error| format!("storing the reserved ion ids failed: {error}"))
}

fn global_terrain_endpoint(state: &AppState) -> Result<Json<IonEndpoint>, IonError> {
    if let Some(missing) = state.global_terrain.missing_configuration() {
        return Err(ion_error(StatusCode::SERVICE_UNAVAILABLE, missing));
    }
    Ok(Json(terrain_layer_endpoint(
        state,
        global_terrain::ROUTE_ROOT,
        state.global_terrain.terrain_credits(),
    )))
}

fn global_bathymetry_endpoint(state: &AppState) -> Result<Json<IonEndpoint>, IonError> {
    if let Some(missing) = state.global_terrain.missing_bathymetry_configuration() {
        return Err(ion_error(StatusCode::SERVICE_UNAVAILABLE, missing));
    }
    Ok(Json(terrain_layer_endpoint(
        state,
        global_terrain::BATHYMETRY_ROUTE_ROOT,
        &global_terrain::BATHYMETRY_CREDITS,
    )))
}

fn terrain_layer_endpoint(state: &AppState, route_root: &str, credits: &[&str]) -> IonEndpoint {
    IonEndpoint {
        endpoint_type: map_asset_type(&AssetType::Terrain),
        url: format!("{}{route_root}", state.ion_base_url),
        access_token: String::new(),
        // cesium shows an ion attribution on screen only when collapsible is false
        attributions: credits
            .iter()
            .map(|credit| json!({ "html": credit, "collapsible": false }))
            .collect(),
        external_type: None,
        options: None,
    }
}

fn world_imagery_endpoint(imagery: &WorldImagery) -> IonEndpoint {
    IonEndpoint {
        endpoint_type: map_asset_type(&AssetType::Imagery),
        url: imagery.url_template.clone(),
        access_token: String::new(),
        attributions: vec![json!({ "html": imagery.attribution, "collapsible": false })],
        external_type: Some("URL_TEMPLATE"),
        options: Some(json!({
            "url": imagery.url_template,
            "maximumLevel": imagery.max_zoom,
        })),
    }
}

fn osm_buildings_endpoint(state: &AppState) -> Result<Json<IonEndpoint>, IonError> {
    if let Some(missing) = state.osm_buildings.missing_configuration() {
        return Err(ion_error(StatusCode::SERVICE_UNAVAILABLE, missing));
    }
    Ok(Json(IonEndpoint {
        endpoint_type: map_asset_type(&AssetType::Model),
        url: format!("{}{}", state.ion_base_url, osm_buildings::TILESET_PATH),
        access_token: String::new(),
        attributions: vec![json!({
            "html": osm_buildings::COPYRIGHT,
            "collapsible": false,
        })],
        external_type: None,
        options: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_and_blank_base_urls_are_refused_naming_the_variable() {
        for raw in [None, Some(""), Some("   ")] {
            let error = checked_ion_base_url(raw).unwrap_err();
            assert!(
                error.starts_with("TILETOPIA_ION_BASE_URL is not set"),
                "{raw:?}: {error}"
            );
        }
    }

    #[test]
    fn malformed_base_urls_are_refused_naming_the_variable() {
        for raw in [
            "not a url",
            "tiles.example.com",
            "localhost:3000",
            "http://",
            "http:tiles.example.com",
            "ftp://tiles.example.com",
            "file:///srv/tiles",
        ] {
            let error = checked_ion_base_url(Some(raw)).unwrap_err();
            assert!(
                error.starts_with("TILETOPIA_ION_BASE_URL is "),
                "{raw}: {error}"
            );
        }
    }

    #[test]
    fn base_urls_with_more_than_an_origin_are_refused_naming_the_origin() {
        for raw in [
            "https://tiles.example.com/",
            "https://tiles.example.com/tiletopia",
            "https://tiles.example.com/tiletopia/",
            "https://tiles.example.com?region=eu",
            "https://tiles.example.com#top",
            "https://user:password@tiles.example.com",
        ] {
            let error = checked_ion_base_url(Some(raw)).unwrap_err();
            assert!(
                error.starts_with("TILETOPIA_ION_BASE_URL is ")
                    && error.contains("expected exactly \"https://tiles.example.com\""),
                "{raw}: {error}"
            );
        }
    }

    #[test]
    fn origins_are_accepted_unchanged() {
        for raw in [
            "http://localhost:3000",
            "http://localhost:5174",
            "http://127.0.0.1:38473",
            "http://[::1]:3000",
            "https://tiles.example.com",
            "https://tiles.example.com:8443",
        ] {
            assert_eq!(checked_ion_base_url(Some(raw)).as_deref(), Ok(raw));
        }
    }

    #[test]
    fn surrounding_whitespace_is_not_part_of_the_base_url() {
        assert_eq!(
            checked_ion_base_url(Some(" https://tiles.example.com\n")).as_deref(),
            Ok("https://tiles.example.com")
        );
    }
}
