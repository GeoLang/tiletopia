//! tiletopia-server: HTTP tile server and REST API
//!
//! Serves 3D Tiles tilesets, manages assets, streams tiles with
//! view-dependent LOD, and provides WebSocket for real-time data.

pub mod admin;
mod admin_storage;
pub mod alignment;
pub mod allowed_urls;
pub mod analysis;
pub mod analysis_tiles;
pub mod api_keys;
pub mod archives;
mod asset_clip;
mod asset_details;
pub mod asset_exports;
mod asset_failure;
mod asset_files;
pub(crate) mod asset_listing;
pub mod asset_tiles;
pub mod audit;
pub mod auth;
mod base_terrain;
pub mod bcf;
pub(crate) mod bcf_xml;
pub mod catalog;
pub mod change_reports;
pub mod cicd;
mod citygml_tiling;
mod clip_area;
pub mod clipping_polygon;
pub mod coarse_dem;
pub mod cog;
pub(crate) mod crs_search;
pub mod czml;
pub mod dashboard_files;
pub mod db;
pub mod drawing;
pub mod dxf_export;
pub mod edits;
pub(crate) mod element_query;
pub mod element_snap;
pub mod element_store;
pub mod elements;
pub mod elevation;
pub mod export;
mod external_tiler;
mod footprint;
pub mod geoprocessing;
pub mod geostatistics;
pub mod global_terrain;
mod horizon_occlusion;
pub mod hosted_documents;
pub mod http_cache;
pub mod ids_check;
pub mod imagery;
pub mod imagery_services;
pub mod ion_account;
pub mod ion_compat;
pub mod ion_geocode;
pub mod ion_s3_endpoint;
pub mod ion_upload;
pub mod job_queue;
pub mod job_schedule;
mod jp2;
pub mod key_usage;
mod kml_ground;
pub(crate) mod labels;
pub(crate) mod link_tokens;
pub mod mail;
pub mod map_tiles;
mod mcp;
pub mod model_versions;
mod netcdf_grid;
pub mod offline_export;
pub mod oidc;
pub mod organizations;
pub mod osm_buildings;
pub(crate) mod passwords;
mod past_disconnect;
pub mod photogrammetry;
pub mod premium_routes;
mod quantized_mesh_extensions;
mod raster_files;
pub mod reality_capture;
pub mod realtime;
pub(crate) mod request_limits;
pub mod rfc3339;
pub mod s3_client;
mod s3_import;
pub mod scheduler;
pub(crate) mod scratch_files;
mod section;
pub(crate) mod sessions;
pub mod sign_in;
pub(crate) mod single_sign_on;
pub mod source_options;
mod source_sets;
pub mod stac;
pub mod static_map;
pub mod stories_api;
pub mod story_content;
mod story_images;
mod story_sharing;
pub mod terrain_api;
pub mod terrain_bundle;
mod terrain_mosaic;
pub mod terrain_rgb;
mod tile_cache;
#[cfg(feature = "martin")]
pub mod tilesets;
mod tiling_output;
pub mod tilings;
pub(crate) mod tokens;
pub mod topojson;
pub mod upload;
pub mod users;
mod vector_files;
mod voxels;
pub mod webhooks;
pub mod world_imagery;
pub(crate) mod zip_unpack;

