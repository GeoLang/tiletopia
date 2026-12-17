mod common;

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::Request;
use futures::StreamExt;
use tiletopia_server::{AppState, router};
use tower::ServiceExt;

const BOUNDARY: &str = "tiletopiaabandonedboundary";

fn files_named(directory: &Path, file_name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_named(&path, file_name));
        } else if path.ends_with(file_name) {
            found.push(path);
        }
    }
    found
}

fn upload(uri: &str, body: Body) -> Request<Body> {
    let editor = common::token("abandoned-upload-editor", "editor");
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {editor}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(body)
        .unwrap()
}

fn file_field_start(file_name: &str) -> String {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
    )
}

async fn disconnect_once_stored(state: &Arc<AppState>, request: Request<Body>, file_name: &str) {
    let mut answer = Box::pin(router(Arc::clone(state)).oneshot(request));
    while files_named(&state.data_dir, file_name).is_empty() {
        assert!(
            futures::poll!(&mut answer).is_pending(),
            "the upload was answered before {file_name} was stored"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

async fn assert_a_cut_off_upload_leaves_no_file(uri: &str, file_name: &str, stored_name: &str) {
    let state = common::test_state().await;
    let start = format!("{}first bytes", file_field_start(file_name));
    let frames = futures::stream::once(async move { Ok::<_, Infallible>(Bytes::from(start)) })
        .chain(futures::stream::pending());

    disconnect_once_stored(&state, upload(uri, Body::from_stream(frames)), stored_name).await;

    assert_eq!(
        files_named(&state.data_dir, stored_name),
        Vec::<PathBuf>::new()
    );
}

#[tokio::test]
async fn an_asset_upload_cut_off_by_its_client_leaves_no_file() {
    assert_a_cut_off_upload_leaves_no_file("/api/v1/assets", "scan.las", "scan.las").await;
}

#[cfg(feature = "martin")]
#[tokio::test]
async fn a_tileset_upload_cut_off_by_its_client_leaves_no_file() {
    assert_a_cut_off_upload_leaves_no_file("/api/v1/tilesets", "roads.geojson", "source.geojson")
        .await;
}

#[tokio::test]
async fn an_upload_whose_client_leaves_after_the_last_byte_becomes_an_asset() {
    let state = common::test_state().await;
    let slots = [
        state.elevation_store.build_slot().await,
        state.elevation_store.build_slot().await,
    ];
    let mut body = file_field_start("sent.png").into_bytes();
    body.extend_from_slice(&common::texture_png());
    for (name, value) in [
        ("name", "stored.png"),
        ("bounds", "7,46,8,47"),
        ("crs", "EPSG:4326"),
    ] {
        body.extend_from_slice(
            format!(
                "\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

    // the upload is renamed to stored.png once every field is read, and then waits for a build slot
    disconnect_once_stored(
        &state,
        upload("/api/v1/assets", Body::from(body)),
        "stored.png",
    )
    .await;
    drop(slots);

    let deadline = Instant::now() + Duration::from_secs(60);
    let asset = loop {
        if let Some(asset) = state.db.list_assets().await.unwrap().pop() {
            break asset;
        }
        assert!(
            Instant::now() < deadline,
            "the upload never became an asset"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(
        files_named(&state.data_dir, "stored.png"),
        [state
            .data_dir
            .join(asset.id.to_string())
            .join("input/stored.png")]
    );
}
