use reqwest::StatusCode;
use reqwest::blocking::{Response, multipart};
use serde_json::{Value, json};

use super::{Server, StartedOp, body, editor, token};

const WEST: f64 = 400_000.0;
const SOUTH: f64 = 5_200_000.0;
const POINTS_A_SIDE: usize = 160;
const UNCLASSIFIED: u8 = 1;
const GROUND: u8 = 2;
const BUILDING: u8 = 6;

struct Point {
    // metres from the south west corner
    position: [f64; 3],
    class: u8,
}

// flat ground at 100 metres with a roof of 20 x 20 metres at 106, a point every half metre
fn house(roof_class: u8) -> Vec<Point> {
    (0..POINTS_A_SIDE * POINTS_A_SIDE)
        .map(|index| {
            let [x, y] = [index % POINTS_A_SIDE, index / POINTS_A_SIDE]
                .map(|place| place as f64 * 0.5 + 0.25);
            let is_roof = (30.0..50.0).contains(&x) && (30.0..50.0).contains(&y);
            Point {
                position: [x, y, if is_roof { 106.0 } else { 100.0 }],
                class: if is_roof { roof_class } else { UNCLASSIFIED },
            }
        })
        .collect()
}

fn las(points: &[Point]) -> Vec<u8> {
    const HEADER_BYTES: usize = 227;
    const RECORD_BYTES: u16 = 20;
    const MILLIMETRES: f64 = 0.001;
    let offsets = [WEST, SOUTH, 0.0];
    let range = |axis: usize| {
        points
            .iter()
            .map(|point| point.position[axis] + offsets[axis])
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| {
                (low.min(value), high.max(value))
            })
    };
    let mut file = vec![0u8; HEADER_BYTES];
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"LASF");
    put(24, &[1, 2]);
    put(94, &(HEADER_BYTES as u16).to_le_bytes());
    put(96, &(HEADER_BYTES as u32).to_le_bytes());
    put(105, &RECORD_BYTES.to_le_bytes());
    put(107, &(points.len() as u32).to_le_bytes());
    put(111, &(points.len() as u32).to_le_bytes());
    for (axis, offset) in offsets.iter().enumerate() {
        let (low, high) = range(axis);
        put(131 + 8 * axis, &MILLIMETRES.to_le_bytes());
        put(155 + 8 * axis, &offset.to_le_bytes());
        put(179 + 16 * axis, &high.to_le_bytes());
        put(187 + 16 * axis, &low.to_le_bytes());
    }
    for point in points {
        for metres in point.position {
            file.extend(((metres / MILLIMETRES).round() as i32).to_le_bytes());
        }
        // no intensity, return 1 of 1, then the class and 4 bytes nobody reads
        file.extend([0, 0, 0b0000_1001, point.class, 0, 0, 0, 0]);
    }
    file
}

impl Server {
    fn send_las(&self, bearer: &str, file: Vec<u8>, crs: Option<&str>) -> Response {
        let mut form = multipart::Form::new()
            .text("name", "scan.las")
            .part("file", multipart::Part::bytes(file).file_name("scan.las"));
        if let Some(crs) = crs {
            form = form.text("crs", crs.to_string());
        }
        self.http
            .post(format!("{}/api/v1/assets", self.address))
            .bearer_auth(bearer)
            .multipart(form)
            .send()
            .unwrap()
    }

    fn upload_scan(&self, bearer: &str, points: &[Point], crs: Option<&str>) -> String {
        let response = self.send_las(bearer, las(points), crs);
        let asset = body(response, StatusCode::CREATED);
        asset["id"].as_str().unwrap().to_string()
    }

    fn run_scan_op(&self, bearer: &str, scan: &str, product: Value) -> Response {
        let request = json!({ "input": scan, "product": product, "cell_size": 1.0 });
        self.post("/api/v1/scan-ops", bearer, &request)
    }

    fn scan(&self, bearer: &str, scan: &str) -> Value {
        body(
            self.get(&format!("/api/v1/assets/{scan}/scan"), bearer),
            StatusCode::OK,
        )
    }
}

fn assert_names_its_system(laz: &[u8], name: &str) {
    assert!(laz.starts_with(b"LASF"));
    let start_of_points = u32::from_le_bytes(laz[96..100].try_into().unwrap());
    let records = String::from_utf8_lossy(&laz[..start_of_points as usize]);
    assert!(records.contains("PROJCS[") && records.contains(name));
}

