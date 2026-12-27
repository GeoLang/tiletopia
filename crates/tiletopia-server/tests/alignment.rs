mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{geotiff, test_state, token};
use serde_json::Value;
use tiletopia_server::db::JobStatus;
use tiletopia_server::{AppState, router};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "alignment-owner";

const ROAD_IN_MILLIMETRES_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [Alignment-basedView]'),'2;1');
FILE_NAME('road.ifc','2026-11-13',(''),(''),'','','');
FILE_SCHEMA(('IFC4X3_ADD2'));
ENDSEC;
DATA;
#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);
#2=IFCSITE('0Site00000000000000000',$,'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
#5=IFCRELAGGREGATES('0Rel1',$,$,$,#1,(#2));
#7=IFCUNITASSIGNMENT((#8));
#8=IFCSIUNIT(*,.LENGTHUNIT.,.MILLI.,.METRE.);
#10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,$);
#11=IFCAXIS2PLACEMENT3D(#12,$,$);
#12=IFCCARTESIANPOINT((0.,0.,0.));
#13=IFCGEOMETRICREPRESENTATIONSUBCONTEXT('Body','Model',*,*,*,*,#10,$,.MODEL_VIEW.,$);
#20=IFCLOCALPLACEMENT($,#21);
#21=IFCAXIS2PLACEMENT3D(#22,$,$);
#22=IFCCARTESIANPOINT((0.,0.,0.));
#30=IFCRECTANGLEPROFILEDEF(.AREA.,'WallProfile',#31,4000.,300.);
#31=IFCAXIS2PLACEMENT2D(#32,$);
#32=IFCCARTESIANPOINT((0.,0.));
#40=IFCEXTRUDEDAREASOLID(#30,#41,#42,2500.);
#41=IFCAXIS2PLACEMENT3D(#43,$,$);
#42=IFCDIRECTION((0.,0.,1.));
#43=IFCCARTESIANPOINT((0.,0.,0.));
#50=IFCSHAPEREPRESENTATION(#13,'Body','SweptSolid',(#40));
#51=IFCPRODUCTDEFINITIONSHAPE($,$,(#50));
#100=IFCWALL('0Wall00000000000000000',$,'Wall',$,$,#20,#51,$,$);
#101=IFCRELCONTAINEDINSPATIALSTRUCTURE('0Rel2',$,$,$,(#100),#2);
#200=IFCALIGNMENT('0Alignment000000000000',$,'Road',$,$,#203,#206,$);
#201=IFCCARTESIANPOINT((3000.,0.,0.));
#202=IFCAXIS2PLACEMENT3D(#201,$,$);
#203=IFCLOCALPLACEMENT($,#202);
#204=IFCGEOMETRICREPRESENTATIONSUBCONTEXT('Axis','Model',*,*,*,*,#10,$,.MODEL_VIEW.,$);
#205=IFCSHAPEREPRESENTATION(#204,'Axis','Curve3D',(#240));
#206=IFCPRODUCTDEFINITIONSHAPE($,$,(#205));
#210=IFCCARTESIANPOINT((0.,0.));
#211=IFCDIRECTION((1.,0.));
#212=IFCVECTOR(#211,1.);
#213=IFCLINE(#210,#212);
#214=IFCDIRECTION((0.,1.));
#215=IFCAXIS2PLACEMENT2D(#210,#214);
#216=IFCCURVESEGMENT(.CONTINUOUS.,#215,IFCLENGTHMEASURE(0.),IFCLENGTHMEASURE(20000.),#213);
#217=IFCCOMPOSITECURVE((#216),.F.);
#220=IFCCARTESIANPOINT((0.,5000.));
#221=IFCAXIS2PLACEMENT2D(#220,#211);
#222=IFCCURVESEGMENT(.CONTINUOUS.,#221,IFCLENGTHMEASURE(0.),IFCLENGTHMEASURE(10000.),#213);
#230=IFCCARTESIANPOINT((10000.,5000.));
#231=IFCDIRECTION((1.,0.1));
#232=IFCAXIS2PLACEMENT2D(#230,#231);
#233=IFCCURVESEGMENT(.CONTINUOUS.,#232,IFCLENGTHMEASURE(0.),IFCLENGTHMEASURE(10050.),#213);
#240=IFCGRADIENTCURVE((#222,#233),.F.,#217,$);
#250=IFCALIGNMENT('0Alignment000000000001',$,'Curveless',$,$,$,$,$);
#260=IFCRELAGGREGATES('0Rel5',$,$,$,#1,(#200,#250));
#300=IFCPOINTBYDISTANCEEXPRESSION(IFCLENGTHMEASURE(0.),$,$,$,#240);
#301=IFCAXIS2PLACEMENTLINEAR(#300,$,$);
#302=IFCLINEARPLACEMENT($,#301,$);
#303=IFCREFERENT('0Referent0000000000000',$,'Start',$,$,#302,$,.STATION.);
#310=IFCPOINTBYDISTANCEEXPRESSION(IFCLENGTHMEASURE(15000.),$,$,$,#240);
#311=IFCAXIS2PLACEMENTLINEAR(#310,$,$);
#312=IFCLINEARPLACEMENT($,#311,$);
#313=IFCREFERENT('0Referent0000000000001',$,'Culvert',$,$,#312,$,.STATION.);
#320=IFCREFERENT('0Referent0000000000002',$,'Unplaced',$,$,$,$,.STATION.);
#330=IFCRELNESTS('0Rel6',$,$,$,#200,(#303,#313,#320));
#340=IFCPROPERTYSINGLEVALUE('Station',$,IFCLENGTHMEASURE(12400000.),$);
#341=IFCPROPERTYSINGLEVALUE('HasIncreasingStation',$,IFCBOOLEAN(.F.),$);
#342=IFCPROPERTYSET('0Set1',$,'Pset_Stationing',$,(#340,#341));
#343=IFCRELDEFINESBYPROPERTIES('0Rel7',$,$,$,(#303),#342);
ENDSEC;
END-ISO-10303-21;
";

