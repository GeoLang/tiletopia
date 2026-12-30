mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;

const LIMIT_BYTES: u64 = 100_000;
const BOUNDARY: &str = "storage-limit";

fn czml_of(bytes: usize) -> String {
    let start = r#"[{"id":"document","version":"1.0","name":""#;
    let end = r#""}]"#;
    format!(
        "{start}{}{end}",
        "x".repeat(bytes - start.len() - end.len())
    )
}

fn upload_body(file_name: &str, contents: &str) -> String {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n{contents}\r\n--{BOUNDARY}--\r\n"
    )
}

fn upload_request(body: Body) -> Request<Body> {
    Request::post("/api/v1/assets")
        .header("authorization", format!("Bearer {}", editor()))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(body)
        .unwrap()
}

fn editor() -> String {
    common::token("editor-1", "editor")
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, String) {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn upload(state: &Arc<AppState>, file_name: &str, contents: &str) -> (StatusCode, String) {
    let body = Body::from(upload_body(file_name, contents));
    send(state, upload_request(body)).await
}

async fn request(state: &Arc<AppState>, method: &str, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    send(state, request).await
}

async fn used_bytes(state: &Arc<AppState>) -> u64 {
    let (status, body) = request(state, "GET", "/api/v1/storage").await;
    assert_eq!(status, StatusCode::OK);
    let storage: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(storage["limit_bytes"], LIMIT_BYTES);
    storage["used_bytes"].as_u64().unwrap()
}

fn id_in(body: &str) -> String {
    let answer: Value = serde_json::from_str(body).unwrap();
    answer["id"].as_str().unwrap().to_string()
}

fn uploads_in_progress(state: &AppState) -> usize {
    std::fs::read_dir(state.data_dir.join("coordination_scratch"))
        .map_or(0, |entries| entries.count())
}

#[tokio::test]
async fn an_upload_past_the_limit_is_refused_and_no_bytes_of_it_are_kept() {
    let state = common::test_state_with_storage_limit(LIMIT_BYTES).await;
    let (stored, _) = upload(&state, "first.czml", &czml_of(60_000)).await;
    assert_eq!(stored, StatusCode::CREATED);
    assert_eq!(used_bytes(&state).await, 60_000);

    let second = upload_body("second.czml", &czml_of(60_000));
    let mut with_length = upload_request(Body::from_stream(futures::stream::pending::<
        Result<Bytes, std::io::Error>,
    >()));
    with_length
        .headers_mut()
        .insert("content-length", second.len().into());
    // a body that never arrives shows that the length alone is enough
    let answer = tokio::time::timeout(Duration::from_secs(60), send(&state, with_length));
    let (refused, reason) = answer.await.expect("the server waits for the body");
    assert_eq!(refused, StatusCode::INSUFFICIENT_STORAGE);
    assert!(
        reason.contains("60000 bytes of your 100000 bytes"),
        "{reason}"
    );

    let (refused, reason) = send(&state, upload_request(Body::from(second))).await;
    assert_eq!(refused, StatusCode::INSUFFICIENT_STORAGE);
    assert!(
        reason.contains("60000 bytes of your 100000 bytes"),
        "{reason}"
    );
    assert_eq!(uploads_in_progress(&state), 0);
    assert_eq!(used_bytes(&state).await, 60_000);
    assert_eq!(state.db.count_assets().await.unwrap(), 1);
}

#[tokio::test]
async fn a_zip_that_unpacks_past_the_limit_is_refused() {
    let state = common::test_state_with_storage_limit(LIMIT_BYTES).await;
    let zeros = vec![b' '; 200_000];
    let zip = common::zip_of(&[("site.ifc", &zeros)]);
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"site.ifczip\"\r\n\r\n"
    )
    .into_bytes();
    body.extend(zip);
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());

    let (refused, reason) = send(&state, upload_request(Body::from(body))).await;

    assert_eq!(refused, StatusCode::INSUFFICIENT_STORAGE, "{reason}");
    assert_eq!(uploads_in_progress(&state), 0);
    assert_eq!(used_bytes(&state).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_at_once_do_not_get_the_same_free_space() {
    const UPLOADS: usize = 8;
    let state = common::test_state_with_storage_limit(LIMIT_BYTES).await;
    let body = upload_body("scene.czml", &czml_of(60_000));

    let answers = futures::future::join_all((0..UPLOADS).map(|_| {
        let mut request = upload_request(Body::from(body.clone()));
        request
            .headers_mut()
            .insert("content-length", body.len().into());
        let state = Arc::clone(&state);
        tokio::spawn(async move { send(&state, request).await.0 })
    }))
    .await;

    let count_of = |wanted| {
        answers
            .iter()
            .filter(|answer| *answer.as_ref().unwrap() == wanted)
            .count()
    };
    assert_eq!(count_of(StatusCode::CREATED), 1);
    assert_eq!(count_of(StatusCode::INSUFFICIENT_STORAGE), UPLOADS - 1);
    assert_eq!(used_bytes(&state).await, 60_000);
}

#[tokio::test]
async fn deleting_an_asset_frees_its_space_and_a_restart_measures_the_same() {
    let state = common::test_state_with_storage_limit(LIMIT_BYTES).await;
    let (_, first) = upload(&state, "first.czml", &czml_of(60_000)).await;
    let (refused, _) = upload(&state, "second.czml", &czml_of(50_000)).await;
    assert_eq!(refused, StatusCode::INSUFFICIENT_STORAGE);

    let uri = format!("/api/v1/assets/{}", id_in(&first));
    let (deleted, _) = request(&state, "DELETE", &uri).await;
    assert_eq!(deleted, StatusCode::NO_CONTENT);
    assert_eq!(used_bytes(&state).await, 0);

    let (stored, _) = upload(&state, "second.czml", &czml_of(50_000)).await;
    assert_eq!(stored, StatusCode::CREATED);
    tiletopia_server::user_storage::measure_all(&state.db, &state.data_dir)
        .await
        .unwrap();
    assert_eq!(used_bytes(&state).await, 50_000);
}

#[tokio::test]
async fn a_tiling_that_does_not_fit_fails_its_job_and_leaves_no_tiles() {
    let state = common::test_state_with_storage_limit(LIMIT_BYTES).await;
    let (stored, _) = upload(&state, "filler.czml", &czml_of(99_000)).await;
    assert_eq!(stored, StatusCode::CREATED);
    let placed = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"crs\"\r\n\r\nEPSG:32632\r\n{}",
        upload_body("cloud.ply", common::PLY_FIXTURE)
    );
    let (stored, answer) = send(&state, upload_request(Body::from(placed))).await;
    assert_eq!(stored, StatusCode::CREATED, "{answer}");
    let asset_id = id_in(&answer);
    let before = used_bytes(&state).await;

    let _worker = Arc::clone(&state.job_queue).start().await;

    let jobs_uri = format!("/api/v1/assets/{asset_id}/jobs");
    let deadline = Instant::now() + Duration::from_secs(60);
    let job = loop {
        let (_, jobs) = request(&state, "GET", &jobs_uri).await;
        let jobs: Value = serde_json::from_str(&jobs).unwrap();
        if ["failed", "done"].contains(&jobs[0]["status"].as_str().unwrap()) {
            break jobs[0].clone();
        }
        assert!(Instant::now() < deadline, "the job did not end: {jobs}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(job["status"], json!("failed"), "{job}");
    let reason = job["error"].as_str().unwrap();
    assert!(
        reason.contains("of your 100000 bytes of storage are used"),
        "{reason}"
    );
    assert!(!state.data_dir.join("tilings").join(&asset_id).exists());
    let asset_dir = state.data_dir.join(&asset_id);
    assert!(!asset_dir.join("tiling-in-progress").exists());
    assert_eq!(used_bytes(&state).await, before);
}

#[tokio::test]
async fn a_tiling_is_refused_at_the_start_when_the_storage_is_full() {
    let state = common::test_state_with_storage_limit(LIMIT_BYTES).await;
    let (_, asset) = upload(&state, "full.czml", &czml_of(LIMIT_BYTES as usize)).await;

    let uri = format!("/api/v1/assets/{}/tile", id_in(&asset));
    let (refused, reason) = request(&state, "POST", &uri).await;

    assert_eq!(refused, StatusCode::INSUFFICIENT_STORAGE);
    assert!(
        reason.contains("100000 bytes of your 100000 bytes"),
        "{reason}"
    );
}
