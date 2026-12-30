mod common;

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode, request};
use common::{PLY_FIXTURE, test_state, texture_png, token, zip_of};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use terrano_core::{
    BandedRaster, CogParams, GeoKeyDirectory, Raster, SampleFormat, write_cog_bands,
};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_server::audit::{AuditAction, AuditQuery};
use tiletopia_server::db::{JobRecord, JobStatus};
use tiletopia_server::ion_upload::MOST_ASSETS_AWAITING_FILES_PER_OWNER;
use tiletopia_server::upload::MAX_UPLOAD_BYTES;
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tower::ServiceExt;
use uuid::Uuid;

const GDAL_COG: &[u8] = include_bytes!("fixtures/imagery_rgb_gdal_cog.tif");

const HOST: &str = "localhost";
const REGION: &str = "us-east-1";
// aws-sdk 2 signs these four headers
const SIGNED_HEADERS: &str = "host;x-amz-content-sha256;x-amz-date;x-amz-security-token";

fn editor() -> String {
    token("ion-upload-owner", "editor")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hmac_sha256(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn create(state: &Arc<AppState>, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/assets")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::from(body.to_string()))
        .unwrap();
    let (status, bytes) = send(state, request).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn created(state: &Arc<AppState>, ion_type: &str, source_type: &str) -> Value {
    let (status, body) = create(
        state,
        json!({ "name": "survey", "type": ion_type, "options": { "sourceType": source_type } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn location<'a>(created: &'a Value, field: &str) -> &'a str {
    created["uploadLocation"][field].as_str().unwrap()
}

fn created_asset_id(created: &Value) -> Uuid {
    let asset_id = location(created, "prefix")
        .trim_start_matches("sources/")
        .trim_end_matches('/');
    Uuid::parse_str(asset_id).unwrap()
}

fn asset_dir(state: &AppState, created: &Value) -> std::path::PathBuf {
    state.data_dir.join(created_asset_id(created).to_string())
}

async fn tileset_dir(state: &AppState, created: &Value) -> std::path::PathBuf {
    common::live_tileset_dir(state, created_asset_id(created)).await
}

fn s3_request(
    created: &Value,
    secret_access_key: &str,
    method: &str,
    file_name: &str,
    canonical_query: &str,
    payload_hash: &str,
) -> request::Builder {
    let path = format!(
        "/{}/{}{file_name}",
        location(created, "bucket"),
        location(created, "prefix")
    );
    let session_token = location(created, "sessionToken");
    let amz_date = jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    let date = &amz_date[..8];
    let canonical_request = format!(
        "{method}\n{path}\n{canonical_query}\nhost:{HOST}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\nx-amz-security-token:{session_token}\n\n{SIGNED_HEADERS}\n{payload_hash}"
    );
    let scope = format!("{date}/{REGION}/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let mut signing_key = format!("AWS4{secret_access_key}").into_bytes();
    for part in [date, REGION, "s3", "aws4_request"] {
        signing_key = hmac_sha256(&signing_key, part);
    }
    let signature = hex(&hmac_sha256(&signing_key, &string_to_sign));

    let uri = match canonical_query {
        "" => path,
        query => format!("{path}?{query}"),
    };
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", HOST)
        .header("x-amz-content-sha256", payload_hash)
        .header("x-amz-date", amz_date)
        .header("x-amz-security-token", session_token)
        .header(
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={SIGNED_HEADERS}, Signature={signature}",
                location(created, "accessKey")
            ),
        )
}

async fn put_file(
    state: &Arc<AppState>,
    created: &Value,
    file_name: &str,
    contents: &[u8],
) -> (StatusCode, Vec<u8>) {
    let request = s3_request(
        created,
        location(created, "secretAccessKey"),
        "PUT",
        file_name,
        "",
        &sha256_hex(contents),
    )
    .body(Body::from(contents.to_vec()))
    .unwrap();
    send(state, request).await
}

#[tokio::test]
async fn files_put_through_the_s3_endpoint_stop_at_the_storage_limit() {
    let state = common::test_state_with_storage_limit(1000).await;
    let first = created(&state, "3DTILES", "POINT_CLOUD").await;
    let second = created(&state, "3DTILES", "POINT_CLOUD").await;
    assert_eq!(
        put_file(&state, &first, "a.ply", &[1; 700]).await.0,
        StatusCode::OK
    );

    let (refused, xml) = put_file(&state, &second, "b.ply", &[2; 700]).await;
    let xml = String::from_utf8(xml).unwrap();
    assert_eq!(refused, StatusCode::FORBIDDEN);
    assert_eq!(element_text(&xml, "Code"), "QuotaExceeded");
    assert!(xml.contains("700 bytes of your 1000 bytes"), "{xml}");
    assert!(!asset_dir(&state, &second).exists());

    // a retried copy replaces the first one
    assert_eq!(
        put_file(&state, &first, "a.ply", &[1; 900]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        put_file(&state, &second, "b.ply", &[2; 101]).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        put_file(&state, &second, "b.ply", &[2; 100]).await.0,
        StatusCode::OK
    );
}

fn url_path(url: &str) -> String {
    let after_scheme = url.split_once("://").unwrap().1;
    format!("/{}", after_scheme.split_once('/').unwrap().1)
}

async fn upload_complete(state: &Arc<AppState>, created: &Value) -> (StatusCode, Value) {
    let on_complete = &created["onComplete"];
    let request = Request::builder()
        .method(on_complete["method"].as_str().unwrap())
        .uri(url_path(on_complete["url"].as_str().unwrap()))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::from(on_complete["fields"].to_string()))
        .unwrap();
    let (status, bytes) = send(state, request).await;
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn ion_asset(state: &Arc<AppState>, created: &Value) -> Value {
    let id = created["assetMetadata"]["id"].as_i64().unwrap();
    let request = Request::builder()
        .uri(format!("/v1/assets/{id}"))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(state, request).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&bytes).unwrap()
}

async fn poll_until_settled(state: &Arc<AppState>, created: &Value) -> Value {
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let asset = ion_asset(state, created).await;
        let settled = matches!(
            asset["status"].as_str(),
            Some("COMPLETE" | "ERROR" | "DATA_ERROR")
        );
        let jobs = state
            .db
            .list_jobs_for_asset(created_asset_id(created))
            .await
            .unwrap();
        let has_open_job = jobs
            .iter()
            .any(|job| matches!(job.status, JobStatus::Queued | JobStatus::Running));
        if (settled && !has_open_job) || Instant::now() > deadline {
            worker.abort();
            return asset;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn element_text<'a>(xml: &'a str, name: &str) -> &'a str {
    let open = format!("<{name}>");
    let start = xml.find(&open).unwrap() + open.len();
    let end = start + xml[start..].find(&format!("</{name}>")).unwrap();
    &xml[start..end]
}

#[tokio::test]
async fn a_point_cloud_goes_from_create_through_an_aws_chunked_put_to_complete() {
    let state = test_state().await;
    let (status, created) = create(
        &state,
        json!({
            "name": "survey",
            "type": "3DTILES",
            "options": { "sourceType": "POINT_CLOUD", "inputCrs": "EPSG:4978" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["assetMetadata"]["status"], "AWAITING_FILES");
    assert_eq!(location(&created, "bucket"), "tiletopia_ion_uploads");
    assert_eq!(created["onComplete"]["method"], "POST");
    assert_eq!(created["onComplete"]["fields"], json!({}));
    assert_eq!(location(&created, "endpoint"), common::TEST_ION_BASE_URL);
    assert_eq!(
        created["onComplete"]["url"],
        format!(
            "{}/v1/assets/{}/uploadComplete",
            common::TEST_ION_BASE_URL,
            created["assetMetadata"]["id"]
        )
    );

    // the aws cli 2 body: aws-chunked, unsigned, with a checksum trailer
    let (first, second) = PLY_FIXTURE.as_bytes().split_at(100);
    let mut body = Vec::new();
    for chunk in [first, second] {
        body.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        body.extend_from_slice(chunk);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\nx-amz-checksum-crc64nvme:AAAAAAAAAAA=\r\n\r\n");
    let request = s3_request(
        &created,
        location(&created, "secretAccessKey"),
        "PUT",
        "cloud.ply",
        "",
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER",
    )
    .header("content-encoding", "aws-chunked")
    .header(
        "x-amz-decoded-content-length",
        PLY_FIXTURE.len().to_string(),
    )
    .header("x-amz-trailer", "x-amz-checksum-crc64nvme")
    .body(Body::from(body))
    .unwrap();
    let response = router(Arc::clone(&state)).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("etag"));
    assert_eq!(
        ion_asset(&state, &created).await["status"],
        "AWAITING_FILES"
    );

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let input = std::fs::read(asset_dir(&state, &created).join("input/cloud.ply")).unwrap();
    assert_eq!(input, PLY_FIXTURE.as_bytes());
    assert_eq!(ion_asset(&state, &created).await["status"], "NOT_STARTED");
    let audit_entries = state.audit_log.query(&AuditQuery::default()).await.unwrap();
    assert!(
        audit_entries
            .iter()
            .any(|entry| entry.action == AuditAction::Upload && entry.resource_type == "asset"),
        "{audit_entries:?}"
    );

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_eq!(settled["percentComplete"], 100);
    assert_eq!(settled["type"], "3DTILES");

    let id = created["assetMetadata"]["id"].as_i64().unwrap();
    let request = Request::builder()
        .uri(format!("/v1/assets/{id}/endpoint"))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let endpoint: Value = serde_json::from_slice(&bytes).unwrap();
    let tileset = Request::builder()
        .uri(url_path(endpoint["url"].as_str().unwrap()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, tileset).await.0, StatusCode::OK);

    let (status, body) = put_file(&state, &created, "again.ply", b"late").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("InvalidAccessKeyId"));
}

#[tokio::test]
async fn an_imagery_upload_is_complete_once_upload_complete_answers() {
    let state = test_state().await;
    let created = created(&state, "IMAGERY", "RASTER_IMAGERY").await;

    let (status, body) = put_file(&state, &created, "ortho.tif", GDAL_COG).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let asset = ion_asset(&state, &created).await;
    assert_eq!(asset["status"], "COMPLETE");
    assert_eq!(asset["type"], "IMAGERY");

    let id = created["assetMetadata"]["id"].as_i64().unwrap();
    let request = Request::builder()
        .uri(format!("/v1/assets/{id}/endpoint"))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let endpoint: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(endpoint["externalType"], "URL_TEMPLATE");
    let tile = endpoint["url"]
        .as_str()
        .unwrap()
        .replace("{z}", "0")
        .replace("{x}", "0")
        .replace("{y}", "0");
    let request = Request::builder()
        .uri(url_path(&tile))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, request).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_put_with_a_bad_or_expired_signature_is_refused() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let contents = PLY_FIXTURE.as_bytes();

    let forged = s3_request(
        &created,
        "not-the-issued-secret",
        "PUT",
        "cloud.ply",
        "",
        &sha256_hex(contents),
    )
    .body(Body::from(contents.to_vec()))
    .unwrap();
    let (status, body) = send(&state, forged).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("SignatureDoesNotMatch"));

    sqlx::query("UPDATE ion_uploads SET expires_at = ?")
        .bind(jiff::Timestamp::now().as_second() - 1)
        .execute(&state.db.pool)
        .await
        .unwrap();
    let (status, body) = put_file(&state, &created, "cloud.ply", contents).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("ExpiredToken"));

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["message"].as_str().unwrap().contains("no file"),
        "{body}"
    );
}

#[tokio::test]
async fn upload_complete_with_no_files_is_refused_and_the_asset_keeps_waiting() {
    let state = test_state().await;
    let created = created(&state, "TERRAIN", "RASTER_TERRAIN").await;

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("no file") && message.contains(location(&created, "prefix")),
        "{message}"
    );
    assert_eq!(
        ion_asset(&state, &created).await["status"],
        "AWAITING_FILES"
    );
}

#[tokio::test]
async fn unknown_types_and_source_types_are_refused_naming_the_accepted_values() {
    let state = test_state().await;

    let (status, body) = create(
        &state,
        json!({ "name": "model", "type": "GLTF", "options": { "sourceType": "3D_MODEL" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("3DTILES, IMAGERY, TERRAIN, KML, CZML and GEOJSON"),
        "{message}"
    );

    let (status, body) = create(
        &state,
        json!({ "name": "scan", "type": "3DTILES", "options": { "sourceType": "LIDAR" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("LIDAR")
            && message.contains("POINT_CLOUD for 3DTILES")
            && message.contains("RASTER_IMAGERY for IMAGERY"),
        "{message}"
    );

    let (status, body) = create(
        &state,
        json!({ "name": "city", "type": "3DTILES", "options": { "sourceType": "VECTOR_DATA", "lodProperty": "volume" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("lodProperty"), "{message}");

    let (status, _) = create(&state, json!({ "name": "untyped" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = create(
        &state,
        json!({ "name": "scan", "type": "TERRAIN", "options": { "sourceType": "POINT_CLOUD" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("makes a 3DTILES asset"), "{message}");

    let (status, body) = create(
        &state,
        json!({
            "name": "imported",
            "type": "3DTILES",
            "options": { "sourceType": "POINT_CLOUD" },
            "from": { "type": "S3" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("from"), "{message}");

    // viewtopia polls an uploading asset until its status changes, so a refusal leaves no row
    assert!(state.db.list_assets().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_abandoned_upload_is_expired_by_the_sweep() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let (status, _) = put_file(&state, &created, "partial.ply", b"ply\nformat").await;
    assert_eq!(status, StatusCode::OK);
    assert!(asset_dir(&state, &created).exists());

    sqlx::query("UPDATE ion_uploads SET expires_at = ?")
        .bind(jiff::Timestamp::now().as_second() - 1)
        .execute(&state.db.pool)
        .await
        .unwrap();
    // the worker the serve path starts
    let worker = Arc::clone(&state.scheduler).start();
    let deadline = Instant::now() + Duration::from_secs(120);
    while ion_asset(&state, &created).await["status"] != "ERROR"
        || asset_dir(&state, &created).exists()
    {
        assert!(
            Instant::now() < deadline,
            "the scheduler never expired the upload"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    worker.abort();

    let (status, body) = put_file(&state, &created, "partial.ply", b"more").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("InvalidAccessKeyId"));
}

async fn queued_job(
    state: &Arc<AppState>,
    created: &Value,
    file_name: &str,
    contents: &[u8],
) -> JobRecord {
    let (status, _) = put_file(state, created, file_name, contents).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(state, created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let mut jobs = state
        .db
        .list_jobs_for_asset(created_asset_id(created))
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    jobs.remove(0)
}

#[tokio::test]
async fn a_model_job_carries_the_options_of_the_create_call() {
    let state = test_state().await;

    let (status, created) = create(
        &state,
        json!({
            "name": "statue",
            "type": "3DTILES",
            "options": {
                "sourceType": "3D_MODEL",
                "position": [7.4, 43.7, 0.0],
                "geometryCompression": "MESHOPT",
                "textureFormat": "KTX2",
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let job = queued_job(&state, &created, "statue.glb", b"read when the job runs").await;
    assert_eq!(job.placement.longitude, Some(7.4));
    assert_eq!(job.placement.latitude, Some(43.7));
    assert_eq!(job.mesh_compression, MeshCompression::Meshopt);
    assert_eq!(job.texture_compression, TextureCompression::Ktx2);
    assert!(job.input_path.ends_with("input/statue.glb"), "{job:?}");

    // ion's spec has DRACO and AUTO as the defaults
    let (status, created) = create(
        &state,
        json!({
            "name": "capture",
            "type": "3DTILES",
            "options": { "sourceType": "3D_CAPTURE", "position": [7.4, 43.7, 0.0] },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let job = queued_job(&state, &created, "statue.glb", b"read when the job runs").await;
    assert_eq!(job.mesh_compression, MeshCompression::Draco);
    assert_eq!(job.texture_compression, TextureCompression::None);
}

#[tokio::test]
async fn a_point_cloud_takes_meshopt_or_no_compression() {
    let state = test_state().await;
    let with_options =
        |options: Value| json!({ "name": "scan", "type": "3DTILES", "options": options });
    for (options, expected) in [
        (
            json!({ "sourceType": "POINT_CLOUD", "inputCrs": "EPSG:4978" }),
            MeshCompression::Meshopt,
        ),
        (
            json!({
                "sourceType": "POINT_CLOUD",
                "inputCrs": "EPSG:4978",
                "geometryCompression": "NONE",
            }),
            MeshCompression::None,
        ),
    ] {
        let (status, created) = create(&state, with_options(options)).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let job = queued_job(&state, &created, "cloud.ply", PLY_FIXTURE.as_bytes()).await;
        assert_eq!(job.mesh_compression, expected);
    }
    for refused in ["DRACO", "QUANTIZATION"] {
        let options = json!({ "sourceType": "POINT_CLOUD", "geometryCompression": refused });
        let (status, answer) = create(&state, with_options(options)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert!(answer.to_string().contains("meshopt"), "{answer}");
    }
}

#[tokio::test]
async fn a_model_tiles_at_the_position_and_compressions_of_the_create_call() {
    let state = test_state().await;
    let (status, created) = create(
        &state,
        json!({
            "name": "statue",
            "type": "3DTILES",
            "options": {
                "sourceType": "3D_MODEL",
                "position": [7.4, 43.7, 0.0],
                "geometryCompression": "MESHOPT",
                "textureFormat": "KTX2",
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let texture = texture_png();
    let zip = zip_of(&[
        ("statue.obj", TEXTURED_OBJ.as_bytes()),
        ("statue.mtl", MATERIALS.as_bytes()),
        ("wall.png", texture.as_slice()),
    ]);
    let (status, _) = put_file(&state, &created, "statue.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");

    let tileset_dir = tileset_dir(&state, &created).await;
    let tileset: Value =
        serde_json::from_slice(&std::fs::read(tileset_dir.join("tileset.json")).unwrap()).unwrap();
    let transform: Vec<f64> = serde_json::from_value(tileset["root"]["transform"].clone()).unwrap();
    let expected =
        tiletopia_core::spatial::enu_to_ecef_matrix(43.7f64.to_radians(), 7.4f64.to_radians(), 0.0);
    assert_eq!(transform.len(), expected.len());
    for (index, (written, wanted)) in transform.iter().zip(expected).enumerate() {
        assert!(
            (written - wanted).abs() < 1e-9,
            "element {index}: {written} != {wanted}"
        );
    }

    let root_tile = std::fs::read(tileset_dir.join("tiles/root.glb")).unwrap();
    let glb = gltf::Glb::from_slice(&root_tile).unwrap();
    let document: Value = serde_json::from_slice(&glb.json).unwrap();
    assert_eq!(
        document["extensionsRequired"],
        json!([
            "KHR_texture_basisu",
            "KHR_mesh_quantization",
            "EXT_meshopt_compression"
        ]),
        "{document}"
    );
    assert_eq!(document["images"][0]["mimeType"], "image/ktx2");
}

#[tokio::test]
async fn a_tiling_asset_reports_in_progress_at_its_running_jobs_progress() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let (status, _) = put_file(&state, &created, "cloud.ply", PLY_FIXTURE.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let mut job = only_job(&state, &created).await;
    job.status = JobStatus::Running;
    job.progress = 0.25;
    state.db.update_job(&job).await.unwrap();
    let mut asset = state
        .db
        .get_asset(created_asset_id(&created))
        .await
        .unwrap()
        .unwrap();
    asset.status = AssetStatus::Tiling;
    state.db.update_asset(&asset).await.unwrap();

    let reported = ion_asset(&state, &created).await;
    assert_eq!(reported["status"], "IN_PROGRESS");
    assert_eq!(reported["percentComplete"], 25);

    let request = Request::builder()
        .uri("/v1/assets")
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let listing: Value = serde_json::from_slice(&bytes).unwrap();
    let listed = listing["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == created["assetMetadata"]["id"])
        .unwrap();
    assert_eq!(listed["status"], "IN_PROGRESS");
    assert_eq!(listed["percentComplete"], 25);
}

#[tokio::test]
async fn a_file_the_source_type_does_not_take_fails_the_asset() {
    let state = test_state().await;
    let created = created(&state, "IMAGERY", "RASTER_IMAGERY").await;
    let (status, _) = put_file(&state, &created, "ortho.jpg", b"jpeg").await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("ortho.jpg") && message.contains("tif"),
        "{message}"
    );

    assert_eq!(ion_asset(&state, &created).await["status"], "DATA_ERROR");
    assert!(!asset_dir(&state, &created).exists());
    let (status, body) = put_file(&state, &created, "ortho.tif", GDAL_COG).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(String::from_utf8_lossy(&body).contains("InvalidAccessKeyId"));
}

#[tokio::test]
async fn two_ifc_files_fail_the_asset_naming_both() {
    let state = test_state().await;
    let created = created_placed_bim_model(&state).await;
    for file_name in ["east.ifc", "west.ifc"] {
        let (status, _) = put_file(&state, &created, file_name, b"ISO-10303-21;").await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("east.ifc") && message.contains("west.ifc"),
        "{message}"
    );
    assert_eq!(ion_asset(&state, &created).await["status"], "DATA_ERROR");
}

#[tokio::test]
async fn another_editor_cannot_complete_the_upload() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let (status, _) = put_file(&state, &created, "cloud.ply", PLY_FIXTURE.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);

    let request = Request::builder()
        .method("POST")
        .uri(url_path(created["onComplete"]["url"].as_str().unwrap()))
        .header(
            "authorization",
            format!("Bearer {}", token("ion-upload-stranger", "editor")),
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, request).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        ion_asset(&state, &created).await["status"],
        "AWAITING_FILES"
    );
}

#[tokio::test]
async fn only_an_uploading_asset_nothing_can_finish_is_failed() {
    let state = test_state().await;
    let stranded = Asset {
        id: Uuid::new_v4(),
        name: "stranded".into(),
        asset_type: AssetType::PointCloud,
        status: AssetStatus::Uploading,
        created_at: jiff::Timestamp::now(),
        tile_count: 0,
        size_bytes: 0,
        description: String::new(),
        tags: Vec::new(),
        owner_id: None,
        tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
        converted_from: None,
    };
    state.db.create_asset(&stranded).await.unwrap();
    let awaiting_files = created(&state, "3DTILES", "POINT_CLOUD").await;
    let job_queued = created(&state, "3DTILES", "POINT_CLOUD").await;
    let (status, _) = put_file(&state, &job_queued, "cloud.ply", PLY_FIXTURE.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &job_queued).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    assert_eq!(state.db.fail_stranded_uploads().await.unwrap(), 1);

    let stored = state.db.get_asset(stranded.id).await.unwrap().unwrap();
    assert!(matches!(stored.status, AssetStatus::Error));
    assert_eq!(
        ion_asset(&state, &awaiting_files).await["status"],
        "AWAITING_FILES"
    );
    assert_eq!(
        ion_asset(&state, &job_queued).await["status"],
        "NOT_STARTED"
    );
}

#[tokio::test]
async fn a_multipart_upload_joins_its_parts_in_part_number_order() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let secret = location(&created, "secretAccessKey");

    let request = s3_request(
        &created,
        secret,
        "POST",
        "survey/cloud.ply",
        "uploads=",
        &sha256_hex(b""),
    )
    .body(Body::empty())
    .unwrap();
    let (status, body) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let xml = String::from_utf8(body).unwrap();
    let upload_id = element_text(&xml, "UploadId").to_string();

    let (first, second) = PLY_FIXTURE.as_bytes().split_at(120);
    let mut etags = Vec::new();
    for (part_number, contents) in [(2, second), (1, first)] {
        let request = s3_request(
            &created,
            secret,
            "PUT",
            "survey/cloud.ply",
            &format!("partNumber={part_number}&uploadId={upload_id}"),
            &sha256_hex(contents),
        )
        .body(Body::from(contents.to_vec()))
        .unwrap();
        let response = router(Arc::clone(&state)).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let etag = response.headers()["etag"].to_str().unwrap().to_string();
        etags.push((part_number, etag));
    }
    etags.sort();

    let parts: String = etags
        .iter()
        .map(|(part_number, etag)| {
            format!("<Part><ETag>{etag}</ETag><PartNumber>{part_number}</PartNumber></Part>")
        })
        .collect();
    let complete = format!(
        "<CompleteMultipartUpload xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{parts}</CompleteMultipartUpload>"
    );
    let request = s3_request(
        &created,
        secret,
        "POST",
        "survey/cloud.ply",
        &format!("uploadId={upload_id}"),
        &sha256_hex(complete.as_bytes()),
    )
    .body(Body::from(complete))
    .unwrap();
    let (status, body) = send(&state, request).await;
    let xml = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::OK, "{xml}");
    assert!(xml.contains("<CompleteMultipartUploadResult"), "{xml}");
    assert_eq!(
        element_text(&xml, "Location"),
        format!(
            "{}/{}/{}survey/cloud.ply",
            common::TEST_ION_BASE_URL,
            location(&created, "bucket"),
            location(&created, "prefix")
        )
    );

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let input = std::fs::read(asset_dir(&state, &created).join("input/cloud.ply")).unwrap();
    assert_eq!(input, PLY_FIXTURE.as_bytes());
}

fn fill_staging_to_within(
    state: &AppState,
    created: &Value,
    free_bytes: u64,
) -> std::path::PathBuf {
    let staging = asset_dir(state, created).join("ion_upload");
    std::fs::create_dir_all(&staging).unwrap();
    let first_file = std::fs::File::create(staging.join("first.ply")).unwrap();
    // set_len leaves a sparse file, which reaches the cap without writing 4 GiB
    first_file
        .set_len(MAX_UPLOAD_BYTES as u64 - free_bytes)
        .unwrap();
    staging
}

#[tokio::test]
async fn a_second_file_past_the_credentials_cap_is_refused_and_stores_nothing() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let staging = fill_staging_to_within(&state, &created, 10);

    let (status, body) = put_file(&state, &created, "second.ply", &[0u8; 11]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("<Code>EntityTooLarge</Code>"));
    assert!(!staging.join("second.ply").exists());
    let parts = asset_dir(&state, &created).join("ion_upload_parts");
    assert_eq!(std::fs::read_dir(parts).unwrap().count(), 0);

    let (status, _) = put_file(&state, &created, "second.ply", &[0u8; 10]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(staging.join("second.ply").exists());

    let (status, body) = put_file(&state, &created, "third.ply", &[0u8; 1]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("<Code>EntityTooLarge</Code>"));
    assert!(!staging.join("third.ply").exists());
}

async fn put_part(
    state: &Arc<AppState>,
    created: &Value,
    upload_id: &str,
    part_number: u32,
    contents: &[u8],
) -> StatusCode {
    let request = s3_request(
        created,
        location(created, "secretAccessKey"),
        "PUT",
        "cloud.ply",
        &format!("partNumber={part_number}&uploadId={upload_id}"),
        &sha256_hex(contents),
    )
    .body(Body::from(contents.to_vec()))
    .unwrap();
    send(state, request).await.0
}

#[tokio::test]
async fn a_retried_put_or_part_counts_once_against_the_credentials_cap() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let staging = fill_staging_to_within(&state, &created, 100);
    let secret = location(&created, "secretAccessKey");

    for contents in [[1u8; 80], [2u8; 80]] {
        let (status, _) = put_file(&state, &created, "a.ply", &contents).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(std::fs::read(staging.join("a.ply")).unwrap(), [2u8; 80]);

    let request = s3_request(
        &created,
        secret,
        "POST",
        "cloud.ply",
        "uploads=",
        &sha256_hex(b""),
    )
    .body(Body::empty())
    .unwrap();
    let (status, body) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let xml = String::from_utf8(body).unwrap();
    let upload_id = element_text(&xml, "UploadId");

    let last_part_one = [4u8; 15];
    assert_eq!(
        put_part(&state, &created, upload_id, 1, &[3u8; 15]).await,
        StatusCode::OK
    );
    assert_eq!(
        put_part(&state, &created, upload_id, 1, &last_part_one).await,
        StatusCode::OK
    );
    assert_eq!(
        put_part(&state, &created, upload_id, 2, &[5u8; 6]).await,
        StatusCode::BAD_REQUEST
    );
    let part_two = [5u8; 5];
    assert_eq!(
        put_part(&state, &created, upload_id, 2, &part_two).await,
        StatusCode::OK
    );

    let complete = format!(
        "<CompleteMultipartUpload><Part><ETag>{}</ETag><PartNumber>1</PartNumber></Part><Part><ETag>{}</ETag><PartNumber>2</PartNumber></Part></CompleteMultipartUpload>",
        &sha256_hex(&last_part_one)[..32],
        &sha256_hex(&part_two)[..32]
    );
    let request = s3_request(
        &created,
        secret,
        "POST",
        "cloud.ply",
        &format!("uploadId={upload_id}"),
        &sha256_hex(complete.as_bytes()),
    )
    .body(Body::from(complete))
    .unwrap();
    assert_eq!(send(&state, request).await.0, StatusCode::OK);
    assert_eq!(
        std::fs::metadata(staging.join("cloud.ply")).unwrap().len(),
        20
    );

    let (status, _) = put_file(&state, &created, "tiny.ply", &[0u8; 1]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_cut_off_incoming_file_is_deleted_by_the_first_request_after_a_restart() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let parts = asset_dir(&state, &created).join("ion_upload_parts");
    std::fs::create_dir_all(&parts).unwrap();
    let cut_off = parts.join("cut-off.incoming");
    std::fs::write(&cut_off, [0u8; 40]).unwrap();

    let (status, _) = put_file(&state, &created, "cloud.ply", PLY_FIXTURE.as_bytes()).await;

    assert_eq!(status, StatusCode::OK);
    assert!(!cut_off.exists());
}

#[tokio::test]
async fn an_owner_at_the_cap_of_assets_awaiting_files_is_refused_until_one_expires() {
    let state = test_state().await;
    let source =
        json!({ "name": "survey", "type": "3DTILES", "options": { "sourceType": "POINT_CLOUD" } });
    for _ in 0..MOST_ASSETS_AWAITING_FILES_PER_OWNER {
        created(&state, "3DTILES", "POINT_CLOUD").await;
    }

    let (status, body) = create(&state, source.clone()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("awaiting files"),
        "{body}"
    );
    assert_eq!(
        state.db.list_assets().await.unwrap().len(),
        MOST_ASSETS_AWAITING_FILES_PER_OWNER as usize
    );

    let another_editor = Request::builder()
        .method("POST")
        .uri("/v1/assets")
        .header("content-type", "application/json")
        .header(
            "authorization",
            format!("Bearer {}", token("ion-upload-other-owner", "editor")),
        )
        .body(Body::from(source.to_string()))
        .unwrap();
    assert_eq!(send(&state, another_editor).await.0, StatusCode::OK);

    sqlx::query("UPDATE ion_uploads SET expires_at = ?")
        .bind(jiff::Timestamp::now().as_second() - 1)
        .execute(&state.db.pool)
        .await
        .unwrap();
    tiletopia_server::ion_upload::expire_abandoned_uploads(
        &state.db,
        &state.data_dir,
        jiff::Timestamp::now(),
    )
    .await
    .unwrap();
    let (status, body) = create(&state, source).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn the_refusal_of_many_source_files_names_some_and_counts_the_rest() {
    let state = test_state().await;
    let created = created_placed_bim_model(&state).await;
    for index in 0..25 {
        let (status, _) = put_file(&state, &created, &format!("{index:02}.ifc"), b"").await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, body) = upload_complete(&state, &created).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("25 source files"), "{message}");
    assert!(message.contains("19.ifc, and 5 more"), "{message}");
    assert!(!message.contains("20.ifc"), "{message}");
}

const TEXTURED_OBJ: &str = "mtllib statue.mtl\nusemtl wall\n\
v 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\n\
vt 0 0\nvt 1 0\nvt 0 1\nvt 1 1\n\
f 1/1 2/2 3/3\nf 2/2 4/4 3/3\n";
const MATERIALS: &str = "newmtl wall\nKd 1 1 1\nmap_Kd wall.png\n";

async fn created_placed_model(state: &Arc<AppState>) -> Value {
    let (status, created) = create(
        state,
        json!({
            "name": "statue",
            "type": "3DTILES",
            "options": {
                "sourceType": "3D_MODEL",
                "position": [7.4, 43.7, 0.0],
                "geometryCompression": "NONE",
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created
}

async fn only_job(state: &Arc<AppState>, created: &Value) -> JobRecord {
    let mut jobs = state
        .db
        .list_jobs_for_asset(created_asset_id(created))
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1, "{jobs:?}");
    jobs.remove(0)
}

async fn assert_root_tile_has_a_texture(state: &Arc<AppState>, created: &Value) {
    let request = Request::builder()
        .uri(format!(
            "/api/v1/assets/{}/tiles/root.glb",
            created_asset_id(created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, tile) = send(state, request).await;
    assert_eq!(status, StatusCode::OK);
    let glb = gltf::Glb::from_slice(&tile).unwrap();
    let document: Value = serde_json::from_slice(&glb.json).unwrap();
    assert!(document["images"][0]["bufferView"].is_u64(), "{document}");
}

async fn assert_refused_naming(state: &Arc<AppState>, created: &Value, zip: &[u8], named: &[&str]) {
    let (status, _) = put_file(state, created, "upload.zip", zip).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(state, created).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap();
    for name in named {
        assert!(message.contains(name), "{name} is not in {message}");
    }
    assert_eq!(ion_asset(state, created).await["status"], "DATA_ERROR");
    assert!(!asset_dir(state, created).exists());
}

#[tokio::test]
async fn an_obj_zip_with_materials_and_a_texture_reaches_a_ready_asset_without_nodeodm() {
    let state = test_state().await;
    assert!(!state.job_queue.reconstructs_photo_sets());
    let created = created_placed_model(&state).await;
    let texture = texture_png();
    let zip = zip_of(&[
        ("statue/statue.obj", TEXTURED_OBJ.as_bytes()),
        ("statue/statue.mtl", MATERIALS.as_bytes()),
        ("statue/wall.png", texture.as_slice()),
        ("__MACOSX/statue/._statue.obj", b"resource fork".as_slice()),
    ]);
    let (status, _) = put_file(&state, &created, "statue.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let job = only_job(&state, &created).await;
    assert!(job.input_path.ends_with("input/statue.obj"), "{job:?}");

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_root_tile_has_a_texture(&state, &created).await;

    let request = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/assets/{}/tile",
            created_asset_id(&created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let retile: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(retile["input_path"], job.input_path);
}

#[tokio::test]
async fn an_obj_with_its_materials_as_separate_files_reaches_a_ready_asset() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let texture = texture_png();
    for (file_name, contents) in [
        ("statue.obj", TEXTURED_OBJ.as_bytes()),
        ("statue.mtl", MATERIALS.as_bytes()),
        ("wall.png", texture.as_slice()),
    ] {
        let (status, _) = put_file(&state, &created, file_name, contents).await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_root_tile_has_a_texture(&state, &created).await;
}

#[tokio::test]
async fn an_obj_with_its_texture_under_a_subdirectory_key_reaches_a_ready_asset() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let materials = MATERIALS.replace("wall.png", "textures/wall.png");
    let texture = texture_png();
    let files = [
        ("statue/statue.obj", TEXTURED_OBJ.as_bytes()),
        ("statue/statue.mtl", materials.as_bytes()),
        ("statue/textures/wall.png", texture.as_slice()),
    ];
    for (key, contents) in files {
        let (status, body) = put_file(&state, &created, key, contents).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_root_tile_has_a_texture(&state, &created).await;
    let total_bytes: usize = files.iter().map(|(_, contents)| contents.len()).sum();
    let asset = state
        .db
        .get_asset(created_asset_id(&created))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(asset.size_bytes, total_bytes as u64);
}

#[tokio::test]
async fn a_key_that_leaves_the_upload_is_refused_and_stores_nothing() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    for key in [
        "../escape.obj",
        "statue/../../escape.obj",
        "statue/%2E%2E/%2E%2E/escape.obj",
        "/etc/escape.obj",
        "statue//escape.obj",
        "statue/./escape.obj",
        "statue%5C..%5Cescape.obj",
        "statue/",
    ] {
        let (status, body) = put_file(&state, &created, key, TEXTURED_OBJ.as_bytes()).await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::FORBIDDEN, "{key}: {body}");
        assert!(body.contains("AccessDenied"), "{key}: {body}");
    }
    assert!(!asset_dir(&state, &created).exists());
}

#[tokio::test]
async fn a_key_that_is_a_file_and_a_directory_of_one_upload_is_refused() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    for (stored, refused) in [("statue", "statue/a/b.obj"), ("walls/a.png", "walls")] {
        let (status, _) = put_file(&state, &created, stored, b"stored").await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = put_file(&state, &created, refused, b"refused").await;
        let body = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("ObjectKeyConflict"), "{body}");
    }
}

#[tokio::test]
async fn a_gltf_zip_finds_its_external_buffer() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let positions = [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
    let normals = [[0.0f32, 0.0, 1.0]; 3];
    let buffer: Vec<u8> = positions
        .iter()
        .chain(&normals)
        .flatten()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let document = json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0 }],
        "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0, "NORMAL": 1 } }] }],
        "buffers": [{ "uri": "mesh.bin", "byteLength": buffer.len() }],
        "bufferViews": [
            { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
            { "buffer": 0, "byteOffset": 36, "byteLength": 36 },
        ],
        "accessors": [
            { "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
              "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0] },
            { "bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3" },
        ],
    })
    .to_string();
    let zip = zip_of(&[
        ("mesh.gltf", document.as_bytes()),
        ("mesh.bin", buffer.as_slice()),
    ]);
    let (status, _) = put_file(&state, &created, "mesh.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
}

#[tokio::test]
async fn a_zip_entry_that_leaves_the_upload_is_refused() {
    let state = test_state().await;
    for entry_name in [
        "../escape.obj",
        "statue/../../escape.obj",
        "/etc/escape.obj",
        "..\\escape.obj",
    ] {
        let created = created_placed_model(&state).await;
        let zip = zip_of(&[(entry_name, TEXTURED_OBJ.as_bytes())]);
        assert_refused_naming(&state, &created, &zip, &[entry_name, "leaves"]).await;
        assert!(!state.data_dir.join("escape.obj").exists());
    }
}

#[tokio::test]
async fn a_zip_with_a_symbolic_link_is_refused() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    writer
        .add_symlink(
            "statue.obj",
            "/etc/passwd",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    let zip = writer.finish().unwrap().into_inner();
    assert_refused_naming(&state, &created, &zip, &["statue.obj", "symbolic link"]).await;
}

#[tokio::test]
async fn a_zip_with_an_ifc_beside_another_model_or_no_main_file_is_refused_naming_them() {
    let state = test_state().await;

    let created = created_placed_bim_model(&state).await;
    let zip = zip_of(&[
        ("a/first.ifc", b"ISO-10303-21;".as_slice()),
        ("b/second.obj", TEXTURED_OBJ.as_bytes()),
        ("statue.mtl", MATERIALS.as_bytes()),
    ]);
    assert_refused_naming(&state, &created, &zip, &["a/first.ifc", "b/second.obj"]).await;

    let created = created_placed_model(&state).await;
    let zip = zip_of(&[("statue.mtl", MATERIALS.as_bytes())]);
    assert_refused_naming(&state, &created, &zip, &["statue.mtl", "3D_MODEL"]).await;
}

#[tokio::test]
async fn a_folder_of_capture_blocks_is_placed_by_its_metadata_xml() {
    const METADATA: &str = "<ModelMetadata version=\"1\"><SRS>EPSG:28355</SRS>\
        <SRSOrigin>319000,5813000,40</SRSOrigin></ModelMetadata>";
    let block = |east: f64| {
        format!(
            "mtllib statue.mtl\nusemtl wall\nv {east} 0 0\nv {0} 0 0\nv {0} 0 5\nv {east} 0 5\n\
             vt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\nf 1/1 2/2 3/3 4/4\n",
            east + 10.0
        )
    };
    let state = test_state().await;
    let (status, created) = create(
        &state,
        json!({
            "name": "photomesh",
            "type": "3DTILES",
            "options": { "sourceType": "3D_CAPTURE", "geometryCompression": "NONE" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let texture = texture_png();
    let (west, east) = (block(0.0), block(10.0));
    let zip = zip_of(&[
        ("Data/west/west.obj", west.as_bytes()),
        ("Data/west/statue.mtl", MATERIALS.as_bytes()),
        ("Data/west/wall.png", texture.as_slice()),
        ("Data/east/east.obj", east.as_bytes()),
        ("Data/east/statue.mtl", MATERIALS.as_bytes()),
        ("Data/east/wall.png", texture.as_slice()),
        ("metadata.xml", METADATA.as_bytes()),
    ]);
    let (status, _) = put_file(&state, &created, "photomesh.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");

    let root_box = root_box(&state, &created).await;
    assert!((root_box[3] - 10.0).abs() < 0.02, "{root_box:?}");
    assert!((root_box[11] - 2.5).abs() < 0.02, "{root_box:?}");
    let directory = asset_dir(&state, &created);
    assert!(!directory.join("capture-scratch").exists());
    let tileset: Value = serde_json::from_slice(
        &std::fs::read(tileset_dir(&state, &created).await.join("tileset.json")).unwrap(),
    )
    .unwrap();
    let transform: Vec<f64> = serde_json::from_value(tileset["root"]["transform"].clone()).unwrap();
    // GDAL's gdaltransform puts 319010, 5813000 of EPSG:28355 at 144.943884 E, 37.812470 S in EPSG:4326
    let longitude = transform[13].atan2(transform[12]).to_degrees();
    assert!((longitude - 144.943884).abs() < 1e-4, "{longitude}");
    let up_z = transform[10];
    assert!(
        (up_z - (-37.812470f64).to_radians().sin()).abs() < 1e-5,
        "{up_z}"
    );

    let request = Request::builder()
        .uri(format!(
            "/v1/assets/{}/section?axis=z&position=1",
            created_asset_id(&created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, answer) = send(&state, request).await;
    let answer = String::from_utf8(answer).unwrap();
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert!(answer.contains("3D_CAPTURE"), "{answer}");
}

#[tokio::test]
async fn a_capture_in_a_compound_crs_names_the_geoid_grid_this_server_lacks() {
    const METADATA: &str = "<ModelMetadata version=\"1\"><SRS>EPSG:28355+5711</SRS>\
        <SRSOrigin>319000,5813000,40</SRSOrigin></ModelMetadata>";
    const BLOCK: &str = "mtllib statue.mtl\nusemtl wall\nv 0 0 0\nv 10 0 0\nv 10 0 5\nv 0 0 5\n\
        vt 0 0\nvt 1 0\nvt 1 1\nvt 0 1\nf 1/1 2/2 3/3 4/4\n";
    let state = test_state().await;
    let created = created(&state, "3DTILES", "3D_CAPTURE").await;
    let texture = texture_png();
    let zip = zip_of(&[
        ("statue.obj", BLOCK.as_bytes()),
        ("statue.mtl", MATERIALS.as_bytes()),
        ("wall.png", texture.as_slice()),
        ("metadata.xml", METADATA.as_bytes()),
    ]);
    let (status, _) = put_file(&state, &created, "photomesh.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    let note = only_job(&state, &created).await.error.unwrap_or_default();
    assert!(note.contains("AHD height at 319005, 5813000"), "{note}");
    assert!(note.contains("needs the grid"), "{note}");
}

#[tokio::test]
async fn a_capture_placed_twice_or_not_at_all_is_refused() {
    let state = test_state().await;
    let (status, refused) = create(
        &state,
        json!({
            "name": "photomesh",
            "type": "3DTILES",
            "options": {
                "sourceType": "3D_CAPTURE",
                "position": [7.4, 43.7, 0.0],
                "inputCrs": "EPSG:32632",
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");

    let created = created(&state, "3DTILES", "3D_CAPTURE").await;
    let (status, _) = put_file(&state, &created, "statue.obj", TEXTURED_OBJ.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "DATA_ERROR", "{settled}");
    let error = only_job(&state, &created).await.error.unwrap();
    assert!(error.contains("metadata.xml"), "{error}");
}

#[tokio::test]
async fn a_zip_of_photos_is_no_3d_capture_source() {
    let state = test_state().await;
    let (status, created) = create(
        &state,
        json!({
            "name": "survey",
            "type": "3DTILES",
            "options": { "sourceType": "3D_CAPTURE", "position": [7.4, 43.7, 0.0] },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let zip = zip_of(&[
        ("IMG_0001.jpg", b"jpeg".as_slice()),
        ("IMG_0002.jpg", b"jpeg".as_slice()),
    ]);
    assert_refused_naming(&state, &created, &zip, &["IMG_0001.jpg", "3D_CAPTURE"]).await;
    assert!(
        state
            .db
            .list_jobs_for_asset(created_asset_id(&created))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn upload_complete_waits_for_a_multipart_join() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let (status, _) = put_file(&state, &created, "wall.obj", wall_obj(0.0).as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let joining = asset_dir(&state, &created).join("ion_upload_parts/session.joining");
    std::fs::create_dir_all(&joining).unwrap();

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        ion_asset(&state, &created).await["status"],
        "AWAITING_FILES"
    );

    std::fs::remove_dir(&joining).unwrap();
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

#[tokio::test]
async fn upload_complete_finishes_after_its_client_disconnects() {
    let state = test_state().await;
    let created = created(&state, "IMAGERY", "RASTER_IMAGERY").await;
    let mut raster = GDAL_COG.to_vec();
    raster.resize(raster.len() + 64 * 1024 * 1024, 0);
    let zip = zip_of(&[("nodata.tif", raster.as_slice())]);
    let (status, _) = put_file(&state, &created, "nodata.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);

    let unpacked = asset_dir(&state, &created).join("ion_upload_unpacked");
    let unpacking = async {
        while !unpacked.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    // select drops the request future once the unpacking starts, as hyper does when a client disconnects
    tokio::select! {
        _ = upload_complete(&state, &created) => {}
        () = unpacking => {}
    }

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
}

#[tokio::test]
async fn a_zipped_raster_of_one_value_past_100_to_1_is_stored() {
    let state = test_state().await;
    let created = created(&state, "IMAGERY", "RASTER_IMAGERY").await;
    let mut raster = GDAL_COG.to_vec();
    raster.resize(raster.len() + 32 * 1024 * 1024, 0);
    let zip = zip_of(&[("nodata.tif", raster.as_slice())]);
    assert!(zip.len() * 100 < raster.len());
    let (status, _) = put_file(&state, &created, "nodata.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;

    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let stored = std::fs::read(asset_dir(&state, &created).join("input/nodata.tif")).unwrap();
    assert!(stored == raster);
}

fn wall_obj(east: f64) -> String {
    format!(
        "v {east} 0 0\nv {} 0 0\nv {east} 3 0\nf 1 2 3\n",
        east + 1.0
    )
}

// glTF and OBJ are y up, and this drawing's z axis is up
fn wall_dxf(east: f64) -> String {
    [
        "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n6\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n0\n3DFACE\n8\n0\n",
        &format!("10\n{east}\n20\n0\n30\n0\n"),
        &format!("11\n{}\n21\n0\n31\n0\n", east + 1.0),
        &format!("12\n{east}\n22\n0\n32\n3\n"),
        &format!("13\n{east}\n23\n0\n33\n3\n"),
        "0\nENDSEC\n0\nEOF\n",
    ]
    .concat()
}

async fn root_box(state: &Arc<AppState>, created: &Value) -> Vec<f64> {
    let request = Request::builder()
        .uri(format!(
            "/api/v1/assets/{}/tileset.json",
            created_asset_id(created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(state, request).await;
    assert_eq!(status, StatusCode::OK);
    let tileset: Value = serde_json::from_slice(&bytes).unwrap();
    serde_json::from_value(tileset["root"]["boundingVolume"]["box"].clone()).unwrap()
}

fn assert_spans(root_box: &[f64], east: [f64; 2], up: [f64; 2]) {
    // mesh_tiler pads the box of a repeated shape by 1 mm
    for (axis, [low, high]) in [(0, east), (2, up)] {
        let half: f64 = (0..3).map(|row| root_box[3 + row * 3 + axis].abs()).sum();
        assert!(
            (root_box[axis] - half - low).abs() < 0.002
                && (root_box[axis] + half - high).abs() < 0.002,
            "axis {axis} is not {low} to {high} in {root_box:?}"
        );
    }
}

#[tokio::test]
async fn several_models_of_one_upload_tile_into_one_asset_with_their_offsets() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let west = wall_obj(0.0);
    let east = wall_obj(40.0);
    for (key, contents) in [("west/wall.obj", &west), ("east/wall.obj", &east)] {
        let (status, _) = put_file(&state, &created, key, contents.as_bytes()).await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_spans(&root_box(&state, &created).await, [0.0, 41.0], [0.0, 3.0]);

    let request = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/assets/{}/tile",
            created_asset_id(&created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, request).await.0, StatusCode::ACCEPTED);
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_spans(&root_box(&state, &created).await, [0.0, 41.0], [0.0, 3.0]);
}

#[tokio::test]
async fn a_y_up_and_a_z_up_model_of_one_zip_both_stand_upright() {
    let state = test_state().await;
    let created = created_placed_bim_model(&state).await;
    let zip = zip_of(&[
        ("wall.obj", wall_obj(0.0).as_bytes()),
        ("plan/wall.dxf", wall_dxf(10.0).as_bytes()),
    ]);
    let (status, _) = put_file(&state, &created, "walls.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");

    let root_box = root_box(&state, &created).await;
    assert_spans(&root_box, [0.0, 11.0], [0.0, 3.0]);
    let north_half: f64 = (0..3).map(|row| root_box[4 + row * 3].abs()).sum();
    assert!(north_half < 0.01, "{root_box:?}");
}

#[tokio::test]
async fn one_model_with_no_geometry_fails_the_merge_naming_it() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    for (key, contents) in [
        ("wall.obj", wall_obj(0.0)),
        ("empty.obj", "v 0 0 0\n".to_string()),
    ] {
        let (status, _) = put_file(&state, &created, key, contents.as_bytes()).await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "DATA_ERROR", "{settled}");
    let error = only_job(&state, &created).await.error.unwrap();
    assert!(error.contains("empty.obj"), "{error}");
}

#[tokio::test]
async fn a_zip_with_too_many_entries_is_refused() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let names: Vec<String> = (0..10_001).map(|index| format!("{index}.png")).collect();
    let entries: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), b"".as_slice()))
        .collect();
    assert_refused_naming(&state, &created, &zip_of(&entries), &["10001 entries"]).await;
}

#[tokio::test]
async fn a_zip_beside_other_files_is_refused() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let (status, _) = put_file(&state, &created, "statue.obj", TEXTURED_OBJ.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);
    let zip = zip_of(&[("statue.mtl", MATERIALS.as_bytes())]);
    assert_refused_naming(&state, &created, &zip, &["statue.obj", "upload.zip"]).await;
}

async fn created_placed_bim_model(state: &Arc<AppState>) -> Value {
    let (status, created) = create(
        state,
        json!({
            "name": "plan",
            "type": "3DTILES",
            "options": {
                "sourceType": "BIM_CAD",
                "position": [7.4, 43.7, 0.0],
                "geometryCompression": "NONE",
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created
}

#[tokio::test]
async fn an_ifczip_under_bim_cad_queues_its_single_ifc() {
    let state = test_state().await;
    let created = created_placed_bim_model(&state).await;
    let ifczip = zip_of(&[("nested/model.ifc", b"ISO-10303-21;".as_slice())]);
    let (status, _) = put_file(&state, &created, "site.ifczip", &ifczip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;

    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        only_job(&state, &created).await.input_path,
        "input/model.ifc"
    );
}

fn dxf_with_insunits(unit_code: &str) -> String {
    format!(
        "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n{unit_code}\n0\nENDSEC\n\
         0\nSECTION\n2\nENTITIES\n0\n3DFACE\n\
         10\n0\n20\n0\n30\n0\n11\n1000\n21\n0\n31\n0\n\
         12\n0\n22\n1000\n32\n0\n13\n0\n23\n1000\n33\n0\n\
         0\nENDSEC\n0\nEOF\n"
    )
}

#[tokio::test]
async fn a_dxf_that_names_its_unit_tiles_under_bim_cad() {
    const MILLIMETRES_INSUNITS: &str = "4";
    let state = test_state().await;
    let created = created_placed_bim_model(&state).await;
    let dxf = dxf_with_insunits(MILLIMETRES_INSUNITS);
    let (status, _) = put_file(&state, &created, "plan.dxf", dxf.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
}

fn dwg_with_insunits(unit_code: i16) -> Vec<u8> {
    use opendwg::object::{EntityCommon, Line};
    let mut drawing = opendwg::Drawing::new();
    drawing.header.insunits = unit_code;
    let mut wall = Line::new([0.0; 3], [1000.0, 0.0, 0.0]);
    wall.thickness = 2500.0;
    let (layer, model_space) = (drawing.header.clayer, drawing.model_space());
    drawing
        .add_entity(model_space, EntityCommon::new(layer), wall.into())
        .unwrap();
    drawing.to_bytes().unwrap()
}

#[tokio::test]
async fn a_dwg_tiles_under_bim_cad_only_when_it_names_its_unit() {
    const MILLIMETRES_INSUNITS: i16 = 4;
    let state = test_state().await;
    let created = created_placed_bim_model(&state).await;
    let dwg = dwg_with_insunits(MILLIMETRES_INSUNITS);
    let (status, _) = put_file(&state, &created, "plan.dwg", &dwg).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");

    let created = created_placed_bim_model(&state).await;
    let (status, _) = put_file(&state, &created, "plan.dwg", &dwg_with_insunits(0)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("$INSUNITS"), "{message}");
}

#[tokio::test]
async fn a_unitless_dxf_is_refused_at_upload_complete_since_ion_has_no_units_option() {
    let state = test_state().await;
    let (status, body) = create(
        &state,
        json!({
            "name": "plan",
            "type": "3DTILES",
            "options": { "sourceType": "BIM_CAD", "units": "metres" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("units"), "{message}");

    let created = created_placed_bim_model(&state).await;
    let dxf = dxf_with_insunits("0");
    let (status, _) = put_file(&state, &created, "plan.dxf", dxf.as_bytes()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("plan.dxf") && message.contains("$INSUNITS"),
        "{message}"
    );
    assert_eq!(ion_asset(&state, &created).await["status"], "DATA_ERROR");
}

const SPLAT_PLY_PROPERTIES: [&str; 14] = [
    "x", "y", "z", "f_dc_0", "f_dc_1", "f_dc_2", "opacity", "scale_0", "scale_1", "scale_2",
    "rot_0", "rot_1", "rot_2", "rot_3",
];

fn splat_ply() -> Vec<u8> {
    let mut bytes = format!(
        "ply\nformat binary_little_endian 1.0\nelement vertex 3\n{}end_header\n",
        SPLAT_PLY_PROPERTIES
            .map(|name| format!("property float {name}\n"))
            .concat()
    )
    .into_bytes();
    for splat in 0..3 {
        let offset = splat as f32;
        let row = [
            offset,
            2.0 * offset,
            -offset,
            0.1,
            0.2,
            0.3,
            1.0,
            -3.0,
            -3.0,
            -3.0,
            1.0,
            0.0,
            0.0,
            0.0,
        ];
        for value in row {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    bytes
}

async fn created_placed_point_cloud(state: &Arc<AppState>) -> Value {
    let (status, created) = create(
        state,
        json!({
            "name": "capture",
            "type": "3DTILES",
            "options": { "sourceType": "POINT_CLOUD", "position": [7.4, 43.7, 0.0] },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    created
}

#[tokio::test]
async fn a_splat_ply_sent_with_a_position_tiles_at_that_position() {
    let state = test_state().await;
    let created = created_placed_point_cloud(&state).await;
    let (status, _) = put_file(&state, &created, "capture.ply", &splat_ply()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let job = only_job(&state, &created).await;
    assert_eq!(job.placement.longitude, Some(7.4));
    assert_eq!(job.placement.latitude, Some(43.7));

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    let first_tileset = tileset_dir(&state, &created).await;
    let expected = json!(tiletopia_core::spatial::enu_to_ecef_matrix(
        43.7f64.to_radians(),
        7.4f64.to_radians(),
        0.0,
    ));
    assert_eq!(json!(root_transform(&state, &created).await), expected);

    let re_tile = Request::builder()
        .method("POST")
        .uri(format!(
            "/api/v1/assets/{}/tile",
            created_asset_id(&created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, re_tile).await.0, StatusCode::ACCEPTED);
    let job_queue = Arc::clone(&state.job_queue).start().await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while tileset_dir(&state, &created).await == first_tileset {
        assert!(Instant::now() < deadline, "the asset was not tiled again");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    job_queue.abort();
    assert_eq!(json!(root_transform(&state, &created).await), expected);
}

fn splat_spz() -> Vec<u8> {
    const SPZ_MAGIC: u32 = 0x5053_474e;
    let mut spz: Vec<u8> = [SPZ_MAGIC, 3, 1]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    spz.extend([0, 12, 0, 0]);
    let position = [0; 9];
    let alpha_color_and_scale = [255, 128, 128, 128, 100, 100, 100];
    let no_turn = (3u32 << 30).to_le_bytes();
    spz.extend(position);
    spz.extend(alpha_color_and_scale);
    spz.extend(no_turn);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&spz).unwrap();
    encoder.finish().unwrap()
}

#[tokio::test]
async fn an_spz_sent_as_a_gaussian_splat_point_cloud_tiles() {
    let state = test_state().await;
    let (status, created) = create(
        &state,
        json!({
            "name": "capture",
            "type": "3DTILES",
            "options": {
                "sourceType": "POINT_CLOUD",
                "position": [7.4, 43.7, 0.0],
                "gaussianSplats": true,
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let (status, _) = put_file(&state, &created, "capture.spz", &splat_spz()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert!(
        tileset_dir(&state, &created)
            .await
            .join("tiles/root.glb")
            .exists()
    );
}

#[tokio::test]
async fn a_gaussian_splats_option_that_does_not_match_the_file_is_refused() {
    let state = test_state().await;
    for (expected, file) in [
        (true, PLY_FIXTURE.as_bytes().to_vec()),
        (false, splat_ply()),
    ] {
        let (status, created) = create(
            &state,
            json!({
                "name": "capture",
                "type": "3DTILES",
                "options": { "sourceType": "POINT_CLOUD", "gaussianSplats": expected },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let (status, _) = put_file(&state, &created, "capture.ply", &file).await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = upload_complete(&state, &created).await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("options.gaussianSplats"), "{message}");
    }
}

#[tokio::test]
async fn data_the_tiling_job_cannot_read_ends_in_data_error_and_a_server_fault_in_error() {
    let state = test_state().await;
    let truncated = created_placed_point_cloud(&state).await;
    let mut capture = splat_ply();
    capture.truncate(capture.len() - 1);
    let (status, _) = put_file(&state, &truncated, "capture.ply", &capture).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &truncated).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let settled = poll_until_settled(&state, &truncated).await;

    assert_eq!(settled["status"], "DATA_ERROR", "{settled}");
    let request = Request::builder()
        .uri(format!("/api/v1/assets/{}", created_asset_id(&truncated)))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let native: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(native["status"], "error");

    let lost = created_placed_point_cloud(&state).await;
    let (status, _) = put_file(&state, &lost, "capture.ply", &splat_ply()).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &lost).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    std::fs::remove_file(asset_dir(&state, &lost).join("input/capture.ply")).unwrap();

    let settled = poll_until_settled(&state, &lost).await;

    assert_eq!(settled["status"], "ERROR", "{settled}");

    let request = Request::builder()
        .uri("/api/v1/assets?status=error")
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let listed: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
    let mut listed: Vec<&str> = listed
        .iter()
        .map(|asset| asset["id"].as_str().unwrap())
        .collect();
    listed.sort_unstable();
    let mut failed = [&truncated, &lost].map(|created| created_asset_id(created).to_string());
    failed.sort_unstable();
    assert_eq!(listed, failed);
}

#[tokio::test]
async fn a_splat_ply_without_a_position_is_refused_at_upload_complete() {
    let state = test_state().await;
    let created = created(&state, "3DTILES", "POINT_CLOUD").await;
    let (status, _) = put_file(&state, &created, "capture.ply", &splat_ply()).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = upload_complete(&state, &created).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains("capture.ply") && message.contains("options.position"),
        "{message}"
    );
    assert_eq!(ion_asset(&state, &created).await["status"], "DATA_ERROR");
    assert!(
        state
            .db
            .list_jobs_for_asset(created_asset_id(&created))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_point_cloud_with_no_crs_stands_at_its_position() {
    use tiletopia_core::spatial::geodetic_to_ecef;

    let state = test_state().await;
    let created = placed_upload(
        &state,
        json!({ "sourceType": "POINT_CLOUD", "position": [7.4, 43.7, 812.5] }),
        ("cloud.ply", PLY_FIXTURE.as_bytes()),
    )
    .await;

    let bounds = root_box(&state, &created).await;
    let expected = geodetic_to_ecef(43.7f64.to_radians(), 7.4f64.to_radians(), 812.5);
    for (found, expected) in bounds[..3].iter().zip(expected) {
        // the four points span one metre from the position
        assert!((found - expected).abs() < 1.5, "{bounds:?} {expected:?}");
    }
}

async fn root_transform(state: &AppState, created: &Value) -> Vec<f64> {
    let tileset = tileset_dir(state, created).await.join("tileset.json");
    let tileset: Value = serde_json::from_slice(&std::fs::read(tileset).unwrap()).unwrap();
    serde_json::from_value(tileset["root"]["transform"].clone()).unwrap()
}

async fn placed_upload(state: &Arc<AppState>, options: Value, file: (&str, &[u8])) -> Value {
    let ion_type = match options["sourceType"].as_str().unwrap() {
        "RASTER_TERRAIN" => "TERRAIN",
        _ => "3DTILES",
    };
    let (status, created) = create(
        state,
        json!({ "name": "placed", "type": ion_type, "options": options }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let (status, _) = put_file(state, &created, file.0, file.1).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(state, &created).await;
    let error = only_job(state, &created).await.error;
    assert_eq!(settled["status"], "COMPLETE", "{error:?}");
    created
}

#[tokio::test]
async fn a_re_tile_of_a_zip_upload_finds_its_main_file_after_the_data_directory_moves() {
    let state = test_state().await;
    let created = created_placed_model(&state).await;
    let zip = zip_of(&[
        ("statue/statue.obj", TEXTURED_OBJ.as_bytes()),
        ("statue/statue.mtl", MATERIALS.as_bytes()),
    ]);
    let (status, _) = put_file(&state, &created, "statue.zip", &zip).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        only_job(&state, &created).await.input_path,
        "input/statue.obj"
    );

    let asset_id = created_asset_id(&created);
    sqlx::query("UPDATE jobs SET input_path = ?")
        .bind(format!("/moved/away/{asset_id}/input/statue.obj"))
        .execute(&state.db.pool)
        .await
        .unwrap();

    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/assets/{asset_id}/tile"))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(&state, request).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let re_tile: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(re_tile["input_path"], "input/statue.obj");
}

async fn completed_merge(
    state: &Arc<AppState>,
    ion_type: &str,
    source_type: &str,
    files: &[(&str, Vec<u8>)],
) -> Value {
    let created = created(state, ion_type, source_type).await;
    for (name, contents) in files {
        let (status, _) = put_file(state, &created, name, contents).await;
        assert_eq!(status, StatusCode::OK, "{name}");
    }
    let (status, body) = upload_complete(state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(state, &created).await;
    assert_eq!(settled["status"], "COMPLETE", "{settled}");
    assert_eq!(settled["percentComplete"], 100);
    created
}

const SCAN_LONGITUDE: f64 = 9.0;
const SCAN_LATITUDE: f64 = 45.0;
const SCAN_POINTS: usize = 9;

// nine points on a one metre grid of the given UTM zone, all at the same place on the earth
fn utm_scan(epsg: u16) -> Vec<u8> {
    use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};

    let origin = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(u32::from(epsg)))
        .transform(Coord3D {
            x: SCAN_LONGITUDE,
            y: SCAN_LATITUDE,
            z: 0.0,
        })
        .unwrap();
    let mut builder = las::Builder::from((1, 2));
    let millimetres = |offset: f64| las::Transform {
        scale: 0.001,
        offset,
    };
    builder.transforms = las::Vector {
        x: millimetres(origin.x.floor()),
        y: millimetres(origin.y.floor()),
        z: millimetres(0.0),
    };
    // GeoKeyDirectoryTag with a ProjectedCRSGeoKey
    builder.vlrs.push(las::Vlr {
        user_id: "LASF_Projection".to_string(),
        record_id: 34735,
        description: String::new(),
        data: [1, 1, 0, 1, 3072, 0, 1, epsg]
            .iter()
            .flat_map(|value: &u16| value.to_le_bytes())
            .collect(),
    });
    let bytes = std::io::Cursor::new(Vec::new());
    let mut writer = las::Writer::new(bytes, builder.into_header().unwrap()).unwrap();
    for index in 0..SCAN_POINTS {
        writer
            .write_point(las::Point {
                x: origin.x + (index % 3) as f64,
                y: origin.y + (index / 3) as f64,
                z: 1.0,
                ..Default::default()
            })
            .unwrap();
    }
    writer.into_inner().unwrap().into_inner()
}

#[tokio::test]
async fn point_clouds_of_two_utm_zones_tile_into_one_cloud_at_one_place() {
    let state = test_state().await;
    let created = completed_merge(
        &state,
        "3DTILES",
        "POINT_CLOUD",
        &[
            ("zone32.las", utm_scan(32632)),
            ("zone33.las", utm_scan(32633)),
        ],
    )
    .await;

    let tile = std::fs::read(tileset_dir(&state, &created).await.join("tiles/root.glb")).unwrap();
    let glb = gltf::Glb::from_slice(&tile).unwrap();
    let document: Value = serde_json::from_slice(&glb.json).unwrap();
    assert_eq!(document["accessors"][0]["count"], 2 * SCAN_POINTS);

    let root_box = root_box(&state, &created).await;
    let expected = tiletopia_core::spatial::geodetic_to_ecef(
        SCAN_LATITUDE.to_radians(),
        SCAN_LONGITUDE.to_radians(),
        1.0,
    );
    for axis in 0..3 {
        assert!(
            (root_box[axis] - expected[axis]).abs() < 4.0,
            "{root_box:?}"
        );
        assert!(root_box[3 + 4 * axis].abs() < 4.0, "{root_box:?}");
    }
}

const RASTER_SIDE: u32 = 64;
const RASTER_WEST: f64 = 500_000.0;
const RASTER_NORTH: f64 = 5_000_000.0;
const RASTER_PIXEL_METRES: f64 = 10.0;

fn utm_tags(west: f64) -> ([f64; 3], [f64; 6], [u16; 12]) {
    (
        [RASTER_PIXEL_METRES, RASTER_PIXEL_METRES, 0.0],
        [0.0, 0.0, 0.0, west, RASTER_NORTH, 0.0],
        // GTRasterTypeGeoKey area, ProjectedCRSGeoKey EPSG:32632
        [1, 1, 0, 2, 1025, 0, 1, 1, 3072, 0, 1, 32632],
    )
}

fn utm_raster<Color: tiff::encoder::colortype::ColorType>(
    west: f64,
    samples: &[Color::Inner],
) -> Vec<u8>
where
    [Color::Inner]: tiff::encoder::TiffValue,
{
    let (_, _, geo_keys) = utm_tags(west);
    utm_raster_with_keys::<Color>(west, samples, &geo_keys)
}

fn flat_dem_above(vertical_epsg: u16, west: f64, height: f32) -> Vec<u8> {
    const VERTICAL_CRS_KEY: u16 = 4096;
    let (_, _, utm_keys) = utm_tags(west);
    let mut geo_keys = utm_keys.to_vec();
    geo_keys[3] += 1;
    geo_keys.extend([VERTICAL_CRS_KEY, 0, 1, vertical_epsg]);
    let samples = vec![height; (RASTER_SIDE * RASTER_SIDE) as usize];
    utm_raster_with_keys::<tiff::encoder::colortype::Gray32Float>(west, &samples, &geo_keys)
}

fn utm_raster_with_keys<Color: tiff::encoder::colortype::ColorType>(
    west: f64,
    samples: &[Color::Inner],
    geo_keys: &[u16],
) -> Vec<u8>
where
    [Color::Inner]: tiff::encoder::TiffValue,
{
    use tiff::tags::Tag;

    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut encoder = tiff::encoder::TiffEncoder::new(&mut bytes).unwrap();
    let mut image = encoder
        .new_image::<Color>(RASTER_SIDE, RASTER_SIDE)
        .unwrap();
    let (scale, tiepoint, _) = utm_tags(west);
    let tags = image.encoder();
    tags.write_tag(Tag::ModelPixelScaleTag, &scale[..]).unwrap();
    tags.write_tag(Tag::ModelTiepointTag, &tiepoint[..])
        .unwrap();
    tags.write_tag(Tag::GeoKeyDirectoryTag, geo_keys).unwrap();
    image.write_data(samples).unwrap();
    bytes.into_inner()
}

#[tokio::test]
async fn two_abutting_rasters_paint_one_layer_with_no_gap_between_them() {
    let state = test_state().await;
    let width = f64::from(RASTER_SIDE) * RASTER_PIXEL_METRES;
    let colored = |red: u8| {
        std::iter::repeat_n([red, 90, 90], (RASTER_SIDE * RASTER_SIDE) as usize)
            .flatten()
            .collect::<Vec<u8>>()
    };
    let created = completed_merge(
        &state,
        "IMAGERY",
        "RASTER_IMAGERY",
        &[
            (
                "west.tif",
                utm_raster::<tiff::encoder::colortype::RGB8>(RASTER_WEST, &colored(10)),
            ),
            (
                "east.tif",
                utm_raster::<tiff::encoder::colortype::RGB8>(RASTER_WEST + width, &colored(240)),
            ),
        ],
    )
    .await;

    let on_the_seam = tiletopia_core::crs::Transformer::new(
        tiletopia_core::crs::CrsDef::Epsg(32632),
        tiletopia_core::crs::CrsDef::Epsg(3857),
    )
    .transform(tiletopia_core::crs::Coord3D {
        x: RASTER_WEST + width,
        y: RASTER_NORTH - width / 2.0,
        z: 0.0,
    })
    .unwrap();
    const ZOOM: u32 = 16;
    let half_world = 20_037_508.342789244;
    let tile_metres = 2.0 * half_world / f64::from(1 << ZOOM);
    let column = ((on_the_seam.x + half_world) / tile_metres) as u32;
    let row = ((half_world - on_the_seam.y) / tile_metres) as u32;
    let request = Request::builder()
        .uri(format!(
            "/api/v1/assets/{}/imagery/{ZOOM}/{column}/{row}.png",
            created_asset_id(&created)
        ))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, png) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let tile = image::load_from_memory(&png).unwrap().into_rgba8();

    let middle_row = tile.height() / 2;
    let reds: Vec<u8> = (0..tile.width())
        .map(|column| tile.get_pixel(column, middle_row))
        .inspect(|pixel| assert_eq!(pixel.0[3], 255, "a transparent pixel on the seam"))
        .map(|pixel| pixel.0[0])
        .collect();
    // bilinear sampling blends across one source pixel, 10 m wide in tiles of 1.7 m pixels
    const SOURCE_PIXEL_IN_TILE_PIXELS: usize = 6;
    let seam_offset = (on_the_seam.x + half_world) / tile_metres - f64::from(column);
    let seam_pixel = (seam_offset * 256.0) as usize;
    assert!(
        reds[..seam_pixel - SOURCE_PIXEL_IN_TILE_PIXELS]
            .iter()
            .all(|red| *red == 10)
            && reds[seam_pixel + SOURCE_PIXEL_IN_TILE_PIXELS..]
                .iter()
                .all(|red| *red == 240),
        "seam at {seam_pixel}: {reds:?}"
    );
}

#[tokio::test]
async fn rasters_with_different_bands_are_refused_naming_the_odd_one() {
    let state = test_state().await;
    let created = created(&state, "IMAGERY", "RASTER_IMAGERY").await;
    let pixels = (RASTER_SIDE * RASTER_SIDE) as usize;
    let color = utm_raster::<tiff::encoder::colortype::RGB8>(RASTER_WEST, &vec![9; 3 * pixels]);
    let deep = utm_raster::<tiff::encoder::colortype::RGB16>(RASTER_WEST, &vec![9; 3 * pixels]);
    for (name, contents) in [("a.tif", &color), ("deep.tif", &deep)] {
        assert_eq!(
            put_file(&state, &created, name, contents).await.0,
            StatusCode::OK
        );
    }
    assert_eq!(
        upload_complete(&state, &created).await.0,
        StatusCode::NO_CONTENT
    );

    let settled = poll_until_settled(&state, &created).await;
    assert_eq!(settled["status"], "DATA_ERROR", "{settled}");
    let error = only_job(&state, &created).await.error.unwrap();
    assert!(error.contains("deep.tif"), "{error}");
}

fn water_with_a_colour_table(west: f64, water: [u16; 3]) -> Vec<u8> {
    const SIDE: usize = 128;
    const WATER: usize = 80;
    let classes = vec![WATER as f64; SIDE * SIDE];
    let raster = Raster::from_vec(SIDE, SIDE, classes, 0.001, f64::NAN).unwrap();
    let mut palette = vec![[0; 3]; 256];
    palette[WATER] = water;
    let params = CogParams {
        tile_width: SIDE as u32,
        tile_height: SIDE as u32,
        overview_levels: 0,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: west,
        origin_y: 47.0,
        pixel_width: 0.001,
        pixel_height: 0.001,
        nodata: Some(0.0.into()),
        format: SampleFormat::U8,
        palette: Some(palette),
        ..CogParams::default()
    };
    let mut file = Vec::new();
    let raster = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&raster, &params, &mut file).unwrap();
    file
}

#[tokio::test]
async fn class_rasters_merge_only_with_the_same_colour_table() {
    const BLUE: [u16; 3] = [0, 0x6464, 0xc8c8];
    const GREEN: [u16; 3] = [0, 0xc8c8, 0];
    let state = test_state().await;
    for (east_water, status) in [(BLUE, "COMPLETE"), (GREEN, "DATA_ERROR")] {
        let created = created(&state, "IMAGERY", "RASTER_IMAGERY").await;
        for (name, west, water) in [("a.tif", 7.0, BLUE), ("east.tif", 7.128, east_water)] {
            let contents = water_with_a_colour_table(west, water);
            assert_eq!(
                put_file(&state, &created, name, &contents).await.0,
                StatusCode::OK
            );
        }
        assert_eq!(
            upload_complete(&state, &created).await.0,
            StatusCode::NO_CONTENT
        );
        let settled = poll_until_settled(&state, &created).await;
        let error = only_job(&state, &created).await.error;
        assert_eq!(settled["status"], status, "{error:?}");
        if status == "DATA_ERROR" {
            let error = error.unwrap();
            assert!(error.contains("east.tif: its colour table"), "{error}");
        }
    }
}

#[tokio::test]
async fn two_abutting_dems_make_one_terrain_with_no_drop_between_them() {
    let state = test_state().await;
    const HEIGHT_METRES: f32 = 750.0;
    let width = f64::from(RASTER_SIDE) * RASTER_PIXEL_METRES;
    let flat = vec![HEIGHT_METRES; (RASTER_SIDE * RASTER_SIDE) as usize];
    let created = completed_merge(
        &state,
        "TERRAIN",
        "RASTER_TERRAIN",
        &[
            (
                "west.tif",
                utm_raster::<tiff::encoder::colortype::Gray32Float>(RASTER_WEST, &flat),
            ),
            (
                "east.tif",
                utm_raster::<tiff::encoder::colortype::Gray32Float>(RASTER_WEST + width, &flat),
            ),
        ],
    )
    .await;

    let bundle = tileset_dir(&state, &created).await;
    let layer: Value =
        serde_json::from_slice(&std::fs::read(bundle.join("layer.json")).unwrap()).unwrap();
    let to_degrees = tiletopia_core::crs::Transformer::new(
        tiletopia_core::crs::CrsDef::Epsg(32632),
        tiletopia_core::crs::CrsDef::Epsg(4326),
    );
    let place = |x: f64| {
        to_degrees
            .transform(tiletopia_core::crs::Coord3D {
                x,
                y: RASTER_NORTH - width / 2.0,
                z: 0.0,
            })
            .unwrap()
    };
    let level = layer["maxzoom"].as_u64().unwrap() as u32;
    let seam = place(RASTER_WEST + width);
    let coord = tiletopia_terrain::global_dem::TerrainTileCoord::tiles_in_bounds(
        level,
        [seam.x, seam.y, seam.x + 1e-9, seam.y + 1e-9],
    )
    .remove(0);
    let tile = common::decode_tile(
        &std::fs::read(bundle.join(format!("{level}/{}/{}.terrain", coord.x, coord.y))).unwrap(),
    );
    let (west, east) = (
        place(RASTER_WEST + 50.0).x,
        place(RASTER_WEST + 2.0 * width - 50.0).x,
    );
    let near_the_seam_line: Vec<[f64; 3]> = tile
        .vertices(&coord)
        .into_iter()
        .filter(|[longitude, latitude, _]| {
            (west..east).contains(longitude) && (latitude - seam.y).abs() < 0.001
        })
        .collect();
    assert!(
        near_the_seam_line.len() > 20,
        "{}",
        near_the_seam_line.len()
    );
    for [longitude, latitude, height] in near_the_seam_line {
        assert!(
            (height - f64::from(HEIGHT_METRES)).abs() < 0.1,
            "{height} at {longitude}, {latitude}"
        );
    }
}

async fn endpoint(state: &Arc<AppState>, created: &Value) -> Value {
    let id = created["assetMetadata"]["id"].as_i64().unwrap();
    let request = Request::builder()
        .uri(format!("/v1/assets/{id}/endpoint"))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    let (status, bytes) = send(state, request).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn fetched(state: &Arc<AppState>, uri: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    send(state, request).await
}

#[tokio::test]
async fn documents_are_hosted_under_their_own_type_with_the_files_beside_them() {
    let state = test_state().await;
    let kml = br#"<kml><Placemark><Point/></Placemark></kml>"#.as_slice();
    let geojson = br#"{"type":"FeatureCollection","features":[]}"#.as_slice();
    let czml = br#"[{"id":"document","version":"1.0"}]"#.as_slice();
    for (ion_type, file_name, contents) in [
        ("KML", "site.kml", kml),
        ("GEOJSON", "site.json", geojson),
        ("CZML", "site.czml", czml),
    ] {
        let created = created(&state, ion_type, ion_type).await;
        for (name, bytes) in [(file_name, contents), ("icons/pin.png", b"pin".as_slice())] {
            let (status, _) = put_file(&state, &created, name, bytes).await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = upload_complete(&state, &created).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let asset = ion_asset(&state, &created).await;
        assert_eq!(
            (&asset["status"], &asset["type"]),
            (&json!("COMPLETE"), &json!(ion_type))
        );

        let endpoint = endpoint(&state, &created).await;
        assert_eq!(endpoint["type"], ion_type);
        let document = url_path(endpoint["url"].as_str().unwrap());
        assert_eq!(
            fetched(&state, &document).await,
            (StatusCode::OK, contents.to_vec())
        );
        if ion_type != "CZML" {
            let (path, query) = document.split_once('?').unwrap();
            let directory = path.rsplit_once('/').unwrap().0;
            let icon = format!("{directory}/icons/pin.png?{query}");
            assert_eq!(
                fetched(&state, &icon).await,
                (StatusCode::OK, b"pin".to_vec())
            );
        }
    }
}

#[tokio::test]
async fn vector_data_takes_a_zipped_geodatabase_and_a_kml_of_placemarks() {
    let state = test_state().await;
    let kml = br#"<kml><Document><Placemark><name>stop</name><Point><coordinates>7,47</coordinates></Point></Placemark></Document></kml>"#.as_slice();
    let geodatabase = include_bytes!("fixtures/layers.gdb.zip").as_slice();
    for (source_type, file_name, contents) in [
        ("VECTOR_DATA", "layers.gdb.zip", geodatabase),
        ("VECTOR_DATA", "stops.kml", kml),
        ("KML", "stops.kmz", zip_of(&[("doc.kml", kml)]).as_slice()),
        (
            "GEOJSON",
            "stop.json",
            br#"{"type":"Point","coordinates":[7,47]}"#.as_slice(),
        ),
    ] {
        let created = created(&state, "3DTILES", source_type).await;
        let (status, _) = put_file(&state, &created, file_name, contents).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = upload_complete(&state, &created).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{file_name}: {body}");
        let asset = poll_until_settled(&state, &created).await;
        assert_eq!(asset["status"], "COMPLETE", "{file_name}");
        assert_eq!(asset["type"], "3DTILES");
    }
}

#[tokio::test]
async fn raster_terrain_takes_a_floating_point_raster_as_separate_files() {
    let state = test_state().await;
    let created = created(&state, "TERRAIN", "RASTER_TERRAIN").await;
    let samples: Vec<u8> = (0..9u8)
        .flat_map(|cell| f32::from(cell).to_le_bytes())
        .collect();
    for (name, bytes) in [
        ("dem.flt", samples.as_slice()),
        (
            "dem.hdr",
            b"ncols 3\nnrows 3\nxllcorner 7\nyllcorner 47\ncellsize 0.01\nbyteorder LSBFIRST\n"
                .as_slice(),
        ),
        (
            "dem.prj",
            b"Projection GEOGRAPHIC\nDatum WGS84\nUnits DD\n".as_slice(),
        ),
    ] {
        let (status, _) = put_file(&state, &created, name, bytes).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        poll_until_settled(&state, &created).await["status"],
        "COMPLETE"
    );
}

#[tokio::test]
async fn several_vector_files_of_any_format_are_layers_of_one_asset() {
    let state = test_state().await;
    let kmz = |longitude: u32| {
        let kml = format!(
            "<kml><Document><name>stops {longitude}</name><Placemark><Point><coordinates>{longitude},47</coordinates></Point></Placemark></Document></kml>"
        );
        zip_of(&[("doc.kml", kml.as_bytes())])
    };
    let created = created(&state, "3DTILES", "VECTOR_DATA").await;
    for (name, bytes) in [
        ("west.kmz", kmz(7)),
        ("east.kmz", kmz(8)),
        (
            "stop.geojson",
            br#"{"type":"Point","coordinates":[9,47]}"#.to_vec(),
        ),
    ] {
        let (status, _) = put_file(&state, &created, name, &bytes).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, body) = upload_complete(&state, &created).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let asset = poll_until_settled(&state, &created).await;
    assert_eq!(asset["status"], "COMPLETE", "{asset}");

    let glb = std::fs::read(tileset_dir(&state, &created).await.join("tiles/0.glb")).unwrap();
    let length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let document: Value = serde_json::from_slice(&glb[20..20 + length]).unwrap();
    let mut layers: Vec<&str> = document["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["name"].as_str().unwrap())
        .collect();
    layers.sort();
    assert_eq!(layers, ["stop", "stops 7", "stops 8"]);
}

#[tokio::test]
async fn ascii_grids_and_floating_point_rasters_merge_into_one_terrain_and_one_image() {
    let state = test_state().await;
    let samples: Vec<u8> = (0..9u8).flat_map(|_| 100f32.to_le_bytes()).collect();
    let header = |west: &str| {
        format!(
            "ncols 3\nnrows 3\nxllcorner {west}\nyllcorner 47\ncellsize 0.01\nNODATA_value -9999\n"
        )
    };
    let prj = b"Projection GEOGRAPHIC\nDatum WGS84\nUnits DD\n".to_vec();
    let grid = format!(
        "{}100.0 100 100\n100 100 100\n100 100 100\n",
        header("7.03")
    );
    let files = [
        ("west.flt", samples),
        (
            "west.hdr",
            format!("{}byteorder LSBFIRST\n", header("7")).into_bytes(),
        ),
        ("west.prj", prj.clone()),
        ("east.asc", grid.into_bytes()),
        ("east.prj", prj),
    ];
    for (ion_type, source_type) in [("TERRAIN", "RASTER_TERRAIN"), ("IMAGERY", "RASTER_IMAGERY")] {
        let created = created(&state, ion_type, source_type).await;
        for (name, bytes) in &files {
            let (status, _) = put_file(&state, &created, name, bytes).await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = upload_complete(&state, &created).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let asset = poll_until_settled(&state, &created).await;
        let jobs = state
            .db
            .list_jobs_for_asset(created_asset_id(&created))
            .await
            .unwrap();
        assert_eq!(asset["status"], "COMPLETE", "{:?}", jobs[0].error);
        let bounds: Vec<f64> = match ion_type {
            "TERRAIN" => {
                let bundle = tileset_dir(&state, &created).await;
                let layer: Value =
                    serde_json::from_slice(&std::fs::read(bundle.join("layer.json")).unwrap())
                        .unwrap();
                serde_json::from_value(layer["bounds"].clone()).unwrap()
            }
            _ => {
                let manifest = asset_dir(&state, &created).join("imagery/manifest.json");
                let manifest: Value =
                    serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
                serde_json::from_value(manifest["bounds_degrees"].clone()).unwrap()
            }
        };
        // a terrain ends at its outer samples, half a cell inside
        assert!((bounds[0] - 7.0).abs() < 0.006, "{bounds:?}");
        assert!((bounds[2] - 7.06).abs() < 0.006, "{bounds:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn merged_dems_have_normals_that_match_across_tiles_and_a_water_mask() {
    use tiletopia_server::global_terrain::{GlobalTerrain, GlobalTerrainSettings};

    // no copernicus cell answers here, which copernicus documents as ocean
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await.unwrap() });
    let cache = tempfile::tempdir().unwrap();
    let state = common::test_state_with_global_terrain(GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some(base.clone()),
        geoid_url: Some(format!("{base}/geoid.tif")),
        coarse_url: None,
        cache_dir: Some(cache.path().to_path_buf()),
        cache_bytes: 1 << 20,
        ion_asset_id: None,
        bathymetry_ion_asset_id: None,
    }))
    .await;
    Arc::clone(&state.job_queue).start().await;

    let rough = |seed: u32| -> Vec<u8> {
        let west = RASTER_WEST + f64::from(seed) * f64::from(RASTER_SIDE) * RASTER_PIXEL_METRES;
        let heights: Vec<f32> = (0..RASTER_SIDE * RASTER_SIDE)
            .map(|index| ((index + seed) * 7919 % 97) as f32)
            .collect();
        utm_raster::<tiff::encoder::colortype::Gray32Float>(west, &heights)
    };
    let created = completed_merge(
        &state,
        "TERRAIN",
        "RASTER_TERRAIN",
        &[("west.tif", rough(0)), ("east.tif", rough(1))],
    )
    .await;

    let bundle = tileset_dir(&state, &created).await;
    let layer: Value =
        serde_json::from_slice(&std::fs::read(bundle.join("layer.json")).unwrap()).unwrap();
    assert_eq!(
        layer["extensions"],
        serde_json::json!(["octvertexnormals", "watermask"])
    );

    let edge = |tile: &common::DecodedTile, across: &[u16], at: u16, along: &[u16]| {
        let normals = tile.octahedral_normals.as_ref().unwrap();
        let mut edge: Vec<(u16, [u8; 2])> = (0..normals.len())
            .filter(|&vertex| across[vertex] == at)
            .map(|vertex| (along[vertex], normals[vertex]))
            .collect();
        edge.sort();
        edge
    };
    let mut shared_edges = 0;
    let mut bent_edges = 0;
    for level in 7..=layer["maxzoom"].as_u64().unwrap() {
        let read = |x: u64, y: u64| {
            std::fs::read(bundle.join(format!("{level}/{x}/{y}.terrain")))
                .ok()
                .map(|bytes| common::decode_tile(&bytes))
        };
        for range in layer["available"][level as usize].as_array().unwrap() {
            let bound = |name: &str| range[name].as_u64().unwrap();
            for x in bound("startX")..=bound("endX") {
                for y in bound("startY")..=bound("endY") {
                    let tile = read(x, y).unwrap();
                    assert_eq!(tile.water_mask.as_deref(), Some(&[255][..]));
                    let sides = [
                        read(x + 1, y).map(|east| {
                            (
                                edge(&tile, &tile.u, 32767, &tile.v),
                                edge(&east, &east.u, 0, &east.v),
                            )
                        }),
                        read(x, y + 1).map(|north| {
                            (
                                edge(&tile, &tile.v, 32767, &tile.u),
                                edge(&north, &north.v, 0, &north.u),
                            )
                        }),
                    ];
                    for (here, there) in sides.into_iter().flatten() {
                        assert_eq!(here, there, "{level}/{x}/{y}");
                        shared_edges += 1;
                        let distinct: std::collections::HashSet<[u8; 2]> =
                            here.into_iter().map(|(_, normal)| normal).collect();
                        bent_edges += usize::from(distinct.len() > 5);
                    }
                }
            }
        }
    }
    assert!(
        shared_edges > 10 && bent_edges > 5,
        "{shared_edges} shared edges, {bent_edges} over rough ground"
    );
}

#[tokio::test]
async fn merged_imagery_tiled_again_is_drawn_from_its_new_files() {
    let state = test_state().await;
    let of_one_colour = |west: f64, colour: [u8; 3]| {
        let samples = colour.repeat((RASTER_SIDE * RASTER_SIDE) as usize);
        utm_raster::<tiff::encoder::colortype::RGB8>(west, &samples)
    };
    let east = RASTER_WEST + f64::from(RASTER_SIDE) * RASTER_PIXEL_METRES;
    let created = completed_merge(
        &state,
        "IMAGERY",
        "RASTER_IMAGERY",
        &[
            ("west.tif", of_one_colour(RASTER_WEST, [200, 0, 0])),
            ("east.tif", of_one_colour(east, [0, 200, 0])),
        ],
    )
    .await;
    let id = created_asset_id(&created);
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(asset_dir(&state, &created).join("imagery/manifest.json")).unwrap(),
    )
    .unwrap();
    let bounds: Vec<f64> = serde_json::from_value(manifest["bounds_degrees"].clone()).unwrap();
    let (longitude, latitude) = (
        bounds[0] + (bounds[2] - bounds[0]) / 4.0,
        (bounds[1] + bounds[3]) / 2.0,
    );
    let zoom = 14;
    let world = f64::from(1u32 << zoom) * 256.0;
    let column = (longitude + 180.0) / 360.0 * world;
    let row = (1.0 - latitude.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * world;
    let west_pixel = async || {
        let uri = format!(
            "/api/v1/assets/{id}/imagery/{zoom}/{}/{}.png",
            (column / 256.0) as u32,
            (row / 256.0) as u32
        );
        let request = Request::builder()
            .uri(uri)
            .header("authorization", format!("Bearer {}", editor()))
            .body(Body::empty())
            .unwrap();
        let (status, png) = send(&state, request).await;
        assert_eq!(status, StatusCode::OK);
        let tile = image::load_from_memory(&png).unwrap().to_rgba8();
        tile.get_pixel((column % 256.0) as u32, (row % 256.0) as u32)
            .0
    };
    assert_eq!(west_pixel().await, [200, 0, 0, 255]);

    let first_job = only_job(&state, &created).await;
    let west = asset_dir(&state, &created)
        .join(&first_job.input_path)
        .with_file_name("west.tif");
    assert!(west.is_file(), "{}", west.display());
    std::fs::write(&west, of_one_colour(RASTER_WEST, [0, 0, 200])).unwrap();
    let re_tile = Request::builder()
        .method("POST")
        .uri(format!("/api/v1/assets/{id}/tile"))
        .header("authorization", format!("Bearer {}", editor()))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, re_tile).await.0, StatusCode::ACCEPTED);
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let newest = state.db.list_jobs_for_asset(id).await.unwrap().remove(0);
        if newest.status == JobStatus::Done {
            assert_ne!(newest.id, first_job.id);
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", newest.error);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    worker.abort();

    assert_eq!(west_pixel().await, [0, 0, 200, 255]);
}

#[tokio::test]
async fn models_and_splats_stand_at_the_height_of_their_position() {
    let state = test_state().await;
    let expected =
        tiletopia_core::spatial::geodetic_to_ecef(43.7f64.to_radians(), 7.4f64.to_radians(), 812.5);
    for (source_type, file, contents) in [
        ("3D_MODEL", "statue.obj", TRIANGLE_OBJ.as_bytes().to_vec()),
        ("3D_CAPTURE", "statue.obj", TRIANGLE_OBJ.as_bytes().to_vec()),
        ("BIM_CAD", "statue.obj", TRIANGLE_OBJ.as_bytes().to_vec()),
        (
            "CITYGML",
            "house.gml",
            city_gml("", "0 0 0", "").into_bytes(),
        ),
        ("POINT_CLOUD", "capture.ply", splat_ply()),
    ] {
        let created = placed_upload(
            &state,
            json!({ "sourceType": source_type, "position": [7.4, 43.7, 812.5] }),
            (file, &contents),
        )
        .await;
        let transform = root_transform(&state, &created).await;
        for (found, expected) in transform[12..15].iter().zip(expected) {
            assert!(
                (found - expected).abs() < 1e-6,
                "{source_type}: {transform:?}"
            );
        }
    }
}

const TRIANGLE_OBJ: &str = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";

// a building 10 metres high with its floor, whose corner is at the given place
fn city_gml(srs_name: &str, corner: &str, ring_attributes: &str) -> String {
    let corner: Vec<f64> = corner
        .split(' ')
        .map(|number| number.parse().unwrap())
        .collect();
    let surface = |height: f64| {
        let ring: Vec<String> = [
            (0.0, 0.0),
            (0.0, 20.0),
            (20.0, 20.0),
            (20.0, 0.0),
            (0.0, 0.0),
        ]
        .iter()
        .map(|(east, north)| {
            format!(
                "{} {} {}",
                corner[0] + east,
                corner[1] + north,
                corner[2] + height
            )
        })
        .collect();
        format!(
            "<gml:Polygon><gml:exterior><gml:LinearRing {ring_attributes}><gml:posList>{}</gml:posList></gml:LinearRing></gml:exterior></gml:Polygon>",
            ring.join(" ")
        )
    };
    format!(
        "<CityModel xmlns:gml=\"http://www.opengis.net/gml\"><gml:boundedBy><gml:Envelope {srs_name}></gml:Envelope></gml:boundedBy><cityObjectMember><Building><boundedBy><GroundSurface><lod2MultiSurface>{}</lod2MultiSurface></GroundSurface></boundedBy><boundedBy><RoofSurface><lod2MultiSurface>{}</lod2MultiSurface></RoofSurface></boundedBy></Building></cityObjectMember></CityModel>",
        surface(0.0),
        surface(10.0)
    )
}

fn layer_of(bundle: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(bundle.join("layer.json")).unwrap()).unwrap()
}

// the heights of the vertices of the deepest tile around a place in EPSG:32632, half a sample to each side
fn terrain_heights_near(bundle: &std::path::Path, x: f64, y: f64) -> Vec<f64> {
    use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};
    use tiletopia_terrain::global_dem::TerrainTileCoord;

    let to_utm = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(32632));
    let place = Transformer::new(CrsDef::Epsg(32632), CrsDef::Epsg(4326))
        .transform(Coord3D { x, y, z: 0.0 })
        .unwrap();
    let (coord, tile) = (0..=layer_of(bundle)["maxzoom"].as_u64().unwrap() as u32)
        .rev()
        .find_map(|level| {
            let coord = TerrainTileCoord::tiles_in_bounds(
                level,
                [place.x, place.y, place.x + 1e-9, place.y + 1e-9],
            )
            .remove(0);
            let path = bundle.join(format!("{level}/{}/{}.terrain", coord.x, coord.y));
            Some((coord, std::fs::read(path).ok()?))
        })
        .unwrap();
    let near: Vec<f64> = common::decode_tile(&tile)
        .vertices(&coord)
        .into_iter()
        .filter(|&[longitude, latitude, _]| {
            let vertex = to_utm
                .transform(Coord3D {
                    x: longitude,
                    y: latitude,
                    z: 0.0,
                })
                .unwrap();
            (vertex.x - x).abs() < 6.0 && (vertex.y - y).abs() < 6.0
        })
        .map(|[_, _, height]| height)
        .collect();
    assert!(!near.is_empty(), "{x}, {y}");
    near
}

const BASE_HEIGHT_METRES: f32 = 750.0;

async fn flat_base_terrain(state: &Arc<AppState>) -> Value {
    let flat = vec![BASE_HEIGHT_METRES; (RASTER_SIDE * RASTER_SIDE) as usize];
    placed_upload(
        state,
        json!({ "sourceType": "RASTER_TERRAIN" }),
        (
            "base.tif",
            &utm_raster::<tiff::encoder::colortype::Gray32Float>(RASTER_WEST, &flat),
        ),
    )
    .await
}

#[tokio::test]
async fn a_dem_in_feet_on_a_base_terrain_covers_it_and_shows_it_in_voids_and_outside() {
    const FEET: f32 = 1000.0;
    const METRES_PER_FOOT: f64 = 0.3048;
    let state = test_state().await;
    let base = flat_base_terrain(&state).await;
    let base_id = base["assetMetadata"]["id"].as_i64().unwrap();
    // the void is 20 samples wide in the half that lies on the base
    let samples: Vec<f32> = (0..RASTER_SIDE * RASTER_SIDE)
        .map(|index| {
            let (row, column) = (index / RASTER_SIDE, index % RASTER_SIDE);
            let is_void = (22..42).contains(&row) && (4..24).contains(&column);
            if is_void { f32::NAN } else { FEET }
        })
        .collect();
    let west = RASTER_WEST + 320.0;
    let dem = utm_raster::<tiff::encoder::colortype::Gray32Float>(west, &samples);

    let created = placed_upload(
        &state,
        json!({
            "sourceType": "RASTER_TERRAIN",
            "baseTerrainId": base_id,
            "toMeters": METRES_PER_FOOT,
            "waterMask": false,
        }),
        ("feet.tif", &dem),
    )
    .await;

    let bundle = tileset_dir(&state, &created).await;
    let covered = f64::from(FEET) * METRES_PER_FOOT;
    let below = f64::from(BASE_HEIGHT_METRES);
    for (x, y, expected) in [
        (west + 500.0, RASTER_NORTH - 100.0, covered),
        (west + 145.0, RASTER_NORTH - 325.0, below),
        (RASTER_WEST + 150.0, RASTER_NORTH - 325.0, below),
        (west + 900.0, RASTER_NORTH - 325.0, 0.0),
    ] {
        for height in terrain_heights_near(&bundle, x, y) {
            assert!(
                (height - expected).abs() < 0.1,
                "{height} is not {expected}"
            );
        }
    }
    let layer = layer_of(&bundle);
    assert_eq!(layer["bounds"], json!([-180.0, -90.0, 180.0, 90.0]));
    assert_eq!(layer["extensions"], json!(["octvertexnormals"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn each_dem_of_a_merge_on_a_base_terrain_keeps_to_its_own_vertical_crs() {
    const EGM96_HEIGHT: u16 = 5773;
    let state = common::test_state_with_a_flat_geoid().await;
    let base = flat_base_terrain(&state).await;
    let base_id = base["assetMetadata"]["id"].as_i64().unwrap();
    let width = f64::from(RASTER_SIDE) * RASTER_PIXEL_METRES;
    // the first quarter of the base stays uncovered
    let middle = RASTER_WEST + width / 4.0;
    let ellipsoidal = vec![200f32; (RASTER_SIDE * RASTER_SIDE) as usize];
    let files = [
        ("egm96.tif", flat_dem_above(EGM96_HEIGHT, middle, 100.0)),
        (
            "ellipsoidal.tif",
            utm_raster::<tiff::encoder::colortype::Gray32Float>(middle + width, &ellipsoidal),
        ),
    ];
    let geoid = common::GEOID_METRES;
    for (height_reference, expected_middle, expected_east) in [
        (None, 100.0 + geoid, 200.0),
        (Some("WGS84"), 100.0, 200.0),
        (Some("MEAN_SEA_LEVEL"), 100.0 + geoid, 200.0 + geoid),
    ] {
        let mut options = json!({ "sourceType": "RASTER_TERRAIN", "baseTerrainId": base_id });
        if let Some(height_reference) = height_reference {
            options["heightReference"] = json!(height_reference);
        }
        let request = json!({ "name": "merge", "type": "TERRAIN", "options": options });
        let (status, created) = create(&state, request).await;
        assert_eq!(status, StatusCode::OK, "{created}");
        for (name, contents) in &files {
            let (status, _) = put_file(&state, &created, name, contents).await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = upload_complete(&state, &created).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let settled = poll_until_settled(&state, &created).await;
        assert_eq!(settled["status"], "COMPLETE", "{settled}");

        let bundle = tileset_dir(&state, &created).await;
        for (x, expected) in [
            (RASTER_WEST + 80.0, f64::from(BASE_HEIGHT_METRES)),
            (middle + width / 2.0, expected_middle),
            (middle + width * 1.5, expected_east),
        ] {
            for height in terrain_heights_near(&bundle, x, RASTER_NORTH - 325.0) {
                assert!(
                    (height - expected).abs() < 0.1,
                    "{height} is not {expected} with {height_reference:?}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dem_in_navd88_feet_fails_without_a_grid_and_tiles_with_a_height_reference() {
    const NAVD88_HEIGHT_US_SURVEY_FEET: u16 = 6360;
    let state = common::test_state_with_a_flat_geoid().await;
    let dem = flat_dem_above(NAVD88_HEIGHT_US_SURVEY_FEET, RASTER_WEST, 1000.0);

    let refused = created(&state, "TERRAIN", "RASTER_TERRAIN").await;
    assert_eq!(
        put_file(&state, &refused, "navd88.tif", &dem).await.0,
        StatusCode::OK
    );
    let (status, body) = upload_complete(&state, &refused).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let settled = poll_until_settled(&state, &refused).await;
    assert_eq!(settled["status"], "DATA_ERROR", "{settled}");
    let error = only_job(&state, &refused).await.error.unwrap();
    assert!(error.contains("NAVD88 height (ftUS)"), "{error}");

    let geoid = common::GEOID_METRES;
    for (options, expected) in [
        (json!({ "heightReference": "WGS84" }), 304.8006),
        (
            json!({ "heightReference": "MEAN_SEA_LEVEL" }),
            304.8006 + geoid,
        ),
        (
            json!({ "heightReference": "MEAN_SEA_LEVEL", "toMeters": 0.5 }),
            500.0 + geoid,
        ),
    ] {
        let mut options = options;
        options["sourceType"] = json!("RASTER_TERRAIN");
        let created = placed_upload(&state, options, ("navd88.tif", &dem)).await;
        let bundle = tileset_dir(&state, &created).await;
        for height in terrain_heights_near(&bundle, RASTER_WEST + 325.0, RASTER_NORTH - 325.0) {
            assert!(
                (height - expected).abs() < 0.1,
                "{height} is not {expected}"
            );
        }
    }
}

#[tokio::test]
async fn a_water_mask_from_the_dem_marks_its_samples_at_sea_level() {
    let state = test_state().await;
    let samples: Vec<f32> = (0..RASTER_SIDE * RASTER_SIDE)
        .map(|index| if index % RASTER_SIDE < 32 { 0.0 } else { 5.0 })
        .collect();
    let dem = utm_raster::<tiff::encoder::colortype::Gray32Float>(RASTER_WEST, &samples);
    let created = placed_upload(
        &state,
        json!({ "sourceType": "RASTER_TERRAIN", "waterMask": true }),
        ("coast.tif", &dem),
    )
    .await;

    let bundle = tileset_dir(&state, &created).await;
    let layer = layer_of(&bundle);
    assert_eq!(
        layer["extensions"],
        json!(["octvertexnormals", "watermask"])
    );
    let level = layer["maxzoom"].as_u64().unwrap();
    let mut masks = Vec::new();
    for range in layer["available"][level as usize].as_array().unwrap() {
        for x in range["startX"].as_u64().unwrap()..=range["endX"].as_u64().unwrap() {
            for y in range["startY"].as_u64().unwrap()..=range["endY"].as_u64().unwrap() {
                let tile = std::fs::read(bundle.join(format!("{level}/{x}/{y}.terrain"))).unwrap();
                masks.push(common::decode_tile(&tile).water_mask.unwrap());
            }
        }
    }
    let land: usize = masks.iter().flatten().filter(|&&texel| texel == 0).count();
    let span_metres = 180.0 / 2f64.powi(level as i32) * 111_132.0;
    let texel_metres = span_metres / 256.0;
    let texel_area = texel_metres * texel_metres * 45.15f64.to_radians().cos();
    // half of 640 by 640 metres is above sea level
    let land_area = land as f64 * texel_area;
    assert!((land_area - 204_800.0).abs() < 6_000.0, "{land_area}");
    assert!(masks.iter().flatten().any(|&texel| texel == 255));
}

#[tokio::test]
async fn a_base_terrain_the_caller_cannot_use_is_refused() {
    let state = test_state().await;
    let with_base = |ion_id: i64| {
        json!({
            "name": "dem",
            "type": "TERRAIN",
            "options": { "sourceType": "RASTER_TERRAIN", "baseTerrainId": ion_id },
        })
    };
    let base = flat_base_terrain(&state).await;
    let ion_id = base["assetMetadata"]["id"].as_i64().unwrap();
    let mut asset = state
        .db
        .get_asset(created_asset_id(&base))
        .await
        .unwrap()
        .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/assets")
        .header("content-type", "application/json")
        .header(
            "authorization",
            format!("Bearer {}", token("another-editor", "editor")),
        )
        .body(Body::from(with_base(ion_id).to_string()))
        .unwrap();
    assert_eq!(send(&state, request).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        create(&state, with_base(987_654)).await.0,
        StatusCode::NOT_FOUND
    );

    asset.asset_type = AssetType::Model;
    state.db.update_asset(&asset).await.unwrap();
    let (status, body) = create(&state, with_base(ion_id)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("no terrain"));

    for (source_type, ion_type, option, value, named) in [
        (
            "CITYGML",
            "3DTILES",
            "baseTerrainId",
            json!(ion_id),
            "clampToTerrain",
        ),
        (
            "RASTER_TERRAIN",
            "TERRAIN",
            "toMeters",
            json!(0.0),
            "toMeters",
        ),
        (
            "RASTER_TERRAIN",
            "TERRAIN",
            "heightReference",
            json!("MEAN_SEA_LEVEL"),
            "TILETOPIA_GLOBAL_TERRAIN_GEOID_URL",
        ),
        (
            "RASTER_TERRAIN",
            "TERRAIN",
            "heightReference",
            json!("NAVD88"),
            "NAVD88",
        ),
    ] {
        let mut options = json!({ "sourceType": source_type });
        options[option] = value;
        let (status, body) = create(
            &state,
            json!({ "name": "refused", "type": ion_type, "options": options }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains(named), "{message}");
    }
}

#[tokio::test]
async fn a_clamped_city_model_stands_on_its_base_terrain() {
    use tiletopia_ingest::ifc_elements::ecef_to_geodetic;

    let state = test_state().await;
    let base = flat_base_terrain(&state).await;
    let base_id = base["assetMetadata"]["id"].as_i64().unwrap();
    let corner = format!("{} {} 91", RASTER_WEST + 300.0, RASTER_NORTH - 300.0);
    let gml = city_gml("srsName=\"urn:ogc:def:crs:EPSG::32632\"", &corner, "");
    for (options, expected) in [
        (json!({}), 91.0),
        (json!({ "clampToTerrain": true }), 0.0),
        (
            json!({ "clampToTerrain": true, "baseTerrainId": base_id }),
            f64::from(BASE_HEIGHT_METRES),
        ),
    ] {
        let mut options = options;
        options["sourceType"] = json!("CITYGML");
        options["geometryCompression"] = json!("NONE");
        let created = placed_upload(&state, options, ("house.gml", gml.as_bytes())).await;

        let transform = root_transform(&state, &created).await;
        let tile =
            std::fs::read(tileset_dir(&state, &created).await.join("tiles/root.glb")).unwrap();
        let heights: Vec<f64> = local_positions(&tile)
            .into_iter()
            .map(|[x, y, z]| {
                ecef_to_geodetic([0, 1, 2].map(|row| {
                    transform[row] * x
                        + transform[row + 4] * y
                        + transform[row + 8] * z
                        + transform[row + 12]
                }))
                .2
            })
            .collect();
        let lowest = heights.iter().copied().fold(f64::INFINITY, f64::min);
        let highest = heights.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            (lowest - expected).abs() < 0.05,
            "{lowest} is not {expected}"
        );
        assert!((highest - lowest - 10.0).abs() < 0.01, "{highest} {lowest}");
    }
}

#[cfg(target_os = "linux")]
async fn json_answer(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, Value) {
    let (status, body) = send(state, request).await;
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[cfg(target_os = "linux")]
struct HeldTiles(Vec<std::fs::File>);

#[cfg(target_os = "linux")]
impl HeldTiles {
    fn below(bundle: &std::path::Path) -> Self {
        // linux sends SIGIO when a leased file is opened, and that ends a process that does not ignore it
        unsafe { libc::signal(libc::SIGIO, libc::SIG_IGN) };
        let tiles: Vec<std::fs::File> = files_of(bundle)
            .iter()
            .filter(|(name, _)| name.extension().is_some_and(|name| name == "terrain"))
            .map(|(name, _)| std::fs::File::open(bundle.join(name)).unwrap())
            .collect();
        for tile in &tiles {
            set_lease(tile, libc::F_WRLCK).unwrap();
        }
        assert!(!tiles.is_empty(), "{} has no tiles", bundle.display());
        Self(tiles)
    }

    async fn wait_for_a_read(&self) {
        use std::os::fd::AsRawFd;

        let deadline = Instant::now() + Duration::from_secs(30);
        // F_GETLEASE answers another type than F_WRLCK while an open waits for the lease
        while self
            .0
            .iter()
            .all(|tile| unsafe { libc::fcntl(tile.as_raw_fd(), libc::F_GETLEASE) } == libc::F_WRLCK)
        {
            assert!(Instant::now() < deadline, "no base terrain tile was read");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for HeldTiles {
    fn drop(&mut self) {
        for tile in &self.0 {
            // linux ends a lease itself after lease-break-time, 45 seconds by default
            let _ = set_lease(tile, libc::F_UNLCK);
        }
    }
}

#[cfg(target_os = "linux")]
fn set_lease(tile: &std::fs::File, kind: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;

    match unsafe { libc::fcntl(tile.as_raw_fd(), libc::F_SETLEASE, kind) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn files_of(directory: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            let entries = std::fs::read_dir(&path).unwrap();
            pending.extend(entries.map(|entry| entry.unwrap().path()));
        } else {
            let name = path.strip_prefix(directory).unwrap().to_path_buf();
            files.push((name, std::fs::read(path).unwrap()));
        }
    }
    files
}

#[cfg(target_os = "linux")]
async fn let_every_job_end(state: &AppState) {
    // placed_upload stops the worker, which can be before it ends its job
    state.job_queue.recover_interrupted_jobs().await.unwrap();
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !state.db.queued_jobs().await.unwrap().is_empty()
        || !state.db.running_jobs().await.unwrap().is_empty()
    {
        assert!(Instant::now() < deadline, "a job did not end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    worker.abort();
    let _ = worker.await;
    state.job_queue.recover_interrupted_jobs().await.unwrap();
}

#[cfg(target_os = "linux")]
async fn sweep_tilings(state: &AppState) {
    // every delete sweeps
    tiletopia_server::model_versions::delete_asset(&state.db, &state.data_dir, Uuid::new_v4())
        .await
        .unwrap();
}

#[cfg(target_os = "linux")]
fn model_on(base: &Value) -> (Value, String) {
    let corner = format!("{} {} 91", RASTER_WEST + 300.0, RASTER_NORTH - 300.0);
    let options = json!({
        "sourceType": "CITYGML",
        "geometryCompression": "NONE",
        "clampToTerrain": true,
        "baseTerrainId": base["assetMetadata"]["id"],
    });
    let gml = city_gml("srsName=\"urn:ogc:def:crs:EPSG::32632\"", &corner, "");
    (options, gml)
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_job_reads_the_base_terrain_it_started_with_to_its_end() {
    let state = test_state().await;
    let base = flat_base_terrain(&state).await;
    let (options, gml) = model_on(&base);
    let expected = placed_upload(&state, options.clone(), ("a.gml", gml.as_bytes())).await;
    let_every_job_end(&state).await;
    let expected = root_transform(&state, &expected).await;
    let started_with = tileset_dir(&state, &base).await;
    let held = HeldTiles::below(&started_with);
    let job = {
        let state = Arc::clone(&state);
        tokio::spawn(
            async move { placed_upload(&state, options, ("house.gml", gml.as_bytes())).await },
        )
    };
    held.wait_for_a_read().await;

    common::seed_live_tiling(&state, created_asset_id(&base)).await;
    sweep_tilings(&state).await;
    assert!(started_with.join("layer.json").exists());
    drop(held);

    let created = job.await.unwrap();
    assert_eq!(root_transform(&state, &created).await, expected);
    let_every_job_end(&state).await;
    assert!(!started_with.exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_clip_on_a_base_terrain_that_is_tiled_again_meanwhile_fails() {
    let state = test_state().await;
    let base = flat_base_terrain(&state).await;
    let (options, gml) = model_on(&base);
    let created = placed_upload(&state, options, ("house.gml", gml.as_bytes())).await;
    let_every_job_end(&state).await;
    let ion_id = &created["assetMetadata"]["id"];
    let [west, south, east, north] = [9.0f64, 45.0, 9.1, 45.2].map(f64::to_radians);
    let clip = json!({
        "name": "clip",
        "assetIds": [ion_id],
        "type": "CLIP_LATITUDE_LONGITUDE_RECTANGLE",
        "format": "TILESET",
        "clipRegion": [west, south, east, north],
    });
    for (uri, body, error_of_the_copy) in [
        (
            "/v1/archives",
            clip,
            "SELECT error FROM ion_archives WHERE error IS NOT NULL",
        ),
        (
            "/v1/assets/clipping-polygon",
            json!({ "assetId": ion_id }),
            "SELECT error FROM jobs WHERE output_format = 'geojson' AND error IS NOT NULL",
        ),
    ] {
        let read_first = tileset_dir(&state, &base).await;
        let files = files_of(&read_first);
        let held = HeldTiles::below(&read_first);
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {}", editor()))
            .body(Body::from(body.to_string()))
            .unwrap();
        let (status, answer) = json_answer(&state, request).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        held.wait_for_a_read().await;

        let next = common::seed_live_tiling(&state, created_asset_id(&base)).await;
        for (name, contents) in files {
            let path = next.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        sweep_tilings(&state).await;
        assert!(!read_first.exists());
        drop(held);

        let deadline = Instant::now() + Duration::from_secs(60);
        let error: String = loop {
            let error = sqlx::query_scalar(error_of_the_copy)
                .fetch_optional(&state.db.pool)
                .await;
            if let Some(error) = error.unwrap() {
                break error;
            }
            assert!(Instant::now() < deadline, "{uri} ended with no error");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(error.contains("tiled again"), "{uri}: {error}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_re_tile_leaves_the_old_terrain_served() {
    let state = test_state().await;
    let base = flat_base_terrain(&state).await;
    let heights = vec![1000.0; (RASTER_SIDE * RASTER_SIDE) as usize];
    let dem = utm_raster::<tiff::encoder::colortype::Gray32Float>(RASTER_WEST + 320.0, &heights);
    let options = json!({
        "sourceType": "RASTER_TERRAIN",
        "baseTerrainId": base["assetMetadata"]["id"],
    });
    let created = placed_upload(&state, options, ("top.tif", &dem)).await;
    let asset_id = created_asset_id(&created);
    let live = tileset_dir(&state, &created).await;
    let held = HeldTiles::below(&tileset_dir(&state, &base).await);
    let request = |method: &str, uri: String| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {}", editor()))
            .body(Body::empty())
            .unwrap()
    };
    let re_tile = request("POST", format!("/api/v1/assets/{asset_id}/tile"));
    let (status, job) = json_answer(&state, re_tile).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{job}");
    let _worker = Arc::clone(&state.job_queue).start().await;
    held.wait_for_a_read().await;

    let cancel = request(
        "POST",
        format!("/api/v1/jobs/{}/cancel", job["id"].as_str().unwrap()),
    );
    assert_eq!(json_answer(&state, cancel).await.0, StatusCode::ACCEPTED);
    drop(held);

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let job = state
            .db
            .list_jobs_for_asset(asset_id)
            .await
            .unwrap()
            .remove(0);
        if job.status == JobStatus::Cancelled {
            break;
        }
        assert_eq!(job.status, JobStatus::Running, "{:?}", job.error);
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(tileset_dir(&state, &created).await, live);
    let layer = request(
        "GET",
        format!("/api/v1/terrain/bundles/{asset_id}/layer.json"),
    );
    let (status, layer) = json_answer(&state, layer).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(layer["format"], "quantized-mesh-1.0");
}

// z up positions of an uncompressed tile in the frame of its tileset
fn local_positions(glb: &[u8]) -> Vec<[f64; 3]> {
    let glb = gltf::Glb::from_slice(glb).unwrap();
    let document: Value = serde_json::from_slice(&glb.json).unwrap();
    let bin = glb.bin.unwrap();
    let accessor = document["meshes"][0]["primitives"][0]["attributes"]["POSITION"]
        .as_u64()
        .unwrap() as usize;
    let view = document["accessors"][accessor]["bufferView"]
        .as_u64()
        .unwrap() as usize;
    let view = &document["bufferViews"][view];
    let start = view["byteOffset"].as_u64().unwrap() as usize;
    let end = start + view["byteLength"].as_u64().unwrap() as usize;
    let translation = &document["nodes"][0]["translation"];
    let moved = |axis: usize| translation[axis].as_f64().unwrap_or(0.0);
    bin[start..end]
        .as_chunks::<12>()
        .0
        .iter()
        .map(|bytes| {
            let [x, y, z] = [0, 4, 8]
                .map(|at| f64::from(f32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())));
            let [x, y, z] = [x + moved(0), y + moved(1), z + moved(2)];
            [x, -z, y]
        })
        .collect()
}

#[tokio::test]
async fn an_input_crs_places_a_model_by_code_wkt_or_proj_string() {
    let state = test_state().await;
    let wkt = r#"PROJCS["UTM 32N",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1]]"#;
    // an OBJ is y up, so its northing is minus z
    let obj = "v 500000 20 -5000000\nv 500001 20 -5000000\nv 500000 20 -5000001\nf 1 2 3\n";
    let mut transforms = Vec::new();
    for crs in [
        "EPSG:32632",
        wkt,
        "+proj=utm +zone=32 +datum=WGS84 +units=m",
    ] {
        let created = placed_upload(
            &state,
            json!({ "sourceType": "BIM_CAD", "inputCrs": crs }),
            ("site.obj", obj.as_bytes()),
        )
        .await;
        transforms.push(root_transform(&state, &created).await);
    }
    let expected = tiletopia_core::crs::Transformer::new(
        tiletopia_core::crs::CrsDef::Epsg(32632),
        tiletopia_core::crs::CrsDef::Epsg(4978),
    )
    .transform(tiletopia_core::crs::Coord3D {
        x: 500_000.5,
        y: 5_000_000.5,
        z: 20.0,
    })
    .unwrap();
    for transform in &transforms {
        for (found, expected) in transform[12..15]
            .iter()
            .zip([expected.x, expected.y, expected.z])
        {
            assert!((found - expected).abs() < 1e-3, "{transform:?}");
        }
    }

    let (status, body) = create(
        &state,
        json!({
            "name": "refused",
            "type": "3DTILES",
            "options": { "sourceType": "BIM_CAD", "inputCrs": "the site grid" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["message"].as_str().unwrap();
    assert!(message.contains("the site grid"), "{message}");
}