#[test]
fn a_scan_gives_rasters_that_the_raster_ops_read() {
    let server = Server::start();
    let owner = editor("owner");
    let scan = server.upload_scan(&owner, &house(UNCLASSIFIED), Some("EPSG:32632"));
    let described = server.scan(&owner, &scan);
    assert_eq!(described["points"], 160 * 160);
    assert_eq!(described["crs"], "EPSG:32632");
    assert_eq!(described["suggested_cell_size"], 1.0);

    let raster = |product: Value| {
        let started = StartedOp::of(server.run_scan_op(&owner, &scan, product));
        assert_eq!(started.asset_type, "imagery");
        assert_eq!(started.grid["columns"], 80);
        server.done(&owner, &started);
        started.asset
    };
    let on_the_roof = |asset: &str| {
        let raster = server.downloaded_raster(&owner, asset);
        assert_eq!((raster.width(), raster.height()), (80, 80));
        raster.get(40, 40).unwrap()
    };
    let terrain = raster(json!({ "kind": "terrain_model" }));
    assert!((on_the_roof(&terrain) - 100.0).abs() < 0.01);
    let summary = server.summary_of_raster(&owner, &terrain);
    assert_eq!(
        summary["ground"],
        json!({ "points": 160 * 160 - 40 * 40, "found_by_the_filter": true })
    );
    assert_eq!(
        on_the_roof(&raster(json!({ "kind": "surface_model" }))),
        106.0
    );
    let above_ground = json!({ "kind": "heights", "statistic": "highest", "above_ground": true });
    assert!((on_the_roof(&raster(above_ground)) - 6.0).abs() < 0.01);
    let points = raster(json!({ "kind": "heights", "statistic": "points" }));
    assert_eq!(on_the_roof(&points), 4.0);
    let percentile = json!({ "kind": "heights", "statistic": { "percentile": 90.0 } });
    assert_eq!(on_the_roof(&raster(percentile)), 106.0);

    let slope = server.started(&owner, &terrain, json!({ "kind": "slope" }));
    server.done(&owner, &slope);
}

#[test]
fn a_cleaned_scan_is_a_point_cloud_that_can_be_downloaded_and_used_again() {
    let server = Server::start();
    let owner = editor("owner");
    let mut points = house(BUILDING);
    points.push(Point {
        position: [10.0, 10.0, 190.0],
        class: UNCLASSIFIED,
    });
    let scan = server.upload_scan(&owner, &points, Some("EPSG:32632"));
    let cleaned = StartedOp::of(server.run_scan_op(
        &owner,
        &scan,
        json!({
            "kind": "cleaned_scan",
            "stray_beyond_deviations": 6.0,
            "ground": {},
            "kept_classes": [GROUND, BUILDING],
            "spacing": 1.0,
        }),
    ));
    assert_eq!(cleaned.asset_type, "pointcloud");
    server.done(&owner, &cleaned);
    let asset = body(
        server.get(&format!("/api/v1/assets/{}", cleaned.asset), &owner),
        StatusCode::OK,
    );
    assert_eq!(asset["status"], "ready");
    let tileset = format!("/api/v1/assets/{}/tileset.json", cleaned.asset);
    assert_eq!(server.get(&tileset, &owner).status(), StatusCode::OK);

    let described = server.scan(&owner, &cleaned.asset);
    // the metre cells of 80 x 80
    assert_eq!(described["points"], 80 * 80);
    assert_eq!(described["crs"], "EPSG:32632");
    let summary = &described["cleaned"];
    assert_eq!(summary["points_read"], 160 * 160 + 1);
    assert_eq!(summary["stray_points"], 1);
    assert_eq!(summary["ground_points"], 80 * 80 - 20 * 20);
    let download = format!("/api/v1/assets/{}/scan.laz", cleaned.asset);
    let laz = server.get(&download, &owner).bytes().unwrap();
    assert_names_its_system(&laz, "UTM zone 32N");
    assert_eq!(summary["notes"], json!([]));

    let terrain = json!({ "kind": "terrain_model" });
    let terrain = StartedOp::of(server.run_scan_op(&owner, &cleaned.asset, terrain));
    server.done(&owner, &terrain);
    let summary = server.summary_of_raster(&owner, &terrain.asset);
    assert_eq!(summary["ground"]["found_by_the_filter"], false);

    let stranger = editor("stranger");
    server.assert_hidden_from(&stranger, &[download, tileset]);
}