use asset_tiles::{LinkKey, TileAccess, TileKey};
use audit::AuditedResource;
use axum::{
    Extension, Router,
    extract::{Path, State},
    http::StatusCode,
    middleware,
    response::Json,
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Instant;
use tiletopia_core::mesh_tiler::MESH_BATCH_DIRECTORY;
use tower_http::cors::CorsLayer;
use uuid::Uuid;

/// Server application state.
pub struct AppState {
    pub db: Arc<db::Database>,
    pub data_dir: std::path::PathBuf,
    /// Where the terrain routes fetch SRTM tiles from, see
    /// [`tiletopia_terrain::dem_cache::srtm_base_url_from_env`].
    pub srtm_base_url: String,
    pub ion_base_url: String,
    pub s3_private_hosts: platform_webhook::PrivateHosts,
    pub staged_upload_ledgers: ion_s3_endpoint::StagedLedgers,
    pub job_queue: Arc<job_queue::JobQueue>,
    pub realtime: realtime::RealtimeState,
    /// Records the mutations that answered 2xx, written by
    /// [`audit::audit_middleware`] and read by `GET /api/v1/audit`.
    pub audit_log: Arc<audit::AuditLog>,
    pub catalog: catalog::OpenDataCatalog,
    pub started_at: Instant,
    /// Per-key request budgets. Process-local and fed by
    /// [`auth::auth_middleware`]; the keys themselves live in the database.
    pub api_key_rate_limiter: api_keys::RateLimiter,
    pub key_usage: Arc<key_usage::KeyUsage>,
    pub geocoder: Option<ion_geocode::Geocoder>,
    pub account_limits: users::AccountLimits,
    pub sign_in: sign_in::SignIn,
    /// Queues and delivers webhook events. Shared with [`job_queue::JobQueue`],
    /// which emits the job lifecycle events.
    pub webhooks: Arc<webhooks::WebhookQueue>,
    /// Shared with [`scheduler::Scheduler`], whose `prune_export_files` action
    /// reads the same job records the export routes do.
    pub export_engine: Arc<export::ExportEngine>,
    /// Runs the scheduled jobs that are due. Shares the database and
    /// [`job_queue::JobQueue`] the routes use, so a scheduled re-tile lands on
    /// the same queue an uploader's does.
    pub scheduler: Arc<scheduler::Scheduler>,
    pub cog_engine: cog::CogEngine,
    /// Shared, so the analysis tile engines can sample it from their own graph.
    pub elevation_store: Arc<elevation::DemStore>,
    pub analysis_engines: analysis_tiles::AnalysisEngines,
    pub imagery_layers: imagery::ImageryLayers,
    pub global_terrain: global_terrain::GlobalTerrain,
    pub osm_buildings: osm_buildings::OsmBuildings,
    pub world_imagery: Option<world_imagery::WorldImagery>,
    pub ids_check: Option<ids_check::IdsCheckSidecar>,
    /// Sources served under `/martin`. Filled in before [`router`] is called,
    /// because registering an archive is async and `router` is not.
    #[cfg(feature = "martin")]
    pub martin_backend: map_tiles::martin_backend::MartinTileBackend,
    /// Where the built PMTiles archives sit, see [`tilesets::tileset_dir`].
    #[cfg(feature = "martin")]
    pub tileset_dir: std::path::PathBuf,
    /// The build the tileset worker is running, so deleting that tileset kills
    /// its manby instead of leaving it to finish an archive nobody wants.
    #[cfg(feature = "martin")]
    pub current_tileset_build: tilesets::CurrentBuild,
}

impl AppState {
    /// The DEM stores every elevation query reads, in the order it reads them.
    pub fn elevation_sources(&self) -> elevation::ElevationSources {
        elevation::ElevationSources::new(
            Arc::clone(&self.elevation_store),
            self.data_dir.clone(),
            self.srtm_base_url.clone(),
        )
    }

    pub(crate) fn terrain_access(&self) -> base_terrain::TerrainAccess {
        base_terrain::TerrainAccess {
            data_dir: self.data_dir.clone(),
            global_ground: self.global_terrain.ground(),
        }
    }
}

/// A managed geospatial asset.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    pub id: Uuid,
    pub name: String,
    pub asset_type: AssetType,
    #[serde(serialize_with = "serialize_without_failure_cause")]
    pub status: AssetStatus,
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub created_at: jiff::Timestamp,
    pub tile_count: u64,
    pub size_bytes: u64,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// JWT `sub` of the creator, `None` for rows created before ownership
    /// existed. Never serialized: it is an internal authz field and would leak
    /// user ids to every reader of the asset list.
    #[serde(default, skip_serializing)]
    pub owner_id: Option<String>,
    #[serde(flatten)]
    pub tile_access: TileAccess,
}

pub fn may_modify_asset(claims: &auth::Claims, owner_id: Option<&str>) -> bool {
    claims.can_admin() || owner_id == Some(claims.sub.as_str())
}

pub fn may_view_asset(claims: &auth::Claims, owner_id: Option<&str>) -> bool {
    claims.can_admin() || owner_id == Some(claims.sub.as_str())
}

