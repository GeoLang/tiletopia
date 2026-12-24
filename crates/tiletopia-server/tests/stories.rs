//! Story writes through the real router. Its own binary because the auth middleware only enforces when
//! `TILETOPIA_JWT_SECRET` is set, which cannot be done in a binary whose other
//! cases expect it unset.

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;
use uuid::Uuid;

struct Answer {
    status: StatusCode,
    body: serde_json::Value,
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> Answer {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    }
}

fn json_request(method: &str, uri: &str, bearer: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn empty_request(method: &str, uri: &str, bearer: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap()
}

async fn create_story(state: &Arc<AppState>, bearer: &str) -> Answer {
    send(
        state,
        json_request(
            "POST",
            "/api/v1/stories",
            bearer,
            serde_json::json!({"title": "a walk", "description": "", "slides": [], "is_public": false}),
        ),
    )
    .await
}

fn rename(story_id: &str, bearer: &str) -> Request<Body> {
    json_request(
        "PUT",
        &format!("/api/v1/stories/{story_id}"),
        bearer,
        serde_json::json!({"title": "a longer walk"}),
    )
}

fn delete(story_id: &str, bearer: &str) -> Request<Body> {
    empty_request("DELETE", &format!("/api/v1/stories/{story_id}"), bearer)
}

#[tokio::test]
async fn a_viewer_cannot_write_a_story() {
    let state = common::test_state().await;
    let editor = common::token("editor-1", "editor");
    let viewer = common::token("viewer-1", "viewer");

    let refused = create_story(&state, &viewer).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    let created = create_story(&state, &editor).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let story_id = created.body["id"].as_str().unwrap().to_owned();

    assert_eq!(
        send(&state, rename(&story_id, &viewer)).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&state, delete(&story_id, &viewer)).await.status,
        StatusCode::FORBIDDEN
    );

    let listed = send(&state, empty_request("GET", "/api/v1/stories", &viewer)).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.body.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn the_author_is_the_caller_and_only_the_author_or_an_admin_modifies() {
    let state = common::test_state().await;
    let author = common::token("editor-1", "editor");
    let other = common::token("editor-2", "editor");
    let admin = common::token("admin-1", "admin");

    let created = create_story(&state, &author).await;
    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(created.body["author_id"], "editor-1");
    let story_id = created.body["id"].as_str().unwrap().to_owned();

    assert_eq!(
        send(&state, rename(&story_id, &other)).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(&state, delete(&story_id, &other)).await.status,
        StatusCode::FORBIDDEN
    );

    let renamed = send(&state, rename(&story_id, &author)).await;
    assert_eq!(renamed.status, StatusCode::OK);
    assert_eq!(renamed.body["title"], "a longer walk");
    assert_eq!(renamed.body["author_id"], "editor-1");

    let by_admin = send(&state, rename(&story_id, &admin)).await;
    assert_eq!(by_admin.status, StatusCode::OK);

    assert_eq!(
        send(&state, delete(&story_id, &admin)).await.status,
        StatusCode::NO_CONTENT
    );
    let gone = send(
        &state,
        empty_request("GET", &format!("/api/v1/stories/{story_id}"), &author),
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn deleting_an_unknown_story_is_not_found() {
    let state = common::test_state().await;
    let admin = common::token("admin-1", "admin");

    let missing = send(&state, delete(&Uuid::new_v4().to_string(), &admin)).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

fn slide_showing(asset_ids: &[Uuid]) -> serde_json::Value {
    serde_json::json!({
        "id": Uuid::new_v4(),
        "title": "harbour",
        "text": [{"type": "paragraph", "runs": [{"text": "<script>alert(1)</script>"}]}],
        "camera": {
            "longitude": 7.4, "latitude": 43.7, "height": 900.0,
            "heading": 0.0, "pitch": -40.0, "roll": 0.0,
        },
        "assets": asset_ids.iter().map(|id| serde_json::json!({"id": id})).collect::<Vec<_>>(),
        "duration_seconds": 5.0,
        "transition": "fly",
        "transition_seconds": 2.0,
    })
}

async fn seed_tileset(state: &Arc<AppState>, owner: &str) -> Uuid {
    let id = Uuid::new_v4();
    state
        .db
        .create_asset(&tiletopia_server::Asset {
            id,
            name: format!("tileset of {owner}"),
            asset_type: tiletopia_server::AssetType::Model,
            status: tiletopia_server::AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 1,
            size_bytes: 10,
            description: String::new(),
            tags: Vec::new(),
            owner_id: Some(owner.to_string()),
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        })
        .await
        .unwrap();
    let directory = state.data_dir.join(id.to_string());
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("tileset.json"),
        r#"{"asset":{"version":"1.1"},"geometricError":1,"root":{"content":{"uri":"tiles/root.glb"}}}"#,
    )
    .unwrap();
    id
}

async fn publish_story(state: &Arc<AppState>, bearer: &str, asset_ids: &[Uuid]) -> Answer {
    let story = serde_json::json!({
        "title": "a walk", "slides": [slide_showing(asset_ids)], "is_public": true,
    });
    let created = send(
        state,
        json_request("POST", "/api/v1/stories", bearer, story),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED);
    created
}

async fn get_anonymously(state: &Arc<AppState>, uri: &str) -> Answer {
    send(state, Request::get(uri).body(Body::empty()).unwrap()).await
}

fn tileset_uri(asset_id: Uuid, key: &str) -> String {
    format!("/api/v1/assets/{asset_id}/tileset.json?tile_key={key}")
}

#[tokio::test]
async fn a_share_token_opens_the_assets_of_its_story_until_sharing_ends() {
    let state = common::test_state().await;
    let author = common::token("editor-1", "editor");
    let shown = seed_tileset(&state, "editor-1").await;
    let not_shown = seed_tileset(&state, "editor-1").await;
    let story = publish_story(&state, &author, &[shown]).await;
    let share_token = story.body["share_token"].as_str().unwrap();

    let shared_uri = format!("/api/v1/stories/share/{share_token}");
    let shared = get_anonymously(&state, &shared_uri).await;
    assert_eq!(shared.status, StatusCode::OK);
    assert_eq!(shared.body["assets"][0]["id"], shown.to_string());
    assert_eq!(shared.body["assets"][0]["tile_key"], share_token);
    assert!(shared.body.get("author_id").is_none());

    let tileset = get_anonymously(&state, &tileset_uri(shown, share_token)).await;
    assert_eq!(tileset.status, StatusCode::OK);
    assert_eq!(
        tileset.body["root"]["content"]["uri"],
        format!("tiles/root.glb?tile_key={share_token}")
    );
    let other = get_anonymously(&state, &tileset_uri(not_shown, share_token)).await;
    assert_eq!(other.status, StatusCode::NOT_FOUND);

    let story_uri = format!("/api/v1/stories/{}", story.body["id"].as_str().unwrap());
    let sharing = |is_public: bool| {
        json_request(
            "PUT",
            &story_uri,
            &author,
            serde_json::json!({"is_public": is_public}),
        )
    };
    assert_eq!(send(&state, sharing(false)).await.status, StatusCode::OK);
    let shared_again = send(&state, sharing(true)).await;
    assert_ne!(shared_again.body["share_token"], share_token);
    for uri in [shared_uri, tileset_uri(shown, share_token)] {
        assert_eq!(
            get_anonymously(&state, &uri).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn a_story_does_not_open_an_asset_its_author_cannot_view() {
    let state = common::test_state().await;
    let foreign = seed_tileset(&state, "editor-2").await;
    let story = publish_story(&state, &common::token("editor-1", "editor"), &[foreign]).await;
    let share_token = story.body["share_token"].as_str().unwrap();

    let shared = get_anonymously(&state, &format!("/api/v1/stories/share/{share_token}")).await;
    assert_eq!(shared.body["assets"], serde_json::json!([]));
    let tileset = get_anonymously(&state, &tileset_uri(foreign, share_token)).await;
    assert_eq!(tileset.status, StatusCode::NOT_FOUND);

    // a stored admin may view every asset, so their story opens it
    let admin = common::stored_admin_token(&state).await;
    let story = publish_story(&state, &admin, &[foreign]).await;
    let share_token = story.body["share_token"].as_str().unwrap();
    let tileset = get_anonymously(&state, &tileset_uri(foreign, share_token)).await;
    assert_eq!(tileset.status, StatusCode::OK);
}

#[tokio::test]
async fn the_presentation_of_a_private_story_is_for_its_author() {
    let state = common::test_state().await;
    let author = common::token("editor-1", "editor");
    let shown = seed_tileset(&state, "editor-1").await;
    let story = serde_json::json!({"title": "a walk", "slides": [slide_showing(&[shown])]});
    let created = send(
        &state,
        json_request("POST", "/api/v1/stories", &author, story),
    )
    .await;
    let uri = format!(
        "/api/v1/stories/{}/presentation",
        created.body["id"].as_str().unwrap()
    );

    let presented = send(&state, empty_request("GET", &uri, &author)).await;
    let tile_key = presented.body["assets"][0]["tile_key"].as_str().unwrap();
    let tileset = get_anonymously(&state, &tileset_uri(shown, tile_key)).await;
    assert_eq!(tileset.status, StatusCode::OK);

    let other = common::token("editor-2", "editor");
    assert_eq!(
        send(&state, empty_request("GET", &uri, &other))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_anonymously(&state, &uri).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn saving_over_a_newer_version_is_a_conflict() {
    let state = common::test_state().await;
    let author = common::token("editor-1", "editor");
    let created = create_story(&state, &author).await;
    let uri = format!("/api/v1/stories/{}", created.body["id"].as_str().unwrap());
    let save = |title: &str| {
        json_request(
            "PUT",
            &uri,
            &author,
            serde_json::json!({
                "title": title,
                "expected_updated_at": created.body["updated_at"],
            }),
        )
    };

    assert_eq!(send(&state, save("first")).await.status, StatusCode::OK);
    assert_eq!(
        send(&state, save("second")).await.status,
        StatusCode::CONFLICT
    );
    let stored = send(&state, empty_request("GET", &uri, &author)).await;
    assert_eq!(stored.body["title"], "first");
}

fn image_upload(story_id: &str, bearer: &str, bytes: Vec<u8>) -> Request<Body> {
    Request::post(format!("/api/v1/stories/{story_id}/images"))
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(bytes))
        .unwrap()
}

fn png_bytes() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(4, 3)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

#[tokio::test]
async fn a_story_image_is_served_as_an_image_to_whoever_reads_the_story() {
    let state = common::test_state().await;
    let author = common::token("editor-1", "editor");
    let story = publish_story(&state, &author, &[]).await;
    let story_id = story.body["id"].as_str().unwrap();

    for refused in [
        b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'/>".to_vec(),
        b"<html><script>alert(1)</script></html>".to_vec(),
        png_bytes()[..20].to_vec(),
    ] {
        let answer = send(&state, image_upload(story_id, &author, refused)).await;
        assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    }
    let other = common::token("editor-2", "editor");
    assert_eq!(
        send(&state, image_upload(story_id, &other, png_bytes()))
            .await
            .status,
        StatusCode::FORBIDDEN
    );

    let stored = send(&state, image_upload(story_id, &author, png_bytes())).await;
    assert_eq!(stored.status, StatusCode::CREATED);
    let image_id = stored.body["image_id"].as_str().unwrap();
    let share_token = story.body["share_token"].as_str().unwrap();
    let request = Request::get(format!(
        "/api/v1/stories/share/{share_token}/images/{image_id}"
    ))
    .body(Body::empty())
    .unwrap();
    let response = router(Arc::clone(&state)).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");

    assert_eq!(
        send(&state, delete(story_id, &author)).await.status,
        StatusCode::NO_CONTENT
    );
    assert!(!state.data_dir.join("story_images").join(story_id).exists());
}

#[tokio::test]
async fn a_story_with_a_script_link_is_refused() {
    let state = common::test_state().await;
    let author = common::token("editor-1", "editor");
    let mut slide = slide_showing(&[]);
    slide["text"] = serde_json::json!([
        {"type": "paragraph", "runs": [{"text": "read", "link": "javascript:alert(1)"}]}
    ]);
    let story = serde_json::json!({"title": "a walk", "slides": [slide]});
    let refused = send(
        &state,
        json_request("POST", "/api/v1/stories", &author, story),
    )
    .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
}