#[test]
fn a_scan_op_that_cannot_work_is_refused_with_a_reason() {
    let server = Server::start();
    let owner = editor("owner");
    let points = house(UNCLASSIFIED);
    let scan = server.upload_scan(&owner, &points, Some("EPSG:32632"));
    let surface = json!({ "kind": "surface_model", "largest_gap": 0.0 });

    for stranger in [
        server.run_scan_op(&editor("stranger"), &scan, surface.clone()),
        server.get(&format!("/api/v1/assets/{scan}/scan"), &editor("stranger")),
    ] {
        assert_eq!(stranger.status(), StatusCode::NOT_FOUND);
    }
    let viewer = token("owner", json!({ "role": "viewer" }));
    let refused = server.run_scan_op(&viewer, &scan, surface.clone());
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let reason = |asset: &str, product: Value, cell_size: f64| {
        let request = json!({ "input": asset, "product": product, "cell_size": cell_size });
        let refusal = body(
            server.post("/api/v1/scan-ops", &owner, &request),
            StatusCode::BAD_REQUEST,
        );
        (
            refusal["error"].as_str().unwrap().to_string(),
            refusal["finest_cell_size"].as_f64(),
        )
    };
    // 80 metres in cells of a centimetre are 64 million cells
    let (too_large, finest) = reason(&scan, surface.clone(), 0.01);
    assert!(too_large.contains("MiB of memory"), "{too_large}");
    let finest = finest.unwrap();
    let request = json!({ "input": scan, "product": surface, "cell_size": finest });
    server.done(
        &owner,
        &StartedOp::of(server.post("/api/v1/scan-ops", &owner, &request)),
    );
    let (nothing_chosen, _) = reason(&scan, json!({ "kind": "cleaned_scan" }), 1.0);
    assert!(
        nothing_chosen.contains("at least one step"),
        "{nothing_chosen}"
    );

    let degrees = server.upload_scan(&owner, &points, Some("EPSG:4326"));
    let (no_metres, _) = reason(&degrees, surface.clone(), 1.0);
    assert!(no_metres.contains("longitude and latitude"), "{no_metres}");
    let dem = server.upload_dem(&owner, 32);
    let (not_a_scan, _) = reason(&dem, surface, 1.0);
    assert!(not_a_scan.contains("not a point cloud"), "{not_a_scan}");
}

fn square_outline_in_degrees(
    crs: &str,
    metres_from_west: f64,
    metres_from_south: f64,
    side: f64,
) -> Value {
    use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};
    let code = crs.trim_start_matches("EPSG:").parse().unwrap();
    let to_degrees = Transformer::new(CrsDef::Epsg(code), CrsDef::Epsg(4326));
    let ring: Vec<[f64; 2]> = [
        (0.0, 0.0),
        (side, 0.0),
        (side, side),
        (0.0, side),
        (0.0, 0.0),
    ]
    .into_iter()
    .map(|(east, north)| {
        let corner = Coord3D {
            x: WEST + metres_from_west + east,
            y: SOUTH + metres_from_south + north,
            z: 0.0,
        };
        let Coord3D { x, y, .. } = to_degrees.transform(corner).unwrap();
        [x, y]
    })
    .collect();
    json!([[ring]])
}

fn moved_east(points: Vec<Point>, metres: f64) -> Vec<Point> {
    points
        .into_iter()
        .map(
            |Point {
                 position: [x, y, z],
                 class,
             }| Point {
                position: [x + metres, y, z],
                class,
            },
        )
        .collect()
}

