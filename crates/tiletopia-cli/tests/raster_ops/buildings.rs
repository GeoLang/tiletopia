use std::path::PathBuf;
use std::time::SystemTime;

use reqwest::StatusCode;
use reqwest::blocking::multipart;
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog_bands,
};

use super::{Server, StartedOp, body, editor, wait_until};

const RUNTIME_VAR: &str = "ORT_DYLIB_PATH";
const CELL_METRES: f64 = 0.2;
// the fixture model gives 32 cells a side, so a part has 448
const PART_CELLS: usize = 448;
const PARTS_A_SIDE: usize = 6;
const HOUSE_CELLS: usize = 60;

// none where onnxruntime is not installed
fn server() -> Option<Server> {
    let is_installed = std::env::var_os(RUNTIME_VAR).is_some();
    if !is_installed {
        let is_required = std::env::var("TILETOPIA_REQUIRE_ONNX").as_deref() == Ok("1");
        assert!(!is_required, "{RUNTIME_VAR} is not set");
        return None;
    }
    let model = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/raster_ops/bright_buildings.onnx"
    );
    let settings = vec![
        ("TILETOPIA_BUILDINGS_MODEL", model.to_string()),
        // the places of raster ops run out before the memory does
        ("TILETOPIA_MEMORY_LIMIT_MIB", "4096".to_string()),
    ];
    Some(Server::with_settings("", &json!([]), settings))
}

// one bright house in the middle of each part and one across the corner of four parts
fn photo(parts_a_side: usize) -> Vec<u8> {
    let side = parts_a_side * PART_CELLS;
    let is_house = |place: usize| (0..HOUSE_CELLS).contains(&(place % (PART_CELLS / 2)));
    let brightness = |index: usize| {
        let (row, column) = (index / side, index % side);
        let in_a_middle =
            row % PART_CELLS >= PART_CELLS / 2 && column % PART_CELLS >= PART_CELLS / 2;
        let across = [row, column]
            .iter()
            .all(|place| place.abs_diff(PART_CELLS) < HOUSE_CELLS / 2);
        match across || (in_a_middle && is_house(row) && is_house(column)) {
            true => 220.0,
            false => 40.0,
        }
    };
    let cells: Vec<f64> = (0..side * side).map(brightness).collect();
    let band = Raster::from_vec(side, side, cells, CELL_METRES, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_width: CELL_METRES,
        pixel_height: CELL_METRES,
        compression: Compression::Deflate,
        format: SampleFormat::U8,
        nodata: None,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![band.clone(), band.clone(), band]).unwrap();
    let mut bytes = std::io::Cursor::new(Vec::new());
    write_cog_bands(&bands, &params, &mut bytes).unwrap();
    bytes.into_inner()
}

fn find_buildings() -> Value {
    json!({ "kind": "find_buildings" })
}

fn slope() -> Value {
    json!({ "kind": "slope" })
}

struct Parts(PathBuf);

impl Parts {
    fn of(server: &Server, started: &StartedOp) -> Parts {
        let asset_dir = server.data_dir.path().join(&started.asset);
        Parts(asset_dir.join("building-parts"))
    }

    fn finished(&self) -> Vec<(PathBuf, SystemTime)> {
        let Ok(files) = std::fs::read_dir(&self.0) else {
            return Vec::new();
        };
        let mut finished: Vec<_> = files
            .map(|file| file.unwrap().path())
            .filter(|path| path.extension().is_some_and(|it| it == "mask"))
            .map(|path| {
                let written = std::fs::metadata(&path).unwrap().modified().unwrap();
                (path, written)
            })
            .collect();
        finished.sort();
        finished
    }
}

fn assert_houses(server: &Server, bearer: &str, started: &StartedOp, parts_a_side: usize) {
    let document = |name: &str| {
        let path = format!("/api/v1/assets/{}/documents/{name}", started.asset);
        body(server.get(&path, bearer), StatusCode::OK)
    };
    let houses = parts_a_side * parts_a_side + 1;
    let buildings = document("doc.geojson");
    let buildings = buildings["features"].as_array().unwrap();
    assert_eq!(buildings.len(), houses);
    let square_metres = (HOUSE_CELLS as f64 * CELL_METRES).powi(2);
    for building in buildings {
        let found = building["properties"]["square_metres"].as_f64().unwrap();
        assert!((found / square_metres - 1.0).abs() < 0.05, "{found}");
    }
    let summary = document("summary.json");
    assert_eq!(summary["kind"], "buildings");
    assert_eq!(summary["count"], houses);
    assert!(summary["notes"].to_string().contains("IGN"), "{summary}");
}

