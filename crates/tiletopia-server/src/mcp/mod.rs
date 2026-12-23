mod answer;
mod caller;
mod tools;

use std::sync::Arc;

use axum::{
    Router,
    extract::{Request, State},
    http::{
        HeaderValue, StatusCode,
        header::{ORIGIN, WWW_AUTHENTICATE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};

use crate::AppState;
use crate::auth::auth_middleware;
use crate::sessions::drop_ended_credentials;
use tools::TiletopiaTools;

const MOST_REQUEST_BYTES: usize = 2 * 1024 * 1024;

pub fn mcp_routes(rest_routes: Router, state: Arc<AppState>) -> Router {
    let tools = TiletopiaTools::new(rest_routes, Arc::clone(&state));
    // rmcp compares Host with a list of names, and refuse_other_origins already stops a rebound browser page
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_max_request_body_bytes(MOST_REQUEST_BYTES)
        .disable_allowed_hosts();
    let service = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            drop_ended_credentials,
        ))
        .layer(middleware::from_fn(name_the_credential_scheme))
        .layer(middleware::from_fn_with_state(state, refuse_other_origins))
}

async fn refuse_other_origins(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let is_other_origin = request
        .headers()
        .get(ORIGIN)
        .is_some_and(|origin| origin.as_bytes() != state.ion_base_url.as_bytes());
    if is_other_origin {
        return (
            StatusCode::FORBIDDEN,
            "this Origin may not use the MCP endpoint",
        )
            .into_response();
    }
    next.run(request).await
}

async fn name_the_credential_scheme(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    if response.status() == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"tiletopia\""),
        );
    }
    response
}