const TRIANGLE_OBJ: &str = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";

const AT_10_EAST_20_NORTH: &[(&str, &str)] = &[("longitude", "10"), ("latitude", "20")];

async fn upload_and_tile(
    state: &Arc<AppState>,
    file_name: &str,
    contents: impl AsRef<[u8]>,
) -> i64 {
    upload_placed(state, file_name, contents, AT_10_EAST_20_NORTH).await
}

async fn upload_placed(
    state: &Arc<AppState>,
    file_name: &str,
    contents: impl AsRef<[u8]>,
    fields: &[(&str, &str)],
) -> i64 {
    let boundary = "alignmenttestboundary";
    let mut body: String = fields
        .iter()
        .map(|(name, value)| {
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
        })
        .collect();
    body.push_str(&format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
    ));
    let mut body = body.into_bytes();
    body.extend_from_slice(contents.as_ref());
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
    let (status, uploaded) = send(state, request).await;
    assert_eq!(status, StatusCode::CREATED, "{uploaded}");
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

    let (_, ion_id) = state.db.get_asset_with_ion_id(id).await.unwrap().unwrap();
    ion_id
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> (StatusCode, Value) {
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

async fn alignments_as(state: &Arc<AppState>, ion_id: i64, subject: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .uri(format!("/v1/assets/{ion_id}/alignments"))
        .header(
            "authorization",
            format!("Bearer {}", token(subject, "viewer")),
        )
        .body(Body::empty())
        .unwrap();
    send(state, request).await
}

fn close(actual: &Value, expected: f64) -> bool {
    (actual.as_f64().unwrap() - expected).abs() < 1.0e-6
}

#[tokio::test]
async fn a_road_in_millimetres_answers_its_placed_stations_at_the_height_of_its_profile() {
    let state = test_state().await;
    let ion_id = upload_and_tile(&state, "road.ifc", ROAD_IN_MILLIMETRES_IFC).await;

    let (status, body) = alignments_as(&state, ion_id, OWNER).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let alignments = body["alignments"].as_array().unwrap();
    assert_eq!(alignments.len(), 1, "{body}");
    let road = &alignments[0];
    assert_eq!(road["expressId"], 200);
    assert_eq!(road["name"], "Road");
    assert!(close(&road["length"], 20.0), "{road}");
    let stations = road["stations"].as_array().unwrap();
    for (metres, height) in [(0.0, 5.0), (5.0, 5.0), (15.0, 5.5), (20.0, 6.0)] {
        let station = stations
            .iter()
            .find(|station| close(&station["distance"], metres))
            .unwrap_or_else(|| panic!("no station at {metres} m: {road}"));
        assert!(close(&station["position"][0], 3.0), "{station}");
        assert!(close(&station["position"][1], metres), "{station}");
        assert!(close(&station["position"][2], height), "{station}");
    }
    let level = &stations[0]["tangent"];
    assert!(close(&level[1], 1.0) && close(&level[2], 0.0), "{level}");
    let climbing = &stations.last().unwrap()["tangent"];
    let slope = climbing[2].as_f64().unwrap() / climbing[1].as_f64().unwrap();
    assert!((slope - 0.1).abs() < 1.0e-6, "{climbing}");
}

#[tokio::test]
async fn referents_nested_in_a_road_answer_their_distance_and_station_value_in_metres() {
    let state = test_state().await;
    let ion_id = upload_and_tile(&state, "road.ifc", ROAD_IN_MILLIMETRES_IFC).await;

    let (status, body) = alignments_as(&state, ion_id, OWNER).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(close(&body["lengthUnitMetres"], 0.001), "{body}");
    let named = body["alignments"][0]["namedStations"].as_array().unwrap();
    let names: Vec<_> = named.iter().map(|station| &station["name"]).collect();
    assert_eq!(names, ["Start", "Culvert", "Unplaced"]);
    assert!(close(&named[0]["distance"], 0.0), "{named:?}");
    assert!(close(&named[0]["value"], 12_400.0), "{named:?}");
    assert!(close(&named[1]["distance"], 15.0), "{named:?}");
    assert!(named[1]["value"].is_null(), "{named:?}");
    assert_eq!(named[1]["valuesDecrease"], true);
    assert!(named[2]["distance"].is_null(), "{named:?}");
}

#[tokio::test]
async fn an_alignment_with_no_curve_is_listed_with_the_reason() {
    let state = test_state().await;
    let ion_id = upload_and_tile(&state, "road.ifc", ROAD_IN_MILLIMETRES_IFC).await;

    let (status, body) = alignments_as(&state, ion_id, OWNER).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let unreadable = body["unreadable"].as_array().unwrap();
    assert_eq!(unreadable.len(), 1, "{body}");
    assert_eq!(unreadable[0]["expressId"], 250);
    assert!(!unreadable[0]["reason"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn another_user_and_a_mesh_get_no_alignments() {
    let state = test_state().await;
    let road = upload_and_tile(&state, "road.ifc", ROAD_IN_MILLIMETRES_IFC).await;
    let mesh = upload_and_tile(&state, "triangle.obj", TRIANGLE_OBJ).await;

    let (status, body) = alignments_as(&state, road, "someone-else").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = alignments_as(&state, mesh, OWNER).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "INVALID_PARAMETER");
}

// 10 metres across the road and 20 along it, 1 metre thick from 102 metres up
fn road_bed_ifc() -> String {
    ROAD_IN_MILLIMETRES_IFC
        .replace(
            "IFCCARTESIANPOINT((0.,0.,0.));\n#30",
            "IFCCARTESIANPOINT((3000.,10000.,102000.));\n#30",
        )
        .replace("4000.,300.", "10000.,20000.")
        .replace("#42,2500.", "#42,1000.")
}

fn level_ground_hgt(metres: i16) -> Vec<u8> {
    metres.to_be_bytes().repeat(33 * 33)
}

async fn earthworks(state: &Arc<AppState>, model: i64, query: &str) -> (StatusCode, Value) {
    let filter = "%7B%22@classFullName%22%3A%22IfcWall%22%7D";
    get(
        state,
        &format!("/v1/assets/{model}/earthworks?filter={filter}&{query}"),
    )
    .await
}

async fn get(state: &Arc<AppState>, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .uri(uri)
        .header(
            "authorization",
            format!("Bearer {}", token(OWNER, "viewer")),
        )
        .body(Body::empty())
        .unwrap();
    send(state, request).await
}

fn within_a_percent(actual: &Value, expected: f64) -> bool {
    (actual.as_f64().unwrap() - expected).abs() <= 0.01 * expected
}

#[tokio::test]
async fn a_road_bed_over_level_ground_answers_its_cut_and_fill_per_interval() {
    let state = test_state().await;
    let model = upload_and_tile(&state, "road.ifc", road_bed_ifc()).await;
    let low = upload_and_tile(&state, "N20E010.hgt", level_ground_hgt(100)).await;
    let high = upload_and_tile(&state, "N20E010.hgt", level_ground_hgt(105)).await;

    let along = "alignment=200&interval=15";
    let (status, body) =
        earthworks(&state, model, &format!("side=bottom&terrain={low}&{along}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        within_a_percent(&body["total"]["fillCubicMetres"], 400.0),
        "{body}"
    );
    assert_eq!(body["total"]["cutCubicMetres"], 0.0);
    assert!(
        within_a_percent(&body["total"]["netCubicMetres"], 400.0),
        "{body}"
    );
    assert!(
        within_a_percent(&body["image"]["darkestMetres"], 2.0),
        "{body}"
    );
    let middle = |low: &str, high: &str| {
        let [low, high] = [low, high].map(|side| body["image"][side].as_f64().unwrap());
        assert!(low < high);
        (low + high) / 2.0
    };
    assert!((middle("south", "north") - 20.0).abs() < 1.0);
    assert!((middle("west", "east") - 10.0).abs() < 1.0);
    assert!(
        within_a_percent(&body["total"]["squareMetres"], 200.0),
        "{body}"
    );
    let intervals = body["intervals"].as_array().unwrap();
    assert_eq!(intervals.len(), 2, "{body}");
    assert!(
        within_a_percent(&intervals[0]["fillCubicMetres"], 300.0),
        "{body}"
    );
    assert!(
        within_a_percent(&intervals[1]["fillCubicMetres"], 100.0),
        "{body}"
    );

    let (status, body) = earthworks(&state, model, &format!("side=top&terrain={high}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        within_a_percent(&body["total"]["cutCubicMetres"], 400.0),
        "{body}"
    );
    assert_eq!(body["total"]["fillCubicMetres"], 0.0);
}

#[tokio::test]
async fn a_design_with_no_ground_in_the_survey_is_refused() {
    let state = test_state().await;
    let model = upload_and_tile(&state, "road.ifc", road_bed_ifc()).await;
    let elsewhere = upload_and_tile(&state, "N40E030.hgt", level_ground_hgt(100)).await;

    let (status, body) =
        earthworks(&state, model, &format!("side=bottom&terrain={elsewhere}")).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("no ground"), "{body}");
}

struct LandXmlSurface<'a> {
    name: &'a str,
    east: [f64; 2],
    north: [f64; 2],
    height_in_the_south_and_north: [f64; 2],
}

fn landxml(linear_unit: &str, metres_per_unit: f64, surfaces: &[LandXmlSurface]) -> String {
    let surfaces: String = surfaces
        .iter()
        .map(|surface| {
            let [west, east] = surface.east;
            let [south, north] = surface.north;
            let [low, high] = surface.height_in_the_south_and_north;
            let far_north = north + 500.0;
            let points: String = [
                [south, west, low],
                [south, east, low],
                [north, east, high],
                [north, west, high],
                [far_north, east, 900.0],
            ]
            .iter()
            .zip(1..)
            .map(|(point, id)| {
                let [northing, easting, elevation] = point.map(|metres| metres / metres_per_unit);
                format!("<P id=\"{id}\">{northing} {easting} {elevation}</P>")
            })
            .collect();
            format!(
                "<Surface name=\"{}\"><Definition surfType=\"TIN\"><Pnts>{points}</Pnts>\
                 <Faces><F>1 2 3</F><F>1 4 3</F><F i=\"1\">4 3 5</F></Faces></Definition></Surface>",
                surface.name
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\"?><LandXML version=\"1.2\">\
         <Units><Imperial linearUnit=\"{linear_unit}\"/></Units>\
         <CoordinateSystem epsgCode=\"32632\"/><Surfaces>{surfaces}</Surfaces></LandXML>"
    )
}

#[tokio::test]
async fn a_landxml_design_in_survey_feet_is_cut_and_filled_against_its_existing_ground() {
    let state = test_state().await;
    let file = landxml(
        "USSurveyFoot",
        1200.0 / 3937.0,
        &[
            LandXmlSurface {
                name: "Existing ground",
                east: [499_900.0, 500_100.0],
                north: [4_999_900.0, 5_000_100.0],
                height_in_the_south_and_north: [100.0, 100.0],
            },
            // 10 metres to the east and 20 to the north, 2 metres under the ground in the south and 2 above in the north
            LandXmlSurface {
                name: "Platform",
                east: [499_995.0, 500_005.0],
                north: [4_999_990.0, 5_000_010.0],
                height_in_the_south_and_north: [98.0, 102.0],
            },
        ],
    );
    let asset = upload_placed(&state, "site.xml", file, &[]).await;

    let (status, listed) = get(
        &state,
        &format!(
            "/v1/assets/{asset}/elements?filter=%7B%22@classFullName%22%3A%22TinSurface%22%7D"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let ids: Vec<_> = (listed["items"].as_array().unwrap().iter())
        .map(|item| &item["id"])
        .collect();
    assert_eq!(ids, ["Existing ground", "Platform"]);

    let (status, body) = get(
        &state,
        &format!(
            "/v1/assets/{asset}/earthworks?surface=Platform&ground={asset}&groundSurface=Existing%20ground"
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (value, expected) in [
        ("cutCubicMetres", 100.0),
        ("fillCubicMetres", 100.0),
        ("squareMetres", 200.0),
    ] {
        assert!(within_a_percent(&body["total"][value], expected), "{body}");
    }
    assert_eq!(body["total"]["squareMetresWithoutGround"], 0.0);
    // easting 500000 of zone 32 is 9 degrees east, and the image is of the platform alone
    let [west, east, south, north] =
        ["west", "east", "south", "north"].map(|side| body["image"][side].as_f64().unwrap());
    assert!(((west + east) / 2.0 - 9.0).abs() < 1e-5, "{west} {east}");
    assert!(
        ((north - south) * 111_132.0 - 20.0).abs() < 0.5,
        "{south} {north}"
    );
    assert!((south - 45.15).abs() < 0.05, "{south}");
}

#[tokio::test]
async fn a_landxml_surface_is_the_ground_of_an_ifc_and_the_design_on_a_terrain() {
    let state = test_state().await;
    let level = |name, metres| LandXmlSurface {
        name,
        east: [499_900.0, 500_100.0],
        north: [-100.0, 100.0],
        height_in_the_south_and_north: [metres, metres],
    };
    let file = landxml(
        "foot",
        0.3048,
        &[level("Ground", 100.0), level("Pad", 103.0)],
    );
    let surfaces = upload_placed(&state, "ground.landxml", file, &[]).await;
    // easting 500000 of zone 32 is 9 degrees east, and northing 0 is the equator
    let same_place = [("longitude", "9"), ("latitude", "0")];
    let road = upload_placed(&state, "road.ifc", road_bed_ifc(), &same_place).await;
    let terrain = upload_and_tile(&state, "N00E009.hgt", level_ground_hgt(100)).await;

    let (status, body) = earthworks(
        &state,
        road,
        &format!("side=bottom&ground={surfaces}&groundSurface=Ground&alignment=200&interval=15"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (found, expected) in [
        (&body["total"], 400.0),
        (&body["intervals"][0], 300.0),
        (&body["intervals"][1], 100.0),
    ] {
        assert!(
            within_a_percent(&found["fillCubicMetres"], expected),
            "{body}"
        );
    }

    let (status, body) = get(
        &state,
        &format!("/v1/assets/{surfaces}/earthworks?surface=Pad&terrain={terrain}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 3 metres over the terrain on 200 by 200 metres
    assert!(
        within_a_percent(&body["total"]["fillCubicMetres"], 120_000.0),
        "{body}"
    );
}

// a metre along the equator and a metre north of it, in degrees of the WGS 84 ellipsoid
const DEGREES_PER_METRE: [f64; 2] = [1.0 / 111_319.491, 1.0 / 110_574.276];

fn assert_volumes(body: &Value, expected: &[(&str, f64)]) {
    for (name, expected) in expected {
        let value = match *name {
            "groundSquareMetresWithoutDesign" => &body[*name],
            name => &body["total"][name],
        };
        let found = value.as_f64().unwrap_or(f64::NAN);
        assert!(
            (found - expected).abs() <= 0.005 * expected.abs().max(1.0),
            "{name} {found} is not {expected}: {}",
            body["total"]
        );
    }
}

// 100 by 100 metres north of the equator from easting 500000, in cells of 1 metre
fn survey_in_utm(height: impl Fn(u32, u32) -> f32) -> Vec<u8> {
    geotiff(100, [500_000.0, 100.0], 1.0, &[(3072, 32632)], height)
}

#[tokio::test]
async fn two_surveys_of_different_cells_crs_and_units_are_compared_where_they_overlap() {
    let state = test_state().await;
    let design = upload_placed(&state, "new.tif", survey_in_utm(|_, _| 105.0), &[]).await;
    // 200 cells of half a metre of longitude, which are 99.33 metres north to south
    let [longitude, latitude] = DEGREES_PER_METRE;
    let feet = 0.3048;
    let ground = geotiff(
        200,
        [9.0 + 40.0 * longitude, 100.0 * latitude],
        0.5 * longitude,
        // key 4099 is the unit of heights, and code 9002 the foot
        &[(2048, 4326), (4099, 9002)],
        |_, column| ((100.0 + 0.1 * (f64::from(column) + 0.5) * 0.5) / feet) as f32,
    );
    let ground = upload_placed(&state, "old.tif", ground, &[]).await;

    let (status, body) = get(
        &state,
        &format!("/v1/assets/{design}/earthworks?terrain={ground}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // utm makes 0.9996 of a metre on its central meridian, so the design is 100.04 metres wide
    let design_side: f64 = 100.0 / 0.9996;
    let north_to_south = 99.33;
    let shared_width = design_side - 40.0;
    // the design is 5 metres above the ground in the west of what they share, and level with it after 50
    let fill = 0.5 * 5.0 * 50.0 * north_to_south;
    let cut = 0.5 * 0.1 * (shared_width - 50.0).powi(2) * north_to_south;
    let shared = shared_width * north_to_south;
    let design_alone = design_side * design_side - shared;
    let ground_alone = 100.0 * north_to_south - shared;
    assert_volumes(
        &body,
        &[
            ("fillCubicMetres", fill),
            ("cutCubicMetres", cut),
            ("netCubicMetres", fill - cut),
            ("squareMetres", shared),
            ("squareMetresWithoutGround", design_alone),
            ("groundSquareMetresWithoutDesign", ground_alone),
        ],
    );
    assert_eq!(body["intervals"].as_array().unwrap().len(), 0);
    let west = body["image"]["west"].as_f64().unwrap();
    assert!((west - 9.0 - 40.0 * longitude).abs() < 2.0 * longitude);

    let (status, body) = get(
        &state,
        &format!("/v1/assets/{ground}/earthworks?terrain={design}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_volumes(
        &body,
        &[
            ("cutCubicMetres", fill),
            ("squareMetresWithoutGround", ground_alone),
            ("groundSquareMetresWithoutDesign", design_alone),
        ],
    );
}

#[tokio::test]
async fn a_void_of_a_survey_is_no_ground() {
    let state = test_state().await;
    let whole = upload_placed(&state, "new.tif", survey_in_utm(|_, _| 102.0), &[]).await;
    let with_void = survey_in_utm(|row, _| if row < 30 { f32::NAN } else { 100.0 });
    let with_void = upload_placed(&state, "old.tif", with_void, &[]).await;

    let (status, body) = get(
        &state,
        &format!("/v1/assets/{whole}/earthworks?terrain={with_void}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_volumes(
        &body,
        &[
            ("fillCubicMetres", 14_000.0),
            ("squareMetres", 7_000.0),
            ("squareMetresWithoutGround", 3_000.0),
            ("groundSquareMetresWithoutDesign", 0.0),
        ],
    );
}

#[tokio::test]
async fn a_terrain_and_a_landxml_surface_are_each_the_design_over_the_other() {
    let state = test_state().await;
    // 100 metres to the east and 50 to the north, half of it past the east edge of the survey
    let pad = LandXmlSurface {
        name: "Pad",
        east: [500_050.0, 500_150.0],
        north: [20.0, 70.0],
        height_in_the_south_and_north: [103.0, 103.0],
    };
    let smaller = LandXmlSurface {
        name: "Smaller",
        east: [500_060.0, 500_080.0],
        north: [30.0, 40.0],
        height_in_the_south_and_north: [104.0, 104.0],
    };
    let file = landxml("foot", 0.3048, &[pad, smaller]);
    let surfaces = upload_placed(&state, "pads.xml", file, &[]).await;
    let terrain = upload_placed(&state, "site.tif", survey_in_utm(|_, _| 100.0), &[]).await;

    for (query, expected) in [
        (
            format!("{surfaces}/earthworks?surface=Pad&terrain={terrain}"),
            [0.0, 7_500.0, 2_500.0, 2_500.0, 7_500.0],
        ),
        (
            format!("{terrain}/earthworks?ground={surfaces}&groundSurface=Pad"),
            [7_500.0, 0.0, 2_500.0, 7_500.0, 2_500.0],
        ),
        (
            format!("{surfaces}/earthworks?surface=Smaller&ground={surfaces}&groundSurface=Pad"),
            [0.0, 200.0, 200.0, 0.0, 4_800.0],
        ),
    ] {
        let (status, body) = get(&state, &format!("/v1/assets/{query}")).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        let names = [
            "cutCubicMetres",
            "fillCubicMetres",
            "squareMetres",
            "squareMetresWithoutGround",
            "groundSquareMetresWithoutDesign",
        ];
        let expected: Vec<(&str, f64)> = names.into_iter().zip(expected).collect();
        assert_volumes(&body, &expected);
        let net = body["total"]["netCubicMetres"].as_f64().unwrap();
        assert!(
            (net - (expected[1].1 - expected[0].1)).abs() < 40.0,
            "{net}"
        );
    }
}

#[tokio::test]
async fn a_terrain_design_without_overlap_or_with_parameters_of_a_model_is_refused() {
    let state = test_state().await;
    let terrain = upload_placed(&state, "site.tif", survey_in_utm(|_, _| 100.0), &[]).await;
    let east_of_it = geotiff(100, [500_150.0, 100.0], 1.0, &[(3072, 32632)], |_, _| 100.0);
    let east_of_it = upload_placed(&state, "east.tif", east_of_it, &[]).await;

    for (query, named) in [
        (format!("terrain={east_of_it}"), "no ground"),
        (format!("surface=Pad&terrain={east_of_it}"), "whole terrain"),
        (format!("side=top&terrain={east_of_it}"), "whole terrain"),
        (
            format!("alignment=200&interval=10&terrain={terrain}"),
            "alignments are not read",
        ),
    ] {
        let (status, body) = get(&state, &format!("/v1/assets/{terrain}/earthworks?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert!(body.to_string().contains(named), "{query}: {body}");
    }
}

#[tokio::test]
async fn earthworks_refuse_a_surface_that_is_missing_or_asked_for_twice() {
    let state = test_state().await;
    let pad = LandXmlSurface {
        name: "Pad",
        east: [0.0, 10.0],
        north: [0.0, 10.0],
        height_in_the_south_and_north: [1.0, 1.0],
    };
    let asset = upload_and_tile(&state, "pad.xml", landxml("foot", 0.3048, &[pad])).await;
    let ground = format!("ground={asset}&groundSurface=Pad");

    for (query, named) in [
        (format!("surface=Bridge&{ground}"), "Bridge"),
        (format!("surface=Pad&side=top&{ground}"), "side"),
        (format!("surface=Pad&filter=%7B%7D&{ground}"), "filter"),
        (format!("surface=Pad&terrain={asset}&{ground}"), "either"),
        (format!("surface=Pad&ground={asset}"), "groundSurface"),
        ("surface=Pad".to_string(), "terrain"),
        (
            format!("surface=Pad&{ground}&alignment=200&interval=10"),
            "alignments are not read",
        ),
    ] {
        let (status, body) = get(&state, &format!("/v1/assets/{asset}/earthworks?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert!(body.to_string().contains(named), "{query}: {body}");
    }
}

const VERTICAL_CRS_KEY: u16 = 4096;
const EGM2008_HEIGHT: (u16, u16) = (VERTICAL_CRS_KEY, 3855);

fn survey_in_the_alps(height: f32, vertical_keys: &[(u16, u16)]) -> Vec<u8> {
    let keys = [&[(3072, 32632)], vertical_keys].concat();
    // easting 300000 and northing 5000100 of zone 32 are at 6.5 degrees east and 45.1 north
    geotiff(100, [300_000.0, 5_000_100.0], 1.0, &keys, |_, _| height)
}

async fn answer(state: &Arc<AppState>, query: &str) -> Value {
    let (status, body) = get(state, &format!("/v1/assets/{query}")).await;
    assert_eq!(status, StatusCode::OK, "{query}: {body}");
    body
}

fn assert_warning(body: &Value, expected: Option<[&str; 2]>) {
    let found = &body["verticalCrsWarning"];
    let Some(phrases) = expected else {
        assert!(found.is_null(), "{found}");
        assert!(body.as_object().unwrap().contains_key("verticalCrsWarning"));
        return;
    };
    let found = found.as_str().unwrap_or_default();
    for phrase in phrases {
        assert!(found.contains(phrase), "{phrase:?} is not in {found:?}");
    }
}

const ONLY_THE_DESIGN: &str =
    "The design names a vertical CRS, and the ground names no vertical CRS.";
const ONLY_THE_GROUND: &str =
    "The design names no vertical CRS, and the ground names a vertical CRS.";

#[tokio::test]
async fn two_surveys_get_a_warning_when_only_one_names_a_vertical_crs() {
    common::register_flat_egm2008();
    let state = test_state().await;
    let above_geoid = 105.0 - common::EGM2008_METRES;
    let ellipsoidal_heights = (VERTICAL_CRS_KEY, 5030);
    let metres = (4099, 9001);
    let wgs84 = [("height_reference", "wgs84")];
    let mut surveys = Vec::new();
    for (name, height, keys, fields) in [
        ("geoid.tif", above_geoid, &[EGM2008_HEIGHT][..], &[][..]),
        ("ellipsoid.tif", 100.0, &[ellipsoidal_heights], &[]),
        ("none.tif", 100.0, &[], &[]),
        ("unit.tif", 100.0, &[metres], &[]),
        ("stated.tif", 100.0, &[], &wgs84),
    ] {
        let file = survey_in_the_alps(height, keys);
        surveys.push(upload_placed(&state, name, file, fields).await);
    }
    let [geoid, ellipsoid, none, unit, stated] = surveys[..] else {
        panic!("{} surveys", surveys.len());
    };

    for (design, ground, expected) in [
        (
            geoid,
            none,
            Some([ONLY_THE_DESIGN, "Upload the ground again"]),
        ),
        (
            none,
            geoid,
            Some([ONLY_THE_GROUND, "Upload the design again"]),
        ),
        (geoid, unit, Some([ONLY_THE_DESIGN, "height_reference"])),
        (none, ellipsoid, Some([ONLY_THE_GROUND, "height_reference"])),
        (geoid, ellipsoid, None),
        (geoid, stated, None),
        (none, unit, None),
    ] {
        let body = answer(&state, &format!("{design}/earthworks?terrain={ground}")).await;
        assert_warning(&body, expected);
        assert!(body["total"]["squareMetres"].as_f64().unwrap() > 9_900.0);
        if design == geoid {
            // 5 metres on 100 by 100 metres, when the 47 metres of the geoid are added
            assert_volumes(&body, &[("cutCubicMetres", 0.0)]);
            let fill = &body["total"]["fillCubicMetres"];
            assert!(within_a_percent(fill, 50_000.0), "{fill}");
        }
    }
}

#[tokio::test]
async fn a_landxml_surface_and_a_survey_get_a_warning_when_one_has_unconverted_heights() {
    common::register_flat_egm2008();
    let state = test_state().await;
    let pad = LandXmlSurface {
        name: "Pad",
        east: [300_020.0, 300_080.0],
        north: [5_000_020.0, 5_000_080.0],
        height_in_the_south_and_north: [103.0, 103.0],
    };
    let file = landxml("foot", 0.3048, &[pad]);
    let mut surfaces = Vec::new();
    for fields in [
        &[][..],
        &[("crs", "EPSG:32632+3855")],
        // the grid of EGM96 is missing here
        &[("crs", "EPSG:32632+5773")],
    ] {
        surfaces.push(upload_placed(&state, "pad.xml", &file, fields).await);
    }
    let [none, geoid, without_grid] = surfaces[..] else {
        panic!("{} surfaces", surfaces.len());
    };
    let geoid_survey = survey_in_the_alps(100.0, &[EGM2008_HEIGHT]);
    let geoid_survey = upload_placed(&state, "geoid.tif", geoid_survey, &[]).await;
    let plain_survey = survey_in_the_alps(100.0, &[]);
    let plain_survey = upload_placed(&state, "none.tif", plain_survey, &[]).await;

    let named_and_not = Some([ONLY_THE_GROUND, "a crs that has a vertical CRS too"]);
    let grid = Some(["heights that are not converted", "us_nga_egm96_15.tif"]);
    for (surface, survey, expected) in [
        (none, geoid_survey, named_and_not),
        (geoid, geoid_survey, None),
        (without_grid, geoid_survey, grid),
        (none, plain_survey, None),
        (
            geoid,
            plain_survey,
            Some([ONLY_THE_DESIGN, "height_reference"]),
        ),
    ] {
        let query = format!("{surface}/earthworks?surface=Pad&terrain={survey}");
        assert_warning(&answer(&state, &query).await, expected);
    }
    for (design, ground, expected) in [
        (
            none,
            geoid,
            Some([ONLY_THE_GROUND, "Upload the design again"]),
        ),
        (without_grid, without_grid, None),
        (without_grid, geoid, grid),
    ] {
        let query = format!("{design}/earthworks?surface=Pad&ground={ground}&groundSurface=Pad");
        assert_warning(&answer(&state, &query).await, expected);
    }
    let survey_design = format!("{geoid_survey}/earthworks?ground={none}&groundSurface=Pad");
    let expected = Some([ONLY_THE_DESIGN, "Upload the ground again with a crs"]);
    assert_warning(&answer(&state, &survey_design).await, expected);
}

#[tokio::test]
async fn an_ifc_gets_a_warning_only_when_its_map_conversion_places_it() {
    common::register_flat_egm2008();
    let state = test_state().await;
    let in_map_crs = |crs: &str, [easting, northing]: [f64; 2]| {
        road_bed_ifc().replace(
            "ENDSEC;\nEND-ISO",
            &format!(
                "#400=IFCPROJECTEDCRS('{crs}',$,$,$,$,$,#402);\n\
                 #401=IFCMAPCONVERSION(#10,#400,{easting:.1},{northing:.1},0.,1.,0.,0.001);\n\
                 #402=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);\nENDSEC;\nEND-ISO"
            ),
        )
    };
    let survey = survey_in_the_alps(100.0, &[EGM2008_HEIGHT]);
    let survey = upload_placed(&state, "geoid.tif", survey, &[]).await;
    let in_zone_32 = in_map_crs("EPSG:32632", [300_050.0, 5_000_050.0]);
    // 6893 is world mercator with EGM2008 heights, and the three places are the same
    let with_egm2008 = in_map_crs("EPSG:6893", [718_844.7, 5_611_027.2]);
    let position = [("longitude", "6.457492"), ("latitude", "45.125618")];
    let missing = Some([ONLY_THE_GROUND, "Export the design again"]);
    for (ifc, fields, expected) in [
        (&in_zone_32, &[][..], missing),
        (&with_egm2008, &[], None),
        (&in_zone_32, &position, None),
    ] {
        let road = upload_placed(&state, "road.ifc", ifc, fields).await;
        let (status, body) =
            earthworks(&state, road, &format!("side=bottom&terrain={survey}")).await;
        assert_eq!(status, StatusCode::OK, "{fields:?}: {body}");
        assert_warning(&body, expected);
    }
}
