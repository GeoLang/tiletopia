mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tiletopia_server::dashboard_files::with_dashboard;
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tower::ServiceExt;
use uuid::Uuid;

async fn send(
    app: Router,
    method: &str,
    uri: &str,
    bearer: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn seed_imagery(state: &Arc<AppState>, owner: &str, size_bytes: u64) -> (Asset, i64) {
    let asset = Asset {
        id: Uuid::new_v4(),
        name: "before".to_string(),
        asset_type: AssetType::Czml,
        status: AssetStatus::Ready,
        created_at: jiff::Timestamp::now(),
        tile_count: 0,
        size_bytes,
        description: "kept".to_string(),
        tags: Vec::new(),
        owner_id: Some(owner.to_string()),
        tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        converted_from: None,
    };
    let ion_id = state.db.create_asset(&asset).await.unwrap();
    (asset, ion_id)
}

#[tokio::test]
async fn an_owner_changes_the_name_and_attribution_an_ion_client_reads() {
    let state = common::test_state().await;
    let owner = common::token("editor-1", "editor");
    let (mut asset, ion_id) = seed_imagery(&state, "editor-1", 1).await;
    let uri = format!("/v1/assets/{ion_id}");
    let change = json!({"name": "after", "attribution": "[NASA](https://nasa.gov/)"});

    for (bearer, status) in [
        (common::token("editor-2", "editor"), StatusCode::NOT_FOUND),
        (common::token("editor-1", "viewer"), StatusCode::FORBIDDEN),
        (owner.clone(), StatusCode::NO_CONTENT),
    ] {
        let (answered, _) = send(
            router(Arc::clone(&state)),
            "PATCH",
            &uri,
            &bearer,
            change.clone(),
        )
        .await;
        assert_eq!(answered, status);
    }

    // a tiling job writes back the asset it read before the rename
    asset.tile_count = 9;
    state.db.update_asset(&asset).await.unwrap();

    let (_, stored) = send(router(Arc::clone(&state)), "GET", &uri, &owner, json!({})).await;
    assert_eq!(stored["name"], "after");
    assert_eq!(stored["description"], "kept");
    assert_eq!(stored["attribution"], "[NASA](https://nasa.gov/)");
    let endpoint_uri = format!("{uri}/endpoint");
    let (_, endpoint) = send(
        router(Arc::clone(&state)),
        "GET",
        &endpoint_uri,
        &owner,
        json!({}),
    )
    .await;
    assert_eq!(
        endpoint["attributions"],
        json!([{
            "html": "<a href=\"https://nasa.gov/\" target=\"_blank\" rel=\"noopener\">NASA</a>",
            "collapsible": false,
        }])
    );

    let too_long = json!({"attribution": "a".repeat(2001)});
    let (refused, _) = send(router(state), "PATCH", &uri, &owner, too_long).await;
    assert_eq!(refused, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_attribution_sent_with_an_ion_upload_is_stored() {
    let state = common::test_state().await;
    let owner = common::token("editor-1", "editor");
    let upload = json!({
        "name": "credited",
        "type": "3DTILES",
        "options": {"sourceType": "POINT_CLOUD"},
        "attribution": "NASA",
    });
    let (status, created) = send(
        router(Arc::clone(&state)),
        "POST",
        "/v1/assets",
        &owner,
        upload,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["assetMetadata"]["attribution"], "NASA");
    let (_, listed) = send(router(state), "GET", "/v1/assets", &owner, json!({})).await;
    assert_eq!(listed["items"][0]["attribution"], "NASA");
}

#[tokio::test]
async fn storage_is_totalled_per_owner_for_admins_alone() {
    let state = common::test_state().await;
    let admin_id = common::stored_admin(&state).await.to_string();
    for (owner, bytes) in [("editor-1", 30), ("editor-1", 12), (admin_id.as_str(), 100)] {
        let (asset, _) = seed_imagery(&state, owner, bytes as u64).await;
        let input = state.data_dir.join(asset.id.to_string()).join("input");
        std::fs::create_dir_all(&input).unwrap();
        std::fs::write(input.join("before.czml"), vec![b' '; bytes]).unwrap();
    }
    tiletopia_server::user_storage::measure_all(&state.db, &state.data_dir)
        .await
        .unwrap();
    let uri = "/api/v1/admin/storage";

    let editor = common::token("editor-1", "editor");
    let (refused, _) = send(router(Arc::clone(&state)), "GET", uri, &editor, json!({})).await;
    assert_eq!(refused, StatusCode::FORBIDDEN);

    let admin = common::token(&admin_id, "admin");
    let (status, storage) = send(router(state), "GET", uri, &admin, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        storage["owners"],
        json!([
            {
                "owner_id": admin_id, "email": format!("{admin_id}@example.com"),
                "asset_count": 1, "size_bytes": 100,
            },
            {"owner_id": "editor-1", "email": null, "asset_count": 2, "size_bytes": 42},
        ])
    );
    let sizes: Vec<u64> = storage["largest_assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|asset| asset["size_bytes"].as_u64().unwrap())
        .collect();
    assert_eq!(sizes, [100, 30, 12]);
}

#[tokio::test]
async fn only_the_story_page_can_be_framed_by_another_site() {
    let gui_dir = tempfile::tempdir().unwrap();
    std::fs::write(gui_dir.path().join("index.html"), "dashboard").unwrap();
    let state = common::test_state().await;
    let missing = with_dashboard(router(Arc::clone(&state)), gui_dir.path()).unwrap_err();
    assert!(missing.contains("story.html"), "{missing}");

    std::fs::write(gui_dir.path().join("story.html"), "story").unwrap();
    let app = with_dashboard(router(state), gui_dir.path()).unwrap();
    let policy = async |uri: &str| {
        let request = Request::get(uri).body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_string()
    };
    assert!(policy("/").await.contains("frame-ancestors 'none'"));
    let story_policy = policy("/story.html").await;
    assert!(!story_policy.contains("frame-ancestors"));
    assert!(story_policy.contains("script-src 'self' blob: 'unsafe-eval';"));
}
