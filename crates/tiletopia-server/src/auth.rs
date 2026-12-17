//! JWT authentication middleware.

use axum::{
    Json,
    extract::{Query, Request, State},
    http::{
        HeaderMap, Method, StatusCode, Uri,
        header::{AUTHORIZATION, RETRY_AFTER},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::sync::Arc;

use crate::AppState;
use crate::api_keys::{ApiKey, Permission, RateLimitResult, hash_presented_key};
use tiletopia_core::mesh_tiler::MESH_BATCH_DIRECTORY;

pub const TILETOPIA_READ_SCOPE: &str = "tiletopia:read";
pub const TILETOPIA_WRITE_SCOPE: &str = "tiletopia:write";

/// Shortest HS256 secret we accept, matching ptolemy and collecta.
pub const MIN_SECRET_LEN: usize = 32;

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
            TokenAuthority::Tool(scopes) => {
                scopes.iter().any(|scope| scope == TILETOPIA_WRITE_SCOPE)
            }
        }
    }

    pub fn can_admin(&self) -> bool {
        matches!(self.authority, TokenAuthority::Platform) && self.claims.can_admin()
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
    if path.starts_with(REALTIME_PREFIX)
        || !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
    {
        TILETOPIA_WRITE_SCOPE
    } else {
        TILETOPIA_READ_SCOPE
    }
}

fn authorize_request(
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
    let secret = secret.unwrap_or_default();
    if secret.is_empty() {
        return Err(
            "TILETOPIA_JWT_SECRET is not set. Set it to 32+ random bytes shared with the other \
             platform services, or set TILETOPIA_AUTH_DISABLED=true to run without auth."
                .into(),
        );
    }
    if secret.len() < MIN_SECRET_LEN {
        return Err(format!(
            "TILETOPIA_JWT_SECRET is {} bytes, need at least {MIN_SECRET_LEN}",
            secret.len()
        ));
    }
    Ok(())
}

/// Path prefix of the realtime collaboration WebSocket.
pub const REALTIME_PREFIX: &str = "/api/v1/realtime/";