#[test]
fn buildings_of_a_photo_are_a_private_document() {
    let Some(server) = server() else { return };
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let ops = body(server.get("/api/v1/raster-ops", &owner), StatusCode::OK);
    let ops = ops["ops"].as_array().unwrap();
    assert!(ops.iter().any(|op| op["kind"] == "find_buildings"));

    let photo = server.upload(&owner, photo(2), multipart::Form::new());
    let started = server.started(&owner, &photo, find_buildings());
    assert_eq!(started.asset_type, "geojson");
    assert_eq!(started.grid["cell_size"], CELL_METRES);
    server.done(&owner, &started);
    assert_houses(&server, &owner, &started, 2);
    assert!(!Parts::of(&server, &started).0.exists());
    let document = format!("/api/v1/assets/{}/documents/doc.geojson", started.asset);
    server.assert_hidden_from(&stranger, &[document]);

    let refusal = |answer| {
        let answer = body(answer, StatusCode::BAD_REQUEST);
        answer["error"].as_str().unwrap().to_string()
    };
    let dem = server.upload_dem(&owner, 64);
    let of_heights = refusal(server.run(&owner, &dem, find_buildings()));
    assert!(of_heights.contains("red, green and blue"), "{of_heights}");
    let region = [7.0, 46.0, 7.1, 46.1];
    let of_terrain = refusal(server.run_on_terrain(&owner, find_buildings(), region));
    assert!(of_terrain.contains("aerial photo"), "{of_terrain}");
}

#[test]
fn a_run_gives_way_again_and_again_and_goes_on_after_a_restart() {
    let Some(mut server) = server() else { return };
    let (first, second) = (editor("first"), editor("second"));
    let photo = server.upload(&first, photo(PARTS_A_SIDE), multipart::Form::new());
    let small_dem = server.upload_dem(&second, 64);
    let users = server.users_with_a_dem();
    let blocking = server.all_but_one_op_slot_taken(&users);
    let long = server.started(&first, &photo, find_buildings());
    let parts = Parts::of(&server, &long);

    let mut before = Vec::new();
    for turn in 0..2 {
        wait_until("another part", || {
            (parts.finished().len() > before.len()).then_some(())
        });
        let other = server.started(&second, &small_dem, slope());
        server.done(&second, &other);
        let now = parts.finished();
        assert!(
            now.len() < PARTS_A_SIDE * PARTS_A_SIDE,
            "too late, turn {turn}"
        );
        assert!(now.starts_with(&before) || before.iter().all(|part| now.contains(part)));
        before = now;
    }
    server.running_job(&first, &long.job);
    server.restart();
    for (bearer, op) in &blocking {
        server.cancel(bearer, &op.job);
    }
    let progress = wait_until("the progress of the parts before the restart", || {
        let job = server.job(&first, &long.job);
        let progress = job["progress"].as_f64().unwrap();
        (progress > 0.0).then_some(progress)
    });
    let share = before.len() as f64 / (PARTS_A_SIDE * PARTS_A_SIDE) as f64;
    assert!(progress >= share, "{progress} and {share}");
    let now = parts.finished();
    assert!(before.iter().all(|part| now.contains(part)));
    server.done(&first, &long);
    assert_houses(&server, &first, &long, PARTS_A_SIDE);
    assert!(!parts.0.exists());
}

#[test]
fn a_second_run_holds_up_no_other_job_of_its_user_and_a_cancelled_one_leaves_no_part() {
    let Some(server) = server() else { return };
    let owner = editor("owner");
    let photo = server.upload(&owner, photo(PARTS_A_SIDE), multipart::Form::new());
    let small_dem = server.upload_dem(&owner, 64);
    let running = server.started(&owner, &photo, find_buildings());
    server.running_job(&owner, &running.job);
    let waiting = server.started(&owner, &photo, find_buildings());
    let other = server.started(&owner, &small_dem, slope());
    server.done(&owner, &other);
    assert_eq!(server.job(&owner, &waiting.job)["status"], "queued");
    assert_eq!(server.job(&owner, &running.job)["status"], "running");

    let parts = Parts::of(&server, &running);
    wait_until("the first part", || {
        (!parts.finished().is_empty()).then_some(())
    });
    assert!(server.cancel(&owner, &running.job).is_success());
    let ended = server.ended_job(&owner, &running.job);
    assert_eq!(ended["status"], "cancelled");
    assert!(!parts.0.exists());
    server.running_job(&owner, &waiting.job);
    server.cancel(&owner, &waiting.job);
    server.ended_job(&owner, &waiting.job);
}

#[test]
fn a_server_without_the_model_neither_lists_nor_runs_it() {
    let server = Server::start();
    let owner = editor("owner");
    let ops = body(server.get("/api/v1/raster-ops", &owner), StatusCode::OK);
    let ops = ops["ops"].as_array().unwrap();
    assert!(ops.iter().all(|op| op["kind"] != "find_buildings"));
    let dem = server.upload_dem(&owner, 64);
    let refused = body(
        server.run(&owner, &dem, find_buildings()),
        StatusCode::NOT_IMPLEMENTED,
    );
    assert!(
        refused["error"].to_string().contains("no model"),
        "{refused}"
    );
}
