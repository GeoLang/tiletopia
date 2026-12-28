use std::path::Path;

use reqwest::StatusCode;
use reqwest::blocking::{Response, multipart};
use serde_json::{Value, json};
use terrano_core::{
    CogParams, Compression, GeoKeyDirectory, Nodata, Raster, SampleFormat, write_cog,
};

use super::{GEOID_GRIDS, Server, StartedOp, body, editor, token};

#[path = "raw_radar.rs"]
mod raw_radar;

// sample = 200 + 200 ((longitude - 7.5) / 0.01 + 0.4 (height - 500) / 500), line = 200 - 200 (latitude - 46.5) / 0.007
const RPB: &str = include_str!("level.RPB");
const SIDE: usize = 400;
const GROUND: f64 = 40.0;
const ROOF: f64 = 900.0;
// a bright square of 9 pixels a side around this pixel
const ROOF_PIXEL: [usize; 2] = [120, 260];
const GEOID_METRES: f64 = 40.0;

// where the roof is when the terrain is this high above the ellipsoid
fn roof_at(ellipsoid_height: f64) -> [f64; 2] {
    let [column, row] = ROOF_PIXEL.map(|index| index as f64);
    [
        7.5 + 0.01 * ((column - 200.0) / 200.0 - 0.4 * (ellipsoid_height - 500.0) / 500.0),
        46.5 - 0.007 * (row - 200.0) / 200.0,
    ]
}

fn geotiff(side: usize, params: CogParams, value: impl Fn(usize, usize) -> f64) -> Vec<u8> {
    let values = (0..side * side)
        .map(|index| value(index % side, index / side))
        .collect();
    let raster = Raster::from_vec(side, side, values, 1.0, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        compression: Compression::Deflate,
        ..params
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &params, &mut bytes).unwrap();
    bytes.into_inner()
}

fn photo() -> Vec<u8> {
    let params = CogParams {
        overview_levels: 0,
        format: SampleFormat::U16,
        nodata: Some(Nodata::F64(0.0)),
        ..CogParams::default()
    };
    geotiff(SIDE, params, |column, row| {
        let [roof_column, roof_row] = ROOF_PIXEL;
        match column.abs_diff(roof_column).max(row.abs_diff(roof_row)) <= 4 {
            true => ROOF,
            false => GROUND,
        }
    })
}

