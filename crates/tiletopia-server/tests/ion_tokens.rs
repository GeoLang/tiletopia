mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use common::{create_token, stored_account, test_state, token};
use serde_json::{Value, json};
use tiletopia_server::asset_tiles::TileAccess;
use tiletopia_server::ion_geocode::Geocoder;
use tiletopia_server::users::UserRole;
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tower::ServiceExt;
use uuid::Uuid;

const TILESET: &str =
    r#"{"asset":{"version":"1.1"},"geometricError":1,"root":{"content":{"uri":"tiles/root.glb"}}}"#;

struct Answer {
    status: StatusCode,
    link: Option<String>,
    size: usize,
    body: Value,
}

struct Call<'a> {
    method: &'a str,
    uri: &'a str,
    bearer: Option<&'a str>,
    referer: Option<&'a str>,
    body: Option<Value>,
}

async fn send(state: &Arc<AppState>, call: Call<'_>) -> Answer {
    let mut request = Request::builder().method(call.method).uri(call.uri);
    if let Some(bearer) = call.bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    if let Some(referer) = call.referer {
        request = request.header(header::REFERER, referer);
    }
    let body = match call.body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router(Arc::clone(state))
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let link = response
        .headers()
        .get(header::LINK)
        .map(|value| value.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        link,
        size: bytes.len(),
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn call(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    bearer: &str,
    body: Option<Value>,
) -> Answer {
    let bearer = Some(bearer);
    send(
        state,
        Call {
            method,
            uri,
            bearer,
            referer: None,
            body,
        },
    )
    .await
}

async fn read(state: &Arc<AppState>, uri: &str, bearer: &str) -> Answer {
    call(state, "GET", uri, bearer, None).await
}

struct Account {
    id: Uuid,
    login: String,
}

async fn account(state: &Arc<AppState>, role: UserRole) -> Account {
    let claim = serde_json::to_value(&role).unwrap();
    let id = stored_account(state, role).await;
    let login = token(&id.to_string(), claim.as_str().unwrap());
    Account { id, login }
}

async fn asset_of(state: &Arc<AppState>, owner: Uuid, name: &str) -> (Uuid, i64) {
    let id = Uuid::new_v4();
    let asset = Asset {
        id,
        name: name.to_string(),
        asset_type: AssetType::Model,
        status: AssetStatus::Ready,
        created_at: jiff::Timestamp::now(),
        tile_count: 1,
        size_bytes: 100,
        description: String::new(),
        tags: Vec::new(),
        owner_id: Some(owner.to_string()),
        tile_access: TileAccess::private(),
    };
    let ion_id = state.db.create_asset(&asset).await.unwrap();
    let directory = state.data_dir.join(id.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("tileset.json"), TILESET).unwrap();
    (id, ion_id)
}

async fn made(state: &Arc<AppState>, bearer: &str, body: Value) -> (String, String) {
    let (status, created) = create_token(state, bearer, body).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    (
        created["id"].as_str().unwrap().to_string(),
        created["token"].as_str().unwrap().to_string(),
    )
}

fn names(answer: &Answer) -> Vec<&str> {
    answer.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn every_scope_opens_its_routes_and_no_others() {
    let mut state = test_state().await;
    Arc::get_mut(&mut state).unwrap().geocoder = Some(geocoder().await);
    let editor = account(&state, UserRole::Editor).await;
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    let label = call(
        &state,
        "POST",
        "/v1/labels",
        &editor.login,
        Some(json!({ "name": "Priority", "color": "#404040" })),
    )
    .await;
    let label_id = label.body["id"].as_i64().unwrap();

    let asset = format!("/v1/assets/{ion_id}");
    let routes: Vec<(&str, &str, String, Option<Value>)> = vec![
        ("assets:list", "GET", "/v1/assets".into(), None),
        ("assets:read", "GET", asset.clone(), None),
        ("assets:read", "GET", format!("{asset}/endpoint"), None),
        (
            "assets:write",
            "PATCH",
            asset.clone(),
            Some(json!({"description": "d"})),
        ),
        (
            "assets:write",
            "PUT",
            format!("{asset}/labels"),
            Some(json!({"labelIds": [label_id]})),
        ),
        (
            "assets:write",
            "POST",
            "/v1/assets".into(),
            Some(json!({"name": "n", "type": "3DTILES", "options": {"sourceType": "POINT_CLOUD"}})),
        ),
        ("labels:read", "GET", "/v1/labels".into(), None),
        (
            "labels:write",
            "PATCH",
            format!("/v1/labels/{label_id}"),
            Some(json!({"name": "Urgent"})),
        ),
        ("tokens:read", "GET", "/v2/tokens".into(), None),
        ("tokens:read", "GET", "/v2/tokens/default".into(), None),
        ("tokens:read", "GET", "/api/v1/token-usage".into(), None),
        (
            "tokens:write",
            "POST",
            "/v2/tokens".into(),
            Some(json!({"scopes": ["tokens:write"]})),
        ),
        (
            "geocode",
            "GET",
            "/v1/geocode/search?text=Bern".into(),
            None,
        ),
        (
            "geocode",
            "GET",
            "/v1/coordinate-reference-system?search=7856".into(),
            None,
        ),
        ("catalog:read", "GET", "/api/v1/catalog".into(), None),
        ("archives:read", "GET", "/v1/archives".into(), None),
        ("archives:read", "GET", format!("{asset}/archives"), None),
        (
            "archives:write",
            "POST",
            "/v1/archives".into(),
            Some(json!({"assetIds": [ion_id], "type": "FULL", "format": "ZIP"})),
        ),
        (
            "archives:write",
            "POST",
            format!("{asset}/archives"),
            Some(json!({"format": "ZIP"})),
        ),
        ("exports:read", "GET", format!("{asset}/exports"), None),
        (
            "exports:write",
            "POST",
            format!("{asset}/exports"),
            Some(json!({
                "type": "S3", "bucket": "nobody-listens", "endpoint": "http://127.0.0.1:9",
                "accessKey": "key", "secretAccessKey": "secret",
            })),
        ),
    ];
    let mut scopes: Vec<&str> = routes.iter().map(|(scope, ..)| *scope).collect();
    scopes.push("profile:read");
    scopes.dedup();
    for scope in scopes {
        let (_, token) = made(&state, &editor.login, json!({ "scopes": [scope] })).await;
        for (needed, method, uri, body) in &routes {
            let answer = call(&state, method, uri, &token, body.clone()).await;
            if *needed == scope {
                assert!(
                    answer.status.is_success(),
                    "{scope}: {method} {uri} {} {}",
                    answer.status,
                    answer.body
                );
            } else {
                assert_eq!(
                    answer.status,
                    StatusCode::FORBIDDEN,
                    "{scope}: {method} {uri}"
                );
            }
        }
        for uri in ["/api/v1/assets", "/api/v1/users/me", "/api/v1/admin/users"] {
            assert_eq!(
                read(&state, uri, &token).await.status,
                StatusCode::FORBIDDEN,
                "{scope}: {uri}"
            );
        }
        let profile = read(&state, "/v1/me", &token).await;
        assert_eq!(profile.body["scopes"], json!([scope]));
        assert_eq!(profile.body["email"].is_string(), scope == "profile:read");
    }
}

#[tokio::test]
async fn a_token_does_no_more_than_the_role_its_maker_has_now() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    let uri = format!("/v1/assets/{ion_id}");
    let (_, token) = made(&state, &editor.login, json!({ "scopes": ["assets:write"] })).await;
    let change = Some(json!({ "name": "renamed" }));
    let answer = call(&state, "PATCH", &uri, &token, change.clone()).await;
    assert_eq!(answer.status, StatusCode::NO_CONTENT);

    let mut user = state.db.get_user(editor.id).await.unwrap().unwrap();
    user.role = UserRole::Viewer;
    state.db.set_user_role(user.id, &user.role).await.unwrap();
    for (method, body) in [("PATCH", change), ("DELETE", None)] {
        let answer = call(&state, method, &uri, &token, body).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method}");
    }
}

#[tokio::test]
async fn a_token_ends_with_the_account_that_made_it() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let admin = account(&state, UserRole::Admin).await;
    let (id, ion_id) = asset_of(&state, editor.id, "house").await;
    let (_, token) = made(&state, &editor.login, json!({ "scopes": ["assets:read"] })).await;
    let tile = format!("/api/v1/assets/{id}/tileset.json");
    let endpoint = format!("/v1/assets/{ion_id}/endpoint");
    for uri in [&tile, &endpoint] {
        assert_eq!(read(&state, uri, &token).await.status, StatusCode::OK);
    }

    let removed = call(
        &state,
        "DELETE",
        &format!("/api/v1/admin/users/{}", editor.id),
        &admin.login,
        None,
    )
    .await;
    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    for uri in [&tile, &endpoint] {
        assert_eq!(
            read(&state, uri, &token).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
    let (status, _) = create_token(&state, &editor.login, json!({ "scopes": ["geocode"] })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_row_left_behind_by_a_removed_account_is_no_credential() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (_, token) = made(&state, &editor.login, json!({ "scopes": ["assets:list"] })).await;
    sqlx::query("DELETE FROM users")
        .execute(&state.db.pool)
        .await
        .unwrap();
    assert_eq!(
        read(&state, "/v1/assets", &token).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn asset_ids_limit_reads_lists_writes_and_tiles() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let stranger = account(&state, UserRole::Editor).await;
    let (named, named_ion_id) = asset_of(&state, editor.id, "named").await;
    let (other, other_ion_id) = asset_of(&state, editor.id, "other").await;
    let (_, foreign_ion_id) = asset_of(&state, stranger.id, "foreign").await;

    for ion_id in [foreign_ion_id, 999_999] {
        let body = json!({ "scopes": ["assets:read"], "assetIds": [ion_id] });
        let (status, refusal) = create_token(&state, &editor.login, body).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refusal["message"], format!("no asset {ion_id}"));
    }

    let scopes = json!(["assets:limited-list", "assets:read", "assets:write"]);
    let (_, token) = made(
        &state,
        &editor.login,
        json!({ "scopes": scopes, "assetIds": [named_ion_id] }),
    )
    .await;
    let change = || Some(json!({ "description": "changed" }));
    for (id, ion_id, read_status, write_status) in [
        (named, named_ion_id, StatusCode::OK, StatusCode::NO_CONTENT),
        (
            other,
            other_ion_id,
            StatusCode::NOT_FOUND,
            StatusCode::NOT_FOUND,
        ),
    ] {
        let asset = format!("/v1/assets/{ion_id}");
        for uri in [
            asset.clone(),
            format!("/v1/assets/{id}"),
            format!("{asset}/endpoint"),
            format!("/api/v1/assets/{id}/tileset.json"),
        ] {
            assert_eq!(
                read(&state, &uri, &token).await.status,
                read_status,
                "{uri}"
            );
        }
        let changed = call(&state, "PATCH", &asset, &token, change()).await;
        assert_eq!(changed.status, write_status);
    }
    let refused = call(
        &state,
        "DELETE",
        &format!("/v1/assets/{other_ion_id}"),
        &token,
        None,
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
    assert!(state.db.get_asset(other).await.unwrap().is_some());
    assert_eq!(names(&read(&state, "/v1/assets", &token).await), ["named"]);
    let created = call(
        &state,
        "POST",
        "/v1/assets",
        &token,
        Some(json!({"name": "n", "type": "3DTILES", "options": {"sourceType": "POINT_CLOUD"}})),
    )
    .await;
    assert_eq!(created.status, StatusCode::FORBIDDEN);

    let (_, lists_nothing) = made(
        &state,
        &editor.login,
        json!({ "scopes": ["assets:limited-list"] }),
    )
    .await;
    assert!(names(&read(&state, "/v1/assets", &lists_nothing).await).is_empty());
}

async fn finished_archive(state: &Arc<AppState>, login: &str, ion_id: i64) -> i64 {
    let body = json!({ "assetIds": [ion_id], "type": "FULL", "format": "ZIP" });
    let created = call(state, "POST", "/v1/archives", login, Some(body)).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.body);
    let archive_id = created.body["id"].as_i64().unwrap();
    let uri = format!("/v1/archives/{archive_id}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let archive = read(state, &uri, login).await.body;
        if archive["status"] == "COMPLETE" {
            return archive_id;
        }
        assert!(
            archive["status"] != "ERROR" && std::time::Instant::now() < deadline,
            "{archive}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn asset_ids_limit_archives_and_exports() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let stranger = account(&state, UserRole::Editor).await;
    let (_, named) = asset_of(&state, editor.id, "named").await;
    let (_, other) = asset_of(&state, editor.id, "other").await;
    let (_, foreign) = asset_of(&state, stranger.id, "foreign").await;
    let of_named = finished_archive(&state, &editor.login, named).await;
    let of_other = finished_archive(&state, &editor.login, other).await;
    let of_both = finished_archive(&state, &editor.login, named).await;
    sqlx::query("UPDATE ion_archives SET asset_ids = ? WHERE id = ?")
        .bind(json!([named, other]).to_string())
        .bind(of_both)
        .execute(&state.db.pool)
        .await
        .unwrap();
    let of_stranger = finished_archive(&state, &stranger.login, foreign).await;

    let scopes = json!([
        "archives:read",
        "archives:write",
        "exports:read",
        "exports:write",
        "assets:write"
    ]);
    let grant = json!({ "scopes": scopes, "assetIds": [named] });
    let (_, limited) = made(&state, &editor.login, grant).await;
    let (_, unlimited) = made(&state, &editor.login, json!({ "scopes": scopes })).await;

    let listed = read(&state, "/v1/archives", &limited).await;
    let ids: Vec<i64> = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|archive| archive["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [of_named]);
    for (token, archive_id, status) in [
        (&limited, of_named, StatusCode::OK),
        (&limited, of_other, StatusCode::NOT_FOUND),
        (&limited, of_both, StatusCode::NOT_FOUND),
        (&limited, of_stranger, StatusCode::NOT_FOUND),
        (&unlimited, of_other, StatusCode::OK),
        (&unlimited, of_stranger, StatusCode::NOT_FOUND),
        (&stranger.login, of_named, StatusCode::NOT_FOUND),
    ] {
        for uri in [
            format!("/v1/archives/{archive_id}"),
            format!("/v1/archives/{archive_id}/download"),
        ] {
            assert_eq!(read(&state, &uri, token).await.status, status, "{uri}");
        }
    }
    for archive_id in [of_other, of_both, of_stranger] {
        let uri = format!("/v1/archives/{archive_id}");
        let deleted = call(&state, "DELETE", &uri, &limited, None).await;
        assert_eq!(deleted.status, StatusCode::NOT_FOUND);
    }

    let archive_of = |ion_id: i64| json!({ "assetIds": [ion_id], "type": "FULL", "format": "ZIP" });
    let export = json!({
        "type": "S3", "bucket": "nobody-listens", "endpoint": "http://127.0.0.1:9",
        "accessKey": "key", "secretAccessKey": "secret",
    });
    for (ion_id, status) in [
        (named, StatusCode::OK),
        (other, StatusCode::NOT_FOUND),
        (foreign, StatusCode::NOT_FOUND),
    ] {
        for (uri, body) in [
            ("/v1/archives".to_string(), archive_of(ion_id)),
            (
                format!("/v1/assets/{ion_id}/archives"),
                json!({ "format": "ZIP" }),
            ),
            (format!("/v1/assets/{ion_id}/exports"), export.clone()),
        ] {
            let created = call(&state, "POST", &uri, &limited, Some(body)).await;
            assert_eq!(created.status, status, "{uri} {ion_id}: {}", created.body);
        }
        let exports = read(&state, &format!("/v1/assets/{ion_id}/exports"), &limited).await;
        assert_eq!(exports.status, status);
    }

    let import = json!({
        "name": "n", "type": "3DTILES", "options": { "sourceType": "POINT_CLOUD" },
        "from": {
            "type": "S3", "bucket": "nobody-listens", "endpoint": "http://127.0.0.1:9",
            "credentials": { "accessKey": "key", "secretAccessKey": "secret" }, "keys": ["a.las"],
        },
    });
    for (uri, body) in [
        ("/v1/assets", import),
        ("/v1/assets/clipping-polygon", json!({ "assetId": named })),
    ] {
        let refused = call(&state, "POST", uri, &limited, Some(body)).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{uri}");
    }
}

#[tokio::test]
async fn archives_need_their_scope_and_never_read_a_token_from_the_query() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    let archive_id = finished_archive(&state, &editor.login, ion_id).await;
    let archive = format!("/v1/archives/{archive_id}");
    let of_asset = format!("/v1/assets/{ion_id}/archives/{archive_id}");
    let reads = [
        archive.clone(),
        format!("{archive}/download"),
        of_asset.clone(),
        format!("{of_asset}/download"),
    ];
    let mut tokens = std::collections::HashMap::new();
    for scope in [
        "archives:read",
        "archives:write",
        "assets:read",
        "assets:write",
    ] {
        let (_, token) = made(&state, &editor.login, json!({ "scopes": [scope] })).await;
        for uri in &reads {
            let expected = match scope {
                "archives:read" => StatusCode::OK,
                _ => StatusCode::FORBIDDEN,
            };
            assert_eq!(
                read(&state, uri, &token).await.status,
                expected,
                "{scope} {uri}"
            );
        }
        tokens.insert(scope, token);
    }
    for scope in ["archives:read", "assets:write"] {
        for (method, uri) in [
            ("PATCH", &archive),
            ("DELETE", &archive),
            ("DELETE", &of_asset),
        ] {
            let body = (method == "PATCH").then(|| json!({ "name": "renamed" }));
            let refused = call(&state, method, uri, &tokens[scope], body).await;
            assert_eq!(
                refused.status,
                StatusCode::FORBIDDEN,
                "{scope} {method} {uri}"
            );
        }
    }

    let in_query = format!(
        "{archive}/download?access_token={}",
        tokens["archives:read"]
    );
    let refused = send(
        &state,
        Call {
            method: "GET",
            uri: &in_query,
            bearer: None,
            referer: None,
            body: None,
        },
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);

    let deleted = call(&state, "DELETE", &of_asset, &tokens["archives:write"], None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        read(&state, &archive, &editor.login).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn archives_go_with_the_account_that_made_them() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let stranger = account(&state, UserRole::Editor).await;
    let admin = account(&state, UserRole::Admin).await;
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    let (_, foreign) = asset_of(&state, stranger.id, "barn").await;
    let deleted = finished_archive(&state, &editor.login, ion_id).await;
    let kept = finished_archive(&state, &stranger.login, foreign).await;
    let directory = |archive_id: i64| state.data_dir.join(format!("ion_archives/{archive_id}"));
    assert!(directory(deleted).exists());

    let removed = call(
        &state,
        "DELETE",
        &format!("/api/v1/admin/users/{}", editor.id),
        &admin.login,
        None,
    )
    .await;

    assert_eq!(removed.status, StatusCode::NO_CONTENT);
    assert!(!directory(deleted).exists());
    assert!(directory(kept).exists());
    let listed = read(&state, "/v1/archives", &admin.login).await;
    let items = listed.body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], kept);
}

#[tokio::test]
async fn an_admins_token_stops_opening_an_asset_the_admin_may_no_longer_see() {
    let state = test_state().await;
    let admin = account(&state, UserRole::Admin).await;
    let owner = account(&state, UserRole::Editor).await;
    let (_, ion_id) = asset_of(&state, owner.id, "house").await;
    let (_, token) = made(
        &state,
        &admin.login,
        json!({ "scopes": ["assets:read"], "assetIds": [ion_id] }),
    )
    .await;
    let uri = format!("/v1/assets/{ion_id}");
    assert_eq!(read(&state, &uri, &token).await.status, StatusCode::OK);

    let mut user = state.db.get_user(admin.id).await.unwrap().unwrap();
    user.role = UserRole::Editor;
    state.db.set_user_role(user.id, &user.role).await.unwrap();
    assert_eq!(
        read(&state, &uri, &token).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn allowed_urls_are_checked_on_the_api_and_on_every_tile() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (id, ion_id) = asset_of(&state, editor.id, "house").await;
    let (_, token) = made(
        &state,
        &editor.login,
        json!({ "scopes": ["assets:read"], "allowedUrls": ["https://example.com"] }),
    )
    .await;
    for path in [
        format!("/v1/assets/{ion_id}/endpoint"),
        format!("/api/v1/assets/{id}/tileset.json"),
    ] {
        for (referer, status) in [
            (Some("https://example.com/map"), StatusCode::OK),
            (Some("https://maps.example.com/"), StatusCode::OK),
            (Some("http://example.com/"), StatusCode::FORBIDDEN),
            (
                Some("https://example.com.attacker.net/"),
                StatusCode::FORBIDDEN,
            ),
            (None, StatusCode::FORBIDDEN),
        ] {
            let in_query = format!("{path}?access_token={token}");
            for (uri, bearer) in [(&path, Some(token.as_str())), (&in_query, None)] {
                let answer = send(
                    &state,
                    Call {
                        method: "GET",
                        uri,
                        bearer,
                        referer,
                        body: None,
                    },
                )
                .await;
                assert_eq!(answer.status, status, "{path} from {referer:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_token_caller_never_gets_the_tile_key() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (id, ion_id) = asset_of(&state, editor.id, "house").await;
    let asset = state.db.get_asset(id).await.unwrap().unwrap();
    let (_, token) = made(&state, &editor.login, json!({ "scopes": ["assets:read"] })).await;
    for uri in [
        format!("/v1/assets/{ion_id}"),
        format!("/v1/assets/{ion_id}/endpoint"),
        format!("/api/v1/assets/{id}/tileset.json"),
    ] {
        let answer = read(&state, &uri, &token).await;
        assert_eq!(answer.status, StatusCode::OK, "{uri}");
        assert!(
            !answer
                .body
                .to_string()
                .contains(asset.tile_access.tile_key.as_str()),
            "{uri}"
        );
    }
}

#[tokio::test]
async fn a_token_makes_and_regenerates_only_tokens_within_its_own_grant() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    let (wide_id, wide) = made(
        &state,
        &editor.login,
        json!({ "scopes": ["assets:read", "assets:write", "tokens:write"] }),
    )
    .await;
    let limits = json!({
        "scopes": ["tokens:write", "assets:read"],
        "assetIds": [ion_id],
        "allowedUrls": ["https://example.com"],
        "expiration": "2100-01-01T00:00:00Z",
    });
    let (_, limited) = made(&state, &editor.login, limits.clone()).await;
    let from_page = async |method: &str, uri: &str, body: Value| {
        send(
            &state,
            Call {
                method,
                uri,
                bearer: Some(&limited),
                referer: Some("https://example.com/"),
                body: Some(body),
            },
        )
        .await
    };

    let within = from_page("POST", "/v2/tokens", limits.clone()).await;
    assert_eq!(within.status, StatusCode::OK, "{}", within.body);
    for (field, value) in [
        ("scopes", json!(["assets:write"])),
        ("assetIds", Value::Null),
        ("allowedUrls", Value::Null),
        ("expiration", Value::Null),
        ("expiration", json!("2100-01-01T00:00:01Z")),
    ] {
        let mut wider = limits.clone();
        wider[field] = value;
        let refused = from_page("POST", "/v2/tokens", wider).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{field}");
        assert!(refused.body["message"].as_str().unwrap().contains(field));
    }
    let stolen = from_page(
        "PATCH",
        &format!("/v2/tokens/{wide_id}"),
        json!({ "regenerate": true }),
    )
    .await;
    assert_eq!(stolen.status, StatusCode::FORBIDDEN);
    assert!(stolen.body["token"].is_null());
    let still_works = read(&state, &format!("/v1/assets/{ion_id}"), &wide).await;
    assert_eq!(still_works.status, StatusCode::OK);
}

#[tokio::test]
async fn another_account_never_reaches_a_token_and_an_admin_only_reads_and_deletes_it() {
    let state = test_state().await;
    let owner = account(&state, UserRole::Viewer).await;
    let stranger = account(&state, UserRole::Editor).await;
    let admin = account(&state, UserRole::Admin).await;
    let (id, token) = made(&state, &owner.login, json!({ "scopes": ["assets:list"] })).await;
    let uri = format!("/v2/tokens/{id}");
    let regenerate = || Some(json!({ "regenerate": true }));
    let (_, admins_token) = made(
        &state,
        &admin.login,
        json!({ "scopes": ["tokens:read", "tokens:write"] }),
    )
    .await;
    for bearer in [&stranger.login, &admins_token] {
        for (method, body) in [("GET", None), ("PATCH", regenerate()), ("DELETE", None)] {
            assert_eq!(
                call(&state, method, &uri, bearer, body).await.status,
                StatusCode::NOT_FOUND,
                "{method}"
            );
        }
        let everyone = read(&state, "/v2/tokens?allAccounts=true", bearer).await;
        assert_eq!(everyone.status, StatusCode::FORBIDDEN);
    }

    assert_eq!(
        call(&state, "PATCH", &uri, &admin.login, regenerate())
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let seen = read(&state, &uri, &admin.login).await;
    assert_eq!(seen.status, StatusCode::OK);
    assert!(seen.body["token"].is_null());
    let everyone = read(&state, "/v2/tokens?allAccounts=true", &admin.login).await;
    assert!(
        everyone.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == id.as_str())
    );
    let deleted = call(&state, "DELETE", &uri, &admin.login, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        read(&state, "/v1/assets", &token).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn changing_what_a_token_opens_replaces_it_and_a_rename_does_not() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    let (id, first) = made(&state, &editor.login, json!({ "scopes": ["assets:read"] })).await;
    let uri = format!("/v2/tokens/{id}");
    let asset = format!("/v1/assets/{ion_id}");

    let renamed = call(
        &state,
        "PATCH",
        &uri,
        &editor.login,
        Some(json!({ "name": "map", "assetIds": null })),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.body);
    assert_eq!(renamed.body["name"], "map");
    assert!(renamed.body["token"].is_null());
    assert_eq!(read(&state, &asset, &first).await.status, StatusCode::OK);

    let mut current = first;
    for change in [
        json!({ "assetIds": [ion_id] }),
        json!({ "expiration": "2100-01-01T00:00:00Z" }),
        json!({ "expiration": null }),
        json!({ "regenerate": true }),
    ] {
        let changed = call(&state, "PATCH", &uri, &editor.login, Some(change.clone())).await;
        let next = changed.body["token"].as_str().unwrap().to_string();
        assert_eq!(
            read(&state, &asset, &current).await.status,
            StatusCode::UNAUTHORIZED,
            "{change}"
        );
        assert_eq!(read(&state, &asset, &next).await.status, StatusCode::OK);
        current = next;
    }

    let deleted = call(&state, "DELETE", &uri, &editor.login, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        read(&state, &asset, &current).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        read(&state, &uri, &editor.login).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_default_token_is_only_ever_regenerated() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let default = read(&state, "/v2/tokens/default", &editor.login).await;
    assert_eq!(default.status, StatusCode::OK);
    assert_eq!(default.body["isDefault"], true);
    assert_eq!(default.body["scopes"], json!(["assets:read", "geocode"]));
    assert!(default.body["token"].is_null());
    let again = read(&state, "/v2/tokens/default", &editor.login).await;
    assert_eq!(again.body["id"], default.body["id"]);

    let uri = format!("/v2/tokens/{}", default.body["id"].as_str().unwrap());
    for (method, body) in [
        ("PATCH", Some(json!({ "scopes": ["assets:write"] }))),
        ("DELETE", None),
    ] {
        assert_eq!(
            call(&state, method, &uri, &editor.login, body).await.status,
            StatusCode::BAD_REQUEST
        );
    }
    let regenerated = call(
        &state,
        "PATCH",
        &uri,
        &editor.login,
        Some(json!({ "regenerate": true })),
    )
    .await;
    let token = regenerated.body["token"].as_str().unwrap();
    let (_, ion_id) = asset_of(&state, editor.id, "house").await;
    assert_eq!(
        read(&state, &format!("/v1/assets/{ion_id}"), token)
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn malformed_tokens_are_refused_with_the_reason() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    for (body, reason) in [
        (json!({}), "scopes"),
        (json!({ "scopes": [] }), "at least one"),
        (json!({ "scopes": ["admin"] }), "unknown scope"),
        (json!({ "scopes": ["geocode"], "name": " " }), "name takes"),
        (json!({ "scopes": ["geocode"], "assetIds": [] }), "assetIds"),
        (
            json!({ "scopes": ["geocode"], "allowedUrls": [] }),
            "allowedUrls",
        ),
        (
            json!({ "scopes": ["geocode"], "allowedUrls": ["example.com"] }),
            "protocol",
        ),
        (
            json!({ "scopes": ["geocode"], "expiration": "2020-01-01T00:00:00Z" }),
            "past",
        ),
        (
            json!({ "scopes": ["geocode"], "isDefault": true }),
            "isDefault",
        ),
    ] {
        let (status, refusal) = create_token(&state, &editor.login, body.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let message = refusal["message"].as_str().unwrap();
        assert!(message.contains(reason), "{message}");
    }
}

#[tokio::test]
async fn a_login_without_an_account_and_a_tool_token_manage_no_tokens() {
    use jsonwebtoken::{EncodingKey, Header, encode};
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let tool = encode(
        &Header::default(),
        &json!({
            "sub": editor.id, "exp": jiff::Timestamp::now().as_second() + 300,
            "token_use": "tool", "scope": ["tiletopia:read", "tiletopia:write"],
        }),
        &EncodingKey::from_secret(common::signing_secret().as_bytes()).unwrap(),
    )
    .unwrap();
    for bearer in [token("platform-admin", "admin"), tool] {
        assert_eq!(
            read(&state, "/v2/tokens", &bearer).await.status,
            StatusCode::FORBIDDEN
        );
        let (status, _) = create_token(&state, &bearer, json!({ "scopes": ["geocode"] })).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn usage_counts_requests_and_bytes_and_survives_a_restart() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let stranger = account(&state, UserRole::Editor).await;
    let admin = account(&state, UserRole::Admin).await;
    let (id, ion_id) = asset_of(&state, editor.id, "house").await;
    let (token_id, token) = made(&state, &editor.login, json!({ "scopes": ["assets:read"] })).await;
    let mut bytes = 0;
    for uri in [
        format!("/v1/assets/{ion_id}"),
        format!("/api/v1/assets/{id}/tileset.json"),
    ] {
        bytes += read(&state, &uri, &token).await.size;
    }
    let refused = read(&state, "/v2/tokens", &token).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let uri = format!("/api/v1/token-usage?days=1&tokenId={token_id}");
    let own = read(&state, &uri, &editor.login).await;
    let counted = &own.body["tokens"][0];
    assert_eq!(counted["requests"], 2, "{}", own.body);
    assert_eq!(counted["bytes"], bytes);
    assert_eq!(counted["days"][0]["date"], own.body["to"]);
    let stored: (i64, i64) =
        sqlx::query_as("SELECT requests, bytes FROM api_key_usage WHERE key_id = ?")
            .bind(&token_id)
            .fetch_one(&state.db.pool)
            .await
            .unwrap();
    assert_eq!(stored, (2, bytes as i64));

    assert_eq!(
        read(&state, &uri, &stranger.login).await.status,
        StatusCode::NOT_FOUND
    );
    let everyone = read(&state, &format!("{uri}&allAccounts=true"), &admin.login).await;
    assert_eq!(everyone.body["tokens"][0]["requests"], 2);
}

#[tokio::test]
async fn the_asset_list_pages_sorts_and_filters() {
    let state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let mut ion_ids = Vec::new();
    for name in ["bridge", "Arch", "canal"] {
        ion_ids.push(asset_of(&state, editor.id, name).await.1);
    }
    let label = call(
        &state,
        "POST",
        "/v1/labels",
        &editor.login,
        Some(json!({ "name": "Water", "color": "#0000ff" })),
    )
    .await
    .body;
    let labelled = call(
        &state,
        "PUT",
        &format!("/v1/assets/{}/labels", ion_ids[2]),
        &editor.login,
        Some(json!({ "labelIds": [label["id"]] })),
    )
    .await;
    assert_eq!(labelled.status, StatusCode::NO_CONTENT);

    for (query, expected) in [
        ("", vec!["bridge", "Arch", "canal"]),
        ("?sortBy=NAME", vec!["Arch", "bridge", "canal"]),
        (
            "?sortBy=NAME&sortOrder=DESC",
            vec!["canal", "bridge", "Arch"],
        ),
        ("?search=water", vec!["canal"]),
        ("?search=ar%20ch", vec!["Arch"]),
        (&format!("?labelId={}", label["id"]), vec!["canal"]),
        (
            "?status=COMPLETE&type=3DTILES&type=TERRAIN",
            vec!["bridge", "Arch", "canal"],
        ),
        ("?type=TERRAIN", vec![]),
        ("?status=ERROR&status=DATA_ERROR", vec![]),
    ] {
        let answer = read(&state, &format!("/v1/assets{query}"), &editor.login).await;
        assert_eq!(names(&answer), expected, "{query}");
        assert_eq!(answer.link, None, "{query}");
    }
    for query in [
        "limit=0",
        "limit=1001",
        "limit=x",
        "page=0",
        "sortBy=SIZE",
        "sortOrder=UP",
        "status=OK",
        "type=PDF",
        "labelId=x",
    ] {
        let answer = read(&state, &format!("/v1/assets?{query}"), &editor.login).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{query}");
    }

    let (_, token) = made(&state, &editor.login, json!({ "scopes": ["assets:list"] })).await;
    let uri = format!("/v1/assets?sortBy=NAME&limit=1&page=2&access_token={token}");
    let middle = send(
        &state,
        Call {
            method: "GET",
            uri: &uri,
            bearer: None,
            referer: None,
            body: None,
        },
    )
    .await;
    assert_eq!(names(&middle), ["bridge"]);
    let base = format!(
        "<{}/v1/assets?sortBy=NAME&limit=1&page=",
        common::TEST_ION_BASE_URL
    );
    assert_eq!(
        middle.link.unwrap(),
        format!("{base}3>; rel=\"next\", {base}1>; rel=\"prev\"")
    );
}

#[tokio::test]
async fn labels_belong_to_one_account_and_go_with_their_asset() {
    let state = test_state().await;
    let owner = account(&state, UserRole::Editor).await;
    let stranger = account(&state, UserRole::Editor).await;
    let (id, ion_id) = asset_of(&state, owner.id, "house").await;
    let new_label = |login: String| {
        let state = Arc::clone(&state);
        async move {
            let body = Some(json!({ "name": "Priority", "color": "#404040" }));
            call(&state, "POST", "/v1/labels", &login, body).await.body["id"]
                .as_i64()
                .unwrap()
        }
    };
    let own = new_label(owner.login.clone()).await;
    let foreign = new_label(stranger.login.clone()).await;
    let labels = format!("/v1/assets/{ion_id}/labels");
    let put = async |login: &str, ids: Value| {
        let body = Some(json!({ "labelIds": ids }));
        call(&state, "PUT", &labels, login, body).await.status
    };
    assert_eq!(
        put(&owner.login, json!([own, foreign])).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put(&stranger.login, json!([foreign])).await,
        StatusCode::NOT_FOUND
    );
    for _ in 0..2 {
        assert_eq!(
            put(&owner.login, json!([own])).await,
            StatusCode::NO_CONTENT
        );
    }
    let asset = read(&state, &format!("/v1/assets/{ion_id}"), &owner.login).await;
    assert_eq!(
        asset.body["labels"],
        json!([{ "id": own, "name": "Priority", "color": "#404040" }])
    );
    let listed = read(&state, "/v1/labels", &owner.login).await;
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 1);
    assert_eq!(listed.body["items"][0]["assets"], 1);

    let own_uri = format!("/v1/labels/{own}");
    for (method, body) in [("PATCH", Some(json!({ "name": "Mine" }))), ("DELETE", None)] {
        assert_eq!(
            call(&state, method, &own_uri, &stranger.login, body)
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }
    let deleted = call(
        &state,
        "DELETE",
        &format!("/v1/assets/{ion_id}"),
        &owner.login,
        None,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(state.db.get_asset(id).await.unwrap().is_none());
    let listed = read(&state, "/v1/labels", &owner.login).await;
    assert_eq!(listed.body["items"][0]["assets"], 0);
}

async fn geocoder() -> Geocoder {
    let app = Router::new().route(
        "/forward",
        get(
            |headers: axum::http::HeaderMap, uri: axum::http::Uri| async move {
                let bearer = headers[header::AUTHORIZATION].to_str().unwrap();
                let jwt = bearer.strip_prefix("Bearer ").unwrap();
                platform_auth::verify_token(jwt, common::signing_secret()).unwrap();
                assert_eq!(uri.query(), Some("q=Bern"));
                axum::Json(json!({ "results": [
                { "name": "Bern", "display_name": "Bern, Switzerland", "lat": 46.95, "lon": 7.45,
                  "bbox": [7.29, 46.91, 7.5, 46.99] },
                { "name": null, "display_name": "Bern, Kansas", "lat": 39.96, "lon": -95.97,
                  "bbox": null },
            ] }))
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Geocoder::new(&format!("http://{address}")).unwrap()
}

#[tokio::test]
async fn the_geocoder_answers_the_geojson_cesiumjs_reads() {
    let mut state = test_state().await;
    let editor = account(&state, UserRole::Editor).await;
    let uri = "/v1/geocode/search?text=Bern";
    assert_eq!(
        read(&state, uri, &editor.login).await.status,
        StatusCode::NOT_FOUND
    );

    Arc::get_mut(&mut state).unwrap().geocoder = Some(geocoder().await);
    let answer = read(&state, uri, &editor.login).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    let features = answer.body["features"].as_array().unwrap();
    assert_eq!(features[0]["properties"]["label"], "Bern, Switzerland");
    assert_eq!(features[0]["bbox"], json!([7.29, 46.91, 7.5, 46.99]));
    assert_eq!(
        features[1]["geometry"]["coordinates"],
        json!([-95.97, 39.96])
    );
    assert!(features[1].get("bbox").is_none());

    for query in ["", "?text=", "?text=Bern&geocoder=google"] {
        let refused = read(&state, &format!("/v1/geocode/search{query}"), &editor.login).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{query}");
    }
    let anonymous = send(
        &state,
        Call {
            method: "GET",
            uri,
            bearer: None,
            referer: None,
            body: None,
        },
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}
