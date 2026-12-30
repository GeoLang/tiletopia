//! JWT authentication middleware.

use axum::{
    Json,
    extract::{Query, Request, State},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode, Uri,
        header::{AUTHORIZATION, CACHE_CONTROL, RETRY_AFTER},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::sync::Arc;

use crate::AppState;
use crate::allowed_urls::referer_is_allowed;
use crate::api_keys::{ApiKey, KEY_PREFIX, KeyCaller, RateLimitResult, Scope, hash_presented_key};
use crate::asset_tiles::presented_tile_keys;
use crate::combined_models::combined_models_opened_by;
use crate::ion_compat::resolve_asset;
use crate::{key_usage, users};
use tiletopia_core::mesh_tiler::MESH_BATCH_DIRECTORY;
use uuid::Uuid;

pub const TILETOPIA_READ_SCOPE: &str = "tiletopia:read";
pub const TILETOPIA_WRITE_SCOPE: &str = "tiletopia:write";
pub const TILETOPIA_RASTER_OPS_SCOPE: &str = "tiletopia:raster-ops";

/// JWT claims.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: usize,
    /// Role name: `admin`, `editor` or `viewer`. Read it through
    /// [`Claims::parsed_role`], never by comparing the string, so an unknown
    /// role is refused instead of landing in a tier.
    pub role: String,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedClaims {
    pub claims: Claims,
    authority: TokenAuthority,
}

#[derive(Debug, Clone)]
enum TokenAuthority {
    Platform,
    Tool(Vec<String>),
}

impl AuthenticatedClaims {
    pub fn can_write(&self) -> bool {
        match &self.authority {
            TokenAuthority::Platform => self.claims.can_write(),
            TokenAuthority::Tool(_) => {
                self.allows_scope(TILETOPIA_WRITE_SCOPE)
                    || self.allows_scope(TILETOPIA_RASTER_OPS_SCOPE)
            }
        }
    }

    pub(crate) fn can_use_editor_route(&self, method: &Method, path: &str) -> bool {
        match &self.authority {
            TokenAuthority::Platform => self.claims.can_write(),
            TokenAuthority::Tool(_) => self.allows_scope(match required_tool_scope(method, path) {
                TILETOPIA_READ_SCOPE => TILETOPIA_WRITE_SCOPE,
                scope => scope,
            }),
        }
    }

    pub fn can_admin(&self) -> bool {
        matches!(self.authority, TokenAuthority::Platform) && self.claims.can_admin()
    }

    pub(crate) fn is_tool(&self) -> bool {
        matches!(self.authority, TokenAuthority::Tool(_))
    }

    fn allows_scope(&self, required: &str) -> bool {
        match &self.authority {
            TokenAuthority::Platform => true,
            TokenAuthority::Tool(scopes) => scopes.iter().any(|scope| scope == required),
        }
    }
}

pub(crate) fn verify_token_with_secret(
    token: &str,
    secret: &str,
) -> Result<AuthenticatedClaims, StatusCode> {
    let verified =
        platform_auth::verify_token(token, secret).map_err(|_| StatusCode::UNAUTHORIZED)?;

    let (authority, role) = match verified.authority {
        platform_auth::TokenAuthority::Platform { role } => (
            TokenAuthority::Platform,
            role.ok_or(StatusCode::UNAUTHORIZED)?,
        ),
        platform_auth::TokenAuthority::Tool { scopes } => {
            (TokenAuthority::Tool(scopes), String::new())
        }
    };

    Ok(AuthenticatedClaims {
        claims: Claims {
            sub: verified.sub,
            exp: verified.exp,
            role,
        },
        authority,
    })
}

fn required_tool_scope(method: &Method, path: &str) -> &'static str {
    // each MCP tool call passes this check again as the REST request it makes
    if path_segments(path) == ["mcp"] {
        return TILETOPIA_READ_SCOPE;
    }
    if *method == Method::POST
        && matches!(
            path_segments(path).as_slice(),
            ["api", "v1", "raster-ops" | "image-periods"]
        )
    {
        return TILETOPIA_RASTER_OPS_SCOPE;
    }
    // a list of places is too long for the address of a GET
    if *method == Method::POST
        && matches!(
            path_segments(path)[..],
            ["api", "v1", "raster-values" | "raster-statistics"]
        )
    {
        return TILETOPIA_READ_SCOPE;
    }
    if path.starts_with(REALTIME_PREFIX)
        || !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
    {
        TILETOPIA_WRITE_SCOPE
    } else {
        TILETOPIA_READ_SCOPE
    }
}

pub(crate) fn authorize_request(
    token: &str,
    secret: &str,
    method: &Method,
    path: &str,
) -> Result<AuthenticatedClaims, StatusCode> {
    let authenticated = verify_token_with_secret(token, secret)?;
    authenticated
        .allows_scope(required_tool_scope(method, path))
        .then_some(authenticated)
        .ok_or(StatusCode::FORBIDDEN)
}

impl Claims {
    /// Parsed role, or `None` when the token carries a role we don't know.
    pub fn parsed_role(&self) -> Option<crate::users::UserRole> {
        crate::users::UserRole::from_claim(&self.role)
    }

    /// Edit tier: editor or admin.
    pub fn can_write(&self) -> bool {
        use crate::users::UserRole;
        matches!(
            self.parsed_role(),
            Some(UserRole::Admin) | Some(UserRole::Editor)
        )
    }

    /// Admin tier.
    pub fn can_admin(&self) -> bool {
        self.parsed_role() == Some(crate::users::UserRole::Admin)
    }
}

/// Whether auth was explicitly turned off with `TILETOPIA_AUTH_DISABLED=true`.
fn auth_disabled() -> bool {
    std::env::var("TILETOPIA_AUTH_DISABLED").as_deref() == Ok("true")
}

fn utf8_jwt_secret(value: Option<OsString>) -> Result<Option<String>, String> {
    value
        .map(|secret| {
            secret
                .into_string()
                .map_err(|_| "TILETOPIA_JWT_SECRET is set but not UTF-8".to_string())
        })
        .transpose()
}

/// Check the auth environment before serving. Returns Err when
/// `TILETOPIA_JWT_SECRET` is missing or too short, so the server refuses to
/// start rather than coming up with every write endpoint open. Explicitly
/// setting `TILETOPIA_AUTH_DISABLED=true` allows an unauthenticated run and
/// logs a loud warning.
///
/// The error text carries the secret's length, never the secret.
pub fn startup_check() -> Result<(), String> {
    let secret = utf8_jwt_secret(std::env::var_os("TILETOPIA_JWT_SECRET"))?;
    check_secret(secret.as_deref(), auth_disabled())
}