// 100 m cells of one height around 7.5 east and 46.5 north
fn level_terrain(height: f64, columns_to_the_east: f64) -> Vec<u8> {
    let params = CogParams {
        overview_levels: 1,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 380_000.0 + columns_to_the_east * 100.0,
        origin_y: 5_155_000.0,
        pixel_width: 100.0,
        pixel_height: 100.0,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    geotiff(100, params, |_, _| height)
}

fn write_level_geoid(directory: &Path) {
    // gtx files start with the south west node, the steps in degrees, and the rows and columns
    let mut gtx: Vec<u8> = [45.0, 5.0, 1.0, 1.0].map(f64::to_be_bytes).concat();
    gtx.extend([3i32, 4].map(i32::to_be_bytes).concat());
    gtx.extend([GEOID_METRES as f32; 12].map(f32::to_be_bytes).concat());
    std::fs::write(directory.join("egm96_15.gtx"), gtx).unwrap();
}

fn stage_level_terrain(server: &Server, tile: &str, height: f32) {
    let directory = server.data_dir.path().join("dem");
    std::fs::create_dir_all(&directory).unwrap();
    let heights: Vec<u8> = std::iter::repeat_n(height.to_le_bytes(), 101 * 101)
        .flatten()
        .collect();
    std::fs::write(directory.join(tile), heights).unwrap();
}

fn server_with_a_geoid() -> Server {
    let server = Server::start();
    let grids = server.data_dir.path().join(GEOID_GRIDS);
    std::fs::create_dir(&grids).unwrap();
    write_level_geoid(&grids);
    server
}

fn upload_scene(server: &Server, bearer: &str, files: &[(&str, Vec<u8>)]) -> Response {
    let form = files
        .iter()
        .fold(multipart::Form::new(), |form, (name, bytes)| {
            let part = multipart::Part::bytes(bytes.clone()).file_name(name.to_string());
            form.part("file", part)
        });
    server
        .http
        .post(format!("{}/api/v1/scenes", server.address))
        .bearer_auth(bearer)
        .multipart(form)
        .send()
        .unwrap()
}

fn uploaded_photo(server: &Server, bearer: &str) -> String {
    let files = [("photo.tif", photo()), ("photo.RPB", RPB.into())];
    let scene = body(upload_scene(server, bearer, &files), StatusCode::CREATED);
    scene["id"].as_str().unwrap().to_string()
}

fn run_scene(server: &Server, bearer: &str, scene: &str, settings: Value) -> Response {
    let mut request = json!({ "image": "photo.tif" });
    let settings = settings.as_object().unwrap().clone();
    request.as_object_mut().unwrap().extend(settings);
    server.post(
        &format!("/api/v1/scenes/{scene}/orthorectify"),
        bearer,
        &request,
    )
}

fn bands_at(server: &Server, bearer: &str, asset: &str, places: &[[f64; 2]]) -> Vec<Value> {
    let request = json!({ "raster": { "asset": asset }, "points": places });
    let answer = server.post("/api/v1/raster-values", bearer, &request);
    let answer = body(answer, StatusCode::OK);
    answer["values"].as_array().unwrap().clone()
}

fn values_at(server: &Server, bearer: &str, asset: &str, places: &[[f64; 2]]) -> Vec<Value> {
    let bands = bands_at(server, bearer, asset, places);
    bands.iter().map(|bands| bands[0].clone()).collect()
}

fn assert_roof_stands_at(server: &Server, bearer: &str, asset: &str, ellipsoid_height: f64) {
    let elsewhere = [-1.0, 1.0].map(|side| ellipsoid_height + side * GEOID_METRES);
    let [below, above] = elsewhere.map(roof_at);
    let found = values_at(
        server,
        bearer,
        asset,
        &[roof_at(ellipsoid_height), below, above],
    );
    let found: Vec<f64> = found.iter().map(|value| value.as_f64().unwrap()).collect();
    assert!((found[0] - ROOF).abs() < 5.0, "{found:?}");
    assert!((found[1] - GROUND).abs() < 5.0, "{found:?}");
    assert!((found[2] - GROUND).abs() < 5.0, "{found:?}");
}

#[test]
fn a_scene_is_set_onto_the_terrain_above_the_geoid_and_nobody_else_reads_it() {
    let server = server_with_a_geoid();
    stage_level_terrain(&server, "46_7.bin", 800.0);
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let without_rpc = [("photo.tif", photo())];
    let refused = upload_scene(&server, &owner, &without_rpc);
    let refused = body(refused, StatusCode::BAD_REQUEST);
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .starts_with("photo.tif: has no RPC numbers"),
        "{refused}"
    );
    let viewer = token("owner", json!({ "role": "viewer" }));
    let refused = upload_scene(&server, &viewer, &without_rpc);
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let scene = uploaded_photo(&server, &owner);
    let listed = |bearer: &str| {
        let scenes = body(server.get("/api/v1/scenes", bearer), StatusCode::OK);
        scenes["scenes"].as_array().unwrap().len()
    };
    assert_eq!((listed(&owner), listed(&stranger)), (1, 0));
    let refused = run_scene(&server, &stranger, &scene, json!({}));
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let delete = |bearer: &str| {
        let request = server
            .http
            .delete(format!("{}/api/v1/scenes/{scene}", server.address));
        request.bearer_auth(bearer).send().unwrap().status()
    };
    assert_eq!(delete(&stranger), StatusCode::NOT_FOUND);

    let started = StartedOp::of(run_scene(&server, &owner, &scene, json!({})));
    assert_eq!(started.grid["crs"], "EPSG:32632");
    server.done(&owner, &started);
    assert_roof_stands_at(&server, &owner, &started.asset, 800.0 + GEOID_METRES);
    let summary = server.summary_of_raster(&owner, &started.asset);
    assert_eq!(summary["kind"], "scene");
    assert_eq!(summary["share_of_scene"], 1.0);
    server.assert_hidden_from(
        &stranger,
        &[
            format!("/api/v1/assets/{}/raster.tif", started.asset),
            format!("/api/v1/jobs/{}", started.job),
        ],
    );

    assert_eq!(delete(&owner), StatusCode::NO_CONTENT);
    assert_eq!(listed(&owner), 0);
    let refused = run_scene(&server, &owner, &scene, json!({}));
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
}

