//! The API key loop through the real router: an account makes a token, the token
//! authenticates a request, and every way it can fail is refused.
//!
//! Its own binary because the auth middleware only enforces when
//! `TILETOPIA_JWT_SECRET` is set, which cannot be done in a binary whose other
//! cases expect it unset.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sqlx::Row;
use tiletopia_server::api_keys::{ApiKey, KeyGrant, RateLimitTier, Scope, hash_presented_key};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;

/// A read route a key can reach: dataset metadata, no claims of its own.
const READ_ROUTE: &str = "/api/v1/catalog";

/// A route in the Analytics class, so a read-only key is refused there.
const ANALYTICS_ROUTE: &str = "/api/v1/geoprocessing/operations";

struct Answer {
    status: StatusCode,
    retry_after: Option<String>,
    body: serde_json::Value,
    text: String,
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> Answer {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let retry_after = response
        .headers()
        .get(axum::http::header::RETRY_AFTER)
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Answer {
        status,
        retry_after,
        body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        text,
    }
}

/// A GET carrying an API key, or nothing when `key` is `None`.
async fn get_with_key(state: &Arc<AppState>, uri: &str, key: Option<&str>) -> Answer {
    let mut request = Request::builder().method("GET").uri(uri);
    if let Some(key) = key {
        request = request.header("x-api-key", key);
    }
    send(state, request.body(Body::empty()).unwrap()).await
}

async fn create_key(
    state: &Arc<AppState>,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let admin = common::stored_admin_token(state).await;
    common::create_token(state, &admin, body).await
}

async fn create_read_key(state: &Arc<AppState>) -> String {
    let (status, body) = create_key(
        state,
        serde_json::json!({ "name": "reader", "scopes": ["catalog:read"], "tier": "free" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_created_key_authenticates_a_read_route() {
    let state = common::test_state().await;
    let key = create_read_key(&state).await;

    let answer = get_with_key(&state, READ_ROUTE, Some(&key)).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
}

#[tokio::test]
async fn the_same_read_without_a_credential_is_unauthorized() {
    let state = common::test_state().await;
    // the key exists, the request just does not carry it
    create_read_key(&state).await;

    let answer = get_with_key(&state, READ_ROUTE, None).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_garbage_key_is_unauthorized() {
    let state = common::test_state().await;
    let real = create_read_key(&state).await;
    let hex = real.strip_prefix("ttk_").unwrap();

    for presented in [
        "garbage",
        "ttk_",
        hex,
        &format!("ttk_{}", &hex[..63]),
        &format!("ttk_{hex}0"),
        &format!("ttk_{}", "f".repeat(64)), // well formed, no such key
        &real.to_uppercase(),
    ] {
        let answer = get_with_key(&state, READ_ROUTE, Some(presented)).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{presented}");
        // the refusal names the class, never the key
        let error = answer.body["error"].as_str().unwrap_or_default();
        assert!(
            error == "malformed api key" || error == "unknown api key",
            "{error}"
        );
        assert!(!answer.text.contains(presented), "{}", answer.text);
    }
}

#[tokio::test]
async fn presenting_the_stored_hash_instead_of_the_key_is_unauthorized() {
    let state = common::test_state().await;
    let key = create_read_key(&state).await;
    let hash = hash_presented_key(&key).unwrap();

    let answer = get_with_key(&state, READ_ROUTE, Some(&hash)).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer.body["error"], "malformed api key");
}

#[tokio::test]
async fn an_expired_key_is_unauthorized() {
    let state = common::test_state().await;
    let key = "ttk_".to_string() + &"ab".repeat(32);
    state
        .db
        .create_api_key(&ApiKey {
            id: uuid::Uuid::new_v4(),
            name: "last year's key".into(),
            key_hash: hash_presented_key(&key).unwrap(),
            grant: KeyGrant {
                scopes: vec![Scope::CatalogRead],
                asset_ids: None,
                allowed_urls: None,
                expires_at: Some(jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24)),
            },
            tier: RateLimitTier::Free,
            is_default: false,
            created_by: common::stored_admin(&state).await,
            created_at: jiff::Timestamp::now() - jiff::SignedDuration::from_hours(400 * 24),
            modified_at: jiff::Timestamp::now(),
            last_used_at: None,
        })
        .await
        .unwrap();

    let answer = get_with_key(&state, READ_ROUTE, Some(&key)).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(answer.body["error"], "expired api key");
}

#[tokio::test]
async fn a_key_without_the_scope_for_a_route_class_is_forbidden() {
    let state = common::test_state().await;
    let key = create_read_key(&state).await;

    let answer = get_with_key(&state, ANALYTICS_ROUTE, Some(&key)).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN, "{}", answer.text);
    assert_eq!(answer.body["error"], "api key not permitted on this route");

    // the same route with the scope for it
    let (status, created) = create_key(
        &state,
        serde_json::json!({ "name": "analyst", "scopes": ["analysis:run"], "tier": "free" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let analyst = created["token"].as_str().unwrap();
    assert_eq!(
        get_with_key(&state, ANALYTICS_ROUTE, Some(analyst))
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn no_key_reaches_an_admin_route_whatever_it_carries() {
    let state = common::test_state().await;
    let (status, created) = create_key(
        &state,
        serde_json::json!({
            "name": "every scope there is",
            "scopes": Scope::ALL,
            "tier": "enterprise"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let key = created["token"].as_str().unwrap();

    for uri in [
        "/api/v1/admin/stats",
        "/api/v1/admin/users",
        "/api/v1/audit",
        "/api/v1/orgs",
    ] {
        let answer = get_with_key(&state, uri, Some(key)).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{uri}");
    }
}

const FREE_TIER_REQUESTS_PER_SECOND: u32 = 10;

#[tokio::test]
async fn a_burst_past_the_per_second_bucket_answers_429_with_retry_timing() {
    let state = common::test_state().await;
    let key = create_read_key(&state).await;

    // time stands still, so the bucket never refills during the burst
    let frozen = std::time::Instant::now();
    state
        .api_key_rate_limiter
        .set_clock(std::sync::Arc::new(move || frozen));

    // free tier is 10 requests a second and the bucket starts full
    for attempt in 0..FREE_TIER_REQUESTS_PER_SECOND {
        let answer = get_with_key(&state, READ_ROUTE, Some(&key)).await;
        assert_eq!(answer.status, StatusCode::OK, "attempt {attempt}");
    }

    let denied = get_with_key(&state, READ_ROUTE, Some(&key)).await;
    assert_eq!(denied.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(denied.retry_after.as_deref(), Some("1"));
    assert_eq!(denied.body["retry_after_ms"], 100);
    assert!(
        denied.body["error"]
            .as_str()
            .unwrap()
            .contains("rate limit exceeded"),
        "{}",
        denied.text
    );
}

#[tokio::test]
async fn the_stored_row_holds_a_hash_and_never_the_key() {
    let state = common::test_state().await;
    let key = create_read_key(&state).await;

    let row = sqlx::query("SELECT * FROM api_keys")
        .fetch_one(&state.db.pool)
        .await
        .unwrap();

    let stored_hash: String = row.get("key_hash");
    assert_eq!(stored_hash.len(), 64);
    assert!(stored_hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(stored_hash, hash_presented_key(&key).unwrap());

    // no column holds the key, or any part of its random half
    let random_half = key.strip_prefix("ttk_").unwrap();
    for column in 0..row.len() {
        let value: Option<String> = row.try_get(column).unwrap_or(None);
        let value = value.unwrap_or_default();
        assert!(!value.contains(&key), "column {column} holds the key");
        assert!(
            !value.contains(random_half),
            "column {column} holds the key's random half"
        );
    }
}

/// An `X-Api-Key` is the credential for the request that sends it. A bad key is
/// refused instead of quietly falling back to whatever bearer token came along,
/// and a good key never inherits the token's reach.
#[tokio::test]
async fn a_key_is_the_credential_and_a_bearer_token_does_not_rescue_it() {
    let state = common::test_state().await;
    let key = create_read_key(&state).await;
    let admin = common::token("root", "admin");

    let refused = send(
        &state,
        Request::builder()
            .method("GET")
            .uri(READ_ROUTE)
            .header("x-api-key", "garbage")
            .header("authorization", format!("Bearer {admin}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
    assert_eq!(refused.body["error"], "malformed api key");

    let no_escalation = send(
        &state,
        Request::builder()
            .method("GET")
            .uri("/api/v1/admin/stats")
            .header("x-api-key", &key)
            .header("authorization", format!("Bearer {admin}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(no_escalation.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn public_reads_stay_public_with_no_credential_and_despite_a_bad_key() {
    let state = common::test_state().await;

    for uri in ["/api/v1/terrain/layer.json"] {
        assert_eq!(
            get_with_key(&state, uri, None).await.status,
            StatusCode::OK,
            "{uri} with no credential"
        );
        // the exemption is decided before any key is looked at
        assert_eq!(
            get_with_key(&state, uri, Some("garbage")).await.status,
            StatusCode::OK,
            "{uri} with a garbage key"
        );
    }

    // and health, which is public for a different reason
    assert_eq!(
        get_with_key(&state, "/api/v1/health", None).await.status,
        StatusCode::OK
    );
}