pub(crate) async fn viewable_asset(
    state: &AppState,
    id: Uuid,
    claims: &auth::Claims,
) -> Result<Asset, StatusCode> {
    state
        .db
        .get_asset(id)
        .await
        .map_err(|error| {
            tracing::error!("reading asset {id} failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .filter(|asset| may_view_asset(claims, asset.owner_id.as_deref()))
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetType {
    PointCloud,
    Terrain,
    Model,
    Imagery,
    Vector,
    Czml,
    Voxels,
    Kml,
    Geojson,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetStatus {
    Uploading,
    Tiling,
    Ready,
    Error,
    #[serde(rename = "data_error")]
    DataError,
}

impl AssetStatus {
    pub(crate) fn without_failure_cause(&self) -> &Self {
        match self {
            // clients of /api/v1 poll until the status is ready or error
            Self::DataError => &Self::Error,
            status => status,
        }
    }
}

fn serialize_without_failure_cause<S: serde::Serializer>(
    status: &AssetStatus,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    status.without_failure_cause().serialize(serializer)
}

/// Build the Axum router.
pub fn router(state: Arc<AppState>) -> Router {
    let rest_routes = rest_router(Arc::clone(&state));
    rest_routes
        .clone()
        .merge(mcp::mcp_routes(rest_routes, state))
}

fn rest_router(state: Arc<AppState>) -> Router {
    // Auth routes — placed BEFORE the auth middleware layer so they don't require auth
    let auth_routes = Router::new()
        .route("/api/v1/auth/signup", axum::routing::post(users::signup))
        .route("/api/v1/auth/login", axum::routing::post(users::login));

    // Admin routes — require Admin role
    let admin_routes = Router::new()
        .route("/api/v1/admin/stats", get(admin::get_stats))
        .route("/api/v1/admin/health", get(admin::get_health))
        .route("/api/v1/admin/users", get(admin::list_users))
        .route("/api/v1/admin/jobs", get(admin::list_jobs))
        .route(
            "/api/v1/admin/users/{id}",
            axum::routing::delete(admin::delete_user),
        )
        .route(
            "/api/v1/admin/users/{id}/role",
            axum::routing::put(admin::set_user_role),
        )
        .route(
            "/api/v1/admin/users/{id}/org",
            axum::routing::put(admin::set_user_org),
        )
        .layer(middleware::from_fn(users::require_admin));

    // Org routes (admin only)
    let org_routes = Router::new()
        .route(
            "/api/v1/orgs",
            get(users::list_orgs).post(users::create_org),
        )
        .layer(middleware::from_fn(users::require_admin));

    // Native asset writes — Edit tier, same gate as the Ion-compat
    // POST /v1/assets so an upload cannot be done at viewer level by going
    // through the native API instead. Asset reads stay on the main router.
    let asset_write_routes = Router::new()
        .merge(
            // the upload streams to disk, so it takes the same 4 GiB body as a
            // tileset build rather than axum's 2 MB default
            Router::new()
                .route("/api/v1/assets", axum::routing::post(upload::upload_asset))
                .layer(axum::extract::DefaultBodyLimit::max(
                    upload::MAX_UPLOAD_BYTES,
                )),
        )
        .route(
            "/api/v1/assets/{id}",
            axum::routing::delete(delete_asset).patch(set_asset_public),
        )
        .route(
            "/api/v1/assets/{id}/tile-key",
            axum::routing::post(replace_tile_key),
        )
        .route(
            "/api/v1/assets/{id}/tile",
            axum::routing::post(start_tiling),
        )
        .route("/api/v1/jobs/{id}/cancel", axum::routing::post(cancel_job))
        .layer(middleware::from_fn(users::require_editor));

    // Annotations are asset content, so writing one is an asset mutation: same
    // Edit tier as the writes above, plus the owner-or-admin check the handlers
    // do. Listing them stays on the main router behind may_view_asset.
    let annotation_write_routes = Router::new()
        .route(
            "/api/v1/assets/{id}/annotations",
            axum::routing::post(create_annotation),
        )
        .route(
            "/api/v1/assets/{id}/annotations/{annotation_id}",
            axum::routing::delete(delete_annotation),
        )
        .layer(middleware::from_fn(users::require_editor));

    // Realtime collaboration websocket. Any valid JWT may join a room; the gate
    // is a layer of its own so an anonymous handshake is refused before the
    // upgrade, and so it holds in the no-secret development mode too.
    let realtime_routes = Router::new()
        .route("/api/v1/realtime/{room}", get(realtime::ws_handler))
        .layer(middleware::from_fn(realtime::require_room_join));

    let tileset_read_routes = Router::new()
        .route("/api/v1/assets/{id}/tileset.json", get(get_tileset))
        .route("/api/v1/assets/{id}/tiles/{path}", get(get_tile))
        .route("/api/v1/assets/{id}/data/{path}", get(get_data_file))
        // an ifc piece over the job budget is itself tiled in mesh batches, so child tilesets nest two levels
        .route(
            &format!(
                "/api/v1/assets/{{id}}/{}/{{*path}}",
                job_queue::IFC_PIECE_DIRECTORY
            ),
            get(|state, link_key, Path((id, path))| {
                get_child_tileset_file(state, link_key, id, job_queue::IFC_PIECE_DIRECTORY, path)
            }),
        )
        .route(
            &format!("/api/v1/assets/{{id}}/{MESH_BATCH_DIRECTORY}/{{*path}}"),
            get(|state, link_key, Path((id, path))| {
                get_child_tileset_file(state, link_key, id, MESH_BATCH_DIRECTORY, path)
            }),
        )
        // brotli quality 5 saved 40% on balconies-a2 tiles at 36 MB/s a core, quality 9 saved 41% at 9 MB/s
        .layer(
            tower_http::compression::CompressionLayer::new()
                .quality(tower_http::CompressionLevel::Precise(5)),
        );

    let asset_tile_routes = tileset_read_routes
        .merge(imagery::imagery_routes())
        .merge(imagery_services::imagery_service_routes())
        .merge(czml::czml_routes())
        .merge(hosted_documents::hosted_document_routes())
        .merge(terrain_bundle::terrain_bundle_routes())
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            asset_tiles::require_tile_access,
        ));

    let app = Router::new()
        .route("/api/v1/assets", get(list_assets))
        .route("/api/v1/assets/{id}", get(get_asset))
        .merge(asset_tile_routes)
        .route("/api/v1/assets/{id}/annotations", get(list_annotations))
        .route("/api/v1/assets/{id}/jobs", get(list_asset_jobs))
        .route("/api/v1/jobs/{id}", get(get_job_status))
        .route("/api/v1/users/me", get(users::get_me).put(users::update_me))
        .route("/api/v1/users/names", get(users::get_user_names))
        .merge(asset_write_routes)
        .merge(annotation_write_routes)
        .merge(realtime_routes)
        .merge(admin_routes)
        .merge(admin_storage::admin_storage_routes())
        .merge(org_routes)
        .merge(organizations::organization_routes())
        .merge(sign_in::account_routes())
        .route("/api/v1/health", get(health))
        .merge(audit::audit_routes())
        .merge(catalog::catalog_routes())
        .merge(terrain_api::terrain_routes())
        .merge(terrain_bundle::terrain_bundle_list_routes())
        .merge(global_terrain::global_terrain_routes())
        .merge(osm_buildings::osm_buildings_routes())
        .merge(terrain_rgb::terrain_rgb_routes())
        .merge(ion_account::ion_account_routes())
        .merge(premium_routes::webhook_routes())
        .merge(premium_routes::export_routes())
        .merge(premium_routes::scheduler_routes())
        .merge(photogrammetry::photogrammetry_routes())
        .merge(premium_routes::stac_routes())
        .merge(premium_routes::cog_routes())
        // Batch 2: competitive gap-closing
        .merge(premium_routes::geoprocessing_routes())
        .merge(premium_routes::elevation_routes())
        .merge(premium_routes::static_map_routes())
        .merge(analysis::analysis_routes())
        .merge(analysis_tiles::analysis_tile_routes())
        .merge(premium_routes::geostatistics_routes())
        .merge(stories_api::story_routes())
        .merge(ion_compat::ion_compat_read_routes())
        .merge(ion_compat::ion_compat_write_routes())
        .merge(archives::archive_routes())
        .merge(asset_exports::asset_export_routes())
        .merge(clipping_polygon::clipping_polygon_routes())
        .merge(elements::element_routes())
        .merge(element_snap::snap_routes())
        .merge(bcf::bcf_routes())
        .merge(change_reports::change_report_routes())
        .merge(dxf_export::dxf_export_routes())
        .merge(section::section_routes())
        .merge(drawing::drawing_routes())
        .merge(alignment::alignment_routes())
        .merge(edits::edit_routes())
        .merge(ids_check::ids_check_routes())
        .merge(model_versions::model_version_routes());

    // merged before the auth layer below, so /martin needs a token like the rest
    // of the API. no source is public: there is nothing to mark one public with,
    // and an archive can hold anything that was dropped in the pmtiles directory.
    #[cfg(feature = "martin")]
    let app = app
        .merge(
            // martin_routes already carries its own state; with_state only retypes
            // the empty state so it can merge into an Arc<AppState> router
            map_tiles::martin_backend::martin_routes(
                state.martin_backend.clone(),
                Arc::clone(&state.db),
            )
            .with_state(()),
        )
        .route("/api/v1/tilesets", get(tilesets::list_tilesets))
        .route("/api/v1/tilesets/{id}", get(tilesets::get_tileset))
        .merge(
            // building an archive and deleting one are both asset-scale writes,
            // so they take the same Edit tier as an asset upload
            Router::new()
                .route(
                    "/api/v1/tilesets",
                    axum::routing::post(tilesets::upload_tileset),
                )
                .route(
                    "/api/v1/tilesets/{id}",
                    axum::routing::delete(tilesets::delete_tileset),
                )
                .layer(axum::extract::DefaultBodyLimit::max(
                    upload::MAX_UPLOAD_BYTES,
                ))
                .layer(middleware::from_fn(users::require_editor)),
        );

    // inside the auth layer, so a request with a bad token is refused before it
    // can leave a row. The role gates are per-router and sit further in still;
    // what keeps a refusal out of the trail is that only a 2xx is recorded.
    app.layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        audit::audit_middleware,
    ))
    .layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        auth::auth_middleware,
    ))
    .merge(auth_routes)
    .merge(sign_in::public_routes())
    .layer(middleware::from_fn_with_state(
        Arc::clone(&state),
        sessions::drop_ended_credentials,
    ))
    // s3 clients sign with the upload credential POST /v1/assets issued, never a JWT
    .merge(ion_s3_endpoint::ion_s3_routes())
    .layer(CorsLayer::permissive())
    .with_state(state)
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

