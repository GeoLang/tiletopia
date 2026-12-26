mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{stored_admin, test_state, test_state_with_global_terrain, token};
use serde_json::{Value, json};
use tiletopia_server::global_terrain::{GlobalTerrain, GlobalTerrainSettings};
use tiletopia_server::ion_compat::{fixed_ion_ids, reserve_ion_ids};
use tiletopia_server::world_imagery::WorldImagery;
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tower::ServiceExt;
use uuid::Uuid;

const GDAL_COG: &[u8] = include_bytes!("fixtures/imagery_rgb_gdal_cog.tif");
const CZML_DOCUMENT: &[u8] = br#"[{"id":"document","version":"1.0"}]"#;
const BUNDLE_LAYER_JSON: &str =
    r#"{"tilejson":"2.1.0","format":"quantized-mesh-1.0","version":"1.0.0","available":[]}"#;

const OWNER: &str = "owner-subject";
const OTHER: &str = "other-subject";
const ADMIN: &str = "admin-subject";

struct Answer {
    status: StatusCode,
    cache_control: Option<String>,
    vary: Option<String>,
    bytes: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap()
    }
}

async fn get(state: &Arc<AppState>, uri: &str, bearer: Option<&str>) -> Answer {
    let mut request = Request::builder().uri(uri);
    if let Some(bearer) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = router(Arc::clone(state))
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let header_text = |name: header::HeaderName| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
    };
    let status = response.status();
    let cache_control = header_text(header::CACHE_CONTROL);
    let vary = header_text(header::VARY);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        cache_control,
        vary,
        bytes,
    }
}

fn owner_token() -> String {
    token(OWNER, "editor")
}

fn other_token() -> String {
    token(OTHER, "editor")
}

fn admin_token() -> String {
    token(ADMIN, "admin")
}

async fn seed_asset(
    state: &Arc<AppState>,
    owner: Option<&str>,
    asset_type: AssetType,
) -> (Uuid, i64) {
    let id = Uuid::new_v4();
    let ion_id = state
        .db
        .create_asset(&Asset {
            id,
            name: format!("named-by-{}", owner.unwrap_or("nobody")),
            asset_type,
            status: AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: 0,
            description: String::new(),
            tags: Vec::new(),
            owner_id: owner.map(str::to_string),
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            converted_from_revit: false,
        })
        .await
        .unwrap();
    (id, ion_id)
}

