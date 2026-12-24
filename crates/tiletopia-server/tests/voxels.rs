mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, token};
use netcdf_reader::NcAttrValue;
use netcdf_writer::{NcFileBuilder, NcWriteOptions};
use serde_json::Value;
use tiletopia_server::db::JobStatus;
use tiletopia_server::{AppState, router};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "voxel-owner";
const BOUNDARY: &str = "voxeltestboundary";

// two times of 2 heights by 2 latitudes by 2 longitudes, numbered from 0
fn atmosphere(vertical_units: &str) -> Vec<u8> {
    let mut builder = NcFileBuilder::new();
    let axes = [
        ("time", "hours since 2020-01-01", [6.0, 12.0]),
        ("height", vertical_units, [100.0, 300.0]),
        ("lat", "degrees_north", [10.0, 11.0]),
        ("lon", "degrees_east", [20.0, 21.0]),
    ];
    let mut dimensions = Vec::new();
    for (name, units, values) in axes {
        let dimension = builder.add_dimension(name, 2).unwrap();
        let variable = builder.add_variable::<f64>(name, &[dimension]).unwrap();
        builder
            .add_variable_attribute(variable, "units", NcAttrValue::Chars(units.to_string()))
            .unwrap();
        builder.write_variable(variable, &values).unwrap();
        dimensions.push(dimension);
    }
    let numbered: Vec<f32> = (0u8..16).map(f32::from).collect();
    for name in ["temperature", "humidity"] {
        let variable = builder.add_variable::<f32>(name, &dimensions).unwrap();
        builder.write_variable(variable, &numbered).unwrap();
    }
    let mut file = Vec::new();
    builder.write(&mut file, NcWriteOptions::default()).unwrap();
    file
}

async fn upload(
    state: &Arc<AppState>,
    file: &[u8],
    fields: &[(&str, &str)],
) -> (StatusCode, Vec<u8>) {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"air.nc\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let request = Request::post("/api/v1/assets")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap();
    send(state, request).await
}

async fn send(state: &Arc<AppState>, mut request: Request<Body>) -> (StatusCode, Vec<u8>) {
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", token(OWNER, "editor"))
            .parse()
            .unwrap(),
    );
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn get(state: &Arc<AppState>, uri: String) -> Vec<u8> {
    let request = Request::get(&uri).body(Body::empty()).unwrap();
    let (status, body) = send(state, request).await;
    assert_eq!(status, StatusCode::OK, "{uri}");
    body
}

#[tokio::test]
async fn a_netcdf_upload_is_served_as_the_voxels_of_the_chosen_step_and_variable() {
    let state = test_state().await;
    let (status, answer) = upload(
        &state,
        &atmosphere("m"),
        &[("time_step", "1"), ("voxel_variables", "humidity")],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&answer)
    );
    let uploaded: Value = serde_json::from_slice(&answer).unwrap();
    assert_eq!(uploaded["asset_type"], "voxels");
    let id = Uuid::parse_str(uploaded["id"].as_str().unwrap()).unwrap();

    let worker = Arc::clone(&state.job_queue).start().await;
    let job = loop {
        let jobs = state.db.list_jobs_for_asset(id).await.unwrap();
        let current = jobs.into_iter().next().expect("a job for the asset");
        if matches!(current.status, JobStatus::Done | JobStatus::Failed) {
            break current;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    worker.abort();
    assert_eq!(job.status, JobStatus::Done, "error: {:?}", job.error);

    let tileset: Value =
        serde_json::from_slice(&get(&state, format!("/api/v1/assets/{id}/tileset.json")).await)
            .unwrap();
    assert_eq!(
        tileset["metadata"]["properties"]["time"],
        "12 hours since 2020-01-01"
    );
    let properties = tileset["schema"]["classes"]["voxel"]["properties"]
        .as_object()
        .unwrap();
    assert_eq!(properties.keys().collect::<Vec<_>>(), ["humidity"]);
    let range = &tileset["statistics"]["classes"]["voxel"]["properties"]["humidity"];
    assert_eq!((&range["min"], &range["max"]), (&8.0.into(), &15.0.into()));

    let subtree = get(&state, format!("/api/v1/assets/{id}/tiles/0-0-0-0.subtree")).await;
    assert_eq!(&subtree[..4], b"subt");
    let tile = get(&state, format!("/api/v1/assets/{id}/tiles/0-0-0-0.glb")).await;
    let samples = &tile[tile.len() - 4 * 8..];
    let sample = |[x, y, z]: [usize; 3]| {
        let start = 4 * ((z * 2 + y) * 2 + x);
        f32::from_le_bytes(samples[start..start + 4].try_into().unwrap())
    };
    assert_eq!(sample([0, 0, 0]), 8.0);
    assert_eq!(sample([1, 0, 0]), 9.0);
    assert_eq!(sample([0, 1, 0]), 10.0);
    assert_eq!(sample([0, 0, 1]), 12.0);

    let request = Request::post(format!("/v1/assets/{id}/archives"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"format":"ZIP"}"#))
        .unwrap();
    let (status, created) = send(&state, request).await;
    assert_eq!(status, StatusCode::OK);
    let created: Value = serde_json::from_slice(&created).unwrap();
    let archive_uri = format!("/v1/archives/{}", created["id"]);
    loop {
        let archive: Value =
            serde_json::from_slice(&get(&state, archive_uri.clone()).await).unwrap();
        if archive["status"] == "COMPLETE" {
            break;
        }
        assert_ne!(archive["status"], "ERROR", "{archive}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let zip = get(&state, format!("{archive_uri}/download")).await;
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
    for (name, served) in [
        ("tiles/0-0-0-0.subtree", &subtree),
        ("tiles/0-0-0-0.glb", &tile),
    ] {
        let mut entry = zip.by_name(name).unwrap();
        let mut stored = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut stored).unwrap();
        assert_eq!(&stored, served, "{name}");
    }
    assert!(zip.by_name("tileset.json").is_ok());
}

#[tokio::test]
async fn a_netcdf_that_cannot_be_voxels_is_refused_and_leaves_no_asset() {
    let state = test_state().await;
    for (file, fields, reason) in [
        (atmosphere("1"), vec![], "has no vertical axis"),
        (
            atmosphere("hPa"),
            vec![],
            "no geopotential or geopotential height",
        ),
        (
            atmosphere("m"),
            vec![("time_step", "2")],
            "has 2 time steps",
        ),
        (
            atmosphere("m"),
            vec![("voxel_variables", "salt")],
            "no variable salt",
        ),
        (
            atmosphere("m"),
            vec![("crs", "EPSG:32632")],
            "crs, longitude and latitude do not apply",
        ),
        (b"CDF\x01 cut off".to_vec(), vec![], "air.nc: "),
    ] {
        let (status, answer) = upload(&state, &file, &fields).await;
        let answer = String::from_utf8(answer).unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert!(answer.contains(reason), "{answer}");
    }
    assert!(state.db.list_assets().await.unwrap().is_empty());
}
