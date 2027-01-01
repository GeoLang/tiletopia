mod common;

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use common::{test_state, token};
use serde_json::{Value, json};
use tiletopia_core::spatial::geodetic_to_ecef;
use tiletopia_server::db::JobStatus;
use tiletopia_server::{AppState, router};
use tower::ServiceExt;

const OWNER: &str = "archive-owner";
const LONGITUDE: f64 = 7.5;
const LATITUDE: f64 = 46.9;

// a flat square of 100 metres a side, 5 metres up, in the y-up axes of an OBJ
const PLATE_OBJ: &str = "v -50 5 50\nv 50 5 50\nv 50 5 -50\nv -50 5 -50\nf 1 2 3\nf 1 3 4\n";

const SECRET: &str = "a-secret-key-that-stays-in-memory";

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

async fn answer_of(state: &Arc<AppState>, request: Request<Body>) -> Answer {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        headers,
        body: body.to_vec(),
    }
}

async fn call(
    state: &Arc<AppState>,
    subject: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header(
            "authorization",
            format!("Bearer {}", token(subject, "editor")),
        )
        .body(body.map_or(Body::empty(), |body| Body::from(body.to_string())))
        .unwrap();
    answer_of(state, request).await
}

async fn settled(state: &Arc<AppState>, uri: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let current = call(state, OWNER, "GET", uri, None).await.json();
        let is_settled = matches!(
            current["status"].as_str(),
            Some("COMPLETE" | "ERROR" | "DATA_ERROR")
        );
        if is_settled || Instant::now() > deadline {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

const PLACEMENT: [(&str, &str); 2] = [("longitude", "7.5"), ("latitude", "46.9")];

async fn tiled_plate(state: &Arc<AppState>) -> i64 {
    complete_upload(state, "plate.obj", PLATE_OBJ.as_bytes(), &PLACEMENT).await
}

async fn complete_upload(
    state: &Arc<AppState>,
    file_name: &str,
    contents: &[u8],
    fields: &[(&str, &str)],
) -> i64 {
    let boundary = "archivetestboundary";
    let mut body: Vec<u8> = fields
        .iter()
        .map(|(name, value)| {
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
        })
        .collect::<String>()
        .into_bytes();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(contents);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/assets")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header(
            "authorization",
            format!("Bearer {}", token(OWNER, "editor")),
        )
        .body(Body::from(body))
        .unwrap();
    let uploaded = answer_of(state, request).await;
    assert_eq!(uploaded.status, StatusCode::CREATED);
    let worker = Arc::clone(&state.job_queue).start().await;
    let id = uploaded.json()["id"].as_str().unwrap().to_string();
    let asset = settled(state, &format!("/v1/assets/{id}")).await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    // tokio can stop an aborted worker before its tiling is settled
    state.job_queue.recover_interrupted_jobs().await.unwrap();
    assert_eq!(asset["status"], "COMPLETE", "{asset}");
    assert_eq!(asset["archivable"], true);
    asset["id"].as_i64().unwrap()
}

fn zip_entries(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    (0..archive.len())
        .map(|index| {
            let mut entry = archive.by_index(index).unwrap();
            let mut contents = Vec::new();
            entry.read_to_end(&mut contents).unwrap();
            (entry.name().unwrap().to_string(), contents)
        })
        .collect()
}

// metres from the plate's centre, turned into degrees over the wgs84 radii at its latitude
fn degrees_at(east: f64, north: f64) -> [f64; 2] {
    let latitude = LATITUDE.to_radians();
    let metres_between = |first: [f64; 3], second: [f64; 3]| {
        (0..3)
            .map(|axis| (first[axis] - second[axis]).powi(2))
            .sum::<f64>()
            .sqrt()
    };
    let step = 1e-5f64;
    let centre = geodetic_to_ecef(latitude, 0.0, 5.0);
    let metres_east = metres_between(centre, geodetic_to_ecef(latitude, step, 5.0)) / step;
    let metres_north = metres_between(centre, geodetic_to_ecef(latitude + step, 0.0, 5.0)) / step;
    [
        LONGITUDE + (east / metres_east).to_degrees(),
        LATITUDE + (north / metres_north).to_degrees(),
    ]
}

fn glb_surface_area(bytes: &[u8]) -> f64 {
    let gltf = gltf::Gltf::from_slice(bytes).unwrap();
    let blob = gltf.blob.as_deref().unwrap();
    let mut area = 0.0;
    for mesh in gltf.meshes() {
        for primitive in mesh.primitives() {
            let reader = primitive.reader(|_| Some(blob));
            let positions: Vec<[f32; 3]> = reader.read_positions().unwrap().collect();
            let indices: Vec<u32> = reader.read_indices().unwrap().into_u32().collect();
            for triangle in indices.as_chunks::<3>().0 {
                let [first, second, third] =
                    [0, 1, 2].map(|corner| positions[triangle[corner] as usize].map(f64::from));
                let along = |to: [f64; 3]| [0, 1, 2].map(|axis| to[axis] - first[axis]);
                let ([ax, ay, az], [bx, by, bz]) = (along(second), along(third));
                let cross = [ay * bz - az * by, az * bx - ax * bz, ax * by - ay * bx];
                area += cross.iter().map(|value| value * value).sum::<f64>().sqrt() / 2.0;
            }
        }
    }
    area
}

#[tokio::test]
async fn a_full_archive_is_the_tileset_and_downloads_in_ranges_for_its_owner_only() {
    let state = test_state().await;
    let asset_id = tiled_plate(&state).await;
    let created = call(
        &state,
        OWNER,
        "POST",
        "/v1/archives",
        Some(json!({ "assetIds": [asset_id], "type": "FULL", "format": "ZIP" })),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let uri = format!("/v1/archives/{}", created.json()["id"]);

    let archive = settled(&state, &uri).await;

    assert_eq!(archive["status"], "COMPLETE", "{archive}");
    let whole = call(&state, OWNER, "GET", &format!("{uri}/download"), None).await;
    assert_eq!(whole.status, StatusCode::OK);
    assert_eq!(archive["bytesArchived"], whole.body.len());
    let entries = zip_entries(&whole.body);
    assert!(entries.contains_key("tileset.json"));
    assert!(entries.keys().any(|name| name.starts_with("tiles/")));
    assert!(!entries.keys().any(|name| name.contains("plate.obj")));

    let request = Request::builder()
        .uri(format!("{uri}/download"))
        .header("range", "bytes=10-19")
        .header(
            "authorization",
            format!("Bearer {}", token(OWNER, "editor")),
        )
        .body(Body::empty())
        .unwrap();
    let part = answer_of(&state, request).await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body, whole.body[10..20]);
    assert_eq!(
        part.headers["content-range"].to_str().unwrap(),
        format!("bytes 10-19/{}", whole.body.len())
    );

    for refused in [uri.clone(), format!("{uri}/download")] {
        let answer = call(&state, "someone-else", "GET", &refused, None).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{refused}");
    }
    let of_someone_else = call(
        &state,
        "someone-else",
        "POST",
        &format!("/v1/assets/{asset_id}/archives"),
        Some(json!({ "format": "ZIP" })),
    )
    .await;
    assert_eq!(of_someone_else.status, StatusCode::NOT_FOUND);

    let deleted = call(&state, OWNER, "DELETE", &uri, None).await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let gone = call(&state, OWNER, "GET", &format!("{uri}/download"), None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn clips_hold_the_surface_inside_the_rectangle_and_inside_the_polygon() {
    let state = test_state().await;
    let asset_id = tiled_plate(&state).await;
    let [west, south] = degrees_at(-20.0, -10.0);
    let [east, north] = degrees_at(80.0, 30.0);
    let rectangle_radians = [west, south, east, north].map(f64::to_radians);
    // the plate ends 50 metres east, so 70 by 40 metres of it are inside
    let rectangle = json!({
        "assetIds": [asset_id],
        "type": "CLIP_LATITUDE_LONGITUDE_RECTANGLE",
        "clipRegion": rectangle_radians,
        "format": "GLTF",
        "name": "east half",
    });
    // a right triangle with legs of 30 metres
    let corners = [
        degrees_at(0.0, 0.0),
        degrees_at(30.0, 0.0),
        degrees_at(0.0, 30.0),
        degrees_at(0.0, 0.0),
    ];
    let polygon = json!({
        "assetIds": [asset_id],
        "type": "CLIP_POLYGON",
        "clipPolygon": { "type": "Polygon", "coordinates": [corners] },
        "format": "GLTF",
        "name": "triangle",
    });

    for (request, expected) in [(rectangle.clone(), 2800.0), (polygon, 450.0)] {
        let created = call(&state, OWNER, "POST", "/v1/archives", Some(request)).await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.json());
        let uri = format!("/v1/archives/{}", created.json()["id"]);
        let archive = settled(&state, &uri).await;
        assert_eq!(archive["status"], "COMPLETE", "{archive}");
        let glb = call(&state, OWNER, "GET", &format!("{uri}/download"), None).await;
        let area = glb_surface_area(&glb.body);
        assert!((area - expected).abs() < 0.02, "{area} is not {expected}");
    }

    let mut as_tileset = rectangle;
    as_tileset["format"] = json!("TILESET");
    let created = call(&state, OWNER, "POST", "/v1/archives", Some(as_tileset)).await;
    let uri = format!("/v1/archives/{}", created.json()["id"]);
    assert_eq!(settled(&state, &uri).await["status"], "COMPLETE");
    let zip = call(&state, OWNER, "GET", &format!("{uri}/download"), None).await;
    let entries = zip_entries(&zip.body);
    let tileset: Value = serde_json::from_slice(&entries["tileset.json"]).unwrap();
    assert_eq!(tileset["asset"]["version"], "1.1");
    assert!(tileset["root"]["transform"].is_array());

    let renamed = call(
        &state,
        OWNER,
        "PATCH",
        &uri,
        Some(json!({ "name": "renamed" })),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::NO_CONTENT);
    let first_page = call(
        &state,
        OWNER,
        "GET",
        "/v1/archives?clipped=true&limit=1&sortOrder=DESC",
        None,
    )
    .await;
    assert_eq!(first_page.json()["items"][0]["name"], "renamed");
    let link = first_page.headers["link"].to_str().unwrap();
    assert!(
        link.contains("page=2") && link.contains("rel=\"next\""),
        "{link}"
    );
}

async fn full_archive_of(state: &Arc<AppState>, asset_id: i64) -> BTreeMap<String, Vec<u8>> {
    let archives = format!("/v1/assets/{asset_id}/archives");
    let body = json!({ "format": "ZIP" });
    let created = call(state, OWNER, "POST", &archives, Some(body)).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let uri = format!("/v1/archives/{}", created.json()["id"]);
    let archive = settled(state, &uri).await;
    assert_eq!(archive["status"], "COMPLETE", "{archive}");
    let zip = call(state, OWNER, "GET", &format!("{uri}/download"), None).await;
    zip_entries(&zip.body)
}

fn content_uris(tile: &Value, uris: &mut Vec<String>) {
    if let Some(uri) = tile["content"]["uri"].as_str() {
        uris.push(uri.to_string());
    }
    for child in tile["children"].as_array().into_iter().flatten() {
        content_uris(child, uris);
    }
}

#[tokio::test]
async fn a_vector_asset_is_archived_with_every_tile_and_not_clipped() {
    let state = test_state().await;
    let features: Vec<Value> = (0..40_000)
        .map(|index| {
            let place = [
                7.0 + f64::from(index % 200) / 200.0,
                46.0 + f64::from(index / 200) / 200.0,
            ];
            json!({
                "type": "Feature",
                "properties": { "name": format!("tree {index}") },
                "geometry": { "type": "Point", "coordinates": place },
            })
        })
        .collect();
    let trees = json!({ "type": "FeatureCollection", "features": features }).to_string();
    let asset_id = complete_upload(&state, "trees.geojson", trees.as_bytes(), &[]).await;

    let entries = full_archive_of(&state, asset_id).await;

    let tileset: Value = serde_json::from_slice(&entries["tileset.json"]).unwrap();
    let mut uris = Vec::new();
    content_uris(&tileset["root"], &mut uris);
    assert!(uris.len() > 1, "{tileset}");
    uris.push("tileset.json".to_string());
    uris.sort();
    assert_eq!(entries.keys().cloned().collect::<Vec<_>>(), uris);

    let rectangle_radians = [7.5f64, 46.5, 7.51, 46.51].map(f64::to_radians);
    let clip = json!({
        "assetIds": [asset_id],
        "type": "CLIP_LATITUDE_LONGITUDE_RECTANGLE",
        "clipRegion": rectangle_radians,
        "format": "TILESET",
        "name": "trees",
    });
    let refused = call(&state, OWNER, "POST", "/v1/archives", Some(clip)).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.json()["code"], "ASSET_NOT_CLIPPABLE");
}

#[tokio::test]
async fn a_document_asset_is_archived_as_the_document_it_hosts() {
    let state = test_state().await;
    let kml = r#"<?xml version="1.0"?><kml xmlns="http://www.opengis.net/kml/2.2"><Placemark><Point><coordinates>7.4,46.9</coordinates></Point></Placemark></kml>"#;
    let geojson = r#"{"type":"FeatureCollection","features":[]}"#;
    let czml = r#"[{"id":"document","version":"1.0"}]"#;
    for (file_name, contents, asset_type, stored_name) in [
        ("site.kml", kml, Some("kml"), "doc.kml"),
        ("site.geojson", geojson, Some("geojson"), "doc.geojson"),
        ("orbit.czml", czml, None, "doc.czml"),
    ] {
        let fields: Vec<(&str, &str)> = asset_type
            .map(|asset_type| ("asset_type", asset_type))
            .into_iter()
            .collect();
        let asset_id = complete_upload(&state, file_name, contents.as_bytes(), &fields).await;
        let entries = full_archive_of(&state, asset_id).await;
        assert_eq!(entries.keys().collect::<Vec<_>>(), [stored_name]);
        assert_eq!(entries[stored_name], contents.as_bytes());
    }
}

// splats 0, 2 and 4 metres north of the placement
fn splat_ply() -> Vec<u8> {
    let properties = [
        "x", "y", "z", "f_dc_0", "f_dc_1", "f_dc_2", "opacity", "scale_0", "scale_1", "scale_2",
        "rot_0", "rot_1", "rot_2", "rot_3",
    ];
    let mut bytes = format!(
        "ply\nformat binary_little_endian 1.0\nelement vertex 3\n{}end_header\n",
        properties
            .map(|name| format!("property float {name}\n"))
            .concat()
    )
    .into_bytes();
    for north in [0.0f32, 2.0, 4.0] {
        let row = [
            0.0, north, 0.0, 0.1, 0.2, 0.3, 1.0, -3.0, -3.0, -3.0, 1.0, 0.0, 0.0, 0.0,
        ];
        bytes.extend(row.iter().flat_map(|value: &f32| value.to_le_bytes()));
    }
    bytes
}

#[tokio::test]
async fn a_splat_clip_keeps_the_splats_inside_and_is_a_tileset_only() {
    let state = test_state().await;
    let asset_id = complete_upload(&state, "capture.ply", &splat_ply(), &PLACEMENT).await;
    let [west, south] = degrees_at(-5.0, 1.0);
    let [east, north] = degrees_at(5.0, 10.0);
    let rectangle_radians = [west, south, east, north].map(f64::to_radians);
    let clip = |format: &str| {
        json!({
            "assetIds": [asset_id],
            "type": "CLIP_LATITUDE_LONGITUDE_RECTANGLE",
            "clipRegion": rectangle_radians,
            "format": format,
            "name": "north",
        })
    };

    let refused = call(&state, OWNER, "POST", "/v1/archives", Some(clip("GLTF"))).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    let created = call(&state, OWNER, "POST", "/v1/archives", Some(clip("TILESET"))).await;
    let uri = format!("/v1/archives/{}", created.json()["id"]);
    let archive = settled(&state, &uri).await;

    assert_eq!(archive["status"], "COMPLETE", "{archive}");
    let zip = call(&state, OWNER, "GET", &format!("{uri}/download"), None).await;
    let glb = zip_entries(&zip.body)
        .into_iter()
        .find_map(|(name, contents)| name.ends_with(".glb").then_some(contents))
        .unwrap();
    let json_length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let document: Value = serde_json::from_slice(&glb[20..20 + json_length]).unwrap();
    assert_eq!(document["accessors"][0]["count"], 2);
}

type StoredObjects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

async fn bucket_object(
    State(objects): State<StoredObjects>,
    method: Method,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    assert!(headers.contains_key("authorization"));
    if method == Method::PUT {
        objects.lock().unwrap().insert(key, body.to_vec());
        return StatusCode::OK.into_response();
    }
    match objects.lock().unwrap().get(&key) {
        Some(contents) => contents.clone().into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "<Error><Code>NoSuchKey</Code></Error>",
        )
            .into_response(),
    }
}