#[derive(Debug, Deserialize)]
pub struct AssetQuery {
    pub q: Option<String>,
    pub tag: Option<String>,
    pub asset_type: Option<String>,
    pub status: Option<String>,
}

/// List assets visible to the caller. A token is required even in the
/// no-secret development mode, because the answer depends on who is asking.
async fn list_assets(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<AssetQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<Asset>>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    let has_filter = query.q.is_some()
        || query.tag.is_some()
        || query.asset_type.is_some()
        || query.status.is_some();

    let assets = if has_filter {
        state
            .db
            .search_assets(
                query.q.as_deref(),
                query.tag.as_deref(),
                query.asset_type.as_deref(),
                query.status.as_deref(),
            )
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    } else {
        state
            .db
            .list_assets()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };
    let visible = assets
        .into_iter()
        .filter(|a| may_view_asset(&claims, a.owner_id.as_deref()))
        .collect();
    Ok(Json(visible))
}

async fn get_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Asset>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    viewable_asset(&state, id, &claims).await.map(Json)
}

async fn delete_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let asset = state
        .db
        .get_asset(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let claims = users::claims_from_headers(&headers)?;
    if !may_modify_asset(&claims, asset.owner_id.as_deref()) {
        return Err(StatusCode::FORBIDDEN);
    }
    remove_asset(&state, &asset, &claims.sub).await
}