#[test]
fn two_scans_are_cut_to_a_site_and_joined_into_one_laz_file() {
    const UTM_32: &str = "EPSG:32632";
    let server = Server::start();
    let owner = editor("owner");
    let west = server.upload_scan(&owner, &house(BUILDING), Some(UTM_32));
    // 80 metres wide, so 20 metres of it are over the first one
    let east = server.upload_scan(&owner, &moved_east(house(BUILDING), 60.0), Some(UTM_32));
    // 40 x 40 metres, of which the first scan has 30 x 40 and the second 30 x 40
    let site = square_outline_in_degrees(UTM_32, 50.0, 10.0, 40.0);
    let points_of = |keep: &str| {
        let product =
            json!({ "kind": "cut_scan", "joined_with": [east], "outline": site, "keep": keep });
        let started = StartedOp::of(server.run_scan_op(&owner, &west, product));
        assert_eq!(started.asset_type, "pointcloud");
        server.done(&owner, &started);
        let laz = server
            .get(
                &format!("/api/v1/assets/{}/scan.laz", started.asset),
                &owner,
            )
            .bytes()
            .unwrap();
        let described = server.scan(&owner, &started.asset);
        assert_eq!(described["crs"], UTM_32);
        assert_eq!(described["cleaned"]["points_read"], 2 * 160 * 160);
        assert_eq!(described["cleaned"]["points_written"], described["points"]);
        assert_eq!(described["cleaned"]["notes"], json!([]));
        assert_names_its_system(&laz, "UTM zone 32N");
        let tileset = format!("/api/v1/assets/{}/tileset.json", started.asset);
        assert_eq!(server.get(&tileset, &owner).status(), StatusCode::OK);
        server.assert_hidden_from(&editor("stranger"), &[tileset]);
        described["points"].as_u64().unwrap()
    };
    let inside = points_of("inside");
    assert_eq!(inside, 2 * 60 * 80);
    assert_eq!(points_of("outside"), 2 * 160 * 160 - inside);
}

#[test]
fn scans_that_do_not_fit_together_or_the_outline_are_refused_with_a_reason() {
    const UTM_32: &str = "EPSG:32632";
    let server = Server::start();
    let owner = editor("owner");
    let points = house(UNCLASSIFIED);
    let scan = server.upload_scan(&owner, &points, Some(UTM_32));
    let reason = |joined_with: Vec<&str>, outline: Value| {
        let product = json!({ "kind": "cut_scan", "joined_with": joined_with, "outline": outline });
        let refusal = body(
            server.run_scan_op(&owner, &scan, product),
            StatusCode::BAD_REQUEST,
        );
        refusal["error"].as_str().unwrap().to_string()
    };
    assert!(reason(Vec::new(), Value::Null).contains("give an outline"));
    assert!(reason(vec![&scan], Value::Null).contains("listed twice"));
    let others: Vec<String> = (0..50)
        .map(|number| format!("00000000-0000-0000-0000-{number:012}"))
        .collect();
    let too_many_scans = reason(others.iter().map(String::as_str).collect(), Value::Null);
    assert!(too_many_scans.contains("at most 50"), "{too_many_scans}");
    let without_system = server.upload_scan(&owner, &points, None);
    let unplaced = reason(vec![&without_system], Value::Null);
    assert!(unplaced.contains("has no coordinate system"), "{unplaced}");

    let zone_33 = server.upload_scan(&owner, &points, Some("EPSG:32633"));
    let other_system = reason(vec![&zone_33], Value::Null);
    assert!(
        other_system.contains("zone 32N") && other_system.contains("zone 33N"),
        "{other_system}"
    );
    let in_feet = server.upload_scan(&owner, &points, Some("EPSG:32632+6360"));
    let other_unit = reason(vec![&in_feet], Value::Null);
    assert!(other_unit.contains("unit of height"), "{other_unit}");
    let far_away = reason(
        Vec::new(),
        square_outline_in_degrees(UTM_32, 500.0, 0.0, 40.0),
    );
    assert!(far_away.contains("does not touch"), "{far_away}");

    // more than the 2 MB that axum takes by default
    let circle = |corners: u32| {
        let ring: Vec<[f64; 2]> = (0..corners)
            .map(|corner| {
                f64::from(corner % (corners - 1)) * std::f64::consts::TAU / f64::from(corners)
            })
            .map(|angle| [7.7 + angle.cos() / 100.0, 46.9 + angle.sin() / 100.0])
            .collect();
        json!([[ring]])
    };
    let too_many = reason(Vec::new(), circle(100_001));
    assert!(too_many.contains("100001 corners"), "{too_many}");

    let of_somebody_else = server.upload_scan(&editor("stranger"), &points, Some(UTM_32));
    let product = json!({ "kind": "cut_scan", "joined_with": [of_somebody_else] });
    let hidden = server.run_scan_op(&owner, &scan, product);
    assert_eq!(hidden.status(), StatusCode::NOT_FOUND);

    // the points are half a metre apart
    let between_points = square_outline_in_degrees(UTM_32, 10.4, 10.4, 0.2);
    let product = json!({ "kind": "cut_scan", "outline": between_points });
    let started = StartedOp::of(server.run_scan_op(&owner, &scan, product));
    let job = server.ended_job(&owner, &started.job);
    assert_eq!(job["status"], "failed");
    assert_eq!(job["error"], "no point of the scan is inside the outline");
}