async fn bucket_keys(
    State(objects): State<StoredObjects>,
    Query(parameters): Query<BTreeMap<String, String>>,
) -> String {
    // two keys a page, so the client has to follow the continuation token
    let start: usize = parameters
        .get("continuation-token")
        .map_or(0, |token| token.parse().unwrap());
    let matching: Vec<String> = objects
        .lock()
        .unwrap()
        .iter()
        .filter(|(key, _)| key.starts_with(&parameters["prefix"]))
        .map(|(key, contents)| {
            format!(
                "<Contents><Key>{key}</Key><Size>{}</Size></Contents>",
                contents.len()
            )
        })
        .collect();
    let end = (start + 2).min(matching.len());
    let is_truncated = end < matching.len();
    format!(
        "<ListBucketResult><IsTruncated>{is_truncated}</IsTruncated><NextContinuationToken>{end}</NextContinuationToken>{}</ListBucketResult>",
        matching[start..end].concat()
    )
}

async fn started_bucket() -> (String, StoredObjects) {
    let objects = StoredObjects::default();
    let app = axum::Router::new()
        .route("/bucket", axum::routing::get(bucket_keys))
        .route("/bucket/{*key}", axum::routing::any(bucket_object))
        .with_state(Arc::clone(&objects));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (endpoint, objects)
}

