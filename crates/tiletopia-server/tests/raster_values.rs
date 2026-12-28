mod common;

use std::io::Cursor;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, token};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog_bands,
};
use tiff::encoder::{TiffEncoder, colortype::RGBA8};
use tiff::tags::Tag;
use tiletopia_server::{AppState, router};
use tower::ServiceExt;

const NODATA: f64 = -9999.0;

// a user reads one table at a time, and the tests of this file run beside each other
fn owner_name() -> String {
    std::thread::current().name().unwrap().to_string()
}

fn owner() -> String {
    token(&owner_name(), "editor")
}

async fn answer(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, Value) {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post(
    state: &Arc<AppState>,
    bearer: &str,
    route: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let request = Request::post(format!("/api/v1/{route}"))
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    answer(state, request).await
}

async fn values(state: &Arc<AppState>, raster: Value, points: Value) -> Value {
    let body = json!({ "raster": raster, "points": points });
    let (status, answer) = post(state, &owner(), "raster-values", &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer["values"].clone()
}

async fn statistics(
    state: &Arc<AppState>,
    raster: Value,
    polygons: &[Value],
    names: &[&str],
) -> Value {
    let body = json!({ "raster": raster, "polygons": polygons, "statistics": names });
    let (status, answer) = post(state, &owner(), "raster-statistics", &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    answer["polygons"].clone()
}

async fn uploaded(state: &Arc<AppState>, tiff: Vec<u8>) -> Value {
    let boundary = "rastervaluesboundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"asset_type\"\r\n\r\nimagery\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"raster.tif\"\r\n\r\n"
    )
    .into_bytes();
    body.extend(tiff);
    body.extend(format!("\r\n--{boundary}--\r\n").into_bytes());
    let request = Request::post("/api/v1/assets")
        .header("authorization", format!("Bearer {}", owner()))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let (status, asset) = answer(state, request).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    json!({ "asset": asset["id"] })
}

struct Grid {
    columns: usize,
    rows: usize,
    west: f64,
    north: f64,
    cell_width: f64,
    cell_height: f64,
    crs: GeoKeyDirectory,
}

const EIGHT_BY_SIX: fn() -> Grid = || Grid {
    columns: 8,
    rows: 6,
    west: 7.0,
    north: 47.0,
    cell_width: 0.01,
    cell_height: 0.01,
    crs: GeoKeyDirectory::geographic(4326),
};

fn cog(grid: Grid, bands: &[&dyn Fn(usize, usize) -> f64]) -> Vec<u8> {
    let rasters = bands
        .iter()
        .map(|value| {
            let cells = (0..grid.columns * grid.rows)
                .map(|index| value(index / grid.columns, index % grid.columns))
                .collect();
            Raster::from_vec(grid.columns, grid.rows, cells, grid.cell_width, NODATA).unwrap()
        })
        .collect();
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 1,
        geo_keys: grid.crs,
        origin_x: grid.west,
        origin_y: grid.north,
        pixel_width: grid.cell_width,
        pixel_height: grid.cell_height,
        compression: Compression::Deflate,
        nodata: Some(terrano_core::Nodata::F64(NODATA)),
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let mut bytes = Cursor::new(Vec::new());
    write_cog_bands(&BandedRaster::new(rasters).unwrap(), &params, &mut bytes).unwrap();
    bytes.into_inner()
}

// 10 for each row and 1 for each column, and no value in row 1, column 2
fn row_and_column(row: usize, column: usize) -> f64 {
    match (row, column) {
        (1, 2) => NODATA,
        _ => (row * 10 + column) as f64,
    }
}

fn rectangle(west: f64, south: f64, east: f64, north: f64) -> Value {
    let ring = [
        [west, south],
        [east, south],
        [east, north],
        [west, north],
        [west, south],
    ];
    json!({ "type": "Polygon", "coordinates": [ring] })
}

#[tokio::test]
async fn points_get_the_stored_cell_of_every_band() {
    let state = test_state().await;
    let tenths = |row: usize, column: usize| (row * 10 + column) as f64 / 10.0;
    let raster = uploaded(&state, cog(EIGHT_BY_SIX(), &[&row_and_column, &tenths])).await;
    let points = json!([
        [7.035, 46.985],
        // the same cell close to its corner
        [7.0301, 46.9899],
        [7.025, 46.985],
        [7.5, 46.985],
        [-120.0, -30.0],
        // the lower right corner of the raster
        [7.08, 46.94],
    ]);
    assert_eq!(
        values(&state, raster, points).await,
        json!([
            [13.0, 1.3],
            [13.0, 1.3],
            [null, 1.2],
            null,
            null,
            [57.0, 5.7]
        ])
    );
}

#[tokio::test]
async fn polygons_get_the_cells_with_their_centre_inside() {
    let state = test_state().await;
    let raster = uploaded(&state, cog(EIGHT_BY_SIX(), &[&row_and_column])).await;
    let rows_1_and_2 = rectangle(7.012, 46.972, 7.04, 46.988);
    let polygons = [
        // cells 11, 13, 21, 22, 23, and 12 has no value
        rows_1_and_2.clone(),
        // the same cells again, since polygons can overlap
        rows_1_and_2,
        rectangle(7.0251, 46.9851, 7.0299, 46.9899),
        rectangle(9.0, 46.0, 9.1, 46.1),
        // cells 0 and 10, the rest of it is outside
        rectangle(6.0, 46.98, 7.01, 48.0),
    ];
    let names = [
        "count",
        "mean",
        "minimum",
        "maximum",
        "sum",
        "median",
        "standard_deviation",
        "most_common",
    ];
    let found = statistics(&state, raster, &polygons, &names).await;
    let first = &found[0][0];
    let expected = [("count", 5.0), ("mean", 18.0), ("sum", 90.0)]
        .into_iter()
        .chain([("minimum", 11.0), ("maximum", 23.0), ("median", 21.0)]);
    for (name, value) in expected {
        assert_eq!(first[name], value, "{name}");
    }
    // distances to 18 of -7, -5, 3, 4 and 5
    let deviation = first["standard_deviation"].as_f64().unwrap();
    assert!((deviation - (124.0_f64 / 5.0).sqrt()).abs() < 1e-12);
    // every value is there once
    assert_eq!(first["most_common"], 11.0);
    assert_eq!(found[1], found[0]);
    for empty in [&found[2][0], &found[3][0]] {
        assert_eq!(empty["count"], 0.0);
        assert!(names[1..].iter().all(|name| empty[*name].is_null()));
    }
    assert_eq!(found[4][0]["count"], 2.0);
    assert_eq!(found[4][0]["mean"], 5.0);
}

#[tokio::test]
async fn cells_that_are_not_square_count_once() {
    let state = test_state().await;
    let grid = Grid {
        cell_width: 0.03,
        ..EIGHT_BY_SIX()
    };
    let raster = uploaded(&state, cog(grid, &[&row_and_column])).await;
    // the cells 31, 32, 41 and 42
    let polygon = rectangle(7.03, 46.95, 7.09, 46.97);
    let found = statistics(&state, raster.clone(), &[polygon], &["count", "sum"]).await;
    assert_eq!(found, json!([[{ "count": 4.0, "sum": 146.0 }]]));
    let points = json!([[7.0899, 46.9501], [7.0901, 46.9501]]);
    assert_eq!(
        values(&state, raster, points).await,
        json!([[42.0], [43.0]])
    );
}

#[tokio::test]
async fn a_projected_raster_is_read_at_longitudes_and_latitudes() {
    let state = test_state().await;
    let grid = Grid {
        columns: 10,
        rows: 10,
        west: 500_000.0,
        north: 10_000.0,
        cell_width: 1000.0,
        cell_height: 1000.0,
        crs: GeoKeyDirectory::projected(32632),
    };
    let raster = uploaded(&state, cog(grid, &[&row_and_column])).await;
    // utm zone 32 starts its eastings of 500 km at 9 east, a degree is 111.3 km there and 110.6 km northwards
    let (column_2, row_4) = (9.0 + 2.5 / 111.3, 5.5 / 110.6);
    let corner = |kilometres: f64| (9.0 + kilometres / 111.3, kilometres / 110.6);
    // the centres of columns 2 and 3 and of rows 4 and 5 are inside
    let polygon = rectangle(corner(2.0).0, corner(4.0).1, corner(4.0).0, corner(6.0).1);
    // the other side of the earth has the same easting in a transverse mercator
    let points = json!([[column_2, row_4], [column_2 - 180.0, row_4]]);
    assert_eq!(
        values(&state, raster.clone(), points).await,
        json!([[42.0], null])
    );
    let found = statistics(&state, raster, &[polygon], &["count", "mean"]).await;
    assert_eq!(found, json!([[{ "count": 4.0, "mean": 47.5 }]]));
}

#[tokio::test]
async fn the_median_of_a_large_polygon_is_its_middle_value() {
    const SIDE: usize = 1100;
    let state = test_state().await;
    let grid = Grid {
        columns: SIDE,
        rows: SIDE,
        cell_width: 0.0001,
        cell_height: 0.0001,
        ..EIGHT_BY_SIX()
    };
    // 7919 is prime, so every number from 0 to 1,209,999 is in one cell
    let shuffled =
        |row: usize, column: usize| ((row * SIDE + column) * 7919 % (SIDE * SIDE)) as f64;
    let raster = uploaded(&state, cog(grid, &[&shuffled])).await;
    let polygon = rectangle(6.9, 46.8, 7.2, 47.1);
    let names = ["count", "mean", "median"];
    let found = statistics(&state, raster, &[polygon], &names).await;
    let middle = 604_999.5;
    assert_eq!(found[0][0]["count"], (SIDE * SIDE) as f64);
    assert_eq!(found[0][0]["median"], middle);
    assert!((found[0][0]["mean"].as_f64().unwrap() - middle).abs() < 1e-6);
}

#[tokio::test]
async fn transparent_pixels_have_no_value() {
    let state = test_state().await;
    let mut tiff = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut tiff).unwrap();
    let mut image = encoder.new_image::<RGBA8>(2, 1).unwrap();
    let tags = image.encoder();
    const UNASSOCIATED_ALPHA: u16 = 2;
    tags.write_tag(Tag::ExtraSamples, UNASSOCIATED_ALPHA)
        .unwrap();
    tags.write_tag(Tag::ModelPixelScaleTag, &[0.01, 0.01, 0.0][..])
        .unwrap();
    tags.write_tag(Tag::ModelTiepointTag, &[0.0, 0.0, 0.0, 7.0, 47.0, 0.0][..])
        .unwrap();
    let geo_keys: [u16; 12] = [1, 1, 0, 2, 1024, 0, 1, 2, 2048, 0, 1, 4326];
    tags.write_tag(Tag::GeoKeyDirectoryTag, &geo_keys[..])
        .unwrap();
    image.write_data(&[1, 2, 3, 255, 4, 5, 6, 0]).unwrap();
    let raster = uploaded(&state, tiff.into_inner()).await;
    let points = json!([[7.005, 46.995], [7.015, 46.995]]);
    assert_eq!(
        values(&state, raster, points).await,
        json!([[1.0, 2.0, 3.0], [null, null, null]])
    );
}

#[tokio::test]
async fn terrain_has_the_height_of_the_elevation_route() {
    const SAMPLES: usize = 601;
    let state = test_state().await;
    let directory = state.data_dir.join("dem");
    std::fs::create_dir_all(&directory).unwrap();
    // counted from the south west corner
    let height = |row: usize, column: usize| (row * 3 + column * 2 + row * column % 17) as f32;
    let heights: Vec<u8> = (0..SAMPLES * SAMPLES)
        .flat_map(|index| height(index / SAMPLES, index % SAMPLES).to_le_bytes())
        .collect();
    std::fs::write(directory.join("46_7.bin"), heights).unwrap();

    let (longitude, latitude) = (7.123_45, 46.543_21);
    let click = Request::get(format!(
        "/api/v1/elevation/point?lat={latitude}&lon={longitude}"
    ))
    .header("authorization", format!("Bearer {}", owner()))
    .body(Body::empty())
    .unwrap();
    let (status, elevation) = answer(&state, click).await;
    assert_eq!(status, StatusCode::OK, "{elevation}");
    let points = json!([[longitude, latitude]]);
    let found = values(&state, json!("terrain"), points).await;
    let difference = found[0][0].as_f64().unwrap() - elevation["elevation_m"].as_f64().unwrap();
    assert!(difference.abs() < 1e-3, "{found} {elevation}");

    // 360 by 180 cells of an arc second
    let polygon = rectangle(7.1, 46.5, 7.2, 46.55);
    let names = ["count", "minimum"];
    let found = statistics(&state, json!("terrain"), &[polygon], &names).await;
    assert_eq!(found[0][0]["count"], 64_800.0);
    // row 300 and column 60 of the file are the south west corner of the polygon
    let corner = found[0][0]["minimum"].as_f64().unwrap() - 1020.0;
    assert!((0.0..20.0).contains(&corner), "{corner}");
}

#[tokio::test]
async fn only_the_owner_reads_values_and_a_reading_chat_token_is_enough() {
    let state = test_state().await;
    let raster = uploaded(&state, cog(EIGHT_BY_SIX(), &[&row_and_column])).await;
    let points = json!({ "raster": raster, "points": [[7.035, 46.985]] });
    let polygons = json!({
        "raster": raster,
        "polygons": [rectangle(7.0, 46.9, 7.1, 47.0)],
        "statistics": ["count"],
    });
    let chat = |scopes: Value| {
        let claims = json!({
            "sub": owner_name(), "exp": jiff::Timestamp::now().as_second() + 300,
            "token_use": "tool", "scope": scopes,
        });
        let key = jsonwebtoken::EncodingKey::from_secret(common::signing_secret().as_bytes());
        jsonwebtoken::encode(&jsonwebtoken::Header::default(), &claims, &key.unwrap()).unwrap()
    };
    let callers = [
        (token(&owner_name(), "viewer"), StatusCode::OK),
        (token("stranger", "editor"), StatusCode::NOT_FOUND),
        (chat(json!(["tiletopia:read"])), StatusCode::OK),
        (chat(json!(["ptolemy:read"])), StatusCode::FORBIDDEN),
        ("no token".to_string(), StatusCode::UNAUTHORIZED),
    ];
    for (caller, expected) in callers {
        for (route, body) in [("raster-values", &points), ("raster-statistics", &polygons)] {
            let (status, answer) = post(&state, &caller, route, body).await;
            assert_eq!(status, expected, "{route} {answer}");
        }
    }
}

#[tokio::test]
async fn requests_past_a_limit_are_refused_by_name() {
    let state = test_state().await;
    let raster = uploaded(&state, cog(EIGHT_BY_SIX(), &[&row_and_column])).await;
    let points = |points: Value| json!({ "raster": raster, "points": points });
    let polygons = |raster: &Value, polygon: Value, count: usize| json!({ "raster": raster, "polygons": vec![polygon; count], "statistics": ["mean"] });
    let small = rectangle(7.0, 46.9, 7.1, 47.0);
    let refusals = [
        (
            "raster-values",
            points(json!(vec![[7.0, 46.9]; 10_001])),
            StatusCode::PAYLOAD_TOO_LARGE,
            "takes 10000",
        ),
        (
            "raster-values",
            points(json!([[7.0, 46.9], [181.0, 0.0]])),
            StatusCode::BAD_REQUEST,
            "point 2 is not a longitude",
        ),
        (
            "raster-statistics",
            polygons(&raster, small, 1001),
            StatusCode::PAYLOAD_TOO_LARGE,
            "takes 1000",
        ),
        (
            "raster-statistics",
            polygons(
                &raster,
                json!({ "type": "Point", "coordinates": [7, 46] }),
                1,
            ),
            StatusCode::BAD_REQUEST,
            "unknown variant `Point`",
        ),
    ];
    for (route, body, expected, text) in refusals {
        let (status, answer) = post(&state, &owner(), route, &body).await;
        assert_eq!(status, expected, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains(text), "{answer}");
    }

    // 6 by 6 degrees of terrain are 467 million cells
    std::fs::create_dir_all(state.data_dir.join("dem")).unwrap();
    std::fs::write(state.data_dir.join("dem/46_7.bin"), [0; 16]).unwrap();
    let large = polygons(&json!("terrain"), rectangle(5.0, 44.0, 11.0, 50.0), 1);
    let (status, answer) = post(&state, &owner(), "raster-statistics", &large).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{answer}");
    let text = answer["error"].as_str().unwrap();
    assert!(text.contains("one request reads 134 million"), "{text}");
}