/// Whether this request is an anonymous tile-DATA read. CesiumJS and deck.gl
/// fetch these with no Authorization header, so they stay open.
///
/// Every arm matches whole path segments anchored at the root, and each one is a
/// route that exists. This used to be substring matching, where any path holding
/// `/tiles/` or `tileset.json` anywhere went public, so `/api/v1/users/me/tiles/`
/// or the whole API mounted under a second `/tiles/v1` prefix would have skipped
/// auth for every GET. Adding a public route is now a deliberate edit here
/// rather than a side effect of what the route is called.
///
/// GET only, so the mutating `POST /v1/assets` stays behind auth. Anything not
/// listed here is protected by default.
pub fn is_public_read(method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    // axum never matches a route with an empty segment, so dropping them keeps a
    // doubled slash from shifting the positions the patterns below rely on
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    match segments.as_slice() {
        // 3D Tiles: the tileset and the tile payloads it references
        ["api", "v1", "assets", _, "tileset.json"] => true,
        ["api", "v1", "assets", _, "tiles", _] => true,
        [
            "api",
            "v1",
            "assets",
            _,
            crate::job_queue::IFC_PIECE_DIRECTORY | MESH_BATCH_DIRECTORY,
            _,
            ..,
        ] => true,
        // the external tiler references its tile content as "data/RC0000.glb",
        // one trailing segment the same way
        ["api", "v1", "assets", _, "data", _] => true,

        // map libraries fetch imagery tiles and their TileJSON with no Authorization header
        ["api", "v1", "assets", _, "imagery", "tilejson.json"] => true,
        ["api", "v1", "assets", _, "imagery", _, _, _] => true,
        // desktop GIS clients send WMTS and TMS requests with no Authorization header
        ["api", "v1", "assets", _, "imagery", "wmts"] => true,
        [
            "api",
            "v1",
            "assets",
            _,
            "imagery",
            "tms",
            "tilemapresource.xml",
        ] => true,
        ["api", "v1", "assets", _, "imagery", "tms", _, _, _] => true,

        // CzmlDataSource fetches the document like a tileset, with no token from this server
        ["api", "v1", "assets", _, "czml"] => true,

        // quantized-mesh terrain: layer.json, the {z}/{x}/{y} tiles it
        // advertises, the terrain-rgb variant, and the same two under
        // /bundles/{name}/ for a prebuilt bundle. A terrain provider is a tile
        // layer like any other and cannot send a header. The bundle listing is
        // read-open too, and terrain_bundle::list_bundles scopes its answer to
        // who is asking.
        ["api", "v1", "terrain", rest @ ..] => !rest.is_empty(),

        // On-demand terrain-analysis tiles. A map library fetches these with no
        // Authorization header like any other tile layer. The op, z, x and y
        // segments are all matched, so the POST compute routes under
        // /api/v1/analysis/ stay gated.
        ["api", "v1", "analysis", "xyz", _, _, _, _] => true,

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

/// Header an API key is presented in.
pub const API_KEY_HEADER: &str = "X-Api-Key";

/// What a live API key needs to reach a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAccess {
    /// No key reaches this route, whatever it carries.
    None,
    /// Any live key. Reading a key's own usage needs no permission.
    AnyKey,
    /// A key carrying this permission.
    Needs(Permission),
}

/// Which routes an API key may reach, and with what permission.
///
/// Anything not listed refuses every key, so widening key access is a
/// deliberate edit here. Two kinds of route are absent on purpose:
///
/// - admin surfaces. Key management, `/api/v1/admin/`, org management and the
///   tile cache stats sit behind [`crate::users::require_admin`], which reads
///   JWTs only, and there is no Admin permission for a key to carry.
/// - routes whose handler reads the caller's JWT `sub` to scope its answer
///   (`/api/v1/assets`, exports, portal items, tilesets, `/api/v1/users/me`). A
///   key has no platform user behind it, so those would 401 inside the handler
///   anyway.
pub fn route_access(method: &Method, path: &str) -> RouteAccess {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let read_only = matches!(*method, Method::GET | Method::HEAD);
    let computes = matches!(*method, Method::GET | Method::POST);

    match segments.as_slice() {
        // a key reading its own usage
        ["api", "v1", "api-keys", "usage"] if read_only => RouteAccess::AnyKey,

        // catalog and dataset metadata
        ["api", "v1", "catalog", ..] if read_only => RouteAccess::Needs(Permission::Read),
        ["api", "v1", "stac", ..] if read_only => RouteAccess::Needs(Permission::Read),
        ["api", "v1", "cog", ..] if read_only => RouteAccess::Needs(Permission::Read),

        // rendered output a caller downloads. the export arm consumes the path
        // whatever the method, so the analysis compute arm below cannot claim a
        // write to it
        ["api", "v1", "analysis", "export", ..] if read_only => {
            RouteAccess::Needs(Permission::Export)
        }
        ["api", "v1", "analysis", "export", ..] => RouteAccess::None,
        ["api", "v1", "static-map", ..] if computes => RouteAccess::Needs(Permission::Export),

        ["v1", "assets"]
        | ["v1", "assets", _]
        | ["v1", "assets", _, "endpoint"]
        | ["v1", "assets", _, "elements"]
        | ["v1", "assets", _, "elements", _]
        | ["v1", "assets", _, "tree", "children" | "parents"]
            if read_only =>
        {
            RouteAccess::Needs(Permission::Assets)
        }

        // terrain and elevation compute
        ["api", "v1", "elevation", ..] if computes => RouteAccess::Needs(Permission::Terrain),

        // analysis compute
        ["api", "v1", "analysis", ..] if computes => RouteAccess::Needs(Permission::Analytics),
        ["api", "v1", "geostatistics", ..] if computes => RouteAccess::Needs(Permission::Analytics),
        ["api", "v1", "geoprocessing", ..] if computes => RouteAccess::Needs(Permission::Analytics),

        _ => RouteAccess::None,
    }
}

/// The API key a request presents, if any.
fn presented_api_key(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(API_KEY_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|presented| !presented.is_empty())
}

#[derive(Deserialize)]
struct IonQuery {
    access_token: Option<String>,
}

fn ion_query_key(headers: &HeaderMap, method: &Method, uri: &Uri) -> Option<String> {
    // cesiumjs puts its built-in ion token in the query even when the app sends an Authorization header
    if headers.contains_key(AUTHORIZATION)
        || route_access(method, uri.path()) != RouteAccess::Needs(Permission::Assets)
    {
        return None;
    }
    let Query(query) = Query::<IonQuery>::try_from_uri(uri).ok()?;
    query.access_token.filter(|presented| !presented.is_empty())
}

/// A refusal naming the reason class. Never the key, and never which key.
/// Boxed, so the error arm of [`authorize_api_key`] stays small.
fn key_refusal(status: StatusCode, reason: &str) -> Box<Response> {
    Box::new((status, Json(serde_json::json!({ "error": reason }))).into_response())
}

/// Authorize a request that presented an API key: resolve the digest, check
/// revocation and expiry, match the route against [`route_access`], then spend a
/// token from the rate limiter.
///
/// Every failure is a refusal, so a bad or over-budget key never falls back to
/// the JWT path.
async fn authorize_api_key(
    state: &AppState,
    presented: &str,
    method: &Method,
    path: &str,
) -> Result<ApiKey, Box<Response>> {
    let hash = hash_presented_key(presented)
        .ok_or_else(|| key_refusal(StatusCode::UNAUTHORIZED, "malformed api key"))?;

    let key = state
        .db
        .api_key_by_hash(&hash)
        .await
        .map_err(|error| {
            tracing::error!("api key lookup failed: {error}");
            key_refusal(StatusCode::INTERNAL_SERVER_ERROR, "api key lookup failed")
        })?
        .ok_or_else(|| key_refusal(StatusCode::UNAUTHORIZED, "unknown api key"))?;

    if key.revoked {
        return Err(key_refusal(StatusCode::UNAUTHORIZED, "revoked api key"));
    }
    if key.expired_at(jiff::Timestamp::now()) {
        return Err(key_refusal(StatusCode::UNAUTHORIZED, "expired api key"));
    }

    let allowed = match route_access(method, path) {
        RouteAccess::None => false,
        RouteAccess::AnyKey => true,
        RouteAccess::Needs(permission) => key.allows(permission),
    };
    if !allowed {
        return Err(key_refusal(
            StatusCode::FORBIDDEN,
            "api key not permitted on this route",
        ));
    }

    match state
        .api_key_rate_limiter
        .check_rate_limit(key.id, &key.rate_limit())
        .await
    {
        RateLimitResult::Allowed => {}
        RateLimitResult::Denied {
            reason,
            retry_after_ms,
        } => {
            // seconds for the standard header, milliseconds in the body for a
            // caller that wants to retry sooner than a whole second
            let retry_after_seconds = retry_after_ms.div_ceil(1000).max(1);
            return Err(Box::new(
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
            ));
        }
    }

    Ok(key)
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

fn is_global_layer_endpoint(state: &AppState, method: &Method, path: &str) -> bool {
    if *method != Method::GET {
        return false;
    }
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    // createWorldTerrainAsync, createOsmBuildingsAsync and createWorldImageryAsync take no token option and ask for fixed asset ids
    matches!(
        segments.as_slice(),
        ["v1", "assets", id, "endpoint"]
            if state.global_terrain.is_named_by_ion_id(id)
                || state.osm_buildings.is_named_by_ion_id(id)
                || state
                    .world_imagery
                    .as_ref()
                    .is_some_and(|imagery| imagery.is_named_by_ion_id(id))
    )
}

/// Auth middleware — validates the JWT in the Authorization header, or the API
/// key in `X-Api-Key`, or in `access_token` on Ion's asset reads.
///
/// If `TILETOPIA_JWT_SECRET` is not set, auth is disabled (open access);
/// [`startup_check`] is what keeps the serve path from reaching that state by
/// accident.
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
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
        || request.uri().path() == "/metrics"
        || request.uri().path().starts_with("/api/v1/auth/")
        || request.uri().path().starts_with("/api/v1/stories/share/")
    {
        return Ok(next.run(request).await);
    }

    if is_public_read(request.method(), request.uri().path())
        || is_global_layer_endpoint(&state, request.method(), request.uri().path())
    {
        return Ok(next.run(request).await);
    }

    // an X-Api-Key is the credential for the request that sends it: a bad key is
    // refused rather than falling back to whatever bearer token came with it
    let presented = presented_api_key(request.headers())
        .map(str::to_owned)
        .or_else(|| ion_query_key(request.headers(), request.method(), request.uri()));
    if let Some(presented) = presented {
        let method = request.method().clone();
        let path = request.uri().path().to_owned();
        let key = match authorize_api_key(&state, &presented, &method, &path).await {
            Ok(key) => key,
            Err(refusal) => return Ok(*refusal),
        };

        // last use is a convenience for the key listing, so it runs off the
        // request path and a failed write only logs
        let db = Arc::clone(&state.db);
        let key_id = key.id;
        tokio::spawn(async move {
            if let Err(error) = db.touch_api_key(key_id, jiff::Timestamp::now()).await {
                tracing::warn!("recording api key use failed: {error}");
            }
        });

        // the resolved key, so the usage handler knows who asked without
        // hashing and looking it up a second time
        request.extensions_mut().insert(key);
        return Ok(next.run(request).await);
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
            &EncodingKey::from_secret(SECRET.as_bytes()),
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
        assert!(check_secret(Some(""), false).is_err());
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
    fn tile_data_reads_are_public() {
        assert!(is_public_read(
            &Method::GET,
            "/api/v1/assets/abc/tileset.json"
        ));
        // one segment, because the tilers flatten octree depth into the filename
        assert!(is_public_read(
            &Method::GET,
            "/api/v1/assets/abc/tiles/037.glb"
        ));
    }

    #[test]
    fn nested_child_tileset_reads_are_public() {
        for path in [
            "/api/v1/assets/abc/ifc-pieces/3/tileset.json",
            "/api/v1/assets/abc/ifc-pieces/3/mesh-batches/0/tiles/037.glb",
            "/api/v1/assets/abc/mesh-batches/1/tiles/037.glb",
        ] {
            assert!(is_public_read(&Method::GET, path), "GET {path}");
        }
        assert!(!is_public_read(
            &Method::GET,
            "/api/v1/assets/abc/ifc-pieces"
        ));
        assert!(!is_public_read(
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
        assert!(!is_public_read(&Method::GET, "/api/v1/portal/items"));
        // an asset's jobs sit under the same prefix as its public tiles
        assert!(!is_public_read(&Method::GET, "/api/v1/assets/abc/jobs"));
        // the realtime websocket needs a token like any other non-tile route
        assert!(!is_public_read(&Method::GET, "/api/v1/realtime/room-1"));
        // a stac search reaches an upstream catalog, and a cog window streams
        // range requests at an operator's source: neither is anonymous
        assert!(!is_public_read(&Method::GET, "/api/v1/stac/search"));
        assert!(!is_public_read(&Method::GET, "/api/v1/cog/datasets"));
        assert!(!is_public_read(
            &Method::GET,
            "/api/v1/cog/datasets/ramp/window"
        ));
    }

    /// Every GET the router serves anonymously, so a tightening of the matcher
    /// that would break the viewer's golden path fails here first.
    #[test]
    fn every_public_route_still_classifies_public() {
        for path in [
            // lib.rs:234-243
            "/api/v1/assets/8d1f/tileset.json",
            "/api/v1/assets/8d1f/tiles/root.glb",
            "/api/v1/assets/8d1f/tiles/037.glb",
            "/api/v1/assets/8d1f/tiles/0.b3dm",
            // imagery::imagery_routes
            "/api/v1/assets/8d1f/imagery/tilejson.json",
            "/api/v1/assets/8d1f/imagery/12/2132/1493.png",
            // imagery_services::imagery_service_routes
            "/api/v1/assets/8d1f/imagery/wmts",
            "/api/v1/assets/8d1f/imagery/wmts/1.0.0/WMTSCapabilities.xml",
            "/api/v1/assets/8d1f/imagery/tms/tilemapresource.xml",
            "/api/v1/assets/8d1f/imagery/tms/12/2132/2602.png",
            // czml::czml_routes
            "/api/v1/assets/8d1f/czml",
            // terrain_api.rs:55-56, terrain_rgb.rs:29
            "/api/v1/terrain/layer.json",
            "/api/v1/terrain/12/2200/1400",
            "/api/v1/terrain/rgb/12/2200/1400",
            // analysis_tiles::analysis_tile_routes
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
            "/api/v1/portal/items/tileset.json",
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
            "/api/v1/assets/8d1f/imagery/tms",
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
    fn an_assets_key_reaches_ions_asset_reads_and_nothing_beside_them() {
        for path in [
            "/v1/assets",
            "/v1/assets/42",
            "/v1/assets/42/endpoint",
            "/v1/assets/42/elements",
            "/v1/assets/42/elements/2O2Fr$t4X7Zf8NOew3FLOH",
            "/v1/assets/42/elements/search",
            "/v1/assets/42/tree/children",
            "/v1/assets/42/tree/parents",
        ] {
            assert_eq!(
                route_access(&Method::GET, path),
                RouteAccess::Needs(Permission::Assets),
                "{path}"
            );
            for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
                assert_eq!(
                    route_access(&method, path),
                    RouteAccess::None,
                    "{method} {path}"
                );
            }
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
            }
        }
    }

    // ── which routes a key reaches ───────────────────────────────────────────

    #[test]
    fn each_permission_reaches_the_routes_it_names() {
        for (method, path, permission) in [
            (Method::GET, "/api/v1/catalog", Permission::Read),
            (
                Method::GET,
                "/api/v1/catalog/opentopography",
                Permission::Read,
            ),
            (Method::GET, "/api/v1/stac/collections", Permission::Read),
            (Method::GET, "/api/v1/cog/datasets", Permission::Read),
            (
                Method::GET,
                "/api/v1/cog/datasets/ramp/window",
                Permission::Read,
            ),
            (Method::GET, "/api/v1/elevation/point", Permission::Terrain),
            (
                Method::POST,
                "/api/v1/analysis/viewshed",
                Permission::Analytics,
            ),
            (
                Method::POST,
                "/api/v1/geostatistics/interpolate",
                Permission::Analytics,
            ),
            (
                Method::POST,
                "/api/v1/geoprocessing/run",
                Permission::Analytics,
            ),
            (Method::GET, "/api/v1/static-map/render", Permission::Export),
            (
                Method::POST,
                "/api/v1/static-map/render",
                Permission::Export,
            ),
            (
                Method::GET,
                "/api/v1/analysis/export/hillshade",
                Permission::Export,
            ),
        ] {
            assert_eq!(
                route_access(&method, path),
                RouteAccess::Needs(permission),
                "{method} {path}"
            );
        }
    }

    #[test]
    fn a_key_reads_its_own_usage_without_a_permission() {
        assert_eq!(
            route_access(&Method::GET, "/api/v1/api-keys/usage"),
            RouteAccess::AnyKey
        );
    }

    /// Key management, admin surfaces, and the routes whose handler scopes its
    /// answer to a platform user. A key reaching any of these would either
    /// escalate or 401 inside the handler.
    #[test]
    fn no_key_reaches_an_admin_surface_or_a_user_scoped_route() {
        for path in [
            "/api/v1/api-keys",
            "/api/v1/api-keys/8d1f",
            "/api/v1/api-keys/8d1f/revoke",
            "/api/v1/admin/stats",
            "/api/v1/admin/users",
            "/api/v1/admin/users/8d1f/role",
            "/api/v1/orgs",
            "/api/v1/plugins/registry",
            "/api/v1/users/me",
            "/api/v1/assets",
            "/api/v1/assets/8d1f",
            "/api/v1/assets/8d1f/jobs",
            "/api/v1/exports",
            "/api/v1/exports/download/8d1f",
            "/api/v1/portal/items",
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
            "/api/v1/cog/datasets",
            "/api/v1/analysis/export/slope",
            "/api/v1/api-keys/usage",
        ] {
            for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
                assert_eq!(
                    route_access(&method, path),
                    RouteAccess::None,
                    "{method} {path}"
                );
            }
        }
        for method in [Method::PUT, Method::DELETE, Method::PATCH] {
            assert_eq!(
                route_access(&method, "/api/v1/static-map/render"),
                RouteAccess::None,
                "{method}"
            );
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
            "/api/v1/api-keys/usage/all",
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
        for path in [
            "/api/v1/terrain/layer.json",
            "/api/v1/assets/8d1f/tileset.json",
        ] {
            assert!(is_public_read(&Method::GET, path), "{path}");
            assert_eq!(
                route_access(&Method::GET, path),
                RouteAccess::None,
                "GET {path}"
            );
        }
    }

    #[test]
    fn a_missing_or_empty_api_key_header_is_no_credential() {
        assert_eq!(presented_api_key(&HeaderMap::new()), None);

        let mut headers = HeaderMap::new();
        headers.insert(API_KEY_HEADER, "".parse().unwrap());
        assert_eq!(presented_api_key(&headers), None);

        headers.insert(API_KEY_HEADER, "ttk_abc".parse().unwrap());
        assert_eq!(presented_api_key(&headers), Some("ttk_abc"));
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
        assert_eq!(request_token(&headers, &uri("/api/v1/portal/items")), None);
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
            request_token(&headers, &uri("/api/v1/portal/items?token=abc")),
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
        assert_eq!(request_token(&headers, &uri("/api/v1/portal/items")), None);
    }
}