fn stored_bytes_below(directory: &std::path::Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            bytes.extend(std::fs::read(path).unwrap());
        }
    }
    bytes
}

#[tokio::test]
async fn an_asset_is_exported_to_a_bucket_and_its_source_imported_from_one() {
    let state = test_state().await;
    let asset_id = tiled_plate(&state).await;
    let (endpoint, objects) = started_bucket().await;
    let exports = format!("/v1/assets/{asset_id}/exports");
    let created = call(
        &state,
        OWNER,
        "POST",
        &exports,
        Some(json!({
            "type": "S3",
            "bucket": "bucket",
            "prefix": "/city plan/",
            "endpoint": endpoint,
            "accessKey": "key",
            "secretAccessKey": SECRET,
        })),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    assert_eq!(created.json()["to"]["prefix"], "city plan");

    let export = settled(&state, &format!("{exports}/{}", created.json()["id"])).await;

    assert_eq!(export["status"], "COMPLETE", "{export}");
    let stored = objects.lock().unwrap().clone();
    assert!(
        stored.contains_key("city plan/tileset.json"),
        "{:?}",
        stored.keys()
    );
    let stored_byte_count: usize = stored.values().map(Vec::len).sum();
    assert_eq!(export["bytesExported"], stored_byte_count);
    let listed = call(&state, OWNER, "GET", &exports, None).await;
    let answers = [listed.body, stored_bytes_below(&state.data_dir)].concat();
    assert!(
        !answers
            .windows(SECRET.len())
            .any(|window| window == SECRET.as_bytes())
    );

    {
        let mut objects = objects.lock().unwrap();
        for (key, contents) in [
            ("source/plate.obj", PLATE_OBJ),
            ("source/notes/readme.txt", "not a model"),
            ("source/more.txt", "nor is this"),
        ] {
            objects.insert(key.to_string(), contents.as_bytes().to_vec());
        }
    }
    let import = |prefix: &str| {
        json!({
            "name": "imported",
            "type": "3DTILES",
            "options": { "sourceType": "3D_MODEL", "position": [LONGITUDE, LATITUDE, 0.0] },
            "from": {
                "type": "S3",
                "bucket": "bucket",
                "endpoint": endpoint,
                "credentials": { "accessKey": "key", "secretAccessKey": SECRET },
                "prefixes": [prefix],
            },
        })
    };
    let worker = Arc::clone(&state.job_queue).start().await;
    let created = call(&state, OWNER, "POST", "/v1/assets", Some(import("source/"))).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    assert!(created.json().get("uploadLocation").is_none());
    let imported = &created.json()["assetMetadata"]["id"];
    let asset = settled(&state, &format!("/v1/assets/{imported}")).await;
    assert_eq!(asset["status"], "COMPLETE", "{asset}");

    let created = call(&state, OWNER, "POST", "/v1/assets", Some(import("absent/"))).await;
    let imported = &created.json()["assetMetadata"]["id"];
    let asset = settled(&state, &format!("/v1/assets/{imported}")).await;
    assert_eq!(asset["status"], "ERROR", "{asset}");
    worker.abort();
}

#[tokio::test]
async fn private_endpoints_are_refused_for_exports_and_imports_unless_allowed() {
    let mut state = test_state().await;
    let asset_id = tiled_plate(&state).await;
    Arc::get_mut(&mut state)
        .expect("nothing else holds the state")
        .s3_private_hosts = platform_webhook::PrivateHosts::Refused;

    for endpoint in ["https://169.254.169.254", "https://127.0.0.1:9000"] {
        let export = json!({
            "type": "S3",
            "bucket": "bucket",
            "endpoint": endpoint,
            "accessKey": "key",
            "secretAccessKey": SECRET,
        });
        let import = json!({
            "name": "imported",
            "type": "3DTILES",
            "options": { "sourceType": "3D_MODEL" },
            "from": {
                "type": "S3",
                "bucket": "bucket",
                "endpoint": endpoint,
                "credentials": { "accessKey": "key", "secretAccessKey": SECRET },
                "keys": ["plate.obj"],
            },
        });
        for (uri, body) in [
            (format!("/v1/assets/{asset_id}/exports"), export),
            ("/v1/assets".to_string(), import),
        ] {
            let answer = call(&state, OWNER, "POST", &uri, Some(body)).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{uri} {endpoint}");
            let message = answer.json()["message"].as_str().unwrap().to_string();
            assert!(message.contains("private address"), "{message}");
        }
    }
}

#[tokio::test]
async fn a_clipping_polygon_is_a_geojson_asset_around_the_model() {
    let state = test_state().await;
    let asset_id = tiled_plate(&state).await;
    let created = call(
        &state,
        OWNER,
        "POST",
        "/v1/assets/clipping-polygon",
        Some(json!({ "assetId": asset_id })),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    assert_eq!(created.json()["type"], "GEOJSON");
    let uri = format!("/v1/assets/{}", created.json()["id"]);
    assert_eq!(settled(&state, &uri).await["status"], "COMPLETE");

    let endpoint = call(&state, OWNER, "GET", &format!("{uri}/endpoint"), None)
        .await
        .json();
    let url = endpoint["url"].as_str().unwrap();
    let path = url.strip_prefix(&state.ion_base_url).unwrap();
    let request = Request::builder().uri(path).body(Body::empty()).unwrap();
    let document = answer_of(&state, request).await;

    assert_eq!(document.status, StatusCode::OK);
    let geometry = &document.json()["features"][0]["geometry"];
    assert_eq!(geometry["type"], "Polygon");
    let ring: Vec<[f64; 2]> = serde_json::from_value(geometry["coordinates"][0].clone()).unwrap();
    assert_eq!(ring.len(), 5, "{ring:?}");
    for corner in ring {
        // the automatic grid has cells of 100 / 4096 metres
        let is_near_a_plate_corner = [[-50.0, -50.0], [50.0, -50.0], [50.0, 50.0], [-50.0, 50.0]]
            .iter()
            .any(|[east, north]| {
                let expected = degrees_at(*east, *north);
                (0..2).all(|axis| (corner[axis] - expected[axis]).abs() < 1e-6)
            });
        assert!(is_near_a_plate_corner, "{corner:?}");
    }
}

#[tokio::test]
async fn another_owners_asset_is_not_cut_or_outlined() {
    let state = test_state().await;
    let asset_id = tiled_plate(&state).await;
    let ring: Vec<[f64; 2]> = [
        [-10.0, -10.0],
        [10.0, -10.0],
        [10.0, 10.0],
        [-10.0, 10.0],
        [-10.0, -10.0],
    ]
    .iter()
    .map(|[east, north]| degrees_at(*east, *north))
    .collect();
    let cut = |asset_ids: Value| {
        json!({
            "name": "piece",
            "assetIds": asset_ids,
            "type": "CLIP_POLYGON",
            "format": "GLTF",
            "clipPolygon": { "type": "Polygon", "coordinates": [ring] },
        })
    };
    let missing = 999_999;
    for asset_ids in [
        json!([asset_id]),
        json!([asset_id, missing]),
        json!([missing]),
    ] {
        let refused = call(
            &state,
            "someone-else",
            "POST",
            "/v1/archives",
            Some(cut(asset_ids.clone())),
        )
        .await;
        assert_eq!(refused.status, StatusCode::NOT_FOUND, "{asset_ids}");
    }
    let refused = call(
        &state,
        "someone-else",
        "POST",
        "/v1/assets/clipping-polygon",
        Some(json!({ "assetId": asset_id })),
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);

    let owners = cut(json!([asset_id]));
    let archive = call(&state, OWNER, "POST", "/v1/archives", Some(owners)).await;
    let archive_uri = format!("/v1/archives/{}", archive.json()["id"]);
    assert_eq!(settled(&state, &archive_uri).await["status"], "COMPLETE");
    let outline = json!({ "assetId": asset_id });
    let outline_uri = "/v1/assets/clipping-polygon";
    let outline = call(&state, OWNER, "POST", outline_uri, Some(outline)).await;
    let outline_uri = format!("/v1/assets/{}", outline.json()["id"]);
    assert_eq!(settled(&state, &outline_uri).await["status"], "COMPLETE");
    for uri in [
        archive_uri.clone(),
        format!("{archive_uri}/download"),
        outline_uri.clone(),
        format!("{outline_uri}/endpoint"),
    ] {
        let answer = call(&state, "someone-else", "GET", &uri, None).await;
        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(
            call(&state, OWNER, "GET", &uri, None).await.status,
            StatusCode::OK
        );
    }
    let list = call(
        &state,
        "someone-else",
        "GET",
        "/v1/archives?clipped=true",
        None,
    )
    .await;
    assert_eq!(list.json()["items"], json!([]));
    let uuid = state
        .db
        .get_asset_by_ion_id(outline.json()["id"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap()
        .0
        .id;
    let document = format!("/api/v1/assets/{uuid}/documents/doc.geojson");
    let answer = call(&state, "someone-else", "GET", &document, None).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(
        call(&state, OWNER, "GET", &document, None).await.status,
        StatusCode::OK
    );
}

async fn tile_again(state: &Arc<AppState>, ion_id: i64) {
    let found = state.db.get_asset_by_ion_id(ion_id).await.unwrap();
    let asset_id = found.unwrap().0.id;
    let replaced = common::live_tileset_dir(state, asset_id).await;
    let uri = format!("/api/v1/assets/{asset_id}/tile");
    let started = call(state, OWNER, "POST", &uri, None).await;
    assert_eq!(started.status, StatusCode::ACCEPTED);
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let jobs = state.db.list_jobs_for_asset(asset_id).await.unwrap();
        let are_done = jobs.iter().all(|job| job.status == JobStatus::Done);
        if are_done && !replaced.exists() {
            break;
        }
        assert!(Instant::now() < deadline, "{jobs:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    worker.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_clip_of_a_model_that_is_tiled_again_meanwhile_fails() {
    let state = test_state().await;
    let ion_id = tiled_plate(&state).await;
    let build_slots = [
        state.build_slots.take().await,
        state.build_slots.take().await,
    ];
    let [west, south] = degrees_at(-10.0, -10.0).map(f64::to_radians);
    let [east, north] = degrees_at(10.0, 10.0).map(f64::to_radians);
    let clip = json!({
        "name": "clip",
        "assetIds": [ion_id],
        "type": "CLIP_LATITUDE_LONGITUDE_RECTANGLE",
        "format": "TILESET",
        "clipRegion": [west, south, east, north],
    });
    let archive = call(&state, OWNER, "POST", "/v1/archives", Some(clip)).await;
    assert_eq!(archive.status, StatusCode::OK, "{}", archive.json());
    let outline = json!({ "assetId": ion_id });
    let polygon = call(
        &state,
        OWNER,
        "POST",
        "/v1/assets/clipping-polygon",
        Some(outline),
    )
    .await;
    assert_eq!(polygon.status, StatusCode::OK, "{}", polygon.json());

    tile_again(&state, ion_id).await;
    drop(build_slots);

    let archive = settled(&state, &format!("/v1/archives/{}", archive.json()["id"])).await;
    assert_eq!(archive["status"], "ERROR", "{archive}");
    let error = archive["error"].as_str().unwrap();
    assert!(error.contains("tiled again"), "{error}");

    let polygon_ion_id = polygon.json()["id"].as_i64().unwrap();
    let polygon = settled(&state, &format!("/v1/assets/{polygon_ion_id}")).await;
    assert_eq!(polygon["status"], "ERROR", "{polygon}");
    let found = state.db.get_asset_by_ion_id(polygon_ion_id).await.unwrap();
    let jobs = state.db.list_jobs_for_asset(found.unwrap().0.id).await;
    let error = jobs.unwrap().remove(0).error.unwrap();
    assert!(error.contains("tiled again"), "{error}");
}

// a reader of a fifo waits until every writer has closed it
#[cfg(unix)]
async fn hold_the_next_read(fifo: &std::path::Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;

    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        // a non-blocking open for writing fails until a reader has the fifo open
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo);
        if let Ok(writer) = opened {
            return writer;
        }
        assert!(Instant::now() < deadline, "{opened:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(unix)]
async fn fifo_among_the_tiles(state: &AppState, asset_id: uuid::Uuid) -> std::path::PathBuf {
    let tileset_dir = common::live_tileset_dir(state, asset_id).await;
    let fifo = tileset_dir.join("tiles/a.glb");
    let made = std::process::Command::new("mkfifo").arg(&fifo).status();
    assert!(made.unwrap().success());
    fifo
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_an_asset_that_is_tiled_again_meanwhile_fails() {
    let state = test_state().await;
    let ion_id = tiled_plate(&state).await;
    let found = state.db.get_asset_by_ion_id(ion_id).await.unwrap();
    let asset_id = found.unwrap().0.id;
    let (endpoint, _) = started_bucket().await;
    let archive = json!({ "assetIds": [ion_id], "type": "FULL", "format": "ZIP" });
    let bucket = json!({
        "type": "S3",
        "bucket": "bucket",
        "endpoint": endpoint,
        "accessKey": "key",
        "secretAccessKey": SECRET,
    });
    for (uri, body) in [
        ("/v1/archives".to_string(), archive),
        (format!("/v1/assets/{ion_id}/exports"), bucket),
    ] {
        let fifo = fifo_among_the_tiles(&state, asset_id).await;
        let created = call(&state, OWNER, "POST", &uri, Some(body.clone())).await;
        assert!(created.status.is_success(), "{uri}: {}", created.json());
        let held_read = hold_the_next_read(&fifo).await;
        tile_again(&state, ion_id).await;
        drop(held_read);

        let copy = settled(&state, &format!("{uri}/{}", created.json()["id"])).await;
        assert_eq!(copy["status"], "ERROR", "{body} {copy}");
        let error = copy["error"].as_str().unwrap();
        assert!(error.contains("tiled again"), "{error}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_export_of_an_asset_that_is_tiled_again_meanwhile_fails() {
    use tiletopia_server::export::ExportFormat;

    let state = test_state().await;
    let ion_id = tiled_plate(&state).await;
    let found = state.db.get_asset_by_ion_id(ion_id).await.unwrap();
    let asset_id = found.unwrap().0.id;
    for format in [ExportFormat::Tiles3DZip, ExportFormat::OfflineViewer] {
        let fifo = fifo_among_the_tiles(&state, asset_id).await;
        let engine = Arc::clone(&state.export_engine);
        let job = engine
            .create_export(
                uuid::Uuid::new_v4(),
                asset_id,
                format.clone(),
                Default::default(),
            )
            .await;
        let (db, data_dir) = (Arc::clone(&state.db), state.data_dir.clone());
        let claim = state.storage.claim("editor");
        let export =
            tokio::spawn(async move { engine.execute_export(job.id, &db, &data_dir, claim).await });
        let held_read = hold_the_next_read(&fifo).await;
        tile_again(&state, ion_id).await;
        drop(held_read);

        let error = export.await.unwrap().unwrap_err();
        assert!(error.contains("tiled again"), "{format:?}: {error}");
    }
}
