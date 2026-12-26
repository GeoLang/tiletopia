mod common;

use std::io::Cursor;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{DecodedTile, decode_tile};
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;
use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};
use tiletopia_server::db::{JobRecord, JobStatus, ModelPlacement};
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tiletopia_terrain::global_dem::TerrainTileCoord;
use tower::ServiceExt;
use uuid::Uuid;

const JOB_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
const GEOGRAPHIC_TYPE_GEO_KEY: u16 = 2048;
const PROJECTED_TYPE_GEO_KEY: u16 = 3072;
// the fixture ramps are exact under bilinear sampling
const HEIGHT_TOLERANCE_METRES: f64 = 0.5;
// decoded vertices move by a quantization step, which can cross the edge of the DEM
const DEM_EDGE_MARGIN_DEGREES: f64 = 1e-3;

async fn started_state() -> Arc<AppState> {
    let state = common::test_state().await;
    Arc::clone(&state.job_queue).start().await;
    state
}

fn editor() -> String {
    common::token("terrain-editor", "editor")
}

async fn post_upload(
    state: &Arc<AppState>,
    file_name: &str,
    contents: &[u8],
    fields: &[(&str, &str)],
) -> axum::response::Response {
    let boundary = "tiletopiaterrainboundary";
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(contents);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/assets")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header("authorization", format!("Bearer {}", editor()))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn upload_dem(
    state: &Arc<AppState>,
    file_name: &str,
    contents: &[u8],
    crs: Option<&str>,
) -> serde_json::Value {
    let fields: Vec<(&str, &str)> = crs.map(|crs| ("crs", crs)).into_iter().collect();
    let response = post_upload(state, file_name, contents, &fields).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    serde_json::from_slice(&response_bytes(response).await).unwrap()
}