#[test]
fn a_terrain_of_the_user_needs_to_say_what_its_heights_are_above() {
    let server = server_with_a_geoid();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let scene = uploaded_photo(&server, &owner);
    let on = |terrain: &str, settings: Value| {
        let mut all = json!({ "terrain": { "asset": terrain } });
        let settings = settings.as_object().unwrap().clone();
        all.as_object_mut().unwrap().extend(settings);
        run_scene(&server, &owner, &scene, all)
    };
    let refused = |answer: Response, status: StatusCode, reason: &str| {
        let answer = body(answer, status);
        assert!(
            answer["error"].as_str().unwrap().contains(reason),
            "{answer}"
        );
        answer
    };
    let terrain = server.upload(&owner, level_terrain(600.0, 0.0), multipart::Form::new());
    refused(
        on(&terrain, json!({})),
        StatusCode::BAD_REQUEST,
        "choose sea level or the ellipsoid",
    );
    let in_feet = json!({ "heights_above": "mean_sea_level", "metres_per_height_unit": 0.5 });
    for (settings, ellipsoid_height) in [
        (json!({ "heights_above": "wgs84" }), 600.0),
        (json!({ "heights_above": "mean_sea_level" }), 640.0),
        (in_feet, 340.0),
    ] {
        let started = StartedOp::of(on(&terrain, settings));
        server.done(&owner, &started);
        assert_roof_stands_at(&server, &owner, &started.asset, ellipsoid_height);
    }

    let above = json!({ "heights_above": "wgs84" });
    let of_a_stranger = server.upload(&stranger, level_terrain(600.0, 0.0), multipart::Form::new());
    refused(
        on(&of_a_stranger, above.clone()),
        StatusCode::NOT_FOUND,
        "no asset",
    );
    let far_away = server.upload(&owner, level_terrain(600.0, 500.0), multipart::Form::new());
    refused(
        on(&far_away, above.clone()),
        StatusCode::BAD_REQUEST,
        "does not reach the scene",
    );
    let too_fine = json!({ "heights_above": "wgs84", "cell_size": 0.02 });
    let answer = refused(
        on(&terrain, too_fine),
        StatusCode::BAD_REQUEST,
        "too large for cells",
    );
    let finest = answer["finest_cell_size"].as_f64().unwrap();
    assert!((0.02..1.0).contains(&finest), "{finest}");

    // its west edge is between the roof and the middle of the photo
    let east_part = server.upload(&owner, level_terrain(600.0, 49.0), multipart::Form::new());
    let started = StartedOp::of(on(&east_part, above));
    server.done(&owner, &started);
    let share = server.summary_of_raster(&owner, &started.asset)["share_of_scene"].clone();
    assert!((0.2..0.8).contains(&share.as_f64().unwrap()), "{share}");
    let [longitude, latitude] = roof_at(600.0);
    let places = [[longitude, latitude], [longitude + 0.006, latitude]];
    let found = values_at(&server, &owner, &started.asset, &places);
    assert_eq!(found, [Value::Null, json!(GROUND)]);
}

#[test]
fn a_server_without_the_geoid_makes_no_shifted_scene() {
    let server = Server::start();
    stage_level_terrain(&server, "46_7.bin", 800.0);
    let owner = editor("owner");
    let scene = uploaded_photo(&server, &owner);
    let answer = run_scene(&server, &owner, &scene, json!({}));
    let answer = body(answer, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        answer["error"]
            .as_str()
            .unwrap()
            .contains("terrain of this server"),
        "{answer}"
    );
}