/// The [`startup_check`] rule over its two inputs, so it is testable without
/// touching process-global environment variables.
pub fn check_secret(secret: Option<&str>, auth_disabled: bool) -> Result<(), String> {
    if auth_disabled {
        // also on stderr: a warning this important must not depend on RUST_LOG
        const MSG: &str = "TILETOPIA_AUTH_DISABLED=true: the auth middleware is OFF, so any route with no role or owner check of its own is open to anonymous callers. Routes that check a role or an owner still need a token";
        eprintln!("WARNING: {MSG}");
        tracing::warn!("{MSG}");
        return Ok(());
    }
    let secret = secret.ok_or(
        "TILETOPIA_JWT_SECRET is not set. Set it to 32+ random bytes shared with the other \
         platform services, or set TILETOPIA_AUTH_DISABLED=true to run without auth.",
    )?;
    platform_auth::check_signing_secret("TILETOPIA_JWT_SECRET", secret)
        .map_err(|error| error.to_string())
}

/// Path prefix of the realtime collaboration WebSocket.
pub const REALTIME_PREFIX: &str = "/api/v1/realtime/";

/// Whether this request reads data the server shares with everyone. Map
/// libraries fetch these with no Authorization header, so they stay open.
///
/// Every arm matches whole path segments anchored at the root, and each one is a
/// route that exists. GET only. Anything not listed here is protected by default.
pub fn is_public_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    match path_segments(path).as_slice() {
        // generated and prebuilt quantized-mesh terrain and terrain-rgb.
        // terrain_bundle::list_bundles scopes its answer to who is asking, and
        // asset_tiles::require_tile_access checks a bundle named after an asset
        ["api", "v1", "terrain", rest @ ..] => !rest.is_empty(),

        // the op, z, x and y segments are all matched, so the POST compute
        // routes under /api/v1/analysis/ stay gated
        ["api", "v1", "analysis", "xyz", _, _, _, _] => true,

        // the list of satellite image collections and indices
        ["api", "v1", "image-periods"] => true,

        ["api", "v1", "buildings", "osm", "tileset.json"] => true,
        [
            "api",
            "v1",
            "buildings",
            "osm",
            "subtrees" | "content",
            _,
            _,
            _,
        ] => true,

        _ => false,
    }
}

pub fn is_asset_tile_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let segments = path_segments(path);
    let ["api", "v1", "assets", _, rest @ ..] = segments.as_slice() else {
        return false;
    };
    match rest {
        ["tileset.json" | "czml"] => true,
        ["documents", _, ..] => true,
        // the external tiler references its tile content as "data/RC0000.glb"
        ["tiles" | "data", _] => true,
        [
            crate::job_queue::IFC_PIECE_DIRECTORY | MESH_BATCH_DIRECTORY,
            _,
            ..,
        ] => true,
        ["imagery", "tilejson.json" | "wmts" | "tms"] => true,
        ["imagery", "tms", "tilemapresource.xml"] => true,
        ["imagery", "tms", _, _, _] => true,
        // an XYZ tile, and wmts/1.0.0/WMTSCapabilities.xml
        ["imagery", _, _, _] => true,
        _ => false,
    }
}

#[derive(Clone)]
pub(crate) struct LinkedElementRead {
    pub(crate) asset_ids: Vec<Uuid>,
}

fn asset_of_element_read<'a>(method: &Method, path: &'a str) -> Option<&'a str> {
    if *method != Method::GET {
        return None;
    }
    match path_segments(path).as_slice() {
        ["v1", "assets", id, "elements"]
        | ["v1", "assets", id, "elements", _]
        | ["v1", "assets", id, "elements", "properties", _]
        | ["v1", "assets", id, "groupings"]
        | ["v1", "assets", id, "schedule"]
        | ["v1", "assets", id, "schedule", "elements"]
        | ["v1", "assets", id, "groupings", _, "quantities"]
        | ["v1", "assets", id, "clash-tests"]
        | ["v1", "assets", id, "clash-tests", _, "clashes"]
        | ["v1", "assets", id, "tree", "children" | "parents"] => Some(id),
        _ => None,
    }
}

fn combined_model_of_read(method: &Method, path: &str) -> Option<Uuid> {
    if *method != Method::GET {
        return None;
    }
    match path_segments(path).as_slice() {
        ["api", "v1", "combined-models", id, "groupings"]
        | [
            "api",
            "v1",
            "combined-models",
            id,
            "groupings",
            _,
            "quantities",
        ]
        | ["api", "v1", "combined-models", id, "schedule"]
        | ["api", "v1", "combined-models", id, "schedule", "elements"] => Uuid::parse_str(id).ok(),
        _ => None,
    }
}

fn lists_combined_models_of_link(method: &Method, uri: &Uri) -> bool {
    *method == Method::GET
        && path_segments(uri.path()) == ["api", "v1", "combined-models"]
        && !presented_tile_keys(uri).is_empty()
}

