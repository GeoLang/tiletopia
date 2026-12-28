use std::io::Write;

use reqwest::StatusCode;
use reqwest::blocking::Response;
use serde_json::{Value, json};
use terrano_core::{CogParams, Nodata, SampleFormat};
use zip::write::SimpleFileOptions;

use super::{
    GEOID_METRES, Server, StartedOp, bands_at, body, editor, geotiff, server_with_a_geoid,
    stage_level_terrain, upload_scene,
};

const PRODUCT: &str = "S1A_IW_GRDH_1SDV_20251025T172340_20251025T172405_061585_07B12B_A629.SAFE";
const ACQUISITION: &str = "20251025t172340-20251025t172405-061585-07b12b";
const SIDE: usize = 120;
// the pixels nearest to the satellite and first in time, which have the annotated ground point in their corner
const BRIGHT_PIXELS: usize = 12;
const CORNER: [f64; 2] = [5.792523363800082, 45.41892558752897];
const CORNER_ELLIPSOID_HEIGHT: f64 = 713.9624933945015;
// where the same slant range and time meet the ground at 40 m and at -360 m above the ellipsoid
const CORNER_AT_SEA_LEVEL: [f64; 2] = [5.77812819, 45.4169594];
const CORNER_BELOW_THE_SEA: [f64; 2] = [5.76955551, 45.41578751];
const METRES_PER_DEGREE: f64 = 111_200.0;

fn amplitudes(bright: f64) -> Vec<u8> {
    let params = CogParams {
        overview_levels: 0,
        format: SampleFormat::U16,
        nodata: Some(Nodata::F64(0.0)),
        ..CogParams::default()
    };
    geotiff(SIDE, params, |column, row| {
        match column.max(row) < BRIGHT_PIXELS {
            true => bright,
            // its square, 2500, is less than the annotated noise of 2885
            false => 50.0,
        }
    })
}