#[test]
fn scans_are_joined_only_when_their_heights_can_start_at_the_same_place() {
    let server = Server::start();
    let owner = editor("owner");
    let points = house(UNCLASSIFIED);
    let known = server.upload_scan(&owner, &points, Some("EPSG:25832+7837"));
    let unknown = server.upload_scan(&owner, &points, Some("EPSG:25832"));
    let product = json!({ "kind": "cut_scan", "joined_with": [unknown] });
    let started = StartedOp::of(server.run_scan_op(&owner, &known, product));
    server.done(&owner, &started);
    let notes = server.scan(&owner, &started.asset)["cleaned"]["notes"].clone();
    let note = notes[0].as_str().unwrap();
    assert!(note.contains("DHHN2016 height"), "{note}");
    let download = format!("/api/v1/assets/{}/scan.laz", started.asset);
    let laz = server.get(&download, &owner).bytes().unwrap();
    assert_names_its_system(&laz, "DHHN2016 height");

    let other_heights = server.upload_scan(&owner, &points, Some("EPSG:25832+5783"));
    let product = json!({ "kind": "cut_scan", "joined_with": [other_heights] });
    let refusal = body(
        server.run_scan_op(&owner, &known, product),
        StatusCode::BAD_REQUEST,
    );
    let reason = refusal["error"].as_str().unwrap();
    assert!(
        reason.contains("DHHN2016 height") && reason.contains("DHHN92 height"),
        "{reason}"
    );
}

#[test]
fn a_joined_scan_with_rounded_coordinates_says_so() {
    const UTM_32: &str = "EPSG:32632";
    const OFFSET_EAST: usize = 155;
    const HIGHEST_EAST: usize = 179;
    let server = Server::start();
    let owner = editor("owner");
    let points = house(UNCLASSIFIED);
    let scan = server.upload_scan(&owner, &points, Some(UTM_32));
    let mut wrong_header = las(&points);
    wrong_header[OFFSET_EAST..][..8].copy_from_slice(&(WEST + 80.0).to_le_bytes());
    wrong_header[HIGHEST_EAST..][..8].copy_from_slice(&1e8f64.to_le_bytes());
    let response = server.send_las(&owner, wrong_header, Some(UTM_32));
    let wide = body(response, StatusCode::CREATED);
    let product = json!({ "kind": "cut_scan", "joined_with": [wide["id"]] });
    let started = StartedOp::of(server.run_scan_op(&owner, &scan, product));
    server.done(&owner, &started);
    let notes = server.scan(&owner, &started.asset)["cleaned"]["notes"].to_string();
    assert!(notes.contains("steps of 0.1 instead of 0.001"), "{notes}");
}

#[test]
fn a_scan_whose_record_claims_more_than_the_file_is_refused_at_the_upload() {
    let server = Server::start();
    let owner = editor("owner");
    // the header of LAS 1.4, and one extended record of 70 TB behind it
    const HEADER_BYTES: usize = 375;
    let mut file = vec![0u8; HEADER_BYTES + 60];
    let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"LASF");
    put(24, &[1, 4]);
    put(94, &(HEADER_BYTES as u16).to_le_bytes());
    put(96, &(HEADER_BYTES as u32).to_le_bytes());
    put(105, &20u16.to_le_bytes());
    put(235, &(HEADER_BYTES as u64).to_le_bytes());
    put(243, &1u32.to_le_bytes());
    put(HEADER_BYTES + 20, &(70u64 << 40).to_le_bytes());
    let response = server.send_las(&owner, file, Some("EPSG:32632"));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let refusal = response.text().unwrap();
    assert!(refusal.contains("past the end of the file"), "{refusal}");
    server.upload_scan(&owner, &house(UNCLASSIFIED), Some("EPSG:32632"));
}