async fn asset_read_routes(state: &Arc<AppState>, id: Uuid, ion_id: i64) -> Vec<String> {
    let job = state
        .job_queue
        .submit(
            id,
            "cloud.ply".to_string(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    vec![
        format!("/v1/assets/{ion_id}"),
        format!("/v1/assets/{id}"),
        format!("/v1/assets/{ion_id}/endpoint"),
        format!("/v1/assets/{id}/endpoint"),
        format!("/api/v1/assets/{id}"),
        format!("/api/v1/assets/{id}/jobs"),
        format!("/api/v1/assets/{id}/annotations"),
        format!("/api/v1/jobs/{}", job.id),
    ]
}

async fn assets_key(state: &Arc<AppState>, creator: Uuid, asset_ids: Option<&[i64]>) -> String {
    let mut body = json!({ "name": "web page", "scopes": ["assets:list", "assets:read"] });
    if let Some(asset_ids) = asset_ids {
        body["assetIds"] = json!(asset_ids);
    }
    let creator = token(&creator.to_string(), "admin");
    let (status, created) = common::create_token(state, &creator, body).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created["token"].as_str().unwrap().to_string()
}

fn listed_ids(answer: &Answer) -> Vec<i64> {
    answer.json()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|asset| asset["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn a_key_in_the_query_reads_only_the_assets_it_names() {
    let state = test_state().await;
    let (named, named_ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    let (_, other_ion_id) = seed_asset(&state, Some(ADMIN), AssetType::PointCloud).await;
    let key = assets_key(&state, stored_admin(&state).await, Some(&[named_ion_id])).await;

    let endpoint = get(
        &state,
        &format!("/v1/assets/{named_ion_id}/endpoint?access_token={key}"),
        None,
    )
    .await;
    assert_eq!(endpoint.status, StatusCode::OK);
    let endpoint = endpoint.json();
    assert_eq!(
        endpoint["url"],
        format!(
            "{}/api/v1/assets/{named}/tileset.json",
            common::TEST_ION_BASE_URL
        )
    );
    assert_eq!(endpoint["accessToken"], key.as_str());

    for uri in [
        format!("/v1/assets/{other_ion_id}/endpoint?access_token={key}"),
        format!("/v1/assets/{other_ion_id}?access_token={key}"),
    ] {
        assert_eq!(
            get(&state, &uri, None).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let listed = get(&state, &format!("/v1/assets?access_token={key}"), None).await;
    assert_eq!(listed_ids(&listed), [named_ion_id]);
}

#[tokio::test]
async fn a_key_that_names_no_assets_reads_the_ones_its_creator_owns() {
    let state = test_state().await;
    let admin = stored_admin(&state).await;
    let (_, own) = seed_asset(&state, Some(&admin.to_string()), AssetType::PointCloud).await;
    seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    seed_asset(&state, None, AssetType::PointCloud).await;
    let key = assets_key(&state, admin, None).await;

    let listed = get(&state, &format!("/v1/assets?access_token={key}"), None).await;

    assert_eq!(listed_ids(&listed), [own]);
}

#[tokio::test]
async fn a_login_token_in_the_query_is_refused() {
    let state = test_state().await;
    let (_, ion_id) = seed_asset(&state, Some(ADMIN), AssetType::PointCloud).await;
    for uri in [
        format!("/v1/assets?access_token={}", admin_token()),
        format!(
            "/v1/assets/{ion_id}/endpoint?access_token={}",
            admin_token()
        ),
    ] {
        assert_eq!(
            get(&state, &uri, None).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn an_authorization_header_is_used_before_a_token_in_the_query() {
    let state = test_state().await;
    let (_, ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;

    let answer = get(
        &state,
        &format!("/v1/assets/{ion_id}/endpoint?access_token=cesiums-built-in-token"),
        Some(&owner_token()),
    )
    .await;

    assert_eq!(answer.status, StatusCode::OK);
}

#[tokio::test]
async fn a_key_in_the_query_is_no_credential_on_any_other_route() {
    let state = test_state().await;
    let (id, ion_id) = seed_asset(&state, Some(ADMIN), AssetType::PointCloud).await;
    let key = assets_key(&state, stored_admin(&state).await, None).await;
    for (method, path) in [
        ("GET", format!("/api/v1/assets/{id}")),
        ("GET", "/api/v1/assets".to_string()),
        ("GET", "/api/v1/catalog".to_string()),
        ("GET", format!("/v1/assets/{ion_id}/bcf/topics")),
        ("POST", "/v1/assets".to_string()),
        ("POST", format!("/v1/assets/{ion_id}/uploadComplete")),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(format!("{path}?access_token={key}"))
            .body(Body::empty())
            .unwrap();
        let status = router(Arc::clone(&state))
            .oneshot(request)
            .await
            .unwrap()
            .status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn anonymous_is_refused_on_every_asset_read() {
    let state = test_state().await;
    let (id, ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    for uri in asset_read_routes(&state, id, ion_id).await {
        assert_eq!(
            get(&state, &uri, None).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
    for uri in ["/v1/assets", "/api/v1/assets"] {
        assert_eq!(
            get(&state, uri, None).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn another_owner_gets_a_404_on_every_asset_read() {
    let state = test_state().await;
    let (id, ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    for uri in asset_read_routes(&state, id, ion_id).await {
        assert_eq!(
            get(&state, &uri, Some(&other_token())).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn the_owner_and_an_admin_read_every_asset_route() {
    let state = test_state().await;
    let (id, ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    for uri in asset_read_routes(&state, id, ion_id).await {
        for bearer in [owner_token(), admin_token()] {
            let answer = get(&state, &uri, Some(&bearer)).await;
            assert_eq!(
                answer.status,
                StatusCode::OK,
                "{uri}: {}",
                String::from_utf8_lossy(&answer.bytes)
            );
        }
    }
}

#[tokio::test]
async fn another_owners_asset_answers_like_a_missing_one() {
    let state = test_state().await;
    let (_, ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    let missing_ion_id = ion_id + 1000;

    let theirs = get(
        &state,
        &format!("/v1/assets/{ion_id}/endpoint"),
        Some(&other_token()),
    )
    .await;
    let missing = get(
        &state,
        &format!("/v1/assets/{missing_ion_id}/endpoint"),
        Some(&other_token()),
    )
    .await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(
        theirs.json(),
        json!({ "message": format!("no asset {ion_id}") })
    );
    assert_eq!(
        missing.json(),
        json!({ "message": format!("no asset {missing_ion_id}") })
    );

    let theirs = get(
        &state,
        &format!("/v1/assets/{ion_id}"),
        Some(&other_token()),
    )
    .await;
    let missing = get(
        &state,
        &format!("/v1/assets/{missing_ion_id}"),
        Some(&other_token()),
    )
    .await;
    assert_eq!(theirs.status, missing.status);
    assert_eq!(theirs.bytes, missing.bytes);
}

#[tokio::test]
async fn the_ion_list_holds_only_what_the_caller_may_view() {
    let state = test_state().await;
    let (_, owner_ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    let (_, other_ion_id) = seed_asset(&state, Some(OTHER), AssetType::PointCloud).await;
    let (_, ownerless_ion_id) = seed_asset(&state, None, AssetType::PointCloud).await;

    let listed_ids = |answer: Answer| -> Vec<i64> {
        assert_eq!(answer.status, StatusCode::OK);
        let mut ids: Vec<i64> = answer.json()["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_i64().unwrap())
            .collect();
        ids.sort();
        ids
    };

    assert_eq!(
        listed_ids(get(&state, "/v1/assets", Some(&owner_token())).await),
        vec![owner_ion_id]
    );
    assert_eq!(
        listed_ids(get(&state, "/v1/assets", Some(&other_token())).await),
        vec![other_ion_id]
    );
    let mut every_id = vec![owner_ion_id, other_ion_id, ownerless_ion_id];
    every_id.sort();
    assert_eq!(
        listed_ids(get(&state, "/v1/assets", Some(&admin_token())).await),
        every_id
    );
}

#[tokio::test]
async fn an_ownerless_asset_is_for_admins_alone() {
    let state = test_state().await;
    let (id, ion_id) = seed_asset(&state, None, AssetType::PointCloud).await;
    for uri in asset_read_routes(&state, id, ion_id).await {
        assert_eq!(
            get(&state, &uri, None).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
        assert_eq!(
            get(&state, &uri, Some(&token("a-viewer", "viewer")))
                .await
                .status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
        assert_eq!(
            get(&state, &uri, Some(&admin_token())).await.status,
            StatusCode::OK,
            "{uri}"
        );
    }
    let listed = get(&state, "/api/v1/assets", Some(&owner_token())).await;
    assert_eq!(listed.json(), json!([]));
}

async fn upload(state: &Arc<AppState>, file_name: &str, contents: &[u8]) -> Uuid {
    let boundary = "assetaccessboundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(contents);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assets")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::AUTHORIZATION, format!("Bearer {}", owner_token()))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let asset: Value = serde_json::from_slice(&bytes).unwrap();
    Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap()
}

fn write_file(path: std::path::PathBuf, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn write_bundle(dir: &std::path::Path) {
    write_file(dir.join("layer.json"), BUNDLE_LAYER_JSON.as_bytes());
    write_file(dir.join("0/0/0.terrain"), b"tile bytes");
}

fn seed_bundle(state: &Arc<AppState>, name: &str) {
    write_bundle(&state.data_dir.join("terrain_bundles").join(name));
}

async fn seed_tiled_terrain(state: &Arc<AppState>, asset_id: Uuid) {
    write_bundle(&common::seed_live_tiling(state, asset_id).await);
}

const TILESET: &str = r#"{"asset":{"version":"1.1"},"root":{"content":{"uri":"tiles/0.glb"},"children":[
    {"content":{"uri":"data/RC0000.glb"}},{"content":{"uri":"ifc-pieces/0/tileset.json"}}]}}"#;
const CHILD_TILESET: &str =
    r#"{"asset":{"version":"1.1"},"root":{"content":{"uri":"tiles/037.glb"}}}"#;

struct TileAssets {
    tiled: Uuid,
    imagery: Uuid,
    czml: Uuid,
    terrain: Uuid,
}

impl TileAssets {
    fn urls(&self) -> Vec<(Uuid, String)> {
        let Self {
            tiled,
            imagery,
            czml,
            terrain,
        } = *self;
        let mut urls = Vec::new();
        for path in [
            "tileset.json",
            "tiles/0.glb",
            "data/RC0000.glb",
            "ifc-pieces/0/tileset.json",
            "ifc-pieces/0/tiles/037.glb",
            "ifc-pieces/1/mesh-batches/0/tiles/0.glb",
            "mesh-batches/2/tiles/01.glb",
        ] {
            urls.push((tiled, format!("/api/v1/assets/{tiled}/{path}")));
        }
        for path in [
            "tilejson.json",
            "0/0/0.png",
            "wmts?SERVICE=WMTS&REQUEST=GetCapabilities",
            "wmts/1.0.0/WMTSCapabilities.xml",
            "tms/tilemapresource.xml",
            "tms/0/0/0.png",
            "tms?tile=/0/0/0.png",
        ] {
            urls.push((imagery, format!("/api/v1/assets/{imagery}/imagery/{path}")));
        }
        urls.push((czml, format!("/api/v1/assets/{czml}/czml")));
        for path in ["layer.json", "0/0/0.terrain"] {
            urls.push((terrain, format!("/api/v1/terrain/bundles/{terrain}/{path}")));
        }
        urls
    }
}

async fn seed_tile_assets(state: &Arc<AppState>) -> TileAssets {
    let (tiled, _) = seed_asset(state, Some(OWNER), AssetType::Model).await;
    let tileset_dir = common::seed_live_tiling(state, tiled).await;
    write_file(tileset_dir.join("tileset.json"), TILESET.as_bytes());
    write_file(
        tileset_dir.join("ifc-pieces/0/tileset.json"),
        CHILD_TILESET.as_bytes(),
    );
    for path in [
        "tiles/0.glb",
        "data/RC0000.glb",
        "ifc-pieces/0/tiles/037.glb",
        "ifc-pieces/1/mesh-batches/0/tiles/0.glb",
        "mesh-batches/2/tiles/01.glb",
    ] {
        write_file(tileset_dir.join(path), b"tile bytes");
    }
    let imagery = upload(state, "ortho.tif", GDAL_COG).await;
    let czml = upload(state, "scene.czml", CZML_DOCUMENT).await;
    let (terrain, _) = seed_asset(state, Some(OWNER), AssetType::Terrain).await;
    seed_tiled_terrain(state, terrain).await;
    TileAssets {
        tiled,
        imagery,
        czml,
        terrain,
    }
}

async fn tile_key(state: &Arc<AppState>, id: Uuid) -> String {
    let answer = get(state, &format!("/api/v1/assets/{id}"), Some(&owner_token())).await;
    answer.json()["tile_key"].as_str().unwrap().to_string()
}

fn with_key(url: &str, key: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}tile_key={key}")
}

async fn change_tile_access(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    bearer: &str,
    body: &str,
) -> Answer {
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    Answer {
        status: response.status(),
        cache_control: None,
        vary: None,
        bytes: axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    }
}

async fn assert_refused(state: &Arc<AppState>, uri: &str, bearer: Option<&str>) {
    let answer = get(state, uri, bearer).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND, "{uri}");
    assert!(answer.bytes.is_empty(), "{uri}");
    assert!(answer.cache_control.unwrap().contains("no-store"), "{uri}");
}

async fn assert_readable(state: &Arc<AppState>, uri: &str, bearer: Option<&str>) -> Answer {
    let answer = get(state, uri, bearer).await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{uri}: {}",
        String::from_utf8_lossy(&answer.bytes)
    );
    let cache_control = answer.cache_control.as_deref().unwrap();
    assert!(
        cache_control.contains("private") || cache_control.contains("no-store"),
        "{uri}: {cache_control}"
    );
    assert!(
        !cache_control.contains("s-maxage"),
        "{uri}: {cache_control}"
    );
    answer
}

#[tokio::test]
async fn an_assets_tiles_open_for_its_key_its_owner_and_an_admin_only() {
    let state = test_state().await;
    let assets = seed_tile_assets(&state).await;
    let missing = Uuid::new_v4();

    for (id, url) in assets.urls() {
        let key = tile_key(&state, id).await;
        let mut key_of_another_asset = String::new();
        for (other, _) in assets.urls() {
            if other != id {
                key_of_another_asset = tile_key(&state, other).await;
            }
        }
        assert_refused(&state, &url, None).await;
        assert_refused(&state, &url, Some(&other_token())).await;
        assert_refused(&state, &url, Some("not-a-token")).await;
        assert_refused(&state, &with_key(&url, ""), None).await;
        assert_refused(&state, &with_key(&url, &key_of_another_asset), None).await;
        assert_refused(&state, &format!("{}0", with_key(&url, &key)), None).await;
        assert_refused(
            &state,
            &with_key(&url, &key).replace("tile_key", "access_token"),
            None,
        )
        .await;
        let missing_url = url.replace(&id.to_string(), &missing.to_string());
        assert_refused(&state, &missing_url, Some(&admin_token())).await;

        assert_readable(&state, &with_key(&url, &key), None).await;
        assert_readable(&state, &with_key(&url, &key), Some("")).await;
        assert_readable(&state, &url, Some(&owner_token())).await;
        assert_readable(&state, &url, Some(&admin_token())).await;
    }
}

#[tokio::test]
async fn a_percent_encoded_or_unhyphenated_asset_id_does_not_skip_the_check() {
    let state = test_state().await;
    let (terrain, _) = seed_asset(&state, Some(OWNER), AssetType::Terrain).await;
    seed_tiled_terrain(&state, terrain).await;
    let name = terrain.to_string();
    let encoded: String = name.bytes().map(|byte| format!("%{byte:02X}")).collect();
    for spelling in [
        encoded,
        name.to_uppercase(),
        terrain.simple().to_string(),
        name.replace('-', "%2D"),
    ] {
        for file in ["layer.json", "0/0/0.terrain"] {
            assert_refused(
                &state,
                &format!("/api/v1/terrain/bundles/{spelling}/{file}"),
                None,
            )
            .await;
        }
    }
}

#[tokio::test]
async fn an_unscoped_tool_token_reads_no_tiles() {
    use jsonwebtoken::{EncodingKey, Header, encode};

    let state = test_state().await;
    let assets = seed_tile_assets(&state).await;
    let url = format!("/api/v1/assets/{}/tileset.json", assets.tiled);
    let tool_token = |scope: &str| {
        encode(
            &Header::default(),
            &json!({
                "sub": OWNER,
                "exp": jiff::Timestamp::now().as_second() + 300,
                "token_use": "tool",
                "scope": [scope],
            }),
            &EncodingKey::from_secret(common::signing_secret().as_bytes()).unwrap(),
        )
        .unwrap()
    };
    assert_refused(&state, &url, Some(&tool_token("ptolemy:read"))).await;
    assert_readable(&state, &url, Some(&tool_token("tiletopia:read"))).await;
}

#[tokio::test]
async fn an_api_key_reads_the_tiles_of_the_assets_it_covers() {
    let state = test_state().await;
    let (covered, covered_ion_id) = seed_asset(&state, Some(OWNER), AssetType::Model).await;
    let (uncovered, _) = seed_asset(&state, Some(OWNER), AssetType::Model).await;
    for id in [covered, uncovered] {
        let dir = common::seed_live_tiling(&state, id).await;
        write_file(dir.join("tileset.json"), TILESET.as_bytes());
    }
    let api_key = assets_key(&state, stored_admin(&state).await, Some(&[covered_ion_id])).await;
    let status = |id: Uuid, api_key: String| {
        let state = Arc::clone(&state);
        async move {
            let request = Request::builder()
                .uri(format!("/api/v1/assets/{id}/tileset.json"))
                .header("X-Api-Key", api_key)
                .body(Body::empty())
                .unwrap();
            router(state).oneshot(request).await.unwrap().status()
        }
    };
    assert_eq!(status(covered, api_key.clone()).await, StatusCode::OK);
    for id in [uncovered, Uuid::new_v4()] {
        assert_eq!(status(id, api_key.clone()).await, StatusCode::NOT_FOUND);
        assert_eq!(
            status(id, "ttk_unknown".to_string()).await,
            StatusCode::UNAUTHORIZED
        );
    }
}

#[tokio::test]
async fn replacing_the_key_cuts_off_the_old_links() {
    let state = test_state().await;
    let assets = seed_tile_assets(&state).await;
    for (id, url) in assets.urls() {
        let old_key = tile_key(&state, id).await;
        let replace_uri = format!("/api/v1/assets/{id}/tile-key");
        for (bearer, status) in [
            (other_token(), StatusCode::NOT_FOUND),
            (token(OWNER, "viewer"), StatusCode::FORBIDDEN),
        ] {
            let refusal = change_tile_access(&state, "POST", &replace_uri, &bearer, "").await;
            assert_eq!(refusal.status, status);
        }
        assert_readable(&state, &with_key(&url, &old_key), None).await;

        let replaced = change_tile_access(&state, "POST", &replace_uri, &owner_token(), "").await;
        assert_eq!(replaced.status, StatusCode::OK);
        let new_key = replaced.json()["tile_key"].as_str().unwrap().to_string();
        assert_ne!(new_key, old_key);
        assert_refused(&state, &with_key(&url, &old_key), None).await;
        assert_readable(&state, &with_key(&url, &new_key), None).await;
    }
}

#[tokio::test]
async fn a_public_asset_reads_anonymously_until_it_is_private_again() {
    let state = test_state().await;
    let assets = seed_tile_assets(&state).await;
    for (id, url) in assets.urls() {
        let key = tile_key(&state, id).await;
        let uri = format!("/api/v1/assets/{id}");
        let body = |public: bool| json!({ "public": public }).to_string();
        let refusal = change_tile_access(&state, "PATCH", &uri, &other_token(), &body(true)).await;
        assert_eq!(refusal.status, StatusCode::NOT_FOUND);
        assert_refused(&state, &url, None).await;

        let opened = change_tile_access(&state, "PATCH", &uri, &owner_token(), &body(true)).await;
        assert_eq!(opened.json()["public"], true);
        let answer = assert_readable(&state, &url, None).await;
        assert!(
            !String::from_utf8_lossy(&answer.bytes).contains(&key),
            "{url}"
        );

        change_tile_access(&state, "PATCH", &uri, &owner_token(), &body(false)).await;
        assert_refused(&state, &url, None).await;
        assert_readable(&state, &with_key(&url, &key), None).await;
    }
}

#[tokio::test]
async fn the_tile_key_stays_out_of_the_audit_trail() {
    let state = test_state().await;
    let (id, _) = seed_asset(&state, Some(OWNER), AssetType::Model).await;
    let old_key = tile_key(&state, id).await;
    let uri = with_key(&format!("/api/v1/assets/{id}/tile-key"), &old_key);
    change_tile_access(&state, "POST", &uri, &owner_token(), "").await;
    let new_key = tile_key(&state, id).await;

    let trail = get(&state, "/api/v1/audit", Some(&admin_token())).await;
    let text = String::from_utf8(trail.bytes).unwrap();
    assert!(text.contains("tile-key"), "{text}");
    assert!(
        !text.contains(&old_key) && !text.contains(&new_key),
        "{text}"
    );
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let after = &text[text
        .find(start)
        .unwrap_or_else(|| panic!("no {start} in {text}"))
        + start.len()..];
    &after[..after.find(end).unwrap()]
}

fn path_and_query(url: &str) -> String {
    let uri: axum::http::Uri = url.replace("&amp;", "&").parse().unwrap();
    uri.path_and_query().unwrap().to_string()
}

#[tokio::test]
async fn the_links_of_every_document_open_with_no_header() {
    let state = test_state().await;
    let TileAssets {
        tiled,
        imagery,
        czml,
        terrain,
    } = seed_tile_assets(&state).await;

    for bearer in [None, Some(owner_token())] {
        let document = |id: Uuid, url: String| {
            let state = Arc::clone(&state);
            let bearer = bearer.clone();
            async move {
                let url = match bearer {
                    Some(_) => url,
                    None => with_key(&url, &tile_key(&state, id).await),
                };
                let answer = assert_readable(&state, &url, bearer.as_deref()).await;
                String::from_utf8(answer.bytes).unwrap()
            }
        };

        let base = format!("/api/v1/assets/{tiled}/");
        let tileset: Value =
            serde_json::from_str(&document(tiled, format!("{base}tileset.json")).await).unwrap();
        let link = |pointer: &str| tileset.pointer(pointer).unwrap().as_str().unwrap();
        assert_readable(
            &state,
            &format!("{base}{}", link("/root/content/uri")),
            None,
        )
        .await;
        let data = link("/root/children/0/content/uri");
        assert_readable(&state, &format!("{base}{data}"), None).await;
        let child = link("/root/children/1/content/uri");
        let child_tileset = assert_readable(&state, &format!("{base}{child}"), None).await;
        let grandchild = child_tileset.json()["root"]["content"]["uri"]
            .as_str()
            .unwrap()
            .to_string();
        assert_readable(&state, &format!("{base}ifc-pieces/0/{grandchild}"), None).await;

        let base = format!("/api/v1/assets/{imagery}/imagery");
        let zero = |template: &str| {
            [
                "{z}",
                "{x}",
                "{y}",
                "{TileMatrix}",
                "{TileCol}",
                "{TileRow}",
            ]
            .iter()
            .fold(template.to_string(), |url, name| url.replace(name, "0"))
        };
        let tilejson: Value =
            serde_json::from_str(&document(imagery, format!("{base}/tilejson.json")).await)
                .unwrap();
        assert_readable(&state, &zero(tilejson["tiles"][0].as_str().unwrap()), None).await;

        let capabilities =
            document(imagery, format!("{base}/wmts/1.0.0/WMTSCapabilities.xml")).await;
        let template = zero(between(&capabilities, "template=\"", "\""));
        assert_readable(&state, &path_and_query(&template), None).await;
        let metadata = between(&capabilities, "<ServiceMetadataURL xlink:href=\"", "\"");
        assert_readable(&state, &path_and_query(metadata), None).await;
        let endpoint = between(&capabilities, "<ows:Get xlink:href=\"", "\"");
        let get_tile = format!(
            "{endpoint}SERVICE=WMTS&VERSION=1.0.0&REQUEST=GetTile&LAYER={imagery}&STYLE=default&FORMAT=image/png&TILEMATRIXSET=GoogleMapsCompatible&TILEMATRIX=0&TILEROW=0&TILECOL=0"
        );
        assert_readable(&state, &path_and_query(&get_tile), None).await;

        let tile_map = document(imagery, format!("{base}/tms/tilemapresource.xml")).await;
        let level_zero = between(&tile_map, "<TileSet href=\"", "\"");
        assert_readable(
            &state,
            &path_and_query(&format!("{level_zero}/0/0.png")),
            None,
        )
        .await;

        let base = format!("/api/v1/terrain/bundles/{terrain}/");
        let layer: Value =
            serde_json::from_str(&document(terrain, format!("{base}layer.json")).await).unwrap();
        let tile = zero(layer["tiles"][0].as_str().unwrap()).replace("{version}", "1.0.0");
        assert_readable(&state, &format!("{base}{tile}"), None).await;
    }

    for (id, layer_json) in [
        (tiled, false),
        (imagery, false),
        (czml, false),
        (terrain, true),
    ] {
        let endpoint = get(
            &state,
            &format!("/v1/assets/{id}/endpoint"),
            Some(&owner_token()),
        )
        .await
        .json();
        let mut url = ["{z}", "{x}", "{y}"].iter().fold(
            endpoint["url"].as_str().unwrap().to_string(),
            |url, name| url.replace(name, "0"),
        );
        if layer_json {
            url = url.replace("/?", "/layer.json?");
        }
        assert_readable(&state, &path_and_query(&url), None).await;
    }
}

#[tokio::test]
async fn a_shared_terrain_bundle_stays_anonymous_and_publicly_cached() {
    let state = test_state().await;
    seed_bundle(&state, "alps");
    for file in ["layer.json", "0/0/0.terrain"] {
        let answer = get(
            &state,
            &format!("/api/v1/terrain/bundles/alps/{file}"),
            None,
        )
        .await;
        assert_eq!(answer.status, StatusCode::OK, "{file}");
        assert!(answer.cache_control.unwrap().contains("public"), "{file}");
        assert!(!String::from_utf8_lossy(&answer.bytes).contains("tile_key"));
    }
}

#[tokio::test]
async fn a_child_path_cannot_leave_the_asset() {
    let state = test_state().await;
    let (tiled, _) = seed_asset(&state, Some(OWNER), AssetType::Model).await;
    let uri = format!("/api/v1/assets/{tiled}/ifc-pieces/..%2F..%2Fsecret");
    let answer = get(&state, &uri, Some(&owner_token())).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
}

fn bundle_names(answer: &Answer) -> Vec<String> {
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.bytes)
    );
    serde_json::from_slice(&answer.bytes).unwrap()
}

#[tokio::test]
async fn the_bundle_list_is_scoped_by_owner_and_keeps_operator_bundles() {
    let state = test_state().await;
    let (owner_bundle, _) = seed_asset(&state, Some(OWNER), AssetType::Terrain).await;
    let (other_bundle, _) = seed_asset(&state, Some(OTHER), AssetType::Terrain).await;
    let (ownerless_bundle, _) = seed_asset(&state, None, AssetType::Terrain).await;
    let no_row_bundle = Uuid::new_v4();
    for asset_id in [owner_bundle, other_bundle, ownerless_bundle] {
        seed_tiled_terrain(&state, asset_id).await;
    }
    let (untiled, _) = seed_asset(&state, Some(OWNER), AssetType::Terrain).await;
    for name in [
        "alps".to_string(),
        untiled.to_string(),
        no_row_bundle.to_string(),
    ] {
        seed_bundle(&state, &name);
    }
    let sorted = |ids: &[Uuid]| {
        let mut names: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        names.push("alps".to_string());
        names.sort();
        names
    };
    let uri = "/api/v1/terrain/bundles";

    assert_eq!(
        bundle_names(&get(&state, uri, None).await),
        vec!["alps".to_string()]
    );
    assert_eq!(
        bundle_names(&get(&state, uri, Some(&owner_token())).await),
        sorted(&[owner_bundle])
    );
    assert_eq!(
        bundle_names(&get(&state, uri, Some(&other_token())).await),
        sorted(&[other_bundle])
    );
    assert_eq!(
        bundle_names(&get(&state, uri, Some(&admin_token())).await),
        sorted(&[owner_bundle, other_bundle, ownerless_bundle])
    );

    assert_eq!(
        get(&state, uri, Some("not-a-token")).await.status,
        StatusCode::UNAUTHORIZED
    );
    let by_hand = format!("/api/v1/terrain/bundles/{untiled}/layer.json");
    assert_eq!(
        get(&state, &by_hand, Some(&owner_token())).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn only_the_anonymous_bundle_list_may_be_cached_publicly() {
    let state = test_state().await;
    let uri = "/api/v1/terrain/bundles";

    let anonymous = get(&state, uri, None).await;
    assert!(
        anonymous
            .cache_control
            .as_deref()
            .unwrap()
            .contains("public"),
        "{:?}",
        anonymous.cache_control
    );
    assert_eq!(anonymous.vary.as_deref(), Some("authorization"));

    let tokened = get(&state, uri, Some(&owner_token())).await;
    assert!(
        tokened
            .cache_control
            .as_deref()
            .unwrap()
            .contains("no-store"),
        "{:?}",
        tokened.cache_control
    );
    assert_eq!(tokened.vary.as_deref(), Some("authorization"));
}

const GLOBAL_TERRAIN_ION_ID: i64 = 1;

async fn state_with_global_terrain() -> Arc<AppState> {
    test_state_with_global_terrain(GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some("http://dem.test".to_string()),
        geoid_url: Some("http://geoid.test/geoid.tif".to_string()),
        coarse_url: None,
        cache_dir: Some(std::env::temp_dir().join(format!("asset_access_{}", Uuid::new_v4()))),
        cache_bytes: 1 << 20,
        ion_asset_id: Some(GLOBAL_TERRAIN_ION_ID),
        bathymetry_ion_asset_id: None,
    }))
    .await
}

#[tokio::test]
async fn the_configured_global_terrain_endpoint_alone_stays_anonymous() {
    let state = state_with_global_terrain().await;

    let endpoint = get(&state, "/v1/assets/1/endpoint", None).await;
    assert_eq!(endpoint.status, StatusCode::OK);
    assert_eq!(endpoint.json()["type"], "TERRAIN");

    for uri in ["/v1/assets/2/endpoint", "/v1/assets/1", "/v1/assets"] {
        assert_eq!(
            get(&state, uri, None).await.status,
            StatusCode::UNAUTHORIZED,
            "{uri}"
        );
    }
}

fn world_imagery() -> WorldImagery {
    WorldImagery {
        url_template: "https://tile.example.com/{z}/{x}/{y}.png".to_string(),
        attribution: "© Example".to_string(),
        max_zoom: 19,
    }
}

#[tokio::test]
async fn cesiums_world_imagery_ids_resolve_to_the_configured_tiles_without_a_token() {
    let mut state = test_state().await;
    Arc::get_mut(&mut state).unwrap().world_imagery = Some(world_imagery());

    for ion_id in [2, 3, 4] {
        let endpoint = get(&state, &format!("/v1/assets/{ion_id}/endpoint"), None).await;
        assert_eq!(endpoint.status, StatusCode::OK);
        let endpoint = endpoint.json();
        assert_eq!(endpoint["type"], "IMAGERY");
        assert_eq!(endpoint["externalType"], "URL_TEMPLATE");
        assert_eq!(
            endpoint["options"],
            json!({ "url": "https://tile.example.com/{z}/{x}/{y}.png", "maximumLevel": 19 })
        );
        assert_eq!(endpoint["attributions"][0]["html"], "© Example");
    }
    let (_, first_upload) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    assert_eq!(
        get(&state, &format!("/v1/assets/{first_upload}/endpoint"), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn startup_refuses_a_terrain_id_that_world_imagery_needs() {
    let state = test_state().await;
    let global_terrain = GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: None,
        geoid_url: None,
        coarse_url: None,
        cache_dir: None,
        cache_bytes: 1 << 20,
        ion_asset_id: Some(3),
        bathymetry_ion_asset_id: None,
    });

    let refusal = reserve_ion_ids(
        &state.db,
        &fixed_ion_ids(
            &global_terrain,
            &common::unconfigured_osm_buildings(),
            Some(&world_imagery()),
        ),
    )
    .await
    .unwrap_err();

    assert!(refusal.contains("TILETOPIA_WORLD_IMAGERY_URL"), "{refusal}");
    assert!(
        refusal.contains("TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID"),
        "{refusal}"
    );
}

#[tokio::test]
async fn a_server_with_no_global_terrain_id_gates_every_endpoint() {
    let state = test_state().await;
    assert_eq!(
        get(&state, "/v1/assets/1/endpoint", None).await.status,
        StatusCode::UNAUTHORIZED
    );
}

async fn post_json(state: &Arc<AppState>, uri: &str, bearer: &str, body: Value) -> Answer {
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        cache_control: None,
        vary: None,
        bytes,
    }
}

#[tokio::test]
async fn an_export_needs_a_view_of_the_asset() {
    let state = test_state().await;
    // the export routes read the tenant off the subject, which has to be a uuid
    let owner_id = Uuid::new_v4().to_string();
    let (asset_id, _) = seed_asset(&state, Some(&owner_id), AssetType::PointCloud).await;
    let body = json!({ "asset_id": asset_id, "format": "3dtiles_zip" });

    let other = token(&Uuid::new_v4().to_string(), "editor");
    assert_eq!(
        post_json(&state, "/api/v1/exports", &other, body.clone())
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    let owner = token(&owner_id, "editor");
    assert_eq!(
        post_json(&state, "/api/v1/exports", &owner, body.clone())
            .await
            .status,
        StatusCode::ACCEPTED
    );

    let admin = token(&Uuid::new_v4().to_string(), "admin");
    assert_eq!(
        post_json(&state, "/api/v1/exports", &admin, body)
            .await
            .status,
        StatusCode::ACCEPTED
    );
}

#[tokio::test]
async fn a_private_story_is_for_its_author_and_admins() {
    let state = test_state().await;
    let story = post_json(
        &state,
        "/api/v1/stories",
        &owner_token(),
        json!({ "title": "private walk", "is_public": false }),
    )
    .await;
    assert_eq!(story.status, StatusCode::CREATED);
    let uri = format!("/api/v1/stories/{}", story.json()["id"].as_str().unwrap());

    assert_eq!(
        get(&state, &uri, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(&state, &uri, Some(&other_token())).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&state, &uri, Some(&owner_token())).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get(&state, &uri, Some(&admin_token())).await.status,
        StatusCode::OK
    );

    let listed_by_other = get(&state, "/api/v1/stories", Some(&other_token())).await;
    assert_eq!(listed_by_other.json(), json!([]));
    let listed_by_author = get(&state, "/api/v1/stories", Some(&owner_token())).await;
    assert_eq!(listed_by_author.json().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn upload_complete_answers_another_owner_like_a_missing_asset() {
    let state = test_state().await;
    let (_, ion_id) = seed_asset(&state, Some(OWNER), AssetType::PointCloud).await;
    let missing_ion_id = ion_id + 1000;
    let upload_complete = |id: i64, bearer: String| {
        let state = Arc::clone(&state);
        async move {
            let uri = format!("/v1/assets/{id}/uploadComplete");
            post_json(&state, &uri, &bearer, json!({})).await
        }
    };

    let theirs = upload_complete(ion_id, other_token()).await;
    let missing = upload_complete(missing_ion_id, other_token()).await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(
        theirs.json(),
        json!({ "message": format!("no asset {ion_id}") })
    );
    assert_eq!(
        missing.json(),
        json!({ "message": format!("no asset {missing_ion_id}") })
    );

    // the owner gets past the check to the state of the upload
    assert_eq!(
        upload_complete(ion_id, owner_token()).await.status,
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn an_ownerless_asset_is_modified_by_admins_alone() {
    let state = test_state().await;
    let (id, ion_id) = seed_asset(&state, None, AssetType::Model).await;
    let editor = owner_token();

    for (uri, body) in [
        (format!("/api/v1/assets/{id}/tile"), json!({})),
        (
            format!("/api/v1/assets/{id}/annotations"),
            json!({ "text": "a note", "longitude": 7.4, "latitude": 43.7 }),
        ),
    ] {
        assert_eq!(
            post_json(&state, &uri, &editor, body).await.status,
            StatusCode::FORBIDDEN,
            "{uri}"
        );
    }
    assert_eq!(
        post_json(
            &state,
            &format!("/v1/assets/{ion_id}/uploadComplete"),
            &editor,
            json!({})
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );

    let delete_as = |bearer: String| {
        let state = Arc::clone(&state);
        async move {
            router(state)
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri(format!("/api/v1/assets/{id}"))
                        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(delete_as(editor).await, StatusCode::FORBIDDEN);
    assert!(state.db.get_asset(id).await.unwrap().is_some());
    assert_eq!(delete_as(admin_token()).await, StatusCode::NO_CONTENT);
    assert!(state.db.get_asset(id).await.unwrap().is_none());
}

#[tokio::test]
async fn a_public_story_is_readable_with_any_token() {
    let state = test_state().await;
    let story = post_json(
        &state,
        "/api/v1/stories",
        &owner_token(),
        json!({ "title": "public walk", "is_public": true }),
    )
    .await;
    assert_eq!(story.status, StatusCode::CREATED);
    let uri = format!("/api/v1/stories/{}", story.json()["id"].as_str().unwrap());

    assert_eq!(
        get(&state, &uri, Some(&other_token())).await.status,
        StatusCode::OK
    );
    let listed_by_other = get(&state, "/api/v1/stories", Some(&other_token())).await;
    assert_eq!(listed_by_other.json().as_array().unwrap().len(), 1);
}