pub(crate) async fn remove_asset(
    state: &AppState,
    asset: &Asset,
    deleted_by: &str,
) -> Result<StatusCode, StatusCode> {
    let id = asset.id;
    model_versions::delete_asset(&state.db, &state.data_dir, id)
        .await
        .map_err(|error| {
            tracing::error!("deleting asset {id} failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;

    state.imagery_layers.forget(id);
    state.job_queue.cancel_jobs_of_asset(id);

    // Remove asset directory
    let asset_dir = state.data_dir.join(id.to_string());
    let _ = tokio::fs::remove_dir_all(&asset_dir).await;
    let _ = tokio::fs::remove_dir_all(terrain_bundle::asset_bundle_dir(&state.data_dir, id)).await;

    state
        .webhooks
        .emit(
            webhooks::WebhookEvent::AssetDeleted,
            asset.owner_id.as_deref(),
            serde_json::json!({
                "asset_id": id,
                "name": asset.name,
                "deleted_by": deleted_by,
            }),
        )
        .await;

    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct AssetPublicity {
    public: bool,
}

async fn set_asset_public(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
    Json(publicity): Json<AssetPublicity>,
) -> Result<Json<Asset>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    viewable_asset(&state, id, &claims).await?;
    state
        .db
        .set_asset_public(id, publicity.public)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    viewable_asset(&state, id, &claims).await.map(Json)
}

async fn replace_tile_key(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Asset>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    viewable_asset(&state, id, &claims).await?;
    state
        .db
        .set_tile_key(id, &TileKey::generate())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    viewable_asset(&state, id, &claims).await.map(Json)
}

async fn asset_file(
    state: &AppState,
    link_key: &LinkKey,
    id: Uuid,
    path: &str,
) -> Result<Vec<u8>, StatusCode> {
    if path.contains("..") || path.contains('\0') {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut missing_from = None;
    let data = loop {
        let tiling = tilings::live_tiling(&state.db, &state.data_dir, id)
            .await
            .map_err(|error| {
                tracing::error!("reading the tiling of asset {id} failed: {error}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .ok_or(StatusCode::NOT_FOUND)?;
        if missing_from == Some(tiling.id) {
            return Err(StatusCode::NOT_FOUND);
        }
        match tokio::fs::read(tiling.directory.join(path)).await {
            Ok(data) => break data,
            // a new tiling can replace this one and remove its folder before the read
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::IsADirectory
                        | std::io::ErrorKind::NotADirectory
                ) =>
            {
                missing_from = Some(tiling.id);
            }
            Err(error) => {
                tracing::error!("reading {path} of asset {id} failed: {error}");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    };
    if !path.ends_with(".json") {
        return Ok(data);
    }
    // tiletopia_core::Tileset cannot represent the external tiler's region bounding volumes
    link_key.add_to_tileset(data).map_err(|error| {
        tracing::error!("{path} of asset {id} is not JSON: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

async fn get_tileset(
    State(state): State<Arc<AppState>>,
    Extension(link_key): Extension<LinkKey>,
    Path(id): Path<Uuid>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], Vec<u8>), StatusCode> {
    let tileset = asset_file(&state, &link_key, id, "tileset.json").await?;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        tileset,
    ))
}

async fn get_tile(
    State(state): State<Arc<AppState>>,
    Extension(link_key): Extension<LinkKey>,
    Path((id, path)): Path<(Uuid, String)>,
) -> Result<Vec<u8>, StatusCode> {
    asset_file(&state, &link_key, id, &format!("tiles/{path}")).await
}

async fn get_child_tileset_file(
    State(state): State<Arc<AppState>>,
    Extension(link_key): Extension<LinkKey>,
    id: Uuid,
    directory: &str,
    path: String,
) -> Result<Vec<u8>, StatusCode> {
    asset_file(&state, &link_key, id, &format!("{directory}/{path}")).await
}

/// Tile content the external tiler wrote, which it references from tileset.json
/// as `data/RC0000.glb` rather than under `tiles/`.
async fn get_data_file(
    State(state): State<Arc<AppState>>,
    Extension(link_key): Extension<LinkKey>,
    Path((id, path)): Path<(Uuid, String)>,
) -> Result<Vec<u8>, StatusCode> {
    asset_file(&state, &link_key, id, &format!("data/{path}")).await
}

/// Start a tiling job for an uploaded asset.
async fn start_tiling(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<(StatusCode, Json<db::JobRecord>), (StatusCode, String)> {
    let asset = state
        .db
        .get_asset(id)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, String::new()))?
        .ok_or((StatusCode::NOT_FOUND, format!("no asset {id}")))?;
    let claims = users::claims_from_headers(&headers).map_err(|status| (status, String::new()))?;
    if !may_modify_asset(&claims, asset.owner_id.as_deref()) {
        return Err((StatusCode::FORBIDDEN, String::new()));
    }

    let job = scheduler::submit_retile_job(&state.db, &state.data_dir, &state.job_queue, id)
        .await
        .map_err(|error| match error {
            scheduler::RetileError::NoUploadedInput => (
                StatusCode::NOT_FOUND,
                format!("asset {id} has no uploaded input to tile"),
            ),
            scheduler::RetileError::ReadingJobs(_)
            | scheduler::RetileError::ReadingInput(_)
            | scheduler::RetileError::Submitting(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, String::new())
            }
        })?;

    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// The asset's tiling jobs, newest first. The upload response names the job it
/// queued, which only helps the session that did the uploading.
async fn list_asset_jobs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<db::JobRecord>>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    viewable_asset(&state, id, &claims).await?;
    state
        .db
        .list_jobs_for_asset(id)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn cancel_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<(StatusCode, Json<db::JobRecord>), (StatusCode, String)> {
    let claims = users::claims_from_headers(&headers).map_err(|status| (status, String::new()))?;
    let server_error = |error: sqlx::Error| {
        tracing::error!("cancelling job {id} failed: {error}");
        (StatusCode::INTERNAL_SERVER_ERROR, String::new())
    };
    let no_job = || (StatusCode::NOT_FOUND, format!("no job {id}"));
    let job = state
        .db
        .get_job(id)
        .await
        .map_err(server_error)?
        .ok_or_else(no_job)?;
    let asset = viewable_asset(&state, job.asset_id, &claims)
        .await
        .map_err(|_| no_job())?;
    if !may_modify_asset(&claims, asset.owner_id.as_deref()) {
        return Err((StatusCode::FORBIDDEN, String::new()));
    }

    let cancellation = state.job_queue.cancel(id).await.map_err(server_error)?;
    let job = state
        .db
        .get_job(id)
        .await
        .map_err(server_error)?
        .ok_or_else(no_job)?;
    match cancellation {
        job_queue::Cancellation::Cancelled => Ok((StatusCode::OK, Json(job))),
        job_queue::Cancellation::Stopping => Ok((StatusCode::ACCEPTED, Json(job))),
        job_queue::Cancellation::AlreadySettled => {
            Err((StatusCode::CONFLICT, format!("job {id} has already ended")))
        }
    }
}

async fn get_job_status(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Json<db::JobRecord>, auth::RefusedWithReason> {
    let claims = users::claims_from_headers(&headers)?;
    let job = state
        .db
        .get_job(id)
        .await
        .map_err(|error| {
            tracing::error!("reading job {id} failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    viewable_asset(&state, job.asset_id, &claims).await?;
    Ok(Json(job))
}

// ─── Annotation Endpoints ────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct CreateAnnotation {
    id: Option<String>,
    text: String,
    longitude: f64,
    latitude: f64,
    #[serde(default)]
    height: f64,
}

async fn list_annotations(
    State(state): State<Arc<AppState>>,
    Path(id): Path<Uuid>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<db::AnnotationRecord>>, StatusCode> {
    let claims = users::claims_from_headers(&headers)?;
    viewable_asset(&state, id, &claims).await?;
    let annotations = state
        .db
        .list_annotations(id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(annotations))
}

/// Claims allowed to write annotations on this asset, or the refusal. Behind
/// `require_editor`, so a valid token is always present and only the per-asset
/// owner-or-admin rule is left to check.
async fn annotation_writer(
    state: &AppState,
    asset_id: Uuid,
    headers: &axum::http::HeaderMap,
) -> Result<auth::Claims, StatusCode> {
    let asset = state
        .db
        .get_asset(asset_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let claims = users::claims_from_headers(headers)?;
    if !may_modify_asset(&claims, asset.owner_id.as_deref()) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(claims)
}

async fn create_annotation(
    State(state): State<Arc<AppState>>,
    Path(asset_id): Path<Uuid>,
    headers: axum::http::HeaderMap,
    Json(body): Json<CreateAnnotation>,
) -> Result<
    (
        StatusCode,
        Extension<AuditedResource>,
        Json<db::AnnotationRecord>,
    ),
    StatusCode,
> {
    let author = annotation_writer(&state, asset_id, &headers).await?.sub;

    let ann = db::AnnotationRecord {
        id: body
            .id
            .and_then(|s| Uuid::parse_str(&s).ok())
            .unwrap_or_else(Uuid::new_v4),
        asset_id,
        text: body.text,
        longitude: body.longitude,
        latitude: body.latitude,
        height: body.height,
        created_at: jiff::Timestamp::now(),
        created_by: Some(author),
    };
    state
        .db
        .create_annotation(&ann)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((
        StatusCode::CREATED,
        Extension(AuditedResource(ann.id.to_string())),
        Json(ann),
    ))
}

async fn delete_annotation(
    State(state): State<Arc<AppState>>,
    Path((asset_id, annotation_id)): Path<(Uuid, Uuid)>,
    headers: axum::http::HeaderMap,
) -> Result<StatusCode, StatusCode> {
    annotation_writer(&state, asset_id, &headers).await?;

    // scoped to the asset in the path, so owning one asset is not a way to
    // delete an annotation that hangs off someone else's
    let deleted = state
        .db
        .delete_annotation(asset_id, annotation_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if deleted == 0 {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}
