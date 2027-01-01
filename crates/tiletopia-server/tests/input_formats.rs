mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{PLY_FIXTURE, test_state, token, zip_of};
use geoplumb::caps::Crs;
use geoplumb::chunk::VectorFeature;
use geoplumb::elements::write_shapefile;
use serde_json::{Value, json};
use tiletopia_server::db::{JobRecord, JobStatus};
use tiletopia_server::{AppState, router};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Point};
use tower::ServiceExt;
use uuid::Uuid;

const LAYERS_GEODATABASE: &[u8] = include_bytes!("fixtures/layers.gdb.zip");
const TWO_POINTS: &str = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{"name":"stop"},"geometry":{"type":"Point","coordinates":[7.4,46.9]}},
{"type":"Feature","properties":{},"geometry":{"type":"Point","coordinates":[7.5,47.0]}}]}"#;
const KML_DOCUMENT: &str = r#"<?xml version="1.0"?><kml xmlns="http://www.opengis.net/kml/2.2"><Placemark><Point><coordinates>7.4,46.9</coordinates></Point></Placemark></kml>"#;

async fn upload(
    state: &Arc<AppState>,
    file_name: &str,
    contents: &[u8],
    fields: &[(&str, &str)],
) -> (StatusCode, Value) {
    let boundary = "tiletopiainputformats";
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
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n")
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
            format!("Bearer {}", token("input-editor", "editor")),
        )
        .body(Body::from(body))
        .unwrap();
    let (status, bytes) = send(state, request).await;
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::from(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes.to_vec())
}

async fn get(state: &Arc<AppState>, uri: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    send(state, request).await
}

async fn settled_job(state: &Arc<AppState>, asset: &Value) -> JobRecord {
    let id = Uuid::parse_str(asset["id"].as_str().unwrap()).unwrap();
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let job = state.db.list_jobs_for_asset(id).await.unwrap().remove(0);
        if matches!(job.status, JobStatus::Done | JobStatus::Failed) {
            worker.abort();
            return job;
        }
        assert!(Instant::now() < deadline, "the job never settled");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn tileset_dir(state: &AppState, asset: &Value) -> std::path::PathBuf {
    let asset_id = asset["id"].as_str().unwrap().parse().unwrap();
    common::live_tileset_dir(state, asset_id).await
}

async fn tile_document(state: &AppState, asset: &Value) -> Value {
    let tile = tileset_dir(state, asset).await.join("tiles/0.glb");
    let glb = std::fs::read(tile).unwrap();
    let length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&glb[20..20 + length]).unwrap()
}

fn property_table_counts(document: &Value) -> Vec<u64> {
    document["extensions"]["EXT_structural_metadata"]["propertyTables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|table| table["count"].as_u64().unwrap())
        .collect()
}

fn zipped_shapefile(directory: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stops.shp");
    let stops: Vec<VectorFeature> = [500_000.0, 500_100.0, 500_200.0]
        .iter()
        .enumerate()
        .map(|(index, &x)| VectorFeature {
            id: index as u64,
            geometry: FeatureGeometry::Point(Point(Coord::new(x, 5_200_000.0))),
            properties: [("name".to_string(), json!(format!("stop {index}")))].into(),
        })
        .collect();
    write_shapefile(&path, &stops, &Crs::from_epsg(32632).unwrap()).unwrap();
    let files: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .map(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            (format!("{directory}{name}"), std::fs::read(&path).unwrap())
        })
        .collect();
    let entries: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
        .collect();
    zip_of(&entries)
}

#[tokio::test]
async fn a_zipped_shapefile_tiles_every_point_at_its_projected_place() {
    let state = test_state().await;
    let (status, asset) = upload(&state, "stops.zip", &zipped_shapefile("export/"), &[]).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    assert_eq!(asset["asset_type"], "vector");

    let job = settled_job(&state, &asset).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);

    assert_eq!(
        property_table_counts(&tile_document(&state, &asset).await),
        [3]
    );
    let tileset: Value = serde_json::from_slice(
        &std::fs::read(tileset_dir(&state, &asset).await.join("tileset.json")).unwrap(),
    )
    .unwrap();
    // easting 500000 of zone 32 is 9 degrees east
    let west = tileset["root"]["boundingVolume"]["region"][0]
        .as_f64()
        .unwrap();
    assert!((west.to_degrees() - 9.0).abs() < 1e-4, "{west}");
}