fn product_zip(edit: impl Fn(&str) -> String) -> Vec<u8> {
    let annotation = edit(include_str!("sentinel1/annotation.xml"));
    let calibration = include_str!("sentinel1/calibration.xml");
    let noise = include_str!("sentinel1/noise.xml");
    let mut entries: Vec<(String, Vec<u8>)> = vec![
        (
            "manifest.safe".to_string(),
            edit(include_str!("sentinel1/manifest.safe")).into(),
        ),
        ("preview/quick-look.png".to_string(), b"a picture".to_vec()),
        (
            "support/s1-level-1-product.xsd".to_string(),
            b"<x/>".to_vec(),
        ),
    ];
    for (polarisation, image, bright) in [("vv", "001", 1000.0), ("vh", "002", 500.0)] {
        let name = format!("s1a-iw-grd-{polarisation}-{ACQUISITION}-{image}");
        entries.extend([
            (format!("annotation/{name}.xml"), annotation.clone().into()),
            (format!("annotation/rfi/rfi-{name}.xml"), b"<rfi/>".to_vec()),
            (
                format!("annotation/calibration/calibration-{name}.xml"),
                calibration.into(),
            ),
            (
                format!("annotation/calibration/noise-{name}.xml"),
                noise.into(),
            ),
            (format!("measurement/{name}.tiff"), amplitudes(bright)),
        ]);
    }
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, content) in entries {
        zip.start_file(format!("{PRODUCT}/{name}"), stored).unwrap();
        zip.write_all(&content).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn beside([longitude, latitude]: [f64; 2], metres: f64) -> [f64; 2] {
    [
        longitude + metres / METRES_PER_DEGREE / latitude.to_radians().cos(),
        latitude + metres / METRES_PER_DEGREE,
    ]
}

fn run(server: &Server, bearer: &str, scene: &str, image: &Value, settings: Value) -> Response {
    let mut request = json!({ "image": image });
    let settings = settings.as_object().unwrap().clone();
    request.as_object_mut().unwrap().extend(settings);
    server.post(
        &format!("/api/v1/scenes/{scene}/orthorectify"),
        bearer,
        &request,
    )
}

fn assert_decibels(found: &Value, expected: f64) {
    let found = found.as_f64().unwrap();
    assert!((found - expected).abs() < 0.02, "{found} of {expected}");
}

// 10 log10((amplitude^2 - 2594 * 1.112) / 613.5^2), with the noise and the gamma table annotated there
const BRIGHT_VV: f64 = 4.231;
const BRIGHT_VH: f64 = -1.827;
const DARKER_THAN_THE_NOISE: f64 = -40.0;

#[test]
fn a_radar_product_becomes_decibels_on_the_terrain_and_nobody_else_reads_it() {
    let server = server_with_a_geoid();
    let (owner, stranger) = (editor("owner"), editor("stranger"));
    let files = [("product.zip", product_zip(str::to_string))];
    let scene = body(upload_scene(&server, &owner, &files), StatusCode::CREATED);
    let id = scene["id"].as_str().unwrap();
    let images = scene["images"].as_array().unwrap();
    let polarisations: Vec<&Value> = images.iter().map(|image| &image["polarisations"]).collect();
    assert_eq!(
        polarisations,
        [&json!(["VV", "VH"]), &json!(["VV"]), &json!(["VH"])]
    );
    assert_eq!(scene["unusable"], json!([]));

    let with_heights = |height: &str| {
        let edit = |text: &str| {
            text.replace(">7.139624933945015e+02<", height)
                .replace(">8.409546151608229e+02<", height)
        };
        let files = [("product.zip", product_zip(edit))];
        let scene = body(upload_scene(&server, &owner, &files), StatusCode::CREATED);
        scene["id"].as_str().unwrap().to_string()
    };
    let on_the_dead_sea = with_heights(">-400<");
    let terrain_height = CORNER_ELLIPSOID_HEIGHT - GEOID_METRES;
    let sea_floor = -4000.0;
    for (product, staged, corner) in [
        (id, terrain_height, CORNER),
        (id, 0.0, CORNER_AT_SEA_LEVEL),
        (id, sea_floor, CORNER_AT_SEA_LEVEL),
        (&on_the_dead_sea, -400.0, CORNER_BELOW_THE_SEA),
    ] {
        stage_level_terrain(&server, "45_5.bin", staged as f32);
        let answer = run(&server, &owner, product, &images[0]["name"], json!({}));
        let started = StartedOp::of(answer);
        assert_eq!(started.grid["crs"], "EPSG:32631");
        assert_eq!(started.grid["cell_size"], 10.0);
        server.done(&owner, &started);
        // 40 m of height move the image by 68 m, so without the geoid the first place is dark
        let places = [60.0, 400.0, -60.0].map(|metres| beside(corner, metres));
        let found = bands_at(&server, &owner, &started.asset, &places);
        assert_decibels(&found[0][0], BRIGHT_VV);
        assert_decibels(&found[0][1], BRIGHT_VH);
        assert_decibels(&found[1][0], DARKER_THAN_THE_NOISE);
        assert_eq!(found[2], json!([null, null]));
        let summary = server.summary_of_raster(&owner, &started.asset);
        assert_eq!(summary["polarisations"], json!(["VV", "VH"]));
        server.assert_hidden_from(
            &stranger,
            &[
                format!("/api/v1/assets/{}/raster.tif", started.asset),
                format!("/api/v1/jobs/{}", started.job),
            ],
        );
    }

    stage_level_terrain(&server, "45_5.bin", terrain_height as f32);
    let started = StartedOp::of(run(&server, &owner, id, &images[2]["name"], json!({})));
    server.done(&owner, &started);
    let found = bands_at(&server, &owner, &started.asset, &[beside(CORNER, 60.0)]);
    assert_eq!(found[0].as_array().unwrap().len(), 1);
    assert_decibels(&found[0][0], BRIGHT_VH);

    let refused = run(&server, &stranger, id, &images[0]["name"], json!({}));
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let listed = body(server.get("/api/v1/scenes", &stranger), StatusCode::OK);
    assert_eq!(listed["scenes"], json!([]));
    let terrain = super::level_terrain(600.0, 0.0);
    let of_a_stranger = server.upload(
        &stranger,
        terrain,
        reqwest::blocking::multipart::Form::new(),
    );
    let on_it = json!({ "terrain": { "asset": of_a_stranger }, "heights_above": "wgs84" });
    let refused = run(&server, &owner, id, &images[0]["name"], on_it);
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
}

#[test]
fn radar_products_that_are_not_read_are_refused_by_name() {
    let server = server_with_a_geoid();
    let owner = editor("owner");
    for (from, to, reason) in [
        (">GRD<", ">SLC<", "is of type SLC, and only GRD"),
        ("\"004.00\"", "\"002.84\"", "of March 2018, or later"),
        ("Sentinel-1 IPF", "Sentinel-2", "is no Sentinel-1 product"),
    ] {
        let files = [("product.zip", product_zip(|text| text.replace(from, to)))];
        let refused = body(
            upload_scene(&server, &owner, &files),
            StatusCode::BAD_REQUEST,
        );
        let refused = refused["error"].as_str().unwrap();
        let expected = format!("{PRODUCT}/manifest.safe: ");
        assert!(
            refused.starts_with(&expected) && refused.contains(reason),
            "{refused}"
        );
    }
}
