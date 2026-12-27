mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, token};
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

async fn upload_and_tile(
    state: &Arc<AppState>,
    file_name: &str,
    contents: impl AsRef<[u8]>,
) -> i64 {
    let boundary = "alignmenttestboundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"longitude\"\r\n\r\n10\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"latitude\"\r\n\r\n20\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
    )
    .into_bytes();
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
    let request = Request::builder()
        .uri(format!(
            "/v1/assets/{model}/earthworks?filter={filter}&{query}"
        ))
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