#[tokio::test]
async fn a_zipped_geodatabase_tiles_each_feature_class_as_a_layer() {
    let state = test_state().await;
    let (status, asset) = upload(&state, "layers.gdb.zip", LAYERS_GEODATABASE, &[]).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");

    let job = settled_job(&state, &asset).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);

    let document = tile_document(&state, &asset).await;
    let names: Vec<&str> = document["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["parcels", "roads"]);
}

#[tokio::test]
async fn a_shapefile_without_its_other_files_is_refused() {
    let state = test_state().await;
    let (status, message) = upload(&state, "roads.shp", b"shp", &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.as_str().unwrap().contains("one zip"), "{message}");
}

#[tokio::test]
async fn longitude_and_latitude_place_a_citygml_and_are_refused_on_vector_files() {
    let state = test_state().await;
    let place = [("longitude", "7"), ("latitude", "47")];
    let (status, message) = upload(&state, "a.geojson", TWO_POINTS.as_bytes(), &place).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.as_str().unwrap().contains("longitude"), "{message}");

    let (status, asset) = upload(&state, "city.gml", b"<CityModel/>", &place).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
}

#[tokio::test]
async fn a_mesh_stands_at_the_height_sent_with_its_place() {
    let state = test_state().await;
    let triangle = b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";
    for (fields, named) in [
        (&[("height", "812.5")][..], "longitude and latitude"),
        (
            &[("longitude", "7"), ("latitude", "47"), ("height", "high")],
            "ellipsoid",
        ),
    ] {
        let (status, message) = upload(&state, "a.obj", triangle, fields).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.as_str().unwrap().contains(named), "{message}");
    }

    let place = [("longitude", "7"), ("latitude", "47"), ("height", "812.5")];
    let (status, asset) = upload(&state, "a.obj", triangle, &place).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    let job = settled_job(&state, &asset).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    let tileset = tileset_dir(&state, &asset).await.join("tileset.json");
    let tileset: Value = serde_json::from_slice(&std::fs::read(tileset).unwrap()).unwrap();
    let transform: Vec<f64> = serde_json::from_value(tileset["root"]["transform"].clone()).unwrap();
    let expected =
        tiletopia_core::spatial::geodetic_to_ecef(47f64.to_radians(), 7f64.to_radians(), 812.5);
    for (found, expected) in transform[12..15].iter().zip(expected) {
        assert!((found - expected).abs() < 1e-6, "{transform:?}");
    }
}