async fn response_bytes(response: axum::response::Response) -> Vec<u8> {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

// no token, because CesiumTerrainProvider sends none
async fn anonymous_get(state: &Arc<AppState>, uri: &str) -> axum::response::Response {
    router(Arc::clone(state))
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn editor_request(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
) -> axum::response::Response {
    router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {}", editor()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn settled_job(state: &Arc<AppState>, job_id: Uuid) -> JobRecord {
    let deadline = std::time::Instant::now() + JOB_DEADLINE;
    loop {
        let job = state.db.get_job(job_id).await.unwrap().unwrap();
        if matches!(job.status, JobStatus::Done | JobStatus::Failed) {
            return job;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "job {job_id} never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

fn job_id_of(uploaded: &serde_json::Value) -> Uuid {
    Uuid::parse_str(uploaded["job_id"].as_str().expect("job_id in the response")).unwrap()
}

fn asset_id_of(uploaded: &serde_json::Value) -> Uuid {
    Uuid::parse_str(uploaded["id"].as_str().unwrap()).unwrap()
}

async fn uploaded_and_tiled(
    state: &Arc<AppState>,
    file_name: &str,
    contents: &[u8],
    crs: Option<&str>,
) -> Uuid {
    let uploaded = upload_dem(state, file_name, contents, crs).await;
    let job = settled_job(state, job_id_of(&uploaded)).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    asset_id_of(&uploaded)
}

async fn terrain_root(state: &Arc<AppState>, asset_id: Uuid) -> String {
    let response = editor_request(state, "GET", &format!("/v1/assets/{asset_id}/endpoint")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let endpoint: serde_json::Value =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(endpoint["type"], "TERRAIN");
    let url = endpoint["url"].as_str().unwrap();
    assert!(
        url.contains(&format!("/api/v1/terrain/bundles/{asset_id}/?tile_key=")),
        "{url}"
    );
    format!(
        "/{}",
        url.split_once("://").unwrap().1.split_once('/').unwrap().1
    )
}

fn bundle_file(root: &str, file: &str) -> String {
    root.replace("/?", &format!("/{file}?"))
}

async fn layer_json(state: &Arc<AppState>, root: &str) -> serde_json::Value {
    let response = anonymous_get(state, &bundle_file(root, "layer.json")).await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&response_bytes(response).await).unwrap()
}

fn deepest_tile_at(layer: &serde_json::Value, longitude: f64, latitude: f64) -> TerrainTileCoord {
    let zoom = layer["maxzoom"].as_u64().unwrap() as u32;
    let span = 180.0 / 2f64.powi(zoom as i32);
    TerrainTileCoord {
        zoom,
        x: ((longitude + 180.0) / span).floor() as u32,
        y: ((latitude + 90.0) / span).floor() as u32,
    }
}

async fn fetch_tile(state: &Arc<AppState>, root: &str, coord: &TerrainTileCoord) -> DecodedTile {
    let file = format!("{}/{}/{}.terrain", coord.zoom, coord.x, coord.y);
    let uri = format!("{}&v=1.0.0", bundle_file(root, &file));
    let response = anonymous_get(state, &uri).await;
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    assert_eq!(
        response.headers()["content-type"],
        "application/vnd.quantized-mesh"
    );
    decode_tile(&response_bytes(response).await)
}

// 33 samples across one degree: 100 m climb per row northward and 10 m per column eastward
const HGT_SIDE: usize = 33;

fn hgt_ramp_elevation(longitude: f64, latitude: f64) -> f64 {
    100.0 + 3200.0 * (latitude - 47.0) + 320.0 * (longitude - 11.0)
}

fn hgt_ramp() -> Vec<u8> {
    let last = (HGT_SIDE - 1) as f64;
    let mut bytes = Vec::with_capacity(HGT_SIDE * HGT_SIDE * 2);
    for row in 0..HGT_SIDE {
        for column in 0..HGT_SIDE {
            let elevation =
                hgt_ramp_elevation(11.0 + column as f64 / last, 48.0 - row as f64 / last);
            bytes.extend_from_slice(&(elevation as i16).to_be_bytes());
        }
    }
    bytes
}

fn assert_tile_matches(
    tile: &DecodedTile,
    coord: &TerrainTileCoord,
    dem_bounds: [f64; 4],
    expected_elevation: impl Fn(f64, f64) -> f64,
) -> usize {
    let [west, south, east, north] = dem_bounds;
    let mut inside = 0;
    for [longitude, latitude, height] in tile.vertices(coord) {
        let distance_inside = (longitude - west)
            .min(east - longitude)
            .min(latitude - south)
            .min(north - latitude);
        if distance_inside.abs() < DEM_EDGE_MARGIN_DEGREES {
            continue;
        }
        let expected = if distance_inside > 0.0 {
            inside += 1;
            expected_elevation(longitude, latitude)
        } else {
            0.0
        };
        assert!(
            (height - expected).abs() < HEIGHT_TOLERANCE_METRES,
            "height {height} at ({longitude}, {latitude}), expected {expected}"
        );
    }
    inside
}

#[tokio::test]
async fn an_hgt_upload_serves_cesium_terrain_with_no_extra_step() {
    let state = started_state().await;
    let uploaded = upload_dem(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    assert_eq!(uploaded["asset_type"], "terrain");

    let job = settled_job(&state, job_id_of(&uploaded)).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert_eq!(job.output_format, "quantized-mesh");
    assert!(job.tiles_written > 0);

    let asset_id = asset_id_of(&uploaded);
    let asset = state.db.get_asset(asset_id).await.unwrap().unwrap();
    assert!(matches!(asset.status, AssetStatus::Ready));
    assert_eq!(asset.tile_count, job.tiles_written);

    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    assert_eq!(layer["format"], "quantized-mesh-1.0");
    assert_eq!(layer["scheme"], "tms");
    assert_eq!(layer["projection"], "EPSG:4326");
    assert!(
        layer["tiles"][0]
            .as_str()
            .unwrap()
            .starts_with("{z}/{x}/{y}.terrain?v={version}&tile_key="),
        "{layer}"
    );
    assert_eq!(layer["bounds"], serde_json::json!([11.0, 47.0, 12.0, 48.0]));
    // cesium fails on a root tile it cannot load
    assert_eq!(
        layer["available"][0],
        serde_json::json!([{ "startX": 0, "startY": 0, "endX": 1, "endY": 0 }])
    );
    let available = layer["available"].as_array().unwrap();
    assert_eq!(
        available.len() as u64,
        layer["maxzoom"].as_u64().unwrap() + 1
    );

    // the north and east of the DEM high as the file says, and flat ground around it
    let coord = deepest_tile_at(&layer, 11.5, 47.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    assert!(tile.edge_vertex_counts.iter().all(|&count| count > 0));
    let inside = assert_tile_matches(&tile, &coord, [11.0, 47.0, 12.0, 48.0], hgt_ramp_elevation);
    assert!(inside > 1000, "{inside} of {}", tile.u.len());

    // straddling the east edge: the DEM to the west of it, flat ground past it
    let coord = deepest_tile_at(&layer, 11.999, 47.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    let inside = assert_tile_matches(&tile, &coord, [11.0, 47.0, 12.0, 48.0], hgt_ramp_elevation);
    assert!(
        inside > 0 && inside < tile.u.len(),
        "{inside} of {}",
        tile.u.len()
    );

    for root_x in [0, 1] {
        let coord = TerrainTileCoord {
            zoom: 0,
            x: root_x,
            y: 0,
        };
        fetch_tile(&state, &root, &coord).await;
    }

    let listing = editor_request(&state, "GET", "/api/v1/terrain/bundles").await;
    let names: Vec<String> = serde_json::from_slice(&response_bytes(listing).await).unwrap();
    assert_eq!(names, vec![asset_id.to_string()]);

    let listing = anonymous_get(&state, "/api/v1/terrain/bundles").await;
    let names: Vec<String> = serde_json::from_slice(&response_bytes(listing).await).unwrap();
    assert!(names.is_empty(), "{names:?}");
}

#[tokio::test]
async fn a_void_inside_an_hgt_takes_nearby_heights_and_flat_ground_stays_outside() {
    const HGT_VOID: i16 = i16::MIN;
    let state = started_state().await;
    let mut hgt = hgt_ramp();
    let void_sample = (HGT_SIDE / 2) * HGT_SIDE + HGT_SIDE / 2;
    hgt[void_sample * 2..void_sample * 2 + 2].copy_from_slice(&HGT_VOID.to_be_bytes());
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt, None).await;
    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    let dem_bounds = [11.0, 47.0, 12.0, 48.0];

    // the mean of a sample's four neighbours on a ramp is the sample's own height
    let coord = deepest_tile_at(&layer, 11.5, 47.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    let inside = assert_tile_matches(&tile, &coord, dem_bounds, hgt_ramp_elevation);
    assert!(inside > 1000, "{inside} of {}", tile.u.len());

    let coord = deepest_tile_at(&layer, 11.999, 47.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    let inside = assert_tile_matches(&tile, &coord, dem_bounds, hgt_ramp_elevation);
    assert!(inside < tile.u.len(), "{inside} of {}", tile.u.len());
}

#[tokio::test]
async fn a_dted_upload_lands_at_its_header_origin() {
    const UHL_BYTES: usize = 80;
    const DSI_AND_ACC_BYTES: usize = 648 + 2700;
    const COLUMN_PREFIX_BYTES: usize = 8;
    const COLUMN_CHECKSUM_BYTES: usize = 4;
    const DTED_DATA_SENTINEL: u8 = 0xAA;

    let last = (HGT_SIDE - 1) as f64;
    let mut uhl = [b' '; UHL_BYTES];
    uhl[..3].copy_from_slice(b"UHL");
    uhl[4..12].copy_from_slice(b"0110000E");
    uhl[12..20].copy_from_slice(b"0470000N");
    // 1125 tenths of an arc-second is 1/32 of a degree
    uhl[20..24].copy_from_slice(b"1125");
    uhl[24..28].copy_from_slice(b"1125");
    uhl[47..51].copy_from_slice(format!("{HGT_SIDE:04}").as_bytes());
    uhl[51..55].copy_from_slice(format!("{HGT_SIDE:04}").as_bytes());

    let mut dted = uhl.to_vec();
    dted.resize(UHL_BYTES + DSI_AND_ACC_BYTES, b' ');
    for column in 0..HGT_SIDE {
        dted.push(DTED_DATA_SENTINEL);
        dted.resize(dted.len() + COLUMN_PREFIX_BYTES - 1, 0);
        // each column runs south to north
        for row in 0..HGT_SIDE {
            let elevation =
                hgt_ramp_elevation(11.0 + column as f64 / last, 47.0 + row as f64 / last);
            dted.extend_from_slice(&(elevation as i16).to_be_bytes());
        }
        dted.resize(dted.len() + COLUMN_CHECKSUM_BYTES, 0);
    }

    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "alps.dt2", &dted, None).await;
    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    assert_eq!(layer["bounds"], serde_json::json!([11.0, 47.0, 12.0, 48.0]));

    let coord = deepest_tile_at(&layer, 11.5, 47.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    let inside = assert_tile_matches(&tile, &coord, [11.0, 47.0, 12.0, 48.0], hgt_ramp_elevation);
    assert!(inside > 1000, "{inside} of {}", tile.u.len());
}

fn geotiff(
    side: u32,
    tiepoint: [f64; 2],
    pixel_scale: f64,
    geo_keys: &[(u16, u16)],
    elevation: impl Fn(u32, u32) -> f32,
) -> Vec<u8> {
    let mut samples = Vec::with_capacity((side * side) as usize);
    for row in 0..side {
        for column in 0..side {
            samples.push(elevation(row, column));
        }
    }

    let mut bytes = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut image = encoder
            .new_image::<colortype::Gray32Float>(side, side)
            .unwrap();
        let tags = image.encoder();
        tags.write_tag(
            Tag::ModelPixelScaleTag,
            &[pixel_scale, pixel_scale, 0.0][..],
        )
        .unwrap();
        tags.write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, tiepoint[0], tiepoint[1], 0.0][..],
        )
        .unwrap();
        if !geo_keys.is_empty() {
            let mut directory = vec![1u16, 1, 0, geo_keys.len() as u16];
            for (key, code) in geo_keys {
                directory.extend([*key, 0, 1, *code]);
            }
            tags.write_tag(Tag::GeoKeyDirectoryTag, &directory[..])
                .unwrap();
        }
        image.write_data(&samples).unwrap();
    }
    bytes.into_inner()
}

const GEOGRAPHIC_SIDE: u32 = 41;
const GEOGRAPHIC_SCALE: f64 = 0.025;
const GEOGRAPHIC_WEST: f64 = 7.0;
const GEOGRAPHIC_NORTH: f64 = 44.0;

fn geographic_ramp_elevation(longitude: f64, latitude: f64) -> f64 {
    50.0 + 800.0 * (longitude - GEOGRAPHIC_WEST) + 1600.0 * (GEOGRAPHIC_NORTH - latitude)
}

fn geographic_tiff(geo_keys: &[(u16, u16)]) -> Vec<u8> {
    geotiff(
        GEOGRAPHIC_SIDE,
        [GEOGRAPHIC_WEST, GEOGRAPHIC_NORTH],
        GEOGRAPHIC_SCALE,
        geo_keys,
        |row, column| {
            // pixel-is-area sample centres sit half a pixel in from the tiepoint
            geographic_ramp_elevation(
                GEOGRAPHIC_WEST + (column as f64 + 0.5) * GEOGRAPHIC_SCALE,
                GEOGRAPHIC_NORTH - (row as f64 + 0.5) * GEOGRAPHIC_SCALE,
            ) as f32
        },
    )
}

#[tokio::test]
async fn a_wgs84_geotiff_lands_where_its_tags_say() {
    let state = started_state().await;
    let tiff = geographic_tiff(&[(GEOGRAPHIC_TYPE_GEO_KEY, 4326)]);
    let asset_id = uploaded_and_tiled(&state, "alps.tif", &tiff, None).await;

    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    let half_pixel = GEOGRAPHIC_SCALE / 2.0;
    let span = GEOGRAPHIC_SCALE * GEOGRAPHIC_SIDE as f64;
    let dem_bounds = [
        GEOGRAPHIC_WEST + half_pixel,
        GEOGRAPHIC_NORTH - span + half_pixel,
        GEOGRAPHIC_WEST + span - half_pixel,
        GEOGRAPHIC_NORTH - half_pixel,
    ];
    for (axis, expected) in dem_bounds.iter().enumerate() {
        let bound = layer["bounds"][axis].as_f64().unwrap();
        assert!((bound - expected).abs() < 1e-9, "{bound} vs {expected}");
    }

    let coord = deepest_tile_at(&layer, 7.5, 43.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    let inside = assert_tile_matches(&tile, &coord, dem_bounds, geographic_ramp_elevation);
    assert!(inside > 0);
}

const VERTICAL_GEO_KEY: u16 = 4096;

fn egm2008_undulation(longitude: f64, latitude: f64) -> f64 {
    40.0 + 4.0 * (longitude - 7.0) + 8.0 * (latitude - 43.0)
}

fn register_egm2008_around_the_dem() {
    const NODES: i32 = 5;
    const SOUTH: f64 = 42.5;
    const WEST: f64 = 6.5;
    const STEP_DEGREES: f64 = 0.5;
    // gtx files start with the south west node, the steps in degrees, and the rows and columns
    let mut gtx: Vec<u8> = [SOUTH, WEST, STEP_DEGREES, STEP_DEGREES]
        .map(f64::to_be_bytes)
        .concat();
    gtx.extend([NODES, NODES].map(i32::to_be_bytes).concat());
    for row in 0..NODES {
        for column in 0..NODES {
            let undulation = egm2008_undulation(
                WEST + f64::from(column) * STEP_DEGREES,
                SOUTH + f64::from(row) * STEP_DEGREES,
            );
            gtx.extend((undulation as f32).to_be_bytes());
        }
    }
    projicio_core::horizontal_shift_grid::register_bytes("egm08_25.gtx", &gtx).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_geotiff_that_names_a_geoid_is_tiled_at_heights_above_the_ellipsoid() {
    register_egm2008_around_the_dem();
    let state = common::test_state_with_a_flat_geoid().await;
    Arc::clone(&state.job_queue).start().await;
    let half = GEOGRAPHIC_SCALE / 2.0;
    let span = f64::from(GEOGRAPHIC_SIDE) * GEOGRAPHIC_SCALE;
    let bounds = [
        GEOGRAPHIC_WEST + half,
        GEOGRAPHIC_NORTH - span + half,
        GEOGRAPHIC_WEST + span - half,
        GEOGRAPHIC_NORTH - half,
    ];
    type Undulation = fn(f64, f64) -> f64;
    let undulations: [(u16, Undulation); 2] = [
        (5773, |_, _| common::GEOID_METRES),
        // echo 43.5 7.5 1000 | PROJ_DATA=<proj.db, proj.ini and the grid above> cs2cs -d 6 EPSG:4326+3855 EPSG:4979 answers 1046
        (3855, egm2008_undulation),
    ];
    for (vertical_epsg, undulation) in undulations {
        let tiff = geographic_tiff(&[
            (GEOGRAPHIC_TYPE_GEO_KEY, 4326),
            (VERTICAL_GEO_KEY, vertical_epsg),
        ]);
        let asset_id = uploaded_and_tiled(&state, "geoid.tif", &tiff, None).await;
        let root = terrain_root(&state, asset_id).await;
        let layer = layer_json(&state, &root).await;
        let coord = deepest_tile_at(&layer, 7.5, 43.5);
        let tile = fetch_tile(&state, &root, &coord).await;
        let inside = assert_tile_matches(&tile, &coord, bounds, |longitude, latitude| {
            geographic_ramp_elevation(longitude, latitude) + undulation(longitude, latitude)
        });
        assert!(inside > 100, "{inside}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_height_reference_replaces_the_datum_the_file_names() {
    const NAVD88_HEIGHT: u16 = 5703;
    let state = common::test_state_with_a_flat_geoid().await;
    Arc::clone(&state.job_queue).start().await;
    let tiff = geographic_tiff(&[
        (GEOGRAPHIC_TYPE_GEO_KEY, 4326),
        (VERTICAL_GEO_KEY, NAVD88_HEIGHT),
    ]);
    let half = GEOGRAPHIC_SCALE / 2.0;
    let span = f64::from(GEOGRAPHIC_SIDE) * GEOGRAPHIC_SCALE;
    let longitudes = GEOGRAPHIC_WEST + half..GEOGRAPHIC_WEST + span - half;
    let latitudes = GEOGRAPHIC_NORTH - span + half..GEOGRAPHIC_NORTH - half;
    for (height_reference, undulation) in [("wgs84", 0.0), ("mean_sea_level", common::GEOID_METRES)]
    {
        let fields = [("height_reference", height_reference)];
        let response = post_upload(&state, "navd88.tif", &tiff, &fields).await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let uploaded = serde_json::from_slice(&response_bytes(response).await).unwrap();
        let job = settled_job(&state, job_id_of(&uploaded)).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);

        let root = terrain_root(&state, asset_id_of(&uploaded)).await;
        let layer = layer_json(&state, &root).await;
        let coord = deepest_tile_at(&layer, 7.5, 43.5);
        let tile = fetch_tile(&state, &root, &coord).await;
        let mut inside = 0;
        for [longitude, latitude, height] in tile.vertices(&coord) {
            if !longitudes.contains(&longitude) || !latitudes.contains(&latitude) {
                continue;
            }
            inside += 1;
            let expected = geographic_ramp_elevation(longitude, latitude) + undulation;
            assert!(
                (height - expected).abs() < HEIGHT_TOLERANCE_METRES,
                "height {height} at ({longitude}, {latitude}), expected {expected}"
            );
        }
        assert!(inside > 100, "{inside}");
    }
}

#[tokio::test]
async fn a_height_reference_that_cannot_apply_is_refused() {
    let state = started_state().await;
    let tiff = geographic_tiff(&[(GEOGRAPHIC_TYPE_GEO_KEY, 4326)]);
    let obj = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";
    let refusals: [(&str, &[u8], &str, &str); 3] = [
        (
            "alps.tif",
            &tiff,
            "navd88",
            "accepted values are mean_sea_level and wgs84",
        ),
        (
            "alps.tif",
            &tiff,
            "mean_sea_level",
            "TILETOPIA_GLOBAL_TERRAIN_GEOID_URL",
        ),
        ("model.obj", obj, "wgs84", "applies to elevation uploads"),
    ];
    for (file_name, contents, height_reference, reason) in refusals {
        let fields = [("height_reference", height_reference)];
        let response = post_upload(&state, file_name, contents, &fields).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = String::from_utf8(response_bytes(response).await).unwrap();
        assert!(body.contains(reason), "{body}");
    }
}

#[tokio::test]
async fn a_geotiff_whose_geoid_grid_is_missing_fails_naming_it() {
    let state = started_state().await;
    let tiff = geographic_tiff(&[(GEOGRAPHIC_TYPE_GEO_KEY, 4326), (VERTICAL_GEO_KEY, 5773)]);

    let uploaded = upload_dem(&state, "egm96.tif", &tiff, None).await;
    let job = settled_job(&state, job_id_of(&uploaded)).await;

    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(error.starts_with("dem_vertical_crs_unsupported"), "{error}");
    assert!(error.contains("EGM96 height"), "{error}");
    assert!(error.contains("us_nga_egm96_15.tif"), "{error}");
}

const UTM_SIDE: u32 = 51;
const UTM_METRES_PER_SAMPLE: f64 = 100.0;
const UTM_WEST_EASTING: f64 = 500_000.0;
const UTM_NORTH_NORTHING: f64 = 5_300_000.0;
const UTM_32_NORTH: u16 = 32632;

fn utm_ramp_elevation(easting: f64) -> f64 {
    100.0 + 0.1 * (easting - UTM_WEST_EASTING)
}

fn utm_tiff() -> Vec<u8> {
    geotiff(
        UTM_SIDE,
        [UTM_WEST_EASTING, UTM_NORTH_NORTHING],
        UTM_METRES_PER_SAMPLE,
        &[(PROJECTED_TYPE_GEO_KEY, UTM_32_NORTH)],
        |_, column| {
            utm_ramp_elevation(UTM_WEST_EASTING + (column as f64 + 0.5) * UTM_METRES_PER_SAMPLE)
                as f32
        },
    )
}

#[tokio::test]
async fn a_projected_geotiff_is_reprojected_through_projicio() {
    const REPROJECTION_TOLERANCE_METRES: f64 = 1.0;

    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "utm.tif", &utm_tiff(), None).await;

    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    let [west, south, east, north] =
        [0, 1, 2, 3].map(|axis| layer["bounds"][axis].as_f64().unwrap());
    // the central meridian of zone 32 is 9 degrees east, where this grid starts
    assert!(
        (8.9..9.2).contains(&west) && (8.9..9.2).contains(&east),
        "{west} {east}"
    );
    assert!(
        (47.0..48.5).contains(&south) && (47.0..48.5).contains(&north),
        "{south} {north}"
    );

    let coord = deepest_tile_at(&layer, (west + east) / 2.0, (south + north) / 2.0);
    let tile = fetch_tile(&state, &root, &coord).await;
    let to_utm = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(UTM_32_NORTH as u32))
        .route()
        .unwrap();
    let mut compared = 0;
    for [longitude, latitude, height] in tile.vertices(&coord) {
        let utm = to_utm
            .apply(Coord3D {
                x: longitude,
                y: latitude,
                z: 0.0,
            })
            .unwrap();
        // one sample in from the source grid on every side, clear of the fill around it
        let inset = 1.5 * UTM_METRES_PER_SAMPLE;
        let width = UTM_SIDE as f64 * UTM_METRES_PER_SAMPLE;
        let in_grid = (UTM_WEST_EASTING + inset..UTM_WEST_EASTING + width - inset).contains(&utm.x)
            && (UTM_NORTH_NORTHING - width + inset..UTM_NORTH_NORTHING - inset).contains(&utm.y);
        if !in_grid {
            continue;
        }
        compared += 1;
        let expected = utm_ramp_elevation(utm.x);
        assert!(
            (height - expected).abs() < REPROJECTION_TOLERANCE_METRES,
            "height {height} at ({longitude}, {latitude}), expected {expected}"
        );
    }
    assert!(compared > 0, "no vertex of {coord:?} fell inside the grid");
}

// the export routes read the tenant off the subject, which has to be a uuid
fn export_admin() -> String {
    common::token(&Uuid::new_v4().to_string(), "admin")
}

async fn exporter_get(
    state: &Arc<AppState>,
    uri: &str,
    exporter: &str,
) -> axum::response::Response {
    router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("authorization", format!("Bearer {exporter}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn settled_terrain_export(
    state: &Arc<AppState>,
    asset_id: Uuid,
    exporter: &str,
) -> serde_json::Value {
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/exports")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {exporter}"))
                .body(Body::from(
                    serde_json::json!({ "asset_id": asset_id, "format": "terrain_bundle" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let job: serde_json::Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    let uri = format!("/api/v1/exports/{}", job["id"].as_str().unwrap());

    let deadline = std::time::Instant::now() + JOB_DEADLINE;
    loop {
        let response = exporter_get(state, &uri, exporter).await;
        assert_eq!(response.status(), StatusCode::OK);
        let job: serde_json::Value =
            serde_json::from_slice(&response_bytes(response).await).unwrap();
        if job["status"] != "Queued" && job["status"] != "Processing" {
            return job;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the export never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_terrain_export_of_a_projected_dem_is_in_degrees() {
    // the outer sample centres of the UTM grid, through the Krueger inverse series on WGS84
    const EXPECTED_BOUNDS: [f64; 4] =
        [9.000_667_806, 47.807_884_984, 9.067_506_733, 47.852_892_068];
    const BOUNDS_TOLERANCE_DEGREES: f64 = 1e-6;
    const GRID_CENTRE: [f64; 2] = [9.034_072_835, 47.830_393_422];
    const GRID_CENTRE_EASTING: f64 = 502_550.0;
    // level 12 vertices are 52 m apart here, so the nearest is within 26 m and 2.6 m of climb
    const CENTRE_HEIGHT_TOLERANCE_METRES: f64 = 4.0;

    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "utm.tif", &utm_tiff(), None).await;
    let exporter = export_admin();
    let job = settled_terrain_export(&state, asset_id, &exporter).await;
    assert_eq!(job["status"], "Ready", "{job}");

    let response = exporter_get(&state, job["download_url"].as_str().unwrap(), &exporter).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut archive = zip::ZipArchive::new(Cursor::new(response_bytes(response).await)).unwrap();
    let mut entry = |name: &str| {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name(name).unwrap(), &mut bytes).unwrap();
        bytes
    };

    let layer: serde_json::Value = serde_json::from_slice(&entry("layer.json")).unwrap();
    for (axis, expected) in EXPECTED_BOUNDS.iter().enumerate() {
        let bound = layer["bounds"][axis].as_f64().unwrap();
        assert!(
            (bound - expected).abs() < BOUNDS_TOLERANCE_DEGREES,
            "{bound} vs {expected}"
        );
    }

    let [longitude, latitude] = GRID_CENTRE;
    let coord = deepest_tile_at(&layer, longitude, latitude);
    let tile = decode_tile(&entry(&format!(
        "{}/{}/{}.terrain",
        coord.zoom, coord.x, coord.y
    )));
    let distance_to_centre =
        |vertex: &[f64; 3]| (vertex[0] - longitude).hypot(vertex[1] - latitude);
    let nearest = tile
        .vertices(&coord)
        .into_iter()
        .min_by(|a, b| distance_to_centre(a).total_cmp(&distance_to_centre(b)))
        .unwrap();
    let expected = utm_ramp_elevation(GRID_CENTRE_EASTING);
    assert!(
        (nearest[2] - expected).abs() < CENTRE_HEIGHT_TOLERANCE_METRES,
        "height {} at the grid centre, expected {expected}",
        nearest[2]
    );
}

#[tokio::test]
async fn a_terrain_export_fails_when_the_dem_could_not_be_tiled() {
    let state = started_state().await;
    let uploaded = upload_dem(&state, "bare.tif", &geographic_tiff(&[]), None).await;
    let tiling = settled_job(&state, job_id_of(&uploaded)).await;
    assert_eq!(tiling.status, JobStatus::Failed);

    let asset_id = asset_id_of(&uploaded);
    let job = settled_terrain_export(&state, asset_id, &export_admin()).await;
    let reason = job["status"]["Failed"].as_str().expect("a failed export");
    assert!(
        reason.contains(&format!("/api/v1/assets/{asset_id}/jobs")),
        "{reason}"
    );
}

#[tokio::test]
async fn a_geotiff_with_no_crs_is_refused_until_the_upload_names_one() {
    let state = started_state().await;
    let tiff = geographic_tiff(&[]);

    let uploaded = upload_dem(&state, "bare.tif", &tiff, None).await;
    let job = settled_job(&state, job_id_of(&uploaded)).await;
    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(error.starts_with("dem_no_crs"), "{error}");

    let asset_id = asset_id_of(&uploaded);
    let asset = state.db.get_asset(asset_id).await.unwrap().unwrap();
    assert!(matches!(asset.status, AssetStatus::DataError));

    let response = editor_request(&state, "GET", &format!("/v1/assets/{asset_id}/endpoint")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: serde_json::Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("/api/v1/assets/{asset_id}/jobs")),
        "{message}"
    );

    let asset_id = uploaded_and_tiled(&state, "bare.tif", &tiff, Some("EPSG:4326")).await;
    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    let coord = deepest_tile_at(&layer, 7.5, 43.5);
    let tile = fetch_tile(&state, &root, &coord).await;
    assert!(tile.max_height > tile.min_height);
}

#[tokio::test]
async fn a_crs_that_is_no_epsg_code_is_refused_naming_it() {
    let state = started_state().await;
    let uploaded = upload_dem(&state, "N47E011.hgt", &hgt_ramp(), Some("utm32")).await;
    let job = settled_job(&state, job_id_of(&uploaded)).await;
    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(error.starts_with("dem_crs_unsupported"), "{error}");
    assert!(error.contains("utm32"), "{error}");
}

#[tokio::test]
async fn a_dem_over_the_sample_cap_fails_its_job_by_name() {
    const OVERSIZED_SIDE: u64 = 4801;
    let state = started_state().await;
    let asset_id = Uuid::new_v4();
    let input_dir = state.data_dir.join(asset_id.to_string()).join("input");
    std::fs::create_dir_all(&input_dir).unwrap();
    let input = input_dir.join("N47E011.hgt");
    std::fs::File::create(&input)
        .unwrap()
        .set_len(2 * OVERSIZED_SIDE * OVERSIZED_SIDE)
        .unwrap();
    state
        .db
        .create_asset(&Asset {
            id: asset_id,
            name: "N47E011.hgt".into(),
            asset_type: AssetType::Terrain,
            status: AssetStatus::Uploading,
            created_at: jiff::Timestamp::now(),
            tile_count: 0,
            size_bytes: 0,
            description: String::new(),
            tags: vec![],
            owner_id: None,
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            converted_from_revit: false,
        })
        .await
        .unwrap();
    let job = state
        .job_queue
        .submit(
            asset_id,
            input.to_string_lossy().into_owned(),
            ModelPlacement::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        )
        .await
        .unwrap();

    let job = settled_job(&state, job.id).await;
    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(error.starts_with("dem_too_large"), "{error}");
    assert!(
        !state
            .data_dir
            .join("tilings")
            .join(asset_id.to_string())
            .exists()
    );
}

#[tokio::test]
async fn a_retile_rebuilds_the_bundle_and_leaves_no_staging_behind() {
    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    let bundle_dir = common::live_tileset_dir(&state, asset_id).await;
    let stray = bundle_dir.join("stray-file");
    std::fs::write(&stray, b"from the earlier bundle").unwrap();

    let response = editor_request(&state, "POST", &format!("/api/v1/assets/{asset_id}/tile")).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let job: serde_json::Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    let job = settled_job(
        &state,
        Uuid::parse_str(job["id"].as_str().unwrap()).unwrap(),
    )
    .await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);

    let rebuilt = common::live_tileset_dir(&state, asset_id).await;
    assert!(!rebuilt.join("stray-file").exists());
    assert!(rebuilt.join("layer.json").is_file());
    assert!(
        !state
            .data_dir
            .join(asset_id.to_string())
            .join("tiling-in-progress")
            .exists()
    );
}

#[tokio::test]
async fn a_rebuild_reads_the_crs_the_upload_named() {
    let state = started_state().await;
    let tiff = geographic_tiff(&[]);
    let asset_id = uploaded_and_tiled(&state, "bare.tif", &tiff, Some("EPSG:4326")).await;

    let response = editor_request(&state, "POST", &format!("/api/v1/assets/{asset_id}/tile")).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let job: serde_json::Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    let job = settled_job(
        &state,
        Uuid::parse_str(job["id"].as_str().unwrap()).unwrap(),
    )
    .await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert_eq!(job.placement.crs.as_deref(), Some("EPSG:4326"));
}

#[tokio::test]
async fn deleting_the_asset_takes_its_bundle_with_it() {
    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    let root = terrain_root(&state, asset_id).await;

    let response = editor_request(&state, "DELETE", &format!("/api/v1/assets/{asset_id}")).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let layer = anonymous_get(&state, &bundle_file(&root, "layer.json")).await;
    assert_eq!(layer.status(), StatusCode::NOT_FOUND);
    assert!(
        !state
            .data_dir
            .join("tilings")
            .join(asset_id.to_string())
            .exists()
    );
}

#[tokio::test]
async fn an_uploaded_dem_is_tiled_with_normals_and_no_mask_without_a_water_source() {
    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    assert_eq!(layer["extensions"], serde_json::json!(["octvertexnormals"]));

    let coord = deepest_tile_at(&layer, 11.5, 47.5);
    let plain = fetch_tile(&state, &root, &coord).await;
    assert!(plain.octahedral_normals.is_none());

    let file = format!("{}/{}/{}.terrain", coord.zoom, coord.x, coord.y);
    let uri = format!(
        "{}&extensions=octvertexnormals-watermask",
        bundle_file(&root, &file)
    );
    let tile = decode_tile(&response_bytes(anonymous_get(&state, &uri).await).await);
    assert_eq!(tile.octahedral_normals.unwrap().len(), tile.u.len());
    assert!(tile.water_mask.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_uploaded_dem_takes_its_water_mask_from_global_terrain() {
    // no copernicus cell answers here, which copernicus documents as ocean
    let app = axum::Router::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cache = tempfile::tempdir().unwrap();
    let state = common::test_state_with_global_terrain(
        tiletopia_server::global_terrain::GlobalTerrain::new(
            tiletopia_server::global_terrain::GlobalTerrainSettings {
                dem_url: Some(base.clone()),
                geoid_url: Some(format!("{base}/geoid.tif")),
                coarse_url: None,
                cache_dir: Some(cache.path().to_path_buf()),
                cache_bytes: 1 << 20,
                ion_asset_id: None,
                bathymetry_ion_asset_id: None,
            },
        ),
    )
    .await;
    Arc::clone(&state.job_queue).start().await;

    // 257 samples across a degree take the bundle past level 7, where the masks start
    const SIDE: u32 = 257;
    let pixel = 1.0 / f64::from(SIDE - 1);
    let dem = geotiff(
        SIDE,
        [11.0, 48.0],
        pixel,
        &[(GEOGRAPHIC_TYPE_GEO_KEY, 4326)],
        |row, column| (row + column) as f32,
    );
    let asset_id = uploaded_and_tiled(&state, "alps.tif", &dem, None).await;
    let root = terrain_root(&state, asset_id).await;
    let layer = layer_json(&state, &root).await;
    assert_eq!(
        layer["extensions"],
        serde_json::json!(["octvertexnormals", "watermask"])
    );
    let coord = deepest_tile_at(&layer, 11.5, 47.5);
    assert!(coord.zoom >= 7, "{coord:?}");
    let file = format!("{}/{}/{}.terrain", coord.zoom, coord.x, coord.y);
    let uri = format!(
        "{}&extensions=octvertexnormals-watermask",
        bundle_file(&root, &file)
    );
    let tile = decode_tile(&response_bytes(anonymous_get(&state, &uri).await).await);
    assert_eq!(tile.water_mask.unwrap(), [255]);
}

async fn tile_again(state: &Arc<AppState>, asset_id: Uuid) -> JobRecord {
    let response = editor_request(state, "POST", &format!("/api/v1/assets/{asset_id}/tile")).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let job: serde_json::Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    settled_job(state, job["id"].as_str().unwrap().parse().unwrap()).await
}

async fn wait_for_one_tiling(state: &Arc<AppState>, asset_id: Uuid) -> String {
    let deadline = std::time::Instant::now() + JOB_DEADLINE;
    loop {
        let tilings: Vec<String> = sqlx::query_scalar("SELECT id FROM tilings WHERE asset_id = ?")
            .bind(asset_id.to_string())
            .fetch_all(&state.db.pool)
            .await
            .unwrap();
        if let [tiling] = tilings.as_slice() {
            return tiling.clone();
        }
        assert!(std::time::Instant::now() < deadline, "{tilings:?}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_re_tile_leaves_the_old_terrain_served() {
    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    let root = terrain_root(&state, asset_id).await;
    let before = layer_json(&state, &root).await;
    let live = common::live_tileset_dir(&state, asset_id).await;
    let input = state
        .data_dir
        .join(asset_id.to_string())
        .join("input/N47E011.hgt");
    std::fs::write(input, "no longer a DEM").unwrap();

    let job = tile_again(&state, asset_id).await;

    assert_eq!(job.status, JobStatus::Failed);
    assert_eq!(common::live_tileset_dir(&state, asset_id).await, live);
    assert_eq!(layer_json(&state, &root).await, before);
    fetch_tile(&state, &root, &deepest_tile_at(&before, 11.5, 47.5)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn re_tiling_switches_while_terrain_is_read_and_removes_the_old_folder() {
    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    let root = terrain_root(&state, asset_id).await;
    let coord = Arc::new(deepest_tile_at(
        &layer_json(&state, &root).await,
        11.5,
        47.5,
    ));
    let first = common::live_tileset_dir(&state, asset_id).await;
    let is_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (state, root) = (Arc::clone(&state), root.clone());
            let (coord, is_done) = (Arc::clone(&coord), Arc::clone(&is_done));
            tokio::spawn(async move {
                while !is_done.load(std::sync::atomic::Ordering::Relaxed) {
                    layer_json(&state, &root).await;
                    fetch_tile(&state, &root, &coord).await;
                }
            })
        })
        .collect();

    let mut newest = String::new();
    for _ in 0..5 {
        let job = tile_again(&state, asset_id).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
        newest = job.id.to_string();
        let live = common::live_tileset_dir(&state, asset_id).await;
        assert!(live.ends_with(&newest));
    }
    is_done.store(true, std::sync::atomic::Ordering::Relaxed);
    for reader in readers {
        reader.await.unwrap();
    }

    assert_eq!(wait_for_one_tiling(&state, asset_id).await, newest);
    assert!(!first.exists());
    assert!(!state.data_dir.join("terrain_bundles").exists());
}

#[tokio::test]
async fn a_terrain_path_stays_in_the_folder() {
    let state = started_state().await;
    let asset_id = uploaded_and_tiled(&state, "N47E011.hgt", &hgt_ramp(), None).await;
    let live = common::live_tileset_dir(&state, asset_id).await;
    std::fs::create_dir(state.data_dir.join("terrain_bundles")).unwrap();
    for directory in [live.parent().unwrap(), state.data_dir.as_path()] {
        std::fs::write(directory.join("private.txt"), "private").unwrap();
        std::fs::write(directory.join("layer.json"), "private").unwrap();
    }
    let bundles = "/api/v1/terrain/bundles";
    for uri in [
        format!("{bundles}/{asset_id}/0/0/..%2F..%2F..%2Fprivate.txt"),
        format!("{bundles}/{asset_id}/..%2F../0/private.txt"),
        format!("{bundles}/{asset_id}%2F../layer.json"),
        format!("{bundles}/{asset_id}%2F..%2F..%2F../layer.json"),
        format!("{bundles}/%2E%2E/layer.json"),
    ] {
        let response = editor_request(&state, "GET", &uri).await;
        assert!(
            response.status().is_client_error(),
            "{uri}: {}",
            response.status()
        );
        assert_ne!(response_bytes(response).await, b"private", "{uri}");
    }
}
