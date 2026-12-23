mod common;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::IntoResponse;
use jsonwebtoken::{EncodingKey, Header, encode};
use serde_json::{Value, json};
use std::sync::Arc;
use tiletopia_server::users::{MAX_USER_NAMES_PER_REQUEST, UserNamesQuery, get_user_names};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;
use uuid::Uuid;

async fn send(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, String) {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn send_json(
    state: &Arc<AppState>,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let (status, text) = send(state, request.body(Body::from(body.to_string())).unwrap()).await;
    (status, serde_json::from_str(&text).unwrap())
}

struct Account {
    id: String,
    token: String,
}

async fn signup(state: &Arc<AppState>, email: &str, name: &str) -> Account {
    let (status, body) = send_json(
        state,
        Method::POST,
        "/api/v1/auth/signup",
        None,
        json!({ "email": email, "password": "pw123456", "name": name }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    Account {
        id: body["user"]["id"].as_str().unwrap().to_string(),
        token: body["token"].as_str().unwrap().to_string(),
    }
}

async fn names_answer(
    state: &Arc<AppState>,
    ids: &str,
    credential: Option<(&str, String)>,
) -> (StatusCode, String) {
    let mut request = Request::builder().uri(format!("/api/v1/users/names?ids={ids}"));
    if let Some((header, value)) = credential {
        request = request.header(header, value);
    }
    send(state, request.body(Body::empty()).unwrap()).await
}

async fn names_for(state: &Arc<AppState>, ids: &str, token: &str) -> Value {
    let (status, body) = names_answer(state, ids, Some(bearer(token))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str(&body).unwrap()
}

fn bearer(token: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {token}"))
}

fn signed(mut claims: Value) -> String {
    claims["exp"] = json!(jiff::Timestamp::now().as_second() + 300);
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(common::signing_secret().as_bytes()).unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn a_viewer_gets_the_names_of_the_ids_asked_for_and_nothing_else() {
    let state = common::test_state().await;
    let ada = signup(&state, "ada@example.com", "Ada Lovelace").await;
    let grace = signup(&state, "grace@example.com", " Grace Hopper ").await;
    signup(&state, "unasked@example.com", "Unasked User").await;

    let ids = format!("{},{},{}", ada.id, grace.id, Uuid::new_v4());
    assert_eq!(
        names_for(&state, &ids, &ada.token).await,
        json!({ ada.id: "Ada Lovelace", grace.id: "Grace Hopper" })
    );
}

#[tokio::test]
async fn only_a_platform_session_or_a_read_scoped_tool_token_gets_names() {
    let state = common::test_state().await;
    let ada = signup(&state, "ada@example.com", "Ada Lovelace").await;
    let (status, created) = send_json(
        &state,
        Method::POST,
        "/api/v1/api-keys",
        Some(&common::token("root", "admin")),
        json!({ "name": "every permission", "permissions": ["read", "terrain", "analytics", "export", "assets"], "tier": "enterprise" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let api_key = created["key"].as_str().unwrap().to_string();

    let share_link_session = signed(json!({
        "sub": format!("guest-{}", Uuid::new_v4()),
        "aud": "agora-session",
        "doc": Uuid::new_v4(),
        "role": "edit",
        "link": "link-token",
    }));
    let feed_token = signed(json!({
        "sub": Uuid::new_v4(), "doc": Uuid::new_v4(), "role": "editor", "agora_use": "feed",
    }));
    let tool_token =
        |scope: &str| signed(json!({ "sub": ada.id, "token_use": "tool", "scope": [scope] }));

    for (caller, credential, expected) in [
        ("nobody", None, StatusCode::UNAUTHORIZED),
        (
            "a malformed token",
            Some(bearer("nonsense")),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "a share link guest",
            Some(bearer(&share_link_session)),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "a sensor feed",
            Some(bearer(&feed_token)),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "a tool scoped to another service",
            Some(bearer(&tool_token("ptolemy:read"))),
            StatusCode::FORBIDDEN,
        ),
        (
            "an api key",
            Some(("x-api-key", api_key)),
            StatusCode::FORBIDDEN,
        ),
        (
            "a tool with the read scope",
            Some(bearer(&tool_token("tiletopia:read"))),
            StatusCode::OK,
        ),
    ] {
        let (status, body) = names_answer(&state, &ada.id, credential).await;
        assert_eq!(status, expected, "{caller}");
        assert_eq!(
            body.contains("Ada Lovelace"),
            expected == StatusCode::OK,
            "{caller}: {body}"
        );
    }
}

#[tokio::test]
async fn the_handler_needs_a_token_even_without_the_auth_middleware() {
    let state = common::test_state().await;
    let ada = signup(&state, "ada@example.com", "Ada Lovelace").await;

    let refused = get_user_names(
        State(Arc::clone(&state)),
        HeaderMap::new(),
        Query(UserNamesQuery { ids: ada.id }),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.into_response().status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_request_past_the_id_limit_is_refused() {
    let state = common::test_state().await;
    let ada = signup(&state, "ada@example.com", "Ada Lovelace").await;
    let ids_ending_with_ada = |count: usize| {
        let mut ids: Vec<String> = (1..count).map(|_| Uuid::new_v4().to_string()).collect();
        ids.push(ada.id.clone());
        ids.join(",")
    };

    let at_the_limit = ids_ending_with_ada(MAX_USER_NAMES_PER_REQUEST);
    assert_eq!(
        names_for(&state, &at_the_limit, &ada.token).await,
        json!({ ada.id.clone(): "Ada Lovelace" })
    );

    let past_the_limit = ids_ending_with_ada(MAX_USER_NAMES_PER_REQUEST + 1);
    let (status, body) = names_answer(&state, &past_the_limit, Some(bearer(&ada.token))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.contains("Ada Lovelace"), "{body}");
}

#[tokio::test]
async fn nothing_but_a_whole_id_finds_a_user() {
    let state = common::test_state().await;
    let ada = signup(&state, "ada@example.com", "Ada Lovelace").await;

    for not_an_id in [
        "",
        "%25",
        "*",
        "Ada",
        "ada@example.com",
        &ada.id[..35],
        &format!("{}%25", &ada.id[..8]),
        &ada.id.replace('-', ""),
    ] {
        assert_eq!(
            names_for(&state, not_an_id, &ada.token).await,
            json!({}),
            "{not_an_id}"
        );
    }

    let (status, _) = send(
        &state,
        Request::builder()
            .uri("/api/v1/users/names")
            .header("authorization", format!("Bearer {}", ada.token))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_name_that_shows_an_email_is_left_out() {
    let state = common::test_state().await;
    let ada = signup(&state, "ada@example.com", "Ada Lovelace").await;
    let mut ids = Vec::new();
    for (email, name) in [
        ("own@example.com", "own@example.com"),
        ("wrapped@example.com", "Wrapped <wrapped@example.com>"),
        ("no-at-sign", "No-At-Sign"),
        ("blank@example.com", "  "),
    ] {
        ids.push(signup(&state, email, name).await.id);
    }
    let ids = ids.join(",");
    assert_eq!(names_for(&state, &ids, &ada.token).await, json!({}));

    let (status, _) = send_json(
        &state,
        Method::PUT,
        "/api/v1/users/me",
        Some(&ada.token),
        json!({ "name": "ada@example.com" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(names_for(&state, &ada.id, &ada.token).await, json!({}));
}
