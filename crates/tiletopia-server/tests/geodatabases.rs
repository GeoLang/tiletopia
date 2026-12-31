mod common;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::{test_state, token, zip_of};
use geoplumb::elements::{feature_tables, read_geopackage};
use tiletopia_server::router;
use tower::ServiceExt;

const GEODATABASE: &[u8] = include_bytes!("fixtures/layers.gdb.zip");
const BOUNDARY: &str = "geodatabaseboundary";

async fn convert(role: &str, zip: &[u8], layers: &[&str]) -> (StatusCode, Vec<u8>) {
    let mut body = Vec::new();
    for layer in layers {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"layer\"\r\n\r\n{layer}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.zip\"\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(zip);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let request = Request::post("/api/v1/geodatabases/geopackage")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", token(&uuid::Uuid::new_v4().to_string(), role)),
        )
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap();
    let state = test_state().await;
    let response = router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    let scratch = state.data_dir.join("coordination_scratch");
    let left_over = std::fs::read_dir(&scratch).map_or(0, |entries| entries.count());
    assert_eq!(left_over, 0, "files stay in {}", scratch.display());
    (status, bytes)
}

fn reason(bytes: &[u8]) -> String {
    let body: serde_json::Value = serde_json::from_slice(bytes).unwrap();
    body["error"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn the_wanted_layer_comes_back_in_a_geopackage() {
    let (status, bytes) = convert("editor", GEODATABASE, &["roads", "rivers"]).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("converted.gpkg");
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(feature_tables(&path).unwrap(), ["roads"]);
    let (roads, _) = read_geopackage(&path, Some("roads"), None).unwrap();
    assert!(!roads.features.is_empty());
}

#[tokio::test]
async fn a_request_for_no_layer_of_the_geodatabase_is_refused_with_the_ones_it_has() {
    let (status, bytes) = convert("editor", GEODATABASE, &["rivers"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reason = reason(&bytes);
    assert!(
        reason.contains("rivers") && reason.contains("roads"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_zip_without_a_geodatabase_and_a_viewer_are_refused() {
    let (status, bytes) = convert("editor", &zip_of(&[("a.txt", b"a")]), &["roads"]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(reason(&bytes).contains("one .gdb folder"));
    let (status, _) = convert("viewer", GEODATABASE, &["roads"]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