#[tokio::test]
async fn an_ifc_is_turned_by_the_rotation_sent_with_its_place_and_so_is_its_next_version() {
    let state = test_state().await;
    let boxes = include_bytes!("../../tiletopia-ingest/tests/fixtures/twin_boxes.ifc");
    let place = [("longitude", "7"), ("latitude", "47"), ("height", "812.5")];
    let with_rotation = |degrees| [&place[..], &[("rotation", degrees)]].concat();
    for (name, fields, named) in [
        (
            "a.ifc",
            vec![("rotation", "30")],
            "its longitude and latitude",
        ),
        ("a.ifc", with_rotation("NaN"), "counter-clockwise"),
        ("a.obj", with_rotation("30"), "ifc and ifczip"),
    ] {
        let (status, message) = upload(&state, name, boxes, &fields).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.as_str().unwrap().contains(named), "{message}");
    }

    let (status, asset) = upload(&state, "a.ifc", boxes, &with_rotation("30")).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    let job = settled_job(&state, &asset).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    let base = [("base_asset_id", asset["id"].as_str().unwrap())];
    let (status, next_version) = upload(&state, "a.ifc", boxes, &base).await;
    assert_eq!(status, StatusCode::CREATED, "{next_version}");
    let job = settled_job(&state, &next_version).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);

    let (longitude, latitude) = (7f64.to_radians(), 47f64.to_radians());
    let east_north_up = tiletopia_core::spatial::enu_to_ecef_matrix(latitude, longitude, 812.5);
    let (sine, cosine) = 30f64.to_radians().sin_cos();
    for asset in [&asset, &next_version] {
        let tileset = tileset_dir(&state, asset).await.join("tileset.json");
        let tileset: Value = serde_json::from_slice(&std::fs::read(tileset).unwrap()).unwrap();
        let transform: Vec<f64> =
            serde_json::from_value(tileset["root"]["transform"].clone()).unwrap();
        for row in 0..3 {
            let x_axis = cosine * east_north_up[row] + sine * east_north_up[4 + row];
            assert!((transform[row] - x_axis).abs() < 1e-9, "{transform:?}");
            assert!(
                (transform[12 + row] - east_north_up[12 + row]).abs() < 1e-6,
                "{transform:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_drawing_lands_in_one_place_in_a_grid_in_feet_and_the_same_grid_in_metres() {
    let state = test_state().await;
    let triangle_in_survey_feet = "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n21\n0\nENDSEC\n\
        0\nSECTION\n2\nENTITIES\n0\n3DFACE\n8\n0\n\
        10\n987000\n20\n211000\n30\n100\n11\n987300\n21\n211000\n31\n100\n\
        12\n987000\n22\n211300\n32\n130\n13\n987000\n23\n211300\n33\n130\n0\nENDSEC\n0\nEOF\n";
    let mut placed = Vec::new();
    for new_york_long_island in ["EPSG:2263", "EPSG:32118"] {
        let crs = [("crs", new_york_long_island)];
        let drawing = triangle_in_survey_feet.as_bytes();
        let (status, asset) = upload(&state, "site.dxf", drawing, &crs).await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");
        let job = settled_job(&state, &asset).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
        let tileset = tileset_dir(&state, &asset).await.join("tileset.json");
        let tileset: Value = serde_json::from_slice(&std::fs::read(tileset).unwrap()).unwrap();
        let root = &tileset["root"];
        let transform: Vec<f64> = serde_json::from_value(root["transform"].clone()).unwrap();
        let bounds: Vec<f64> =
            serde_json::from_value(root["boundingVolume"]["box"].clone()).unwrap();
        placed.push([transform[12..15].to_vec(), bounds].concat());
    }
    for (in_feet, in_metres) in placed[0].iter().zip(&placed[1]) {
        assert!((in_feet - in_metres).abs() < 1e-3, "{placed:?}");
    }
}

#[tokio::test]
async fn a_landxml_without_a_coordinate_system_needs_a_crs_or_a_place() {
    let state = test_state().await;
    let file = br#"<LandXML><Units><Metric linearUnit="meter"/></Units><Surfaces>
<Surface name="Ground"><Definition surfType="TIN"><Pnts><P id="1">0 500000 3</P><P id="2">0 500010 3</P><P id="3">10 500000 3</P></Pnts>
<Faces><F>1 2 3</F></Faces></Definition></Surface><Surface name="Contours"/></Surfaces></LandXML>"#;

    let (_, asset) = upload(&state, "ground.xml", file, &[]).await;
    let job = settled_job(&state, &asset).await;
    assert_eq!(job.status, JobStatus::Failed);
    let error = job.error.unwrap();
    assert!(error.contains("nothing places this LandXML"), "{error}");

    let place = [("longitude", "9"), ("latitude", "0")];
    for fields in [&[("crs", "EPSG:32632")][..], &place] {
        let (status, asset) = upload(&state, "ground.xml", file, fields).await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");
        assert_eq!(asset["asset_type"], "model");
        let job = settled_job(&state, &asset).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
        let left_out = job.error.unwrap();
        assert!(left_out.contains("Contours"), "{left_out}");
        let tileset = tileset_dir(&state, &asset).await.join("tileset.json");
        let tileset: Value = serde_json::from_slice(&std::fs::read(tileset).unwrap()).unwrap();
        // easting 500000 of zone 32 is 9 degrees east, and northing 0 is the equator
        let expected = tiletopia_core::spatial::geodetic_to_ecef(0.0, 9f64.to_radians(), 0.0);
        for (index, expected) in (12..15).zip(expected) {
            let found = tileset["root"]["transform"][index].as_f64().unwrap();
            assert!((found - expected).abs() < 10.0, "{fields:?}: {found}");
        }
    }
}

#[tokio::test]
async fn a_landxml_with_an_unused_vertical_datum_says_so_beside_the_surfaces_left_out() {
    let state = test_state().await;
    for (datum, crs, is_unused) in [
        ("verticalDatum", "EPSG:32632", true),
        ("verticalCoordinateSystemName", "EPSG:32632", true),
        ("verticalDatum", "EPSG:32632+5773", false),
    ] {
        let file = format!(
            r#"<LandXML><Units><Metric linearUnit="meter"/></Units><CoordinateSystem {datum}="DHHN2016"/><Surfaces>
<Surface name="Ground"><Definition surfType="TIN"><Pnts><P id="1">0 500000 3</P><P id="2">0 500010 3</P><P id="3">10 500000 3</P></Pnts>
<Faces><F>1 2 3</F></Faces></Definition></Surface><Surface name="Contours"/></Surfaces></LandXML>"#
        );
        let (_, asset) = upload(&state, "ground.xml", file.as_bytes(), &[("crs", crs)]).await;
        let job = settled_job(&state, &asset).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
        let note = job.error.unwrap();
        assert!(note.contains("Contours"), "{note}");
        assert_eq!(
            note.contains("DHHN2016"),
            is_unused,
            "{datum} {crs}: {note}"
        );
    }
}

fn cloud_in_utm_zone_32() -> String {
    PLY_FIXTURE
        .replace("property float", "property double")
        .replace("\n0.0 ", "\n300000.0 ")
        .replace("\n1.0 ", "\n300001.0 ")
        .replace("0.0 0.0 0.0 255", "0.0 5000000.0 0.0 255")
        .replace("1.0 0.0 0.0 0 255", "1.0 5000000.0 0.0 0 255")
        .replace("0.0 1.0 0.0", "0.0 5000001.0 0.0")
        .replace("1.0 1.0 1.0 255", "1.0 5000001.0 1.0 255")
}

#[tokio::test]
async fn a_height_reference_says_what_the_heights_of_a_scan_are_above() {
    common::register_flat_egm2008();
    let state = test_state().await;
    let cloud = cloud_in_utm_zone_32();
    let mut places = Vec::new();
    for fields in [
        &[("crs", "EPSG:32632"), ("height_reference", "wgs84")][..],
        &[
            ("crs", "EPSG:32632"),
            ("height_reference", "mean_sea_level"),
        ],
        &[("crs", "EPSG:32632+3855")],
        &[("crs", "EPSG:32632")],
        &[("crs", "EPSG:32632+3855"), ("height_reference", "wgs84")],
    ] {
        let (status, asset) = upload(&state, "scan.ply", cloud.as_bytes(), fields).await;
        assert_eq!(status, StatusCode::CREATED, "{fields:?}: {asset}");
        let job = settled_job(&state, &asset).await;
        assert_eq!(job.status, JobStatus::Done, "{fields:?}: {:?}", job.error);
        assert_eq!(job.error, None, "{fields:?}");
        let tileset = tileset_dir(&state, &asset).await.join("tileset.json");
        let tileset: Value = serde_json::from_slice(&std::fs::read(tileset).unwrap()).unwrap();
        let bounds: Vec<f64> =
            serde_json::from_value(tileset["root"]["boundingVolume"]["box"].clone()).unwrap();
        places.push([bounds[0], bounds[1], bounds[2]]);
    }
    // easting 300000 and northing 5000000 of zone 32 are at 6.5 degrees east and 45.1 north
    let (latitude, longitude) = (45.1f64.to_radians(), 6.5f64.to_radians());
    let up = [
        latitude.cos() * longitude.cos(),
        latitude.cos() * longitude.sin(),
        latitude.sin(),
    ];
    let above_ellipsoid = places[0];
    let geoid = f64::from(common::EGM2008_METRES);
    for (place, expected) in places.iter().zip([0.0, geoid, geoid, geoid, 0.0]) {
        let raised: f64 = (0..3)
            .map(|axis| (place[axis] - above_ellipsoid[axis]) * up[axis])
            .sum();
        assert!(
            (raised - expected).abs() < 0.01,
            "{raised} is not {expected}"
        );
    }
}

#[tokio::test]
async fn every_format_in_a_compound_crs_names_the_geoid_grid_this_server_lacks() {
    common::register_flat_egm2008();
    let state = test_state().await;
    // easting 300000 and northing 5000000 of zone 32 are at 6.5 degrees east and 45.1 north
    let triangle_obj = "v 300000 3 -5000000\nv 300010 3 -5000000\nv 300000 3 -5000010\nf 1 2 3\n";
    let triangle_dxf = "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n6\n0\nENDSEC\n\
        0\nSECTION\n2\nENTITIES\n0\n3DFACE\n8\n0\n\
        10\n300000\n20\n5000000\n30\n3\n11\n300010\n21\n5000000\n31\n3\n\
        12\n300000\n22\n5000010\n32\n3\n13\n300000\n23\n5000010\n33\n3\n0\nENDSEC\n0\nEOF\n";
    let surface = r#"<LandXML><Units><Metric linearUnit="meter"/></Units><Surfaces>
<Surface name="Ground"><Definition surfType="TIN"><Pnts><P id="1">5000000 300000 3</P><P id="2">5000000 300010 3</P><P id="3">5000010 300000 3</P></Pnts>
<Faces><F>1 2 3</F></Faces></Definition></Surface></Surfaces></LandXML>"#;
    let city = "<CityModel xmlns:gml=\"http://www.opengis.net/gml\"><cityObjectMember><Building><boundedBy><RoofSurface>\
        <lod2MultiSurface><gml:Polygon><gml:exterior><gml:LinearRing><gml:posList>300000 5000000 3 300010 5000000 3 300000 5000010 3 300000 5000000 3\
        </gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></lod2MultiSurface></RoofSurface></boundedBy></Building></cityObjectMember></CityModel>";
    let cloud = cloud_in_utm_zone_32();

    for (file_name, contents) in [
        ("site.obj", triangle_obj),
        ("site.dxf", triangle_dxf),
        ("site.xml", surface),
        ("site.gml", city),
        ("site.ply", &cloud),
    ] {
        // 5773 is EGM96, whose grid is missing here, and 3855 is EGM2008
        for (crs, missing_grid) in [
            ("EPSG:32632", None),
            ("EPSG:32632+3855", None),
            ("EPSG:32632+5773", Some("us_nga_egm96_15.tif")),
        ] {
            let fields = [("crs", crs)];
            let (status, asset) = upload(&state, file_name, contents.as_bytes(), &fields).await;
            assert_eq!(status, StatusCode::CREATED, "{file_name}: {asset}");
            let job = settled_job(&state, &asset).await;
            assert_eq!(job.status, JobStatus::Done, "{file_name}: {:?}", job.error);
            match missing_grid {
                None => assert_eq!(job.error, None, "{file_name} {crs}"),
                Some(grid) => {
                    let note = job.error.unwrap_or_default();
                    assert!(note.contains(grid), "{file_name} {crs}: {note}");
                    assert!(note.contains("above the ellipsoid"), "{file_name}: {note}");
                }
            }
        }
    }
}

const WALL_IN_A_DUTCH_COMPOUND_CRS: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('wall.ifc','2026-12-27',(''),(''),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'Project',$,$,$,$,$,$);
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWALL('0002',$,'Wall',$,$,#12,#31,$,$);
#60=IFCPROJECTEDCRS('EPSG:7415',$,$,$,$,$,$);
#61=IFCMAPCONVERSION($,#60,155000.,463000.,10.,1.,0.,1.);
ENDSEC;
END-ISO-10303-21;
";

#[tokio::test]
async fn an_ifc_placed_by_a_compound_map_crs_names_the_missing_geoid_grid() {
    let state = test_state().await;
    let ifc = WALL_IN_A_DUTCH_COMPOUND_CRS.as_bytes();
    let place = [("longitude", "5.4"), ("latitude", "52.2")];
    for (fields, has_note) in [(&[][..], true), (&place, false)] {
        let (status, asset) = upload(&state, "wall.ifc", ifc, fields).await;
        assert_eq!(status, StatusCode::CREATED, "{asset}");
        let job = settled_job(&state, &asset).await;
        assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
        let note = job.error.unwrap_or_default();
        assert_eq!(note.contains("NAP height"), has_note, "{note}");
        assert_eq!(note.contains("needs the grid"), has_note, "{note}");
    }
}

#[tokio::test]
async fn geojson_is_tiled_unless_asset_type_asks_to_host_it() {
    let state = test_state().await;

    let (_, tiled) = upload(&state, "stops.geojson", TWO_POINTS.as_bytes(), &[]).await;
    assert_eq!(tiled["asset_type"], "vector");
    let job = settled_job(&state, &tiled).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    assert_eq!(
        property_table_counts(&tile_document(&state, &tiled).await),
        [2]
    );

    let hosting = [("asset_type", "geojson")];
    let (_, hosted) = upload(&state, "stops.geojson", TWO_POINTS.as_bytes(), &hosting).await;
    assert_eq!(hosted["asset_type"], "geojson");
    assert_eq!(hosted["status"], "ready");
    assert!(hosted["job_id"].is_null());

    let (status, message) = upload(&state, "a.kml", KML_DOCUMENT.as_bytes(), &hosting).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        message.as_str().unwrap().contains("asset_type"),
        "{message}"
    );
}

#[tokio::test]
async fn a_hosted_document_needs_the_assets_key_and_serves_nothing_outside_its_input() {
    let state = test_state().await;
    let hosting = [("asset_type", "kml")];
    let (status, asset) = upload(&state, "site.kml", KML_DOCUMENT.as_bytes(), &hosting).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    let id = asset["id"].as_str().unwrap();
    let key = asset["tile_key"].as_str().unwrap();
    let documents = format!("/api/v1/assets/{id}/documents");
    std::fs::write(state.data_dir.join(id).join("private.txt"), "private").unwrap();

    let (status, body) = get(&state, &format!("{documents}/doc.kml?tile_key={key}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, KML_DOCUMENT.as_bytes());

    let (status, _) = get(&state, &format!("{documents}/doc.kml")).await;
    assert!(status.is_client_error(), "{status}");
    for path in ["..%2Fprivate.txt", "%2E%2E/private.txt", "missing.png"] {
        let (status, body) = get(&state, &format!("{documents}/{path}?tile_key={key}")).await;
        assert!(status.is_client_error(), "{path}: {status}");
        assert_ne!(body, b"private", "{path}");
    }
}

#[tokio::test]
async fn an_ascii_grid_is_terrain_or_imagery_as_asset_type_says() {
    let state = test_state().await;
    let rows: String = (0..20)
        .map(|row| {
            let cells: Vec<String> = (0..20)
                .map(|column| format!("{}.5", row * column))
                .collect();
            cells.join(" ") + "\n"
        })
        .collect();
    let grid = format!(
        "ncols 20\nnrows 20\nxllcorner 7.0\nyllcorner 47.0\ncellsize 0.01\nNODATA_value -9999\n{rows}"
    );
    let crs = ("crs", "EPSG:4326");

    let (_, terrain) = upload(&state, "dem.asc", grid.as_bytes(), &[crs]).await;
    assert_eq!(terrain["asset_type"], "terrain", "{terrain}");
    let job = settled_job(&state, &terrain).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);

    let imagery = [crs, ("asset_type", "imagery")];
    let (_, imagery) = upload(&state, "dem.asc", grid.as_bytes(), &imagery).await;
    assert_eq!(imagery["asset_type"], "imagery", "{imagery}");
    let (id, key) = (&imagery["id"], &imagery["tile_key"]);
    let tilejson = format!(
        "/api/v1/assets/{}/imagery/tilejson.json?tile_key={}",
        id.as_str().unwrap(),
        key.as_str().unwrap()
    );
    let (status, body) = get(&state, &tilejson).await;
    assert_eq!(status, StatusCode::OK);
    let bounds: Vec<f64> =
        serde_json::from_value(serde_json::from_slice::<Value>(&body).unwrap()["bounds"].clone())
            .unwrap();
    for (bound, expected) in bounds.iter().zip([7.0, 47.0, 7.2, 47.2]) {
        assert!((bound - expected).abs() < 1e-6, "{bounds:?}");
    }

    let (status, message) = upload(
        &state,
        "dem.asc",
        grid.as_bytes(),
        &[("asset_type", "imagery")],
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.as_str().unwrap().contains("crs field"), "{message}");
}

#[tokio::test]
async fn a_zipped_floating_point_raster_tiles_as_terrain_and_removes_its_conversion() {
    let state = test_state().await;
    let header = b"ncols 3\nnrows 3\nxllcorner 7.0\nyllcorner 47.0\ncellsize 0.01\nNODATA_value -9999\nbyteorder LSBFIRST\n";
    let samples: Vec<u8> = (0..9u8)
        .flat_map(|cell| f32::from(cell).to_le_bytes())
        .collect();
    let zip = zip_of(&[
        ("ned/dem.flt", samples.as_slice()),
        ("ned/dem.hdr", header.as_slice()),
        ("ned/footprint.shp", b"shp".as_slice()),
    ]);
    let (status, asset) = upload(&state, "dem.zip", &zip, &[("crs", "EPSG:4326")]).await;
    assert_eq!(status, StatusCode::CREATED, "{asset}");
    assert_eq!(asset["asset_type"], "terrain");

    let job = settled_job(&state, &asset).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    let asset_dir = state.data_dir.join(asset["id"].as_str().unwrap());
    assert!(asset_dir.join("input/dem.flt").exists());
    let leftovers: Vec<_> = std::fs::read_dir(&asset_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| Path::new(name) != Path::new("input"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