async fn linked_element_read(
    state: &AppState,
    method: &Method,
    uri: &Uri,
) -> Result<Option<LinkedElementRead>, StatusCode> {
    if let Some(id) = combined_model_of_read(method, uri.path()) {
        let opened = combined_models_opened_by(state, &presented_tile_keys(uri), Some(id))
            .await
            .map_err(|error| {
                tracing::error!("reading combined model {id} for a link failed: {error}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
        return Ok(opened.first().map(|combined| LinkedElementRead {
            asset_ids: combined.models.iter().map(|model| model.asset_id).collect(),
        }));
    }
    let Some(id) = asset_of_element_read(method, uri.path()) else {
        return Ok(None);
    };
    let found = resolve_asset(state, id).await.map_err(|error| {
        tracing::error!("reading asset {id} for an element request failed: {error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(found
        .filter(|(asset, _)| asset.tile_access.is_opened_by(uri))
        .map(|(asset, _)| LinkedElementRead {
            asset_ids: vec![asset.id],
        }))
}

// axum never matches a route with an empty segment, so dropping them keeps a
// doubled slash from shifting the positions the patterns above rely on
fn path_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Header an API key is presented in.
pub const API_KEY_HEADER: &str = "X-Api-Key";

/// What a live API key needs to reach a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAccess {
    None,
    AnyKey,
    AnyOf(&'static [Scope]),
    AssetTiles,
}

/// Which routes an API key may reach, and with what scope.
///
/// Anything not listed refuses every key, so widening key access is a
/// deliberate edit here. A handler behind one of these reads the caller from the
/// [`KeyCaller`] extension, because a key has no JWT claims.
pub fn route_access(method: &Method, path: &str) -> RouteAccess {
    use RouteAccess::AnyOf;

    let segments = path_segments(path);
    let read_only = matches!(*method, Method::GET | Method::HEAD);
    let computes = matches!(*method, Method::GET | Method::POST);

    match segments.as_slice() {
        ["v1", "me"] if read_only => RouteAccess::AnyKey,

        // each MCP tool call passes this check again as the REST request it makes
        ["mcp"] => RouteAccess::AnyKey,

        ["v1", "assets"] if read_only => AnyOf(&[Scope::AssetsList, Scope::AssetsLimitedList]),
        ["v1", "assets"] if *method == Method::POST => AnyOf(&[Scope::AssetsWrite]),
        ["v1", "assets", _]
        | ["v1", "assets", _, "endpoint"]
        | ["v1", "assets", _, "elements"]
        | ["v1", "assets", _, "elements", _]
        | ["v1", "assets", _, "tree", "children" | "parents"]
        | ["v1", "assets", _, "groupings"]
        | ["v1", "assets", _, "schedule"]
        | ["v1", "assets", _, "schedule", "elements"]
        | ["v1", "assets", _, "clash-tests"]
        | ["v1", "assets", _, "clash-tests", _, "clashes"]
        | [
            "v1",
            "assets",
            _,
            "groupings",
            _,
            "quantities" | "quantities.csv" | "newest-quantities.csv",
        ]
        | ["v1", "assets", _, "elements", "properties", _]
        | ["assets", _, "elements", "properties"]
        | ["assets", _, "elements", "properties", _]
        | ["v1", "assets", _, "ecef"]
        | ["assets", _, "ecef"]
            if read_only =>
        {
            AnyOf(&[Scope::AssetsRead])
        }
        ["v1", "assets", _, "elements", _, "snap"] | ["assets", _, "elements", _, "snap"]
            if *method == Method::POST =>
        {
            AnyOf(&[Scope::AssetsRead])
        }
        ["v1", "assets", _] if matches!(*method, Method::PATCH | Method::DELETE) => {
            AnyOf(&[Scope::AssetsWrite])
        }
        ["v1", "assets", _, "labels"] if matches!(*method, Method::PUT | Method::DELETE) => {
            AnyOf(&[Scope::AssetsWrite])
        }
        ["v1", "assets", _, "uploadComplete"] if *method == Method::POST => {
            AnyOf(&[Scope::AssetsWrite])
        }

        ["v1", "assets", "clipping-polygon"] if *method == Method::POST => {
            AnyOf(&[Scope::AssetsWrite])
        }

        ["v1", "archives"]
        | ["v1", "archives", _]
        | ["v1", "archives", _, "download"]
        | ["v1", "assets", _, "archives"]
        | ["v1", "assets", _, "archives", _]
        | ["v1", "assets", _, "archives", _, "download"]
            if read_only =>
        {
            AnyOf(&[Scope::ArchivesRead])
        }
        ["v1", "archives"] | ["v1", "assets", _, "archives"] if *method == Method::POST => {
            AnyOf(&[Scope::ArchivesWrite])
        }
        ["v1", "archives", _] if matches!(*method, Method::PATCH | Method::DELETE) => {
            AnyOf(&[Scope::ArchivesWrite])
        }
        ["v1", "assets", _, "archives", _] if *method == Method::DELETE => {
            AnyOf(&[Scope::ArchivesWrite])
        }
        ["v1", "assets", _, "exports"] | ["v1", "assets", _, "exports", _] if read_only => {
            AnyOf(&[Scope::ExportsRead])
        }
        ["v1", "assets", _, "exports"] if *method == Method::POST => AnyOf(&[Scope::ExportsWrite]),

        ["v1", "labels"] if read_only => AnyOf(&[Scope::LabelsRead]),
        ["v1", "labels"] if *method == Method::POST => AnyOf(&[Scope::LabelsWrite]),
        ["v1", "labels", _] if matches!(*method, Method::PATCH | Method::DELETE) => {
            AnyOf(&[Scope::LabelsWrite])
        }

        ["v1", "geocode", "search" | "autocomplete"] | ["v1", "coordinate-reference-system"]
            if read_only =>
        {
            AnyOf(&[Scope::Geocode])
        }

        ["v2", "tokens"] | ["v2", "tokens", _] | ["api", "v1", "token-usage"] if read_only => {
            AnyOf(&[Scope::TokensRead])
        }
        ["v2", "tokens"] if *method == Method::POST => AnyOf(&[Scope::TokensWrite]),
        ["v2", "tokens", _] if matches!(*method, Method::PATCH | Method::DELETE) => {
            AnyOf(&[Scope::TokensWrite])
        }

        [
            "api",
            "v1",
            "combined-models",
            _,
            "groupings",
            _,
            "quantities.csv",
        ] if read_only => AnyOf(&[Scope::AssetsRead]),

        // catalog and dataset metadata
        ["api", "v1", "catalog" | "stac", ..] if read_only => AnyOf(&[Scope::CatalogRead]),

        // rendered output a caller downloads. the export arm consumes the path
        // whatever the method, so the analysis compute arm below cannot claim a
        // write to it
        ["api", "v1", "analysis", "export", ..] if read_only => AnyOf(&[Scope::RendersRead]),
        ["api", "v1", "analysis", "export", ..] => RouteAccess::None,

        ["api", "v1", "elevation", ..] if computes => AnyOf(&[Scope::ElevationRead]),

        ["api", "v1", "analysis", ..] if computes => AnyOf(&[Scope::AnalysisRun]),

        _ => RouteAccess::None,
    }
}

fn reads_key_from_query(access: RouteAccess) -> bool {
    match access {
        RouteAccess::AssetTiles => true,
        RouteAccess::AnyOf(scopes) => scopes.iter().all(|scope| {
            matches!(
                scope,
                Scope::AssetsList | Scope::AssetsLimitedList | Scope::AssetsRead | Scope::Geocode
            )
        }),
        RouteAccess::None | RouteAccess::AnyKey => false,
    }
}

#[derive(Deserialize)]
struct IonQuery {
    access_token: Option<String>,
}

/// The API key a request presents, if any: `X-Api-Key`, a Bearer token with the
/// key prefix, or `access_token` in the query where CesiumJS sends it.
pub(crate) fn presented_api_key(
    headers: &HeaderMap,
    uri: &Uri,
    access: RouteAccess,
) -> Option<String> {
    let in_header = headers
        .get(API_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|presented| !presented.is_empty());
    if let Some(presented) = in_header {
        return Some(presented.to_string());
    }
    // cesiumjs puts its built-in ion token in the query even when the app sends an Authorization header
    if headers.contains_key(AUTHORIZATION) {
        return platform_auth::bearer_token(headers)
            .filter(|token| token.starts_with(KEY_PREFIX))
            .map(str::to_string);
    }
    if !reads_key_from_query(access) {
        return None;
    }
    let Query(query) = Query::<IonQuery>::try_from_uri(uri).ok()?;
    query.access_token.filter(|presented| match access {
        RouteAccess::AssetTiles => presented.starts_with(KEY_PREFIX),
        _ => !presented.is_empty(),
    })
}

/// A refusal naming the reason class. Never the key, and never which key.
/// Boxed, so the error arm of [`authorize_api_key`] stays small.
fn key_refusal(status: StatusCode, reason: &str) -> Box<Response> {
    Box::new((status, Json(serde_json::json!({ "error": reason }))).into_response())
}

/// Authorize a request that presented an API key: resolve the digest, check
/// expiry, the account behind it, the page it is used from and its scopes, then
/// spend a request from the rate limiter.
///
/// Every failure is a refusal, so a bad or over-budget key never falls back to
/// the JWT path.
pub(crate) async fn authorize_api_key(
    state: &AppState,
    headers: &HeaderMap,
    presented: String,
    access: RouteAccess,
) -> Result<Arc<KeyCaller>, Box<Response>> {
    let hash = hash_presented_key(&presented)
        .ok_or_else(|| key_refusal(StatusCode::UNAUTHORIZED, "malformed api key"))?;
    let lookup_failed = |error: sqlx::Error| {
        tracing::error!("api key lookup failed: {error}");
        key_refusal(StatusCode::INTERNAL_SERVER_ERROR, "api key lookup failed")
    };

    let key = state
        .db
        .api_key_by_hash(&hash)
        .await
        .map_err(lookup_failed)?
        .ok_or_else(|| key_refusal(StatusCode::UNAUTHORIZED, "unknown api key"))?;
    if key.grant.expired_at(jiff::Timestamp::now()) {
        return Err(key_refusal(StatusCode::UNAUTHORIZED, "expired api key"));
    }

    // read on every request, so a key follows its creator's role and stops with the account
    let claims = users::claims_of_stored_subject(&state.db, &key.created_by.to_string())
        .await
        .map_err(lookup_failed)?;
    if claims.parsed_role().is_none() {
        return Err(key_refusal(
            StatusCode::UNAUTHORIZED,
            "the account of this api key is gone",
        ));
    }

    if let Some(allowed_urls) = &key.grant.allowed_urls
        && !referer_is_allowed(allowed_urls, headers)
    {
        return Err(key_refusal(
            StatusCode::FORBIDDEN,
            "api key not permitted from this page",
        ));
    }

    let allowed = match access {
        RouteAccess::None => false,
        RouteAccess::AnyKey => true,
        RouteAccess::AnyOf(scopes) => scopes.iter().any(|scope| key.grant.allows(*scope)),
        RouteAccess::AssetTiles => key.grant.allows(Scope::AssetsRead),
    };
    if !allowed {
        return Err(key_refusal(
            StatusCode::FORBIDDEN,
            "api key not permitted on this route",
        ));
    }

    // one visitor of a page loads hundreds of tiles a second
    if access != RouteAccess::AssetTiles {
        spend_request(state, &key).await?;
    }

    Ok(Arc::new(KeyCaller {
        key,
        claims,
        presented,
    }))
}

async fn spend_request(state: &AppState, key: &ApiKey) -> Result<(), Box<Response>> {
    match state
        .api_key_rate_limiter
        .check_rate_limit(key.id, &key.tier.limits())
        .await
    {
        RateLimitResult::Allowed => Ok(()),
        RateLimitResult::Denied {
            reason,
            retry_after_ms,
        } => {
            // seconds for the standard header, milliseconds in the body for a
            // caller that wants to retry sooner than a whole second
            let retry_after_seconds = retry_after_ms.div_ceil(1000).max(1);
            Err(Box::new(
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(RETRY_AFTER, retry_after_seconds.to_string())],
                    Json(serde_json::json!({
                        "error": reason,
                        "retry_after_ms": retry_after_ms,
                        "retry_after_seconds": retry_after_seconds,
                    })),
                )
                    .into_response(),
            ))
        }
    }
}

#[cfg(feature = "martin")]
async fn is_keyed_tileset_read(
    state: &AppState,
    method: &Method,
    uri: &Uri,
) -> Result<bool, StatusCode> {
    let segments = path_segments(uri.path());
    let ["martin", source_id, ..] = segments.as_slice() else {
        return Ok(false);
    };
    if *method != Method::GET {
        return Ok(false);
    }
    let tileset = state
        .db
        .tileset_of_source(source_id)
        .await
        .map_err(|error| {
            tracing::error!("reading the tileset of source {source_id} failed: {error}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(tileset.is_some_and(|tileset| tileset.tile_key.is_in_query(uri)))
}

/// Bearer token for a request: the `Authorization` header, or on the realtime
/// WebSocket path a `Sec-WebSocket-Protocol: bearer, <jwt>` offer.
///
/// The subprotocol form is there because a browser cannot set the Authorization
/// header on a WebSocket handshake. It is preferred over a query parameter
/// because proxies do not log request headers. It is scoped to the realtime
/// path, so nowhere else does a subprotocol act as a credential.
pub fn request_token<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    let header_token = platform_auth::bearer_header_value(headers, "Authorization");

    let token = match header_token {
        Some(token) => Some(token),
        None if uri.path().starts_with(REALTIME_PREFIX) => {
            platform_auth::subprotocol_token(headers)
        }
        None => None,
    };
    token.filter(|t| !t.is_empty())
}

pub(crate) fn names_global_layer(state: &AppState, ion_id: &str) -> bool {
    state.global_terrain.is_named_by_ion_id(ion_id)
        || state.global_terrain.bathymetry_is_named_by_ion_id(ion_id)
        || state.osm_buildings.is_named_by_ion_id(ion_id)
        || state
            .world_imagery
            .as_ref()
            .is_some_and(|imagery| imagery.is_named_by_ion_id(ion_id))
}

fn is_global_layer_endpoint(state: &AppState, method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let segments = path_segments(path);
    // createWorldTerrainAsync, createOsmBuildingsAsync and createWorldImageryAsync take no token option and ask for fixed asset ids
    matches!(
        segments.as_slice(),
        ["v1", "assets", id, "endpoint"] if names_global_layer(state, id)
    )
}

pub struct RefusedWithReason(StatusCode);

impl From<StatusCode> for RefusedWithReason {
    fn from(status: StatusCode) -> Self {
        Self(status)
    }
}

impl IntoResponse for RefusedWithReason {
    fn into_response(self) -> Response {
        let reason = match self.0 {
            StatusCode::UNAUTHORIZED => "the request has no valid token",
            StatusCode::FORBIDDEN => "the token does not allow this request",
            StatusCode::NOT_FOUND => "not found",
            _ => "the server could not read its database or its settings, see its log",
        };
        (self.0, Json(serde_json::json!({ "error": reason }))).into_response()
    }
}

fn not_stored(mut response: Response) -> Response {
    let no_store = HeaderValue::from_static("no-store");
    response.headers_mut().insert(CACHE_CONTROL, no_store);
    response
}

/// Auth middleware — validates the JWT in the Authorization header, or the API
/// key `presented_api_key` finds.
///
/// If `TILETOPIA_JWT_SECRET` is not set, auth is disabled (open access);
/// [`startup_check`] is what keeps the serve path from reaching that state by
/// accident.
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Result<Response, RefusedWithReason> {
    // explicit opt-out wins, so "disabled" means the same thing here as it does
    // at startup even when a secret happens to be present
    if auth_disabled() {
        return Ok(next.run(request).await);
    }

    let secret = utf8_jwt_secret(std::env::var_os("TILETOPIA_JWT_SECRET")).map_err(|error| {
        tracing::error!("{error}");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    // If no secret configured, allow all requests (development mode)
    let Some(secret) = secret else {
        return Ok(next.run(request).await);
    };

    // Health endpoint is always public
    if request.uri().path() == "/api/v1/health"
        || request.uri().path().starts_with("/api/v1/auth/")
        || request.uri().path().starts_with("/api/v1/stories/share/")
    {
        return Ok(next.run(request).await);
    }

    if is_public_read(request.method(), request.uri().path())
        || is_asset_tile_read(request.method(), request.uri().path())
        || is_global_layer_endpoint(&state, request.method(), request.uri().path())
    {
        return Ok(next.run(request).await);
    }

    #[cfg(feature = "martin")]
    if is_keyed_tileset_read(&state, request.method(), request.uri()).await? {
        return Ok(next.run(request).await);
    }

    if let Some(link) = linked_element_read(&state, request.method(), request.uri()).await? {
        request.extensions_mut().insert(link);
        return Ok(not_stored(next.run(request).await));
    }
    if lists_combined_models_of_link(request.method(), request.uri()) {
        return Ok(not_stored(next.run(request).await));
    }

    // a key is the credential for the request that sends it: a bad key is
    // refused rather than falling back to whatever bearer token came with it
    let access = route_access(request.method(), request.uri().path());
    if let Some(presented) = presented_api_key(request.headers(), request.uri(), access) {
        let caller = match authorize_api_key(&state, request.headers(), presented, access).await {
            Ok(caller) => caller,
            Err(refusal) => return Ok(*refusal),
        };
        let key_id = caller.key.id;
        request.extensions_mut().insert(caller);
        let response = next.run(request).await;
        return Ok(key_usage::counted(&state.key_usage, key_id, response));
    }

    let token = request_token(request.headers(), request.uri()).ok_or(StatusCode::UNAUTHORIZED)?;

    let _claims = authorize_request(token, &secret, request.method(), request.uri().path())?;

    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn live_expiry() -> i64 {
        jiff::Timestamp::now().as_second() + 300
    }

    fn signed(claims: serde_json::Value) -> String {
        encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn tool_tokens_need_the_exact_operation_scope() {
        let read = signed(serde_json::json!({
            "sub": "user-1",
            "exp": live_expiry(),
            "token_use": "tool",
            "scope": [TILETOPIA_READ_SCOPE]
        }));
        assert!(authorize_request(&read, SECRET, &Method::GET, "/api/v1/assets").is_ok());
        assert_eq!(
            authorize_request(&read, SECRET, &Method::POST, "/api/v1/assets").unwrap_err(),
            StatusCode::FORBIDDEN
        );

        let wrong_service = signed(serde_json::json!({
            "sub": "user-1",
            "exp": live_expiry(),
            "token_use": "tool",
            "scope": ["ptolemy:read"]
        }));
        assert_eq!(
            authorize_request(&wrong_service, SECRET, &Method::GET, "/api/v1/assets").unwrap_err(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn the_raster_ops_scope_opens_one_route_and_the_write_scope_does_not_open_it() {
        let tool = |scope: &str| {
            let token = signed(serde_json::json!({
                "sub": "user-1", "exp": live_expiry(), "token_use": "tool",
                "scope": [TILETOPIA_READ_SCOPE, scope]
            }));
            verify_token_with_secret(&token, SECRET).unwrap()
        };
        let (raster_ops, write) = (
            tool(TILETOPIA_RASTER_OPS_SCOPE),
            tool(TILETOPIA_WRITE_SCOPE),
        );
        let run = (Method::POST, "/api/v1/raster-ops");
        assert!(raster_ops.can_use_editor_route(&run.0, run.1));
        assert!(!write.can_use_editor_route(&run.0, run.1));
        for (method, path) in [
            (Method::POST, "/api/v1/assets"),
            (Method::GET, "/api/v1/webhooks"),
            (Method::DELETE, "/api/v1/raster-ops"),
        ] {
            assert!(!raster_ops.can_use_editor_route(&method, path), "{path}");
            assert!(write.can_use_editor_route(&method, path), "{path}");
        }
    }

    #[test]
    fn a_tool_token_cannot_fall_back_to_a_role() {
        let token = signed(serde_json::json!({
            "sub": "user-1",
            "exp": live_expiry(),
            "role": "admin",
            "token_use": "tool",
            "scope": [TILETOPIA_READ_SCOPE]
        }));
        assert_eq!(
            authorize_request(&token, SECRET, &Method::GET, "/api/v1/assets").unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn resource_ownership_does_not_replace_a_missing_operation_scope() {
        let token = signed(serde_json::json!({
            "sub": "user-1",
            "exp": live_expiry(),
            "token_use": "tool",
            "scope": [TILETOPIA_READ_SCOPE]
        }));
        let authenticated = verify_token_with_secret(&token, SECRET).unwrap();
        assert!(crate::may_modify_asset(
            &authenticated.claims,
            Some("user-1")
        ));
        assert_eq!(
            authorize_request(&token, SECRET, &Method::POST, "/api/v1/assets").unwrap_err(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn malformed_and_unknown_tool_claims_are_unauthorized() {
        for claims in [
            serde_json::json!({
                "sub": "user-1", "exp": live_expiry(), "token_use": "tool"
            }),
            serde_json::json!({
                "sub": "user-1", "exp": live_expiry(), "token_use": "tool", "scope": "tiletopia:read"
            }),
            serde_json::json!({
                "sub": "user-1", "exp": live_expiry(), "token_use": "other", "scope": [TILETOPIA_READ_SCOPE]
            }),
        ] {
            let token = signed(claims);
            assert_eq!(
                authorize_request(&token, SECRET, &Method::GET, "/api/v1/assets").unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
        }
    }

    #[test]
    fn platform_roles_keep_the_existing_authority() {
        let editor = signed(serde_json::json!({
            "sub": "user-1", "exp": live_expiry(), "role": "editor"
        }));
        let viewer = signed(serde_json::json!({
            "sub": "user-1", "exp": live_expiry(), "role": "viewer"
        }));
        assert!(
            authorize_request(&editor, SECRET, &Method::POST, "/api/v1/assets")
                .unwrap()
                .can_write()
        );
        assert!(
            !authorize_request(&viewer, SECRET, &Method::POST, "/api/v1/assets")
                .unwrap()
                .can_write()
        );
    }

    #[test]
    fn missing_secret_refuses_startup() {
        let err = check_secret(None, false).unwrap_err();
        assert!(err.contains("TILETOPIA_JWT_SECRET is not set"));
    }

    #[test]
    fn a_blank_secret_of_any_length_refuses_startup() {
        for secret in ["", " ", &" ".repeat(32), &"\t\n".repeat(20)] {
            assert_eq!(
                check_secret(Some(secret), false).unwrap_err(),
                "TILETOPIA_JWT_SECRET is empty or only whitespace",
                "{secret:?}"
            );
        }
    }

    #[test]
    fn short_secret_refuses_startup() {
        let err = check_secret(Some("short-secret"), false).unwrap_err();
        assert!(err.contains("need at least 32"));
        // the error must not leak the secret itself
        assert!(!err.contains("short-secret"));
    }

    #[test]
    fn long_secret_starts() {
        assert!(check_secret(Some("0123456789abcdef0123456789abcdef"), false).is_ok());
    }

    #[test]
    fn explicit_opt_out_starts_without_secret() {
        assert!(check_secret(None, true).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_secret_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let error =
            utf8_jwt_secret(Some(std::ffi::OsStr::from_bytes(&[0xff]).to_owned())).unwrap_err();
        assert_eq!(error, "TILETOPIA_JWT_SECRET is set but not UTF-8");
    }

    #[test]
    fn nested_child_tileset_reads_are_asset_tile_reads() {
        for path in [
            "/api/v1/assets/abc/ifc-pieces/3/tileset.json",
            "/api/v1/assets/abc/ifc-pieces/3/mesh-batches/0/tiles/037.glb",
            "/api/v1/assets/abc/mesh-batches/1/tiles/037.glb",
        ] {
            assert!(is_asset_tile_read(&Method::GET, path), "GET {path}");
        }
        assert!(!is_asset_tile_read(
            &Method::GET,
            "/api/v1/assets/abc/ifc-pieces"
        ));
        assert!(!is_asset_tile_read(
            &Method::GET,
            "/api/v1/assets/abc/elements/3/volume"
        ));
    }

    #[test]
    fn ion_asset_reads_are_gated() {
        for path in ["/v1/assets", "/v1/assets/1", "/v1/assets/1/endpoint"] {
            assert!(!is_public_read(&Method::GET, path), "GET {path}");
        }
    }

    #[test]
    fn terrain_reads_are_public() {
        assert!(is_public_read(&Method::GET, "/api/v1/terrain/layer.json"));
        assert!(is_public_read(&Method::GET, "/api/v1/terrain/12/2200/1400"));
        // a prebuilt bundle is the same tile layer from a directory
        assert!(is_public_read(&Method::GET, "/api/v1/terrain/bundles"));
        assert!(is_public_read(
            &Method::GET,
            "/api/v1/terrain/bundles/alps/layer.json"
        ));
        assert!(is_public_read(
            &Method::GET,
            "/api/v1/terrain/bundles/alps/9/271/183.terrain"
        ));
    }

    #[test]
    fn writes_never_ride_the_read_exemption() {
        for path in [
            "/api/v1/terrain/layer.json",
            "/api/v1/assets/abc/tileset.json",
            "/v1/assets",
        ] {
            assert!(!is_public_read(&Method::POST, path), "POST {path}");
            assert!(!is_public_read(&Method::PUT, path), "PUT {path}");
            assert!(!is_public_read(&Method::DELETE, path), "DELETE {path}");
        }
    }

    #[test]
    fn non_tile_reads_stay_gated() {
        assert!(!is_public_read(&Method::GET, "/api/v1/elevation/point"));
        // the analysis compute routes, next to the public analysis tiles
        assert!(!is_public_read(&Method::GET, "/api/v1/analysis/terrain"));
        assert!(!is_public_read(&Method::GET, "/api/v1/analysis/xyz"));
        assert!(!is_public_read(
            &Method::GET,
            "/api/v1/analysis/xyz/hillshade/12/2132"
        ));
        // an export is one request costing millions of pixels, never anonymous
        assert!(!is_public_read(
            &Method::GET,
            "/api/v1/analysis/export/hillshade"
        ));
        // an asset's jobs sit under the same prefix as its public tiles
        assert!(!is_public_read(&Method::GET, "/api/v1/assets/abc/jobs"));
        // the realtime websocket needs a token like any other non-tile route
        assert!(!is_public_read(&Method::GET, "/api/v1/realtime/room-1"));
        // a stac search reaches an upstream catalog
        assert!(!is_public_read(&Method::GET, "/api/v1/stac/search"));
    }

    #[test]
    fn asset_tile_routes_are_checked_per_asset_and_never_public() {
        for path in [
            "/api/v1/assets/8d1f/tileset.json",
            "/api/v1/assets/8d1f/tiles/root.glb",
            "/api/v1/assets/8d1f/tiles/037.glb",
            "/api/v1/assets/8d1f/tiles/0.b3dm",
            "/api/v1/assets/8d1f/imagery/tilejson.json",
            "/api/v1/assets/8d1f/imagery/12/2132/1493.png",
            "/api/v1/assets/8d1f/imagery/wmts",
            "/api/v1/assets/8d1f/imagery/wmts/1.0.0/WMTSCapabilities.xml",
            "/api/v1/assets/8d1f/imagery/tms/tilemapresource.xml",
            "/api/v1/assets/8d1f/imagery/tms",
            "/api/v1/assets/8d1f/imagery/tms/12/2132/2602.png",
            "/api/v1/assets/8d1f/czml",
            "/api/v1/assets/8d1f/documents/icons/pin.png",
        ] {
            assert!(is_asset_tile_read(&Method::GET, path), "GET {path}");
            assert!(!is_public_read(&Method::GET, path), "GET {path}");
        }
    }

    #[test]
    fn shared_reads_classify_public() {
        for path in [
            "/api/v1/terrain/layer.json",
            "/api/v1/terrain/12/2200/1400",
            "/api/v1/terrain/rgb/12/2200/1400",
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png",
            "/api/v1/analysis/xyz/slope/12/2132/1493.png",
        ] {
            assert!(is_public_read(&Method::GET, path), "GET {path}");
        }
    }

    /// The shapes the old substring matcher let through. Each of these would
    /// have been an anonymous read of an authenticated route.
    #[test]
    fn crafted_paths_no_longer_ride_the_exemption() {
        for path in [
            // "/tiles/" under an authenticated prefix
            "/api/v1/users/me/tiles/",
            "/api/v1/users/me/tiles/1",
            "/api/v1/orgs/acme/tiles/x",
            "/api/v1/admin/stats/tiles/x",
            // the whole API mounted under a second prefix, the alias shape
            "/tiles/v1/catalog",
            "/tiles/v1/users/me",
            "/tiles/v1/assets/8d1f/tiles/0.b3dm",
            "/tiles/v1/terrain/layer.json",
            // a crafted suffix or segment named like the public ones
            "/api/v1/admin/stats/tileset.json",
            "/api/v1/catalog/tileset.json",
            // nested tile paths: the route captures one segment and the tilers
            // never emit these, so the matcher agrees with the router instead of
            // exempting a shape that can only 404
            "/api/v1/assets/8d1f/tiles/0/0/0.b3dm",
            "/api/v1/assets/8d1f/tiles/a/b",
            // near-misses on the anchored prefixes
            "/api/v1/assets",
            "/api/v1/assets/8d1f",
            "/api/v1/assets/8d1f/annotations",
            "/api/v1/assets/8d1f/imagery",
            "/api/v1/assets/8d1f/imagery/12/2132",
            "/api/v1/assets/8d1f/imagery/tms/12",
            "/api/v1/terrain",
            "/api/v1/terrain-rgb/12/2200/1400",
            "/v1/assetsandmore",
            "/v1/tokens",
            "/v1/tokens/42",
            // not anchored at the root
            "/proxy/api/v1/terrain/layer.json",
            "/proxy/api/v1/assets/8d1f/tileset.json",
        ] {
            assert!(!is_public_read(&Method::GET, path), "GET {path}");
            assert!(!is_asset_tile_read(&Method::GET, path), "GET {path}");
        }
    }

    #[test]
    fn element_routes_are_never_a_public_read() {
        for path in [
            "/v1/assets/42/elements",
            "/v1/assets/42/elements/",
            "/v1/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH",
            "/v1/assets/42/elements/search",
            "/v1/assets/42/elements/aggregate",
            "/v1/assets/42/elements/properties",
            "/v1/assets/42/elements/property-index",
            "/v1/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH/properties",
            "/v1/assets/42/tree/children",
            "/v1/assets/42/tree/children/",
            "/v1/assets/42/tree/parents",
            "/v1//assets/42/elements",
            "//v1/assets/42//elements",
            "/v1/assets/42/%65lements",
            "/v1/assets/42/ELEMENTS",
            "/v1/assets/42/%2Felements",
            "/v1/assets/42%2Felements/search",
            "/v1/assets/42/endpoint/../elements",
            "/v1/assets/42/endpoint/elements",
        ] {
            assert!(!is_public_read(&Method::GET, path), "GET {path}");
        }
    }

    #[test]
    fn each_method_of_ions_asset_routes_needs_its_own_scope() {
        for path in [
            "/v1/assets/42",
            "/v1/assets/42/endpoint",
            "/v1/assets/42/elements",
            "/v1/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH",
            "/v1/assets/42/elements/search",
            "/v1/assets/42/tree/children",
            "/v1/assets/42/tree/parents",
            "/v1/assets/42/ecef",
            "/assets/42/ecef",
            "/v1/assets/42/elements/properties/values",
            "/assets/42/elements/properties",
            "/assets/42/elements/properties/Pset_WallCommon.FireRating",
        ] {
            assert_eq!(
                route_access(&Method::GET, path),
                RouteAccess::AnyOf(&[Scope::AssetsRead]),
                "{path}"
            );
        }
        for path in [
            "/v1/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH/snap",
            "/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH/snap",
        ] {
            assert_eq!(
                route_access(&Method::POST, path),
                RouteAccess::AnyOf(&[Scope::AssetsRead]),
                "{path}"
            );
            assert_eq!(route_access(&Method::GET, path), RouteAccess::None);
        }
        assert_eq!(
            route_access(&Method::GET, "/v1/assets"),
            RouteAccess::AnyOf(&[Scope::AssetsList, Scope::AssetsLimitedList])
        );
        for (method, path) in [
            (Method::POST, "/v1/assets"),
            (Method::PATCH, "/v1/assets/42"),
            (Method::DELETE, "/v1/assets/42"),
            (Method::PUT, "/v1/assets/42/labels"),
            (Method::DELETE, "/v1/assets/42/labels"),
            (Method::POST, "/v1/assets/42/uploadComplete"),
        ] {
            assert_eq!(
                route_access(&method, path),
                RouteAccess::AnyOf(&[Scope::AssetsWrite]),
                "{method} {path}"
            );
        }
        for (method, path) in [
            (Method::PUT, "/v1/assets"),
            (Method::DELETE, "/v1/assets"),
            (Method::POST, "/v1/assets/compare"),
            (Method::POST, "/v1/assets/42/endpoint"),
            (Method::PATCH, "/v1/assets/42/labels"),
            (Method::PUT, "/v1/assets/42/elements/abc"),
            (Method::DELETE, "/v1/assets/42/elements"),
        ] {
            assert_eq!(
                route_access(&method, path),
                RouteAccess::None,
                "{method} {path}"
            );
        }
        for path in [
            "/v1/assets/42/uploadComplete",
            "/v1/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH/volume",
            "/v1/assets/42/element-edits",
            "/v1/assets/42/bcf/topics",
            "/v1/assets/42/dxf",
            "/v1/assets/42/section",
            "/v1/assets/42/%65lements",
            "/v1/assets/42/ELEMENTS",
            "/v1/assets/42%2Felements/search",
            "/v1/assets/42/endpoint/../elements",
            "/v1/assetsandmore",
            "/api/v1/assets/42/endpoint",
        ] {
            assert_eq!(
                route_access(&Method::GET, path),
                RouteAccess::None,
                "{path}"
            );
        }
    }

    /// A query string never reaches this function (axum hands it the path only),
    /// but assert it anyway so a caller that passes a full URI cannot open a hole.
    #[test]
    fn query_strings_do_not_make_a_path_public() {
        for path in [
            "/api/v1/catalog?x=/tileset.json",
            "/api/v1/catalog?x=/tiles/",
            "/api/v1/users/me?file=tileset.json",
        ] {
            assert!(!is_public_read(&Method::GET, path), "GET {path}");
        }
    }

    /// Writes never ride the exemption, including on the public-shaped paths.
    #[test]
    fn writes_on_public_shaped_paths_stay_gated() {
        for path in [
            "/api/v1/assets/8d1f/tiles/0.b3dm",
            "/api/v1/assets/8d1f/tileset.json",
            "/api/v1/assets/8d1f/imagery/tilejson.json",
            "/api/v1/assets/8d1f/imagery/12/2132/1493.png",
            "/api/v1/assets/8d1f/imagery/wmts",
            "/api/v1/assets/8d1f/imagery/tms/12/2132/2602.png",
            "/api/v1/terrain/12/2200/1400",
            "/api/v1/analysis/xyz/hillshade/12/2132/1493.png",
            "/v1/assets/42",
        ] {
            for method in [
                Method::POST,
                Method::PUT,
                Method::DELETE,
                Method::PATCH,
                Method::HEAD,
                Method::OPTIONS,
            ] {
                assert!(!is_public_read(&method, path), "{method} {path}");
                assert!(!is_asset_tile_read(&method, path), "{method} {path}");
            }
        }
    }

    // ── which routes a key reaches ───────────────────────────────────────────

    #[test]
    fn each_scope_of_this_server_reaches_the_routes_it_names() {
        for (method, path, scope) in [
            (Method::GET, "/api/v1/catalog", Scope::CatalogRead),
            (
                Method::GET,
                "/api/v1/catalog/opentopography",
                Scope::CatalogRead,
            ),
            (Method::GET, "/api/v1/stac/collections", Scope::CatalogRead),
            (Method::GET, "/api/v1/elevation/point", Scope::ElevationRead),
            (
                Method::POST,
                "/api/v1/analysis/viewshed",
                Scope::AnalysisRun,
            ),
            (
                Method::GET,
                "/api/v1/analysis/export/hillshade",
                Scope::RendersRead,
            ),
        ] {
            let RouteAccess::AnyOf(scopes) = route_access(&method, path) else {
                panic!("no key reaches {method} {path}");
            };
            assert_eq!(scopes, [scope], "{method} {path}");
        }
    }

    #[test]
    fn a_key_is_read_from_the_query_only_where_cesiumjs_sends_it() {
        let presented = |path: &str| {
            let uri: Uri = format!("{path}?access_token=ttk_abc").parse().unwrap();
            presented_api_key(
                &HeaderMap::new(),
                &uri,
                route_access(&Method::GET, uri.path()),
            )
        };
        for path in [
            "/v1/assets",
            "/v1/assets/42/endpoint",
            "/v1/geocode/search",
            "/v1/geocode/autocomplete",
        ] {
            assert_eq!(presented(path).as_deref(), Some("ttk_abc"), "{path}");
        }
        for path in ["/v1/me", "/v1/labels", "/v2/tokens", "/api/v1/catalog"] {
            assert_eq!(presented(path), None, "{path}");
        }
    }

    /// Key management, admin surfaces, and the routes whose handler scopes its
    /// answer to a platform user. A key reaching any of these would either
    /// escalate or 401 inside the handler.
    #[test]
    fn no_key_reaches_an_admin_surface_or_a_user_scoped_route() {
        for path in [
            "/api/v1/admin/stats",
            "/api/v1/admin/users",
            "/api/v1/admin/users/8d1f/role",
            "/api/v1/orgs",
            "/api/v1/users/me",
            "/api/v1/users/names",
            "/api/v1/assets",
            "/api/v1/assets/8d1f",
            "/api/v1/assets/8d1f/jobs",
            "/api/v1/exports",
            "/api/v1/exports/download/8d1f",
            "/api/v1/tilesets",
        ] {
            for method in [Method::GET, Method::POST, Method::DELETE, Method::PUT] {
                assert_eq!(
                    route_access(&method, path),
                    RouteAccess::None,
                    "{method} {path}"
                );
            }
        }
    }

    /// The classes above are GET or POST; nothing else in them is a key route,
    /// so a write cannot ride a read class.
    #[test]
    fn a_write_never_rides_a_key_route_class() {
        for path in [
            "/api/v1/catalog",
            "/api/v1/stac/search",
            "/api/v1/analysis/export/slope",
        ] {
            for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
                assert_eq!(
                    route_access(&method, path),
                    RouteAccess::None,
                    "{method} {path}"
                );
            }
        }
    }

    /// Matching is anchored at the root on whole segments, so a crafted path
    /// cannot borrow a class it is only named like.
    #[test]
    fn crafted_paths_reach_no_class() {
        for path in [
            "/proxy/api/v1/catalog",
            "/api/v1/admin/catalog",
            "/api/v1/users/me/catalog",
            "/api/v1/catalogue",
            "/api/v1/staccato",
            "/api/v1/cognition/datasets",
            "/api/v1/elevation-admin/x",
            "/api/v1",
            "/",
        ] {
            assert_eq!(
                route_access(&Method::GET, path),
                RouteAccess::None,
                "GET {path}"
            );
        }
    }

    /// Public tile reads are decided before any key is looked at, so they need
    /// no class of their own.
    #[test]
    fn public_reads_need_no_key_class() {
        let path = "/api/v1/terrain/layer.json";
        assert!(is_public_read(&Method::GET, path));
        assert_eq!(route_access(&Method::GET, path), RouteAccess::None);
    }

    #[test]
    fn a_missing_or_empty_api_key_header_is_no_credential() {
        let presented = |headers: &HeaderMap| {
            presented_api_key(
                headers,
                &uri("/v2/tokens"),
                RouteAccess::AnyOf(&[Scope::TokensRead]),
            )
        };
        assert_eq!(presented(&HeaderMap::new()), None);

        let mut headers = HeaderMap::new();
        headers.insert(API_KEY_HEADER, "".parse().unwrap());
        assert_eq!(presented(&headers), None);

        headers.insert(AUTHORIZATION, "Bearer a.login.jwt".parse().unwrap());
        assert_eq!(presented(&headers), None);
        headers.insert(AUTHORIZATION, "Bearer ttk_def".parse().unwrap());
        assert_eq!(presented(&headers).as_deref(), Some("ttk_def"));

        headers.insert(API_KEY_HEADER, "ttk_abc".parse().unwrap());
        assert_eq!(presented(&headers).as_deref(), Some("ttk_abc"));
    }

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    fn subprotocol(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("Sec-WebSocket-Protocol", value.parse().unwrap());
        headers
    }

    #[test]
    fn subprotocol_token_is_only_read_on_the_realtime_path() {
        let headers = subprotocol("bearer, jwt-here");
        assert_eq!(
            request_token(&headers, &uri("/api/v1/realtime/room-1")),
            Some("jwt-here")
        );
        // anywhere else a subprotocol offer is not a credential
        assert_eq!(request_token(&headers, &uri("/api/v1/exports")), None);
    }

    #[test]
    fn malformed_subprotocol_offers_carry_no_token() {
        let realtime = uri("/api/v1/realtime/room-1");
        // marker without a token
        assert_eq!(request_token(&subprotocol("bearer"), &realtime), None);
        assert_eq!(request_token(&subprotocol("bearer, "), &realtime), None);
        // a bare token with no marker, and an unrelated subprotocol
        assert_eq!(request_token(&subprotocol("jwt-here"), &realtime), None);
        assert_eq!(request_token(&subprotocol("graphql-ws"), &realtime), None);
        // the marker has to come first
        assert_eq!(request_token(&subprotocol("jwt, bearer"), &realtime), None);
        assert_eq!(request_token(&HeaderMap::new(), &realtime), None);
    }

    #[test]
    fn query_string_is_never_a_credential() {
        // the realtime handshake used to accept ?token=; it must not any more
        let headers = HeaderMap::new();
        assert_eq!(
            request_token(&headers, &uri("/api/v1/realtime/room-1?token=abc")),
            None
        );
        assert_eq!(
            request_token(&headers, &uri("/api/v1/exports?token=abc")),
            None
        );
    }

    #[test]
    fn header_token_wins_over_the_subprotocol() {
        let mut headers = subprotocol("bearer, from-subprotocol");
        headers.insert("Authorization", "Bearer from-header".parse().unwrap());
        assert_eq!(
            request_token(&headers, &uri("/api/v1/realtime/room-1")),
            Some("from-header")
        );
    }

    #[test]
    fn non_bearer_header_is_no_token() {
        let mut headers = HeaderMap::new();
        headers.insert("Authorization", "Basic dXNlcjpwdw==".parse().unwrap());
        assert_eq!(request_token(&headers, &uri("/api/v1/exports")), None);
    }
}
