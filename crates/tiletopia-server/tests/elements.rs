mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, token};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tiletopia_core::mesh_tiler::MeshData;
use tiletopia_ingest::ifc_elements::ModelOrigin;
use tiletopia_server::api_keys::{
    ApiKey, KeyGrant, RateLimitTier, Scope, generate_key, hash_presented_key,
};
use tiletopia_server::db::{JobRecord, JobStatus, ModelPlacement};
use tiletopia_server::element_store::{
    ElementShapes, build_store_and_label_meshes, finish_build, store_path,
};
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, router};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "element-owner";

const PROJECT: &str = "0project0000000000000a";
const SITE: &str = "0site000000000000000aa";
const BUILDING: &str = "0building0000000000000";
const LEVEL_1: &str = "0level10000000000000aa";
const LEVEL_2: &str = "0level20000000000000aa";
const OUTER_WALL: &str = "0wall$outer0000000000a";
const INNER_WALL: &str = "0wall_inner0000000000a";
const INJECTION_WALL: &str = "0wall0injection000000a";
const DOOR: &str = "0door00000000000000000";
const DOOR_TYPE: &str = "0doortype0000000000000";
const INJECTION_NAME: &str = "x'; DROP TABLE elements; --";

const SMALL_BUILDING_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [ReferenceView]'),'2;1');
FILE_NAME('small.ifc','2026-11-05',(''),(''),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCSIUNIT(*,.LENGTHUNIT.,.MILLI.,.METRE.);
#3=IFCUNITASSIGNMENT((#1));
#10=IFCPROJECT('0project0000000000000a',$,'Tower',$,$,$,$,$,#3);
#11=IFCSITE('0site000000000000000aa',$,'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
#12=IFCBUILDING('0building0000000000000',$,'Main',$,$,$,$,$,.ELEMENT.,$,$,$);
#13=IFCBUILDINGSTOREY('0level10000000000000aa',$,'Level 1',$,$,$,$,$,.ELEMENT.,0.);
#14=IFCBUILDINGSTOREY('0level20000000000000aa',$,'Level 2',$,$,$,$,$,.ELEMENT.,3000.);
#20=IFCRELAGGREGATES('0rel000000000000000001',$,$,$,#10,(#11));
#21=IFCRELAGGREGATES('0rel000000000000000002',$,$,$,#11,(#12));
#22=IFCRELAGGREGATES('0rel000000000000000003',$,$,$,#12,(#13,#14));
#30=IFCWALL('0wall$outer0000000000a',$,'Exterior Wall',$,$,$,$,'SENSOR-17',.SOLIDWALL.);
#31=IFCWALL('0wall_inner0000000000a',$,'Interior Wall',$,$,$,$,$,.SOLIDWALL.);
#32=IFCDOOR('0door00000000000000000',$,'Fire Door',$,$,$,$,$,$,$,.DOOR.,.SINGLE_SWING_LEFT.,$);
#34=IFCWALL('0wall0injection000000a',$,'x''; DROP TABLE elements; --',$,$,$,$,$,.SOLIDWALL.);
#33=IFCDOORTYPE('0doortype0000000000000',$,'Steel Door',$,$,(#45),$,$,$,.DOOR.,.SINGLE_SWING_LEFT.,.F.,$);
#40=IFCRELCONTAINEDINSPATIALSTRUCTURE('0rel000000000000000004',$,$,$,(#30,#32),#13);
#41=IFCRELCONTAINEDINSPATIALSTRUCTURE('0rel000000000000000005',$,$,$,(#31,#34),#14);
#42=IFCRELDEFINESBYTYPE('0rel000000000000000006',$,$,$,(#32),#33);
#43=IFCPROPERTYSINGLEVALUE('FireRating',$,IFCLABEL('REI60'),$);
#44=IFCPROPERTYSET('0pset00000000000000001',$,'Pset_WallCommon',$,(#43,#46));
#46=IFCPROPERTYSINGLEVALUE('IsExternal',$,IFCBOOLEAN(.T.),$);
#47=IFCRELDEFINESBYPROPERTIES('0rel000000000000000007',$,$,$,(#30),#44);
#48=IFCQUANTITYLENGTH('Length',$,$,4000.,$);
#49=IFCELEMENTQUANTITY('0qset00000000000000001',$,'Qto_WallBaseQuantities',$,$,(#48));
#50=IFCRELDEFINESBYPROPERTIES('0rel000000000000000008',$,$,$,(#30),#49);
#52=IFCQUANTITYLENGTH('Length',$,$,2500.,$);
#53=IFCELEMENTQUANTITY('0qset00000000000000002',$,'Qto_WallBaseQuantities',$,$,(#52));
#54=IFCRELDEFINESBYPROPERTIES('0rel000000000000000009',$,$,$,(#31),#53);
#45=IFCPROPERTYSET('0pset00000000000000002',$,'Pset_DoorCommon',$,(#51));
#51=IFCPROPERTYSINGLEVALUE('FireRating',$,IFCLABEL('EI30'),$);
#60=IFCMATERIAL('Concrete',$,$);
#61=IFCMATERIALLAYER(#60,200.,$,$,$,$,$);
#62=IFCMATERIALLAYERSET((#61),'Wall 200',$);
#63=IFCMATERIALLAYERSETUSAGE(#62,.AXIS2.,.POSITIVE.,0.,$);
#64=IFCRELASSOCIATESMATERIAL('0rel000000000000000010',$,$,$,(#30),#63);
ENDSEC;
END-ISO-10303-21;
";

const ORIGIN: ModelOrigin = ModelOrigin {
    longitude: 10.0,
    latitude: 20.0,
    height: 0.0,
    x_axis_from_east_radians: 0.0,
    model_point: [0.0; 3],
};

fn wall_mesh() -> MeshData {
    mesh_of(OUTER_WALL)
}

fn mesh_of(element_id: &str) -> MeshData {
    MeshData {
        positions: vec![[0.0, 0.0, 0.0], [4.0, 0.0, 0.0], [0.0, 3.0, 0.0]],
        normals: Vec::new(),
        texcoords: Vec::new(),
        indices: vec![0, 1, 2],
        name: "Exterior Wall".to_string(),
        asset_id: Some(element_id.to_string()),
        class: None,
        storey: None,
        element_color: None,
        drawing: None,
        double_sided: false,
        base_color_factor: None,
        texture: None,
    }
}

async fn create_asset(state: &AppState, owner: Option<&str>) -> (Uuid, i64) {
    let id = Uuid::new_v4();
    let ion_id = state
        .db
        .create_asset(&Asset {
            id,
            name: "small building".to_string(),
            asset_type: AssetType::Model,
            status: AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 1,
            size_bytes: SMALL_BUILDING_IFC.len() as u64,
            description: String::new(),
            tags: Vec::new(),
            owner_id: owner.map(str::to_string),
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            converted_from: None,
        })
        .await
        .unwrap();
    (id, ion_id)
}

async fn build_store(
    asset_dir: std::path::PathBuf,
    ifc: impl AsRef<[u8]> + Send + 'static,
    meshes: Vec<MeshData>,
) -> Vec<MeshData> {
    build_store_with_shapes(asset_dir, ifc, meshes, ElementShapes::default()).await
}

async fn build_store_with_shapes(
    asset_dir: std::path::PathBuf,
    ifc: impl AsRef<[u8]> + Send + 'static,
    meshes: Vec<MeshData>,
    shapes: ElementShapes,
) -> Vec<MeshData> {
    tokio::task::spawn_blocking(move || {
        let labelled = build_store_and_label_meshes(
            ifc.as_ref(),
            &asset_dir,
            ORIGIN,
            None,
            meshes,
            shapes,
            None,
        )
        .unwrap();
        finish_build(&asset_dir, true).unwrap();
        labelled
    })
    .await
    .unwrap()
}

async fn small_building(state: &Arc<AppState>) -> i64 {
    let (id, ion_id) = create_asset(state, Some(OWNER)).await;
    build_store(
        state.data_dir.join(id.to_string()),
        SMALL_BUILDING_IFC,
        vec![wall_mesh()],
    )
    .await;
    ion_id
}

async fn get_as(state: &Arc<AppState>, uri: &str, bearer: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::builder().method("GET").uri(uri);
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let response = router(Arc::clone(state))
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn owner_get(state: &Arc<AppState>, uri: &str) -> Value {
    let (status, body) = get_as(state, uri, Some(&token(OWNER, "viewer"))).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

fn encoded(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

fn filtered_ids(body: &Value) -> Vec<String> {
    let mut ids: Vec<String> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

async fn ids_matching(state: &Arc<AppState>, ion_id: i64, filter: Value) -> Vec<String> {
    let uri = format!(
        "/v1/assets/{ion_id}/elements?filter={}",
        encoded(&filter.to_string())
    );
    filtered_ids(&owner_get(state, &uri).await)
}

const UPLOADED_IFC: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('uploaded.ifc','2026-11-05',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('uploadedproject',$,'Uploaded',$,$,$,$,$,$);
#2=IFCSITE('uploadedsite',$,'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
#3=IFCBUILDING('uploadedbuilding',$,'Main',$,$,$,$,$,.ELEMENT.,$,$,$);
#4=IFCBUILDINGSTOREY('uploadedstorey',$,'Ground',$,$,$,$,$,.ELEMENT.,0.);
#5=IFCRELAGGREGATES('rel1',$,$,$,#1,(#2));
#6=IFCRELAGGREGATES('rel2',$,$,$,#2,(#3));
#7=IFCRELAGGREGATES('rel3',$,$,$,#3,(#4));
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWALL('uploadedwall',$,'Job Wall',$,$,#12,#31,'TAG-9');
#41=IFCOPENINGELEMENT('uploadedopening',$,'Hole',$,$,$,$,$);
#42=IFCRELVOIDSELEMENT('rel4',$,$,$,#40,#41);
#43=IFCRELCONTAINEDINSPATIALSTRUCTURE('rel5',$,$,$,(#40),#4);
ENDSEC;
END-ISO-10303-21;
";

async fn settle_newest_job(state: &Arc<AppState>, asset_id: Uuid) -> JobRecord {
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let job = loop {
        let jobs = state.db.list_jobs_for_asset(asset_id).await.unwrap();
        let current = jobs.into_iter().next().expect("a job for the asset");
        if matches!(current.status, JobStatus::Done | JobStatus::Failed) {
            break current;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the job never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    worker.abort();
    job
}

async fn upload_and_tile(state: &Arc<AppState>) -> (Uuid, i64) {
    let boundary = "elementtestboundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"longitude\"\r\n\r\n10\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"latitude\"\r\n\r\n20\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"uploaded.ifc\"\r\n\r\n\
         {UPLOADED_IFC}\r\n--{boundary}--\r\n"
    );
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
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
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let uploaded: Value = serde_json::from_slice(&bytes).unwrap();
    let id = Uuid::parse_str(uploaded["id"].as_str().unwrap()).unwrap();

    let job = settle_newest_job(state, id).await;
    assert_eq!(job.status, JobStatus::Done, "error: {:?}", job.error);

    let (_, ion_id) = state.db.get_asset_with_ion_id(id).await.unwrap().unwrap();
    (id, ion_id)
}

#[tokio::test]
async fn an_uploaded_ifc_reaches_the_routes_through_the_tiling_job() {
    let state = test_state().await;
    let (id, ion_id) = upload_and_tile(&state).await;
    assert!(store_path(&state.data_dir.join(id.to_string())).is_file());

    let index = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/property-index"),
    )
    .await;
    assert_eq!(index["status"], "Completed");

    let wall = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/uploadedwall"),
    )
    .await;
    assert_eq!(wall["ifcClass"], "IfcWall");
    assert_eq!(wall["storey"], "Ground");
    assert_eq!(wall["properties"]["Element.Tag"]["value"], "TAG-9");
    let center = &wall["location"]["center"];
    assert!(
        (center["longitude"].as_f64().unwrap() - 10.0).abs() < 1e-3,
        "{wall}"
    );
    assert!(
        (center["latitude"].as_f64().unwrap() - 20.0).abs() < 1e-3,
        "{wall}"
    );
    assert!(wall["location"]["radius"].as_f64().unwrap() > 0.0, "{wall}");

    let opening = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/uploadedopening"),
    )
    .await;
    assert_eq!(opening["parentId"], "uploadedwall");
    assert!(opening.get("location").is_none(), "{opening}");

    let storey = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/uploadedstorey"),
    )
    .await;
    assert_eq!(storey["parentId"], "uploadedbuilding");
    assert!(storey.get("location").is_none(), "{storey}");
    let base_height = storey["baseHeight"]
        .as_f64()
        .expect("an IFC2X3 Elevation of 0");
    assert!(base_height.abs() < 1e-3, "{storey}");

    let path = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/tree/parents?elementId=uploadedopening"),
    )
    .await;
    assert_eq!(path["path"].as_array().unwrap().len(), 6);

    let found = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=TAG-9"),
    )
    .await;
    assert_eq!(found["items"][0]["id"], "uploadedwall");

    let (status, _) = get_as(&state, &format!("/v1/assets/{ion_id}/elements"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_tree_walks_from_the_project_to_a_wall() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    let roots = owner_get(&state, &format!("/v1/assets/{ion_id}/tree/children")).await;
    assert_eq!(roots["nodes"].as_array().unwrap().len(), 1);
    let root = &roots["nodes"][0];
    assert_eq!(root["id"], PROJECT);
    assert_eq!(root["kind"], "subject");
    assert_eq!(root["ifcClass"], "IfcProject");
    assert_eq!(root["hasChildren"], true);

    let mut key = root["key"].as_str().unwrap().to_string();
    for (expected_id, expected_kind) in
        [(SITE, "subject"), (BUILDING, "subject"), (LEVEL_1, "model")]
    {
        let uri = format!(
            "/v1/assets/{ion_id}/tree/children?nodeKey={}",
            encoded(&key)
        );
        let nodes = owner_get(&state, &uri).await;
        let node = nodes["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == expected_id)
            .unwrap_or_else(|| panic!("no {expected_id} in {nodes}"));
        assert_eq!(node["kind"], expected_kind);
        key = node["key"].as_str().unwrap().to_string();
    }

    let storey_children = owner_get(
        &state,
        &format!(
            "/v1/assets/{ion_id}/tree/children?nodeKey={}",
            encoded(&key)
        ),
    )
    .await;
    let child_ids: Vec<&str> = storey_children["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert_eq!(child_ids, [OUTER_WALL, DOOR]);
    assert_eq!(storey_children["nodes"][0]["kind"], "element");
    assert_eq!(storey_children["nodes"][0]["hasChildren"], false);

    let path = owner_get(
        &state,
        &format!(
            "/v1/assets/{ion_id}/tree/parents?elementId={}",
            encoded(OUTER_WALL)
        ),
    )
    .await;
    let path_ids: Vec<&str> = path["path"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(path_ids, [PROJECT, SITE, BUILDING, LEVEL_1, OUTER_WALL]);
    assert_eq!(path["path"][3]["kind"], "model");
    assert_eq!(path["path"][4]["kind"], "element");
}

#[tokio::test]
async fn storeys_report_their_elevation_as_ellipsoid_height() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    let storeys = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/tree/children?nodeKey={BUILDING}"),
    )
    .await;
    let base_height = |id: &str| {
        storeys["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == id)
            .unwrap_or_else(|| panic!("no {id} in {storeys}"))["baseHeight"]
            .as_f64()
            .unwrap_or_else(|| panic!("{id} has no baseHeight in {storeys}"))
    };
    assert!(
        (base_height(LEVEL_1) - ORIGIN.height).abs() < 1e-3,
        "{storeys}"
    );
    assert!(
        (base_height(LEVEL_2) - (ORIGIN.height + 3.0)).abs() < 1e-3,
        "3000 mm above the origin: {storeys}"
    );

    let buildings = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/tree/children?nodeKey={SITE}"),
    )
    .await;
    assert!(
        buildings["nodes"][0].get("baseHeight").is_none(),
        "{buildings}"
    );

    let storey = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{LEVEL_2}")).await;
    let height = storey["baseHeight"].as_f64().unwrap();
    assert!((height - (ORIGIN.height + 3.0)).abs() < 1e-3, "{storey}");

    let wall = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{}", encoded(OUTER_WALL)),
    )
    .await;
    assert!(wall.get("baseHeight").is_none(), "{wall}");
}

#[tokio::test]
async fn an_unknown_tree_node_or_element_is_refused() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let bearer = token(OWNER, "viewer");

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/tree/children?nodeKey=nope"),
        Some(&bearer),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "INVALID_PARAMETER");

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/tree/parents?elementId=nope"),
        Some(&bearer),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ELEMENT_NOT_FOUND");

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/nope"),
        Some(&bearer),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ELEMENT_NOT_FOUND");
}

#[tokio::test]
async fn an_element_reads_back_psets_quantities_types_and_materials() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    let wall = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{}", encoded(OUTER_WALL)),
    )
    .await;
    assert_eq!(wall["id"], OUTER_WALL);
    assert_eq!(wall["label"], "Exterior Wall");
    assert_eq!(wall["ifcClass"], "IfcWall");
    assert_eq!(wall["storey"], "Level 1");
    assert_eq!(wall["parentId"], LEVEL_1);
    assert_eq!(wall["location"]["radius"], 2.5);
    assert!(
        (wall["location"]["center"]["latitude"].as_f64().unwrap() - 20.0).abs() < 1e-3,
        "{wall}"
    );

    let properties = &wall["properties"];
    assert_eq!(
        properties["Pset_WallCommon.FireRating"],
        json!({ "displayValue": "REI60", "value": "REI60", "units": null })
    );
    assert_eq!(properties["Pset_WallCommon.IsExternal"]["value"], true);
    assert_eq!(
        properties["Qto_WallBaseQuantities.Length"],
        json!({ "displayValue": "4000 mm", "value": 4000.0, "units": "mm" })
    );
    assert_eq!(properties["Material[0].Name"]["value"], "Concrete");
    assert_eq!(properties["Material[0].Set"]["value"], "Wall 200");
    assert_eq!(properties["Material[0].Thickness"]["units"], "mm");
    assert_eq!(properties["Spatial.Storey"]["value"], "Level 1");
    assert_eq!(properties["Element.Tag"]["value"], "SENSOR-17");

    let door = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{DOOR}")).await;
    assert_eq!(door["properties"]["Type.Name"]["value"], "Steel Door");
    assert_eq!(door["properties"]["Type.Class"]["value"], "IfcDoorType");
    assert_eq!(door["properties"]["Type.GlobalId"]["value"], DOOR_TYPE);
    assert_eq!(
        door["properties"]["Pset_DoorCommon.FireRating"]["value"], "EI30",
        "a door inherits its type's property set"
    );

    let storey = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{LEVEL_2}")).await;
    assert_eq!(storey["ifcClass"], "IfcBuildingStorey");
    assert!(
        storey["properties"].get("Element.Tag").is_none(),
        "{storey}"
    );
    assert!(storey.get("location").is_none(), "{storey}");
}

#[tokio::test]
async fn filters_match_numbers_patterns_and_root_fields() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "Qto_WallBaseQuantities.Length": { "$gt": 3000 } })
        )
        .await,
        [OUTER_WALL]
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "Qto_WallBaseQuantities.Length": { "$gte": 2500, "$lt": 3000 } })
        )
        .await,
        [INNER_WALL]
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "Pset_WallCommon.FireRating": { "$like": "%ei6%" } })
        )
        .await,
        [OUTER_WALL]
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "$or": [{ "@label": "Fire Door" }, { "@label": { "$like": "exterior%" } }] })
        )
        .await,
        [DOOR, OUTER_WALL]
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "@classFullName": "IfcWall", "@storey": "Level 1" })
        )
        .await,
        [OUTER_WALL]
    );
    assert_eq!(
        ids_matching(&state, ion_id, json!({ "Element.Tag": "SENSOR-17" })).await,
        [OUTER_WALL]
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "Pset_WallCommon.IsExternal": true })
        )
        .await,
        [OUTER_WALL]
    );
    assert!(
        ids_matching(
            &state,
            ion_id,
            json!({ "Qto_WallBaseQuantities.Length": "4000" })
        )
        .await
        .is_empty(),
        "a string operand does not match a number"
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "@classFullName": "IfcWall", "Pset_WallCommon.FireRating": null })
        )
        .await
        .len(),
        2,
        "$eq null matches walls with no such property"
    );
    assert_eq!(
        ids_matching(
            &state,
            ion_id,
            json!({ "Pset_WallCommon.FireRating": { "$ne": "EI30" } })
        )
        .await,
        [OUTER_WALL],
        "$ne does not match elements without the property"
    );
}

#[tokio::test]
async fn sql_injection_strings_stay_data() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    assert_eq!(
        ids_matching(&state, ion_id, json!({ "@label": INJECTION_NAME })).await,
        [INJECTION_WALL]
    );
    for hostile in [
        json!({ "@label": "' OR '1'='1" }),
        json!({ "@label": { "$like": "' OR 1=1; DROP TABLE elements; --" } }),
        json!({ "' OR 1=1; DROP TABLE properties; --": "x" }),
        json!({ "Pset_WallCommon.FireRating": { "$in": ["'); DROP TABLE properties; --"] } }),
    ] {
        assert!(
            ids_matching(&state, ion_id, hostile.clone())
                .await
                .is_empty(),
            "{hostile}"
        );
    }
    let all = owner_get(&state, &format!("/v1/assets/{ion_id}/elements")).await;
    assert_eq!(all["total"], 9, "the tables are still there");
    let wall = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{}", encoded(OUTER_WALL)),
    )
    .await;
    assert_eq!(
        wall["properties"]["Pset_WallCommon.FireRating"]["value"],
        "REI60"
    );

    let hostile_id = encoded("' OR '1'='1");
    let (status, _) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{hostile_id}"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bad_filters_are_refused_by_name() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    let uri = format!(
        "/v1/assets/{ion_id}/elements?filter={}",
        encoded(r#"{"A.B":{"$regex":"x"}}"#)
    );
    let (status, body) = get_as(&state, &uri, Some(&token(OWNER, "viewer"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "INVALID_FILTER");
    assert!(
        body["message"].as_str().unwrap().contains("$regex"),
        "{body}"
    );

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements?top=1001"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "INVALID_PARAMETER");
}

#[tokio::test]
async fn pages_follow_the_continuation_token_in_file_order() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    let first = owner_get(&state, &format!("/v1/assets/{ion_id}/elements?top=4")).await;
    assert_eq!(first["total"], 9);
    assert_eq!(first["items"].as_array().unwrap().len(), 4);
    assert_eq!(first["items"][0]["id"], PROJECT);
    let token_value = first["continuationToken"].as_str().unwrap();

    let second = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements?top=5&continuationToken={token_value}"),
    )
    .await;
    assert_eq!(second["items"].as_array().unwrap().len(), 5);
    assert!(second.get("continuationToken").is_none(), "{second}");

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements?continuationToken=1;DROP"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn search_covers_id_name_class_and_property_values() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let found = |search: &'static str| {
        let state = Arc::clone(&state);
        async move {
            let uri = format!(
                "/v1/assets/{ion_id}/elements/search?search={}",
                encoded(search)
            );
            filtered_ids(&owner_get(&state, &uri).await)
        }
    };

    assert_eq!(found("REI60").await, [OUTER_WALL], "a property value");
    assert_eq!(found("exterior").await, [OUTER_WALL], "a name");
    assert_eq!(found("IfcDoor").await, [DOOR], "a class");
    assert_eq!(found(DOOR).await, [DOOR], "an id");
    assert_eq!(found("exteri*").await, [OUTER_WALL], "a prefix");
    assert_eq!(found("rei + -missing").await, [OUTER_WALL]);
    assert!(found("rei + -exterior").await.is_empty());
    assert_eq!(found("SENSOR-17").await, [OUTER_WALL], "a tag");
    assert_eq!(found("\"fire door\"").await, [DOOR], "a phrase");
    assert_eq!(found("wall + exterior").await, [OUTER_WALL]);
    assert_eq!(
        found("REI 60").await,
        [OUTER_WALL],
        "the digit split of REI60"
    );
    assert!(found("name:exterior OR NEAR(a b)").await.is_empty());

    let hit = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=exterior"),
    )
    .await;
    assert_eq!(hit["total"], 1);
    assert_eq!(hit["items"][0]["properties"]["className"], "IfcWall");
    assert_eq!(hit["items"][0]["properties"]["userLabel"], "Exterior Wall");

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=-wall"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "INVALID_SEARCH");
}

const MANY_WALLS: usize = 60;

#[tokio::test]
async fn search_total_counts_every_match_and_not_the_page() {
    let state = test_state().await;
    let (id, ion_id) = create_asset(&state, Some(OWNER)).await;
    let walls: String = (0..MANY_WALLS)
        .map(|index| {
            format!(
                "#{}=IFCWALL('manywall{index:014}',$,'Wall {index}',$,$,$,$,$,$);\n",
                index + 2
            )
        })
        .collect();
    let ifc = format!(
        "ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION((''),'2;1');\n\
         FILE_NAME('many.ifc','2026-11-05',(''),(''),'','','');\nFILE_SCHEMA(('IFC4'));\nENDSEC;\n\
         DATA;\n#1=IFCPROJECT('manyproject',$,'P',$,$,$,$,$,$);\n{walls}ENDSEC;\nEND-ISO-10303-21;\n"
    );
    build_store(state.data_dir.join(id.to_string()), ifc, Vec::new()).await;

    let first = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=wall"),
    )
    .await;
    assert_eq!(first["total"], MANY_WALLS);
    let first_page = first["items"].as_array().unwrap().len();
    assert!(first_page < MANY_WALLS, "{first_page} hits on one page");
    let token_value = first["continuationToken"].as_str().unwrap();

    let second = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=wall&continuationToken={token_value}"),
    )
    .await;
    assert_eq!(second["total"], MANY_WALLS);
    assert_eq!(
        first_page + second["items"].as_array().unwrap().len(),
        MANY_WALLS
    );
}

#[tokio::test]
async fn aggregate_answers_ions_shape_and_group_by() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let length = "Qto_WallBaseQuantities.Length";

    let plain = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/aggregate?aggregations={length},Pset_WallCommon.FireRating"),
    )
    .await;
    assert_eq!(plain["total"], 9);
    assert_eq!(
        plain["aggregations"][0],
        json!({
            "propertyKey": length, "count": 2, "min": 2500.0, "max": 4000.0, "avg": 3250.0, "sum": 6500.0, "units": ["mm"],
        })
    );
    assert_eq!(
        plain["aggregations"][1],
        json!({
            "propertyKey": "Pset_WallCommon.FireRating", "count": 0, "min": null, "max": null, "avg": null, "sum": 0.0, "units": [],
        }),
        "a text property answers with no numeric values"
    );
    assert!(plain.get("groups").is_none());

    let filter = encoded(r#"{"@classFullName":"IfcWall"}"#);
    let grouped = owner_get(
        &state,
        &format!(
            "/v1/assets/{ion_id}/elements/aggregate?aggregations={length}&groupBy=@storey&filter={filter}"
        ),
    )
    .await;
    assert_eq!(grouped["total"], 3);
    assert_eq!(grouped["aggregations"][0]["count"], 2);
    let groups = grouped["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["value"], "Level 1");
    assert_eq!(groups[0]["total"], 1);
    assert_eq!(groups[0]["aggregations"][0]["sum"], 4000.0);
    assert_eq!(groups[0]["aggregations"][0]["units"], json!(["mm"]));
    assert_eq!(groups[1]["value"], "Level 2");
    assert_eq!(groups[1]["total"], 2);
    assert_eq!(groups[1]["aggregations"][0]["count"], 1);

    let counted = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/aggregate?groupBy=@classFullName"),
    )
    .await;
    let wall_group = counted["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["value"] == "IfcWall")
        .unwrap();
    assert_eq!(wall_group["total"], 3);

    let by_property = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/aggregate?groupBy=Pset_WallCommon.FireRating"),
    )
    .await;
    assert_eq!(by_property["groups"][0]["value"], Value::Null);
    assert_eq!(by_property["groups"][0]["total"], 8);
    assert_eq!(by_property["groups"][1]["value"], "REI60");

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/aggregate"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn aggregate_names_every_unit_a_sum_mixes() {
    let state = test_state().await;
    let (id, ion_id) = create_asset(&state, Some(OWNER)).await;
    const MIXED_UNITS: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION((''),'2;1');
FILE_NAME('m.ifc','2026-11-05',(''),(''),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCSIUNIT(*,.LENGTHUNIT.,.MILLI.,.METRE.);
#2=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);
#3=IFCUNITASSIGNMENT((#1));
#4=IFCPROJECT('mixedproject',$,'P',$,$,$,$,$,#3);
#5=IFCWALL('wallmillimetres',$,'A',$,$,$,$,$,$);
#6=IFCWALL('wallmetres',$,'B',$,$,$,$,$,$);
#7=IFCQUANTITYLENGTH('Length',$,$,4000.,$);
#8=IFCQUANTITYLENGTH('Length',$,#2,4.,$);
#9=IFCELEMENTQUANTITY('qsetmillimetres',$,'Q',$,$,(#7));
#10=IFCELEMENTQUANTITY('qsetmetres',$,'Q',$,$,(#8));
#11=IFCRELDEFINESBYPROPERTIES('rel1',$,$,$,(#5),#9);
#12=IFCRELDEFINESBYPROPERTIES('rel2',$,$,$,(#6),#10);
ENDSEC;
END-ISO-10303-21;
";
    build_store(state.data_dir.join(id.to_string()), MIXED_UNITS, Vec::new()).await;

    let answer = owner_get(
        &state,
        &format!(
            "/v1/assets/{ion_id}/elements/aggregate?aggregations=Q.Length&groupBy=@classFullName"
        ),
    )
    .await;
    assert_eq!(answer["aggregations"][0]["units"], json!(["m", "mm"]));
    let wall_group = answer["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["value"] == "IfcWall")
        .unwrap();
    assert_eq!(wall_group["aggregations"][0]["units"], json!(["m", "mm"]));
}

#[tokio::test]
async fn properties_list_names_and_types_with_a_next_link() {
    let state = test_state().await;
    let (id, ion_id) = create_asset(&state, Some(OWNER)).await;
    build_store(
        state.data_dir.join(id.to_string()),
        SMALL_BUILDING_IFC,
        Vec::new(),
    )
    .await;

    let all = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/properties")).await;
    let items = all["items"].as_array().unwrap();
    assert_eq!(all["total"].as_u64().unwrap() as usize, items.len());
    assert!(items.contains(&json!({ "name": "Qto_WallBaseQuantities.Length", "propertyKey": "Qto_WallBaseQuantities.Length", "type": "number" })));
    assert!(items.contains(&json!({ "name": "Pset_WallCommon.FireRating", "propertyKey": "Pset_WallCommon.FireRating", "type": "string" })));
    assert!(items.contains(&json!({ "name": "Pset_WallCommon.IsExternal", "propertyKey": "Pset_WallCommon.IsExternal", "type": "boolean" })));

    let response = router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .uri(format!("/v1/assets/{ion_id}/elements/properties?limit=1"))
                .header(
                    "authorization",
                    format!("Bearer {}", token(OWNER, "viewer")),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let link = response.headers()["link"].to_str().unwrap();
    assert!(link.ends_with("rel=\"next\""), "{link}");
    assert!(link.contains("limit=1&page=2"), "{link}");

    let mut names = Vec::new();
    let mut position = String::new();
    loop {
        let uri = format!("/v1/assets/{ion_id}/elements/properties?top=4{position}");
        let page = owner_get(&state, &uri).await;
        assert_eq!(page["total"], all["total"]);
        names.extend(page["items"].as_array().unwrap().clone());
        let Some(token) = page["continuationToken"].as_str() else {
            break;
        };
        position = format!("&continuationToken={token}");
    }
    assert_eq!(&names, items);
}

#[tokio::test]
async fn property_values_are_distinct_and_paged_both_ways() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    for prefix in ["/assets", "/v1/assets"] {
        let route = format!("{prefix}/{ion_id}/elements/properties");
        for (key, expected) in [
            ("Spatial.Storey", json!(["Level 1", "Level 2"])),
            ("Qto_WallBaseQuantities.Length", json!([2500.0, 4000.0])),
            ("Pset_WallCommon.IsExternal", json!([true])),
        ] {
            let values = owner_get(&state, &format!("{route}/{key}")).await;
            assert_eq!(values["items"], expected, "{key}");
            assert_eq!(values["total"], expected.as_array().unwrap().len());
        }

        let second_page = format!("{route}/Spatial.Storey?limit=1&page=2");
        let request = Request::builder()
            .uri(&second_page)
            .header(
                "authorization",
                format!("Bearer {}", token(OWNER, "viewer")),
            )
            .body(Body::empty())
            .unwrap();
        let response = router(Arc::clone(&state)).oneshot(request).await.unwrap();
        let link = response.headers()["link"].to_str().unwrap().to_string();
        assert!(
            link.contains(&format!(
                "{route}/Spatial.Storey?limit=1&page=1>; rel=\"prev\""
            )),
            "{link}"
        );
        assert!(!link.contains("next"), "{link}");
        assert_eq!(
            owner_get(&state, &second_page).await["items"],
            json!(["Level 2"])
        );

        let unknown = format!("{route}/No.Such");
        let (status, body) = get_as(&state, &unknown, Some(&token(OWNER, "viewer"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "INVALID_PARAMETER");
    }

    // cesiumjs 1.148.1 IonAssetElementService.listPropertyValues
    let route = format!("/v1/assets/{ion_id}/elements/properties/values");
    let lengths = format!("{route}?propertyKey=Qto_WallBaseQuantities.Length&type=number&top=1");
    let first = owner_get(&state, &lengths).await;
    assert_eq!(
        first["items"],
        json!([{ "displayValue": "2500 mm", "value": 2500.0, "units": "mm" }])
    );
    let position = first["continuationToken"].as_str().unwrap();
    let last = owner_get(&state, &format!("{lengths}&continuationToken={position}")).await;
    assert_eq!(last["items"][0]["value"], 4000.0);
    assert_eq!(last["continuationToken"], Value::Null);
    let as_text = format!("{route}?propertyKey=Qto_WallBaseQuantities.Length&type=string");
    assert_eq!(owner_get(&state, &as_text).await["items"], json!([]));
    for query in [
        "propertyKey=Spatial.Storey",
        "type=string",
        "propertyKey=Spatial.Storey&type=text",
        "propertyKey=No.Such&type=string",
        "propertyKey=Spatial.Storey&type=string&top=0",
    ] {
        let uri = format!("{route}?{query}");
        let (status, body) = get_as(&state, &uri, Some(&token(OWNER, "viewer"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
    }
}

#[tokio::test]
async fn property_index_answers_completed_with_named_warnings() {
    let state = test_state().await;
    let (id, ion_id) = create_asset(&state, Some(OWNER)).await;
    const WITH_DUPLICATE: &str = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION((''),'2;1');
FILE_NAME('d.ifc','2026-11-05',(''),(''),'','','');
FILE_SCHEMA(('IFC4'));
ENDSEC;
DATA;
#1=IFCPROJECT('duplicateproject',$,'P',$,$,$,$,$,$);
#2=IFCWALL('same',$,'A',$,$,$,$,$,$);
#3=IFCWALL('same',$,'B',$,$,$,$,$,$);
ENDSEC;
END-ISO-10303-21;
";
    build_store(
        state.data_dir.join(id.to_string()),
        WITH_DUPLICATE,
        Vec::new(),
    )
    .await;

    let status = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/property-index"),
    )
    .await;
    assert_eq!(status["status"], "Completed");
    assert!(status["requestedAt"].is_string() && status["updatedAt"].is_string());
    let warnings = status["warnings"].as_array().unwrap();
    assert!(warnings.contains(&json!({ "name": "duplicate_global_id", "count": 1 })));
    assert!(warnings.contains(&json!({ "name": "uncontained_element", "count": 1 })));
}

#[tokio::test]
async fn meshes_get_the_class_and_storey_their_element_is_stored_under() {
    let state = test_state().await;
    let (id, ion_id) = create_asset(&state, Some(OWNER)).await;
    let unknown = MeshData {
        asset_id: Some("not-in-the-file".to_string()),
        ..wall_mesh()
    };
    let labelled = build_store(
        state.data_dir.join(id.to_string()),
        SMALL_BUILDING_IFC,
        vec![wall_mesh(), unknown],
    )
    .await;
    assert_eq!(labelled[0].class.as_deref(), Some("IfcWall"));
    assert_eq!(labelled[0].storey.as_deref(), Some("Level 1"));
    assert_eq!(labelled[1].class, None);
    assert_eq!(labelled[1].storey, None);

    let wall = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{}", encoded(OUTER_WALL)),
    )
    .await;
    assert_eq!(wall["ifcClass"], "IfcWall");
    assert_eq!(wall["properties"]["Spatial.Storey"]["value"], "Level 1");
}

async fn assets_read_key(state: &Arc<AppState>, ion_id: i64) -> String {
    let key = generate_key();
    state
        .db
        .create_api_key(&ApiKey {
            id: Uuid::new_v4(),
            name: "web page".to_string(),
            key_hash: hash_presented_key(&key).unwrap(),
            grant: KeyGrant {
                scopes: vec![Scope::AssetsRead],
                asset_ids: Some(vec![ion_id]),
                allowed_urls: None,
                expires_at: None,
            },
            tier: RateLimitTier::Enterprise,
            is_default: false,
            created_by: common::stored_admin(state).await,
            created_at: jiff::Timestamp::now(),
            modified_at: jiff::Timestamp::now(),
            last_used_at: None,
        })
        .await
        .unwrap();
    key
}

#[tokio::test]
async fn access_needs_a_token_and_the_listing_read_rule() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let (no_owner_id, no_owner_ion_id) = create_asset(&state, None).await;
    build_store(
        state.data_dir.join(no_owner_id.to_string()),
        SMALL_BUILDING_IFC,
        Vec::new(),
    )
    .await;
    let missing = 999_999;
    let key = assets_read_key(&state, ion_id).await;

    let routes = [
        "elements".to_string(),
        format!("elements/{}", encoded(OUTER_WALL)),
        "elements/search?search=wall".to_string(),
        "elements/aggregate?groupBy=@storey".to_string(),
        "elements/properties".to_string(),
        "elements/properties/Spatial.Storey".to_string(),
        "elements/properties/values?propertyKey=Spatial.Storey&type=string".to_string(),
        "ecef".to_string(),
        "elements/property-index".to_string(),
        "tree/children".to_string(),
        format!("tree/parents?elementId={}", encoded(OUTER_WALL)),
    ];
    let stranger = token("someone-else", "viewer");
    let (_, missing_body) = get_as(
        &state,
        &format!("/v1/assets/{missing}/elements"),
        Some(&stranger),
    )
    .await;
    for route in &routes {
        let uri = format!("/v1/assets/{ion_id}/{route}");

        let (status, _) = get_as(&state, &uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "anonymous {uri}");

        let (status, _) = get_as(
            &state,
            &format!("{uri}{}", separator(&uri, "access_token=x")),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a query token {uri}");

        let (status, _) = get_as(&state, &uri, Some("not-a-jwt")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "a bad token {uri}");

        let key_uri = format!("{uri}{}", separator(&uri, &format!("access_token={key}")));
        let (status, _) = get_as(&state, &key_uri, None).await;
        assert_eq!(status, StatusCode::OK, "an assets key {uri}");

        let (status, body) = get_as(&state, &uri, Some(&stranger)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "another owner {uri}");
        assert_eq!(body["code"], "ResourceNotFound");
        assert_eq!(
            body["message"]
                .as_str()
                .unwrap()
                .replace(&ion_id.to_string(), ""),
            missing_body["message"]
                .as_str()
                .unwrap()
                .replace(&missing.to_string(), ""),
            "a hidden asset reads the same as a missing one"
        );

        owner_get(&state, &uri).await;

        let (status, _) = get_as(&state, &uri, Some(&token("an-admin", "admin"))).await;
        assert_eq!(status, StatusCode::OK, "an admin {uri}");

        let no_owner_uri = format!("/v1/assets/{no_owner_ion_id}/{route}");
        let (status, _) = get_as(&state, &no_owner_uri, Some(&stranger)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "no owner {no_owner_uri}");
        let (status, _) = get_as(&state, &no_owner_uri, Some(&token("an-admin", "admin"))).await;
        assert_eq!(status, StatusCode::OK, "an admin, no owner {no_owner_uri}");
    }
}

async fn tile_key_of(state: &AppState, ion_id: i64) -> String {
    let (asset, _) = state.db.get_asset_by_ion_id(ion_id).await.unwrap().unwrap();
    asset.tile_access.tile_key.as_str().to_string()
}

fn link_reads() -> [String; 13] {
    [
        "clash-tests".to_string(),
        "schedule".to_string(),
        "groupings".to_string(),
        "elements".to_string(),
        format!("elements/{}", encoded(OUTER_WALL)),
        "elements/search?search=wall".to_string(),
        "elements/aggregate?groupBy=@storey".to_string(),
        "elements/properties".to_string(),
        "elements/properties/Spatial.Storey".to_string(),
        "elements/properties/values?propertyKey=Spatial.Storey&type=string".to_string(),
        "elements/property-index".to_string(),
        "tree/children".to_string(),
        format!("tree/parents?elementId={}", encoded(OUTER_WALL)),
    ]
}

#[tokio::test]
async fn a_models_link_opens_its_elements_and_no_others() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let other_ion_id = small_building(&state).await;
    let key = tile_key_of(&state, ion_id).await;
    let other_key = tile_key_of(&state, other_ion_id).await;
    let with_key =
        |uri: &str, key: &str| format!("{uri}{}", separator(uri, &format!("tile_key={key}")));

    for route in link_reads() {
        let uri = format!("/v1/assets/{ion_id}/{route}");

        let (status, body) = get_as(&state, &with_key(&uri, &key), None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body, owner_get(&state, &uri).await, "{uri}");

        let stranger = token("someone-else", "viewer");
        for bearer in [stranger.as_str(), "an-ended-session"] {
            let (status, _) = get_as(&state, &with_key(&uri, &key), Some(bearer)).await;
            assert_eq!(status, StatusCode::OK, "{bearer} with the key {uri}");
        }

        for wrong in ["", "0", other_key.as_str()] {
            let (status, _) = get_as(&state, &with_key(&uri, wrong), None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "key {wrong:?} {uri}");
        }
    }
}

#[tokio::test]
async fn a_models_link_opens_nothing_but_element_reads() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let key = tile_key_of(&state, ion_id).await;

    for route in [
        "",
        "/ecef",
        "/endpoint",
        "/versions",
        "/bcf/topics",
        "/alignments",
    ] {
        let uri = format!("/v1/assets/{ion_id}{route}?tile_key={key}");
        let (status, _) = get_as(&state, &uri, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }

    let element = encoded(OUTER_WALL);
    for (method, route) in [("PUT", "properties"), ("POST", "snap")] {
        let uri = format!("/v1/assets/{ion_id}/elements/{element}/{route}?tile_key={key}");
        let request = Request::builder()
            .method(method)
            .uri(&uri)
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "key": "Pset_WallCommon.FireRating", "value": "REI0" }).to_string(),
            ))
            .unwrap();
        let response = router(Arc::clone(&state)).oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
    }
}

#[tokio::test]
async fn a_replaced_key_closes_the_elements_and_a_public_model_needs_none() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;
    let old_key = tile_key_of(&state, ion_id).await;
    let (asset, _) = state.db.get_asset_by_ion_id(ion_id).await.unwrap().unwrap();
    let uri = format!("/v1/assets/{ion_id}/tree/children");
    let owner = token(OWNER, "editor");
    let send = |method: &'static str, path: String, body: Value| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {owner}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        router(Arc::clone(&state)).oneshot(request)
    };

    let replaced = send(
        "POST",
        format!("/api/v1/assets/{}/tile-key", asset.id),
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(replaced.status(), StatusCode::OK);
    let (status, _) = get_as(&state, &format!("{uri}?tile_key={old_key}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let published = send(
        "PATCH",
        format!("/api/v1/assets/{}", asset.id),
        json!({ "public": true }),
    )
    .await
    .unwrap();
    assert_eq!(published.status(), StatusCode::OK);
    let (status, _) = get_as(&state, &uri, None).await;
    assert_eq!(status, StatusCode::OK);
}

fn separator(uri: &str, parameter: &str) -> String {
    if uri.contains('?') {
        format!("&{parameter}")
    } else {
        format!("?{parameter}")
    }
}

#[tokio::test]
async fn path_tricks_do_not_reach_elements_anonymously() {
    let state = test_state().await;
    let ion_id = small_building(&state).await;

    for uri in [
        format!("/v1/assets/{ion_id}/elements/"),
        format!("/v1//assets/{ion_id}/elements"),
        format!("/v1/assets/{ion_id}//elements"),
        format!("/v1/assets/{ion_id}/%65lements"),
        format!("/v1/assets/{ion_id}%2Felements"),
        format!("/v1/assets/{ion_id}/ELEMENTS"),
        format!("/v1/assets/{ion_id}/tree/children/"),
        format!("/v1/assets/{ion_id}/tree%2Fchildren"),
    ] {
        let (status, body) = get_as(&state, &uri, None).await;
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::NOT_FOUND,
            "{uri}: {status}"
        );
        assert!(
            body.get("items").is_none() && body.get("nodes").is_none(),
            "{uri}: {body}"
        );
    }
}

#[tokio::test]
async fn a_non_ifc_asset_answers_404_naming_the_store() {
    let state = test_state().await;
    let (_, ion_id) = create_asset(&state, Some(OWNER)).await;

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ASSET_HAS_NO_ELEMENT_STORE");
    assert!(body["message"].as_str().unwrap().contains("IFC"), "{body}");
}

#[tokio::test]
async fn deleting_the_asset_removes_the_store_file() {
    let state = test_state().await;
    let (id, ion_id) = create_asset(&state, Some(OWNER)).await;
    let asset_dir = state.data_dir.join(id.to_string());
    build_store(asset_dir.clone(), SMALL_BUILDING_IFC, Vec::new()).await;
    assert!(store_path(&asset_dir).is_file());

    let response = router(Arc::clone(&state))
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/v1/assets/{id}"))
                .header(
                    "authorization",
                    format!("Bearer {}", token(OWNER, "editor")),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(!store_path(&asset_dir).exists());

    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ResourceNotFound");
}

async fn retile(state: &Arc<AppState>, asset_id: Uuid) -> JobRecord {
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/assets/{asset_id}/tile"))
                .header(
                    "authorization",
                    format!("Bearer {}", token(OWNER, "editor")),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    settle_newest_job(state, asset_id).await
}

fn element_store_files(asset_dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(asset_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("elements.sqlite"))
        .collect()
}

#[tokio::test]
async fn a_rebuild_replaces_the_store_and_a_failed_tiling_keeps_nothing() {
    let state = test_state().await;
    let (id, ion_id) = upload_and_tile(&state).await;
    let asset_dir = state.data_dir.join(id.to_string());
    let before = owner_get(&state, &format!("/v1/assets/{ion_id}/elements")).await;
    assert!(before["total"].as_u64().unwrap() > 0, "{before}");

    let newest_job = state.db.list_jobs_for_asset(id).await.unwrap().remove(0);
    let input_path = asset_dir.join(newest_job.input_path);
    let ifc = std::fs::read(&input_path).unwrap();
    std::fs::write(&input_path, b"no longer an IFC").unwrap();
    let failed = retile(&state, id).await;
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(
        element_store_files(&asset_dir),
        Vec::<String>::new(),
        "a failed job publishes no store and keeps no old one"
    );
    let (status, body) = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements"),
        Some(&token(OWNER, "viewer")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ASSET_HAS_NO_ELEMENT_STORE");

    std::fs::write(&input_path, ifc).unwrap();
    let rebuilt = retile(&state, id).await;
    assert_eq!(
        rebuilt.status,
        JobStatus::Done,
        "error: {:?}",
        rebuilt.error
    );
    let after = owner_get(&state, &format!("/v1/assets/{ion_id}/elements")).await;
    assert_eq!(after["total"], before["total"]);
}

async fn ifc_with_store(state: &Arc<AppState>) -> (Uuid, i64, std::path::PathBuf) {
    let (id, ion_id) = create_asset(state, Some(OWNER)).await;
    let asset_dir = state.data_dir.join(id.to_string());
    build_store(asset_dir.clone(), SMALL_BUILDING_IFC, vec![wall_mesh()]).await;
    std::fs::create_dir_all(asset_dir.join("input")).unwrap();
    let ifc_path = asset_dir.join("input/small.ifc");
    std::fs::write(&ifc_path, SMALL_BUILDING_IFC).unwrap();
    state
        .db
        .create_job(&JobRecord {
            id: Uuid::new_v4(),
            asset_id: id,
            status: JobStatus::Done,
            progress: 1.0,
            input_path: "input/small.ifc".to_string(),
            output_format: "3dtiles".to_string(),
            created_at: jiff::Timestamp::now(),
            started_at: None,
            completed_at: None,
            error: None,
            points_processed: 0,
            tiles_written: 0,
            placement: ModelPlacement::default(),
            mesh_compression: Default::default(),
            texture_compression: Default::default(),
            photogrammetry_preset: Default::default(),
        })
        .await
        .unwrap();
    (id, ion_id, ifc_path)
}

async fn put_property(
    state: &Arc<AppState>,
    ion_id: i64,
    element_id: &str,
    key: &str,
    value: Value,
    subject: &str,
    role: &str,
) -> (StatusCode, Vec<u8>) {
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/v1/assets/{ion_id}/elements/{}/properties",
                    encoded(element_id)
                ))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", token(subject, role)))
                .body(Body::from(
                    json!({ "key": key, "value": value }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, bytes)
}

fn json_body(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn an_editor_writes_a_property_into_the_ifc_and_the_store() {
    let state = test_state().await;
    let (_id, ion_id, ifc_path) = ifc_with_store(&state).await;
    let original = std::fs::read(&ifc_path).unwrap();

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "Pset_WallCommon.FireRating",
        json!(1),
        OWNER,
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", json_body(&bytes));
    assert_eq!(json_body(&bytes)["code"], "KIND_MISMATCH");
    assert_eq!(std::fs::read(&ifc_path).unwrap(), original);

    let (status, bytes) = put_property(
        &state,
        ion_id,
        DOOR,
        "Pset_DoorCommon.FireRating",
        json!("EI90"),
        OWNER,
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", json_body(&bytes));
    assert_eq!(json_body(&bytes)["code"], "DEFINED_ON_TYPE");
    assert!(
        json_body(&bytes)["message"]
            .as_str()
            .unwrap()
            .contains("defined on the element's type"),
        "{}",
        json_body(&bytes)
    );
    assert_eq!(std::fs::read(&ifc_path).unwrap(), original);

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "Element.Tag",
        json!("other"),
        OWNER,
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", json_body(&bytes));
    assert_eq!(json_body(&bytes)["code"], "DERIVED_PROPERTY");
    assert_eq!(std::fs::read(&ifc_path).unwrap(), original);

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "Pset_WallCommon.FireRating",
        json!("REI90"),
        OWNER,
        "viewer",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(bytes.is_empty(), "{bytes:?}");
    assert_eq!(std::fs::read(&ifc_path).unwrap(), original);

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "Pset_WallCommon.FireRating",
        json!("REI90"),
        "someone-else",
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{}", json_body(&bytes));
    assert_eq!(json_body(&bytes)["code"], "ResourceNotFound");
    assert_eq!(std::fs::read(&ifc_path).unwrap(), original);

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "missing",
        json!("x"),
        OWNER,
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{}", json_body(&bytes));
    assert_eq!(json_body(&bytes)["code"], "PROPERTY_NOT_FOUND");

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "Qto_WallBaseQuantities.Length",
        json!(4100.0),
        OWNER,
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", json_body(&bytes));
    assert_eq!(
        json_body(&bytes),
        json!({ "displayValue": "4100 mm", "value": 4100.0, "units": "mm" })
    );

    let (status, bytes) = put_property(
        &state,
        ion_id,
        OUTER_WALL,
        "Pset_WallCommon.FireRating",
        json!("REI90"),
        OWNER,
        "editor",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", json_body(&bytes));
    assert_eq!(
        json_body(&bytes),
        json!({ "displayValue": "REI90", "value": "REI90", "units": null })
    );

    let ifc = String::from_utf8(std::fs::read(&ifc_path).unwrap()).unwrap();
    assert_eq!(ifc.matches("IFCLABEL('REI90')").count(), 1);
    assert!(!ifc.contains("IFCLABEL('REI60')"));
    assert!(ifc.contains("IFCLABEL('EI30')"));
    assert_eq!(ifc.matches("IFCPROPERTYSET(").count(), 2);
    assert!(ifc.contains("4100."));
    assert!(ifc.contains("2500."));
    assert!(!ifc.contains("4000."));

    let wall = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{}", encoded(OUTER_WALL)),
    )
    .await;
    assert_eq!(
        wall["properties"]["Pset_WallCommon.FireRating"]["value"],
        "REI90"
    );
    assert_eq!(
        wall["properties"]["Qto_WallBaseQuantities.Length"]["value"],
        4100.0
    );
    let inner = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{}", encoded(INNER_WALL)),
    )
    .await;
    assert_eq!(
        inner["properties"]["Qto_WallBaseQuantities.Length"]["value"],
        2500.0
    );

    let found = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=REI90"),
    )
    .await;
    assert_eq!(filtered_ids(&found), vec![OUTER_WALL.to_string()]);
    let stale = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/search?search=REI60"),
    )
    .await;
    assert_eq!(stale["total"], 0);
}

async fn post_snap(
    state: &Arc<AppState>,
    uri: &str,
    bearer: Option<&str>,
    body: String,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method("POST").uri(uri);
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    let response = router(Arc::clone(state))
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, json_body(&bytes))
}

fn ecef_of(point: &Value) -> [f64; 3] {
    let number = |name: &str| point[name].as_f64().unwrap();
    tiletopia_core::spatial::geodetic_to_ecef(
        number("latitude").to_radians(),
        number("longitude").to_radians(),
        number("height"),
    )
}

#[tokio::test]
async fn a_snap_answers_the_edge_of_the_uploaded_wall_in_cesiumjs_shape() {
    let state = test_state().await;
    let (_, ion_id) = upload_and_tile(&state).await;
    let owner = token(OWNER, "viewer");

    let frame = owner_get(&state, &format!("/assets/{ion_id}/ecef")).await;
    let rows: [[f64; 4]; 4] = serde_json::from_value(frame["ecefTransform"].clone()).unwrap();
    assert_eq!(rows[3], [0.0, 0.0, 0.0, 1.0]);
    let geographic = |[x, y, z]: [f64; 3]| {
        let ecef = std::array::from_fn(|axis| {
            let row = rows[axis];
            row[0] * x + row[1] * y + row[2] * z + row[3]
        });
        let (latitude, longitude, height) = tiletopia_ingest::ifc_elements::ecef_to_geodetic(ecef);
        json!({
            "longitude": longitude.to_degrees(),
            "latitude": latitude.to_degrees(),
            "height": height,
        })
    };
    let assert_at = |answered: &Value, local: [f64; 3]| {
        let (answered, expected) = (ecef_of(answered), ecef_of(&geographic(local)));
        for axis in 0..3 {
            assert!(
                (answered[axis] - expected[axis]).abs() < 1e-3,
                "{answered:?} is not {expected:?}"
            );
        }
    };

    // the wall is 2 m along x, 1 m along y and 3 m high, with its middle on the origin
    let near_top_front = [0.6, -0.5, 2.9];
    let ask = |mode: i64, aperture: f64| {
        json!({
            "testPoint": geographic(near_top_front),
            "snapMode": mode,
            "snapAperture": aperture,
        })
        .to_string()
    };
    for uri in [
        format!("/assets/{ion_id}/elements/uploadedwall/snap"),
        format!("/v1/assets/{ion_id}/elements/uploadedwall/snap"),
    ] {
        let (status, edge) = post_snap(&state, &uri, Some(&owner), ask(1, 0.2)).await;
        assert_eq!(status, StatusCode::OK, "{edge}");
        assert_eq!(edge["status"], 0);
        assert_eq!(
            [&edge["heat"], &edge["geomType"], &edge["parentGeomType"]],
            [2, 2, 4]
        );
        assert_at(&edge["snapPoint"], [0.6, -0.5, 3.0]);
        assert_eq!(edge["hitPoint"], edge["snapPoint"]);
        assert!((edge["normal"]["y"].as_f64().unwrap() + 1.0).abs() < 1e-6);
        let mut ends = edge["curve"]["lineSegment"].as_array().unwrap().clone();
        ends.sort_by(|left, right| {
            let longitude = |point: &Value| point["longitude"].as_f64().unwrap();
            longitude(left).total_cmp(&longitude(right))
        });
        assert_at(&ends[0], [-1.0, -0.5, 3.0]);
        assert_at(&ends[1], [1.0, -0.5, 3.0]);

        let (_, surface) = post_snap(&state, &uri, Some(&owner), ask(1, 0.05)).await;
        assert_eq!(surface["geomType"], 5, "{surface}");
        assert_eq!(surface["curve"], Value::Null);
        assert_at(&surface["snapPoint"], near_top_front);

        let (_, middle) = post_snap(&state, &uri, Some(&owner), ask(4, 0.2)).await;
        assert_eq!(middle["heat"], 1, "{middle}");
        assert_at(&middle["snapPoint"], [0.0, -0.5, 3.0]);

        let far = json!({ "testPoint": geographic([50.0, 0.0, 0.0]), "snapAperture": 1.0 });
        let (status, none) = post_snap(&state, &uri, Some(&owner), far.to_string()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(none["code"], "BadRequest");
        let message = none["message"].as_str().unwrap();
        assert!(message.contains("No snap possible"), "{message}");

        let (status, empty) = post_snap(&state, &uri, Some(&owner), String::new()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(empty["message"], "Request body is required");
    }

    let of_element =
        |element: &str| format!("/v1/assets/{ion_id}/elements/{}/snap", encoded(element));
    let (status, body) = post_snap(&state, &of_element("nosuch"), Some(&owner), ask(1, 1.0)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ELEMENT_NOT_FOUND");
    let storey = of_element("uploadedstorey");
    let (status, body) = post_snap(&state, &storey, Some(&owner), ask(1, 1.0)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let wall = of_element("uploadedwall");
    let (status, _) = post_snap(&state, &wall, None, ask(1, 1.0)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let stranger = token("someone-else", "viewer");
    let (status, body) = post_snap(&state, &wall, Some(&stranger), ask(1, 1.0)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "ResourceNotFound");
}

const GROUPING_ID: &str = "5f0c1d52-6a55-4d0c-9d3b-0a3a5f6b7c81";

async fn measured_building(state: &Arc<AppState>) -> (Uuid, i64) {
    let (id, ion_id) = create_asset(state, Some(OWNER)).await;
    let shapes = ElementShapes {
        cubic_metres_by_express_id: [(30, 6.0), (31, 4.5)].into(),
        ..ElementShapes::default()
    };
    build_store_with_shapes(
        state.data_dir.join(id.to_string()),
        SMALL_BUILDING_IFC,
        [OUTER_WALL, INNER_WALL, INJECTION_WALL, DOOR]
            .map(mesh_of)
            .into(),
        shapes,
    )
    .await;
    (id, ion_id)
}

async fn send_grouping(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    bearer: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = router(Arc::clone(state))
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {bearer}"))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, json_body(&bytes))
}

fn walls_by_rating() -> Value {
    json!({
        "name": "Walls",
        "groups": [
            { "name": "Rated", "filter": { "Pset_WallCommon.FireRating": { "$ne": null } } },
            { "name": "All walls", "filter": { "@classFullName": "IfcWall" } },
            { "name": "Roofs", "filter": { "@classFullName": "IfcRoof" } },
        ]
    })
}

#[tokio::test]
async fn a_grouping_totals_each_element_once_and_counts_missing_volumes() {
    let state = test_state().await;
    let (id, ion_id) = measured_building(&state).await;
    let uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    let owner = token(OWNER, "editor");

    let (status, body) = send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let listed = owner_get(&state, &format!("/v1/assets/{ion_id}/groupings")).await;
    let mut expected = walls_by_rating();
    expected["id"] = json!(GROUPING_ID);
    assert_eq!(listed, json!({ "baseAssetId": id, "items": [expected] }));

    // the outer wall has a rating and is a wall, and the storeys have no mesh
    let quantities = owner_get(&state, &format!("{uri}/quantities")).await;
    assert_eq!(
        quantities,
        json!({
            "name": "Walls",
            "groups": [
                { "name": "Rated", "elements": 1, "elementsWithoutVolume": 0, "cubicMetres": 6.0, "cubicMetresWithFactor": 0.0, "kgCo2e": 0.0 },
                { "name": "All walls", "elements": 2, "elementsWithoutVolume": 1, "cubicMetres": 4.5, "cubicMetresWithFactor": 0.0, "kgCo2e": 0.0 },
                { "name": "Roofs", "elements": 0, "elementsWithoutVolume": 0, "cubicMetres": 0.0, "cubicMetresWithFactor": 0.0, "kgCo2e": 0.0 },
            ],
            "notGrouped": { "elements": 1, "elementsWithoutVolume": 1, "cubicMetres": 0.0, "cubicMetresWithFactor": 0.0, "kgCo2e": 0.0 },
            "hasCarbonFactors": false,
        })
    );

    let (status, _) = send_grouping(&state, "DELETE", &uri, &owner, &Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = get_as(&state, &format!("{uri}/quantities"), Some(&owner)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "GROUPING_NOT_FOUND");
}

#[tokio::test]
async fn a_grouping_is_shared_by_the_versions_and_deleted_with_the_last() {
    let state = test_state().await;
    let (first_id, first_ion_id) = measured_building(&state).await;
    let (second_id, second_ion_id) = measured_building(&state).await;
    tiletopia_server::model_versions::add_version(&state.db, second_id, first_id)
        .await
        .unwrap();
    let owner = token(OWNER, "editor");
    let uri = format!("/v1/assets/{first_ion_id}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;

    let from_second = owner_get(
        &state,
        &format!("/v1/assets/{second_ion_id}/groupings/{GROUPING_ID}/quantities"),
    )
    .await;
    assert_eq!(from_second["groups"][0]["cubicMetres"], 6.0);

    let stored = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM quantity_groupings")
            .fetch_one(&state.db.pool)
            .await
            .unwrap()
    };
    for (asset_id, left) in [(first_id, 1), (second_id, 0)] {
        tiletopia_server::model_versions::delete_asset(&state.db, &state.data_dir, asset_id)
            .await
            .unwrap();
        assert_eq!(stored().await, left);
    }
}

#[tokio::test]
async fn the_newest_csv_follows_the_tiled_versions_past_the_first_one() {
    let state = test_state().await;
    let (first_id, first_ion_id) = measured_building(&state).await;
    let owner = token(OWNER, "editor");
    let grouping_uri = format!("/v1/assets/{first_ion_id}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &grouping_uri, &owner, &walls_by_rating()).await;
    let bearer = format!("Bearer {owner}");
    let csv_at = async |uri: String| {
        let (status, csv) = text_as(&state, &uri, Some(("authorization", &bearer))).await;
        assert_eq!(status, StatusCode::OK, "{csv}");
        csv
    };
    let version_uri =
        |ion_id: i64| format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}/quantities.csv");
    let newest_uri = format!("/v1/assets/{first_id}/groupings/{GROUPING_ID}/newest-quantities.csv");
    let first_csv = csv_at(version_uri(first_ion_id)).await;
    assert_eq!(csv_at(newest_uri.clone()).await, first_csv);

    let second_ion_id = layered_building(&state).await;
    let second = state.db.get_asset_by_ion_id(second_ion_id).await.unwrap();
    let second_id = second.unwrap().0.id;
    let (untiled_id, _) = create_asset(&state, Some(OWNER)).await;
    for version_id in [second_id, untiled_id] {
        tiletopia_server::model_versions::add_version(&state.db, version_id, first_id)
            .await
            .unwrap();
    }
    let second_csv = csv_at(version_uri(second_ion_id)).await;
    assert_ne!(second_csv, first_csv);
    assert_eq!(csv_at(newest_uri.clone()).await, second_csv);
    let listed = owner_get(&state, &format!("/v1/assets/{second_ion_id}/groupings")).await;
    assert_eq!(listed["baseAssetId"], json!(first_id));

    tiletopia_server::model_versions::delete_asset(&state.db, &state.data_dir, first_id)
        .await
        .unwrap();
    assert_eq!(csv_at(newest_uri.clone()).await, second_csv);

    let stranger = format!("Bearer {}", token("someone-else", "editor"));
    let (status, _) = text_as(&state, &newest_uri, Some(("authorization", &stranger))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let key = tile_key_of(&state, second_ion_id).await;
    let (status, _) = text_as(&state, &format!("{newest_uri}?tile_key={key}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_guest_with_the_models_key_reads_quantities_and_changes_nothing() {
    let state = test_state().await;
    let (_, ion_id) = measured_building(&state).await;
    let key = tile_key_of(&state, ion_id).await;
    let uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    let owner = token(OWNER, "editor");
    send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;

    let guest_uri = format!("{uri}/quantities?tile_key={key}");
    let (status, body) = get_as(&state, &guest_uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["groups"][0]["cubicMetres"], 6.0);
    let (status, _) = get_as(&state, &format!("{uri}/quantities?tile_key=0"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let refused = [
        ("an-ended-session".to_string(), StatusCode::UNAUTHORIZED),
        (token(OWNER, "viewer"), StatusCode::FORBIDDEN),
        (token("someone-else", "editor"), StatusCode::NOT_FOUND),
    ];
    for (bearer, expected) in &refused {
        for method in ["PUT", "DELETE"] {
            let with_key = format!("{uri}?tile_key={key}");
            let (status, _) =
                send_grouping(&state, method, &with_key, bearer, &walls_by_rating()).await;
            assert_eq!(status, *expected, "{method} {bearer}");
        }
    }
    let listed = owner_get(&state, &format!("/v1/assets/{ion_id}/groupings")).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_grouping_that_cannot_be_totalled_is_refused() {
    let state = test_state().await;
    let (_, ion_id) = measured_building(&state).await;
    let owner = token(OWNER, "editor");
    let uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    let wall = json!({ "name": "Walls", "filter": { "@classFullName": "IfcWall" } });

    for (grouping, reason) in [
        (json!({ "name": " ", "groups": [wall] }), "needs a name"),
        (json!({ "name": "Empty", "groups": [] }), "1 to 100 groups"),
        (
            json!({ "name": "Twice", "groups": [wall, wall] }),
            "two groups are named",
        ),
        (
            json!({ "name": "Bad", "groups": [{ "name": "Walls", "filter": { "@nope": "x" } }] }),
            "@nope",
        ),
    ] {
        let (status, body) = send_grouping(&state, "PUT", &uri, &owner, &grouping).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{grouping}");
        assert_eq!(body["code"], "INVALID_GROUPING");
        assert!(body["message"].as_str().unwrap().contains(reason), "{body}");
    }
}

#[tokio::test]
async fn a_model_tiled_before_volumes_were_stored_asks_to_be_tiled_again() {
    let state = test_state().await;
    let (id, ion_id) = measured_building(&state).await;
    let owner = token(OWNER, "editor");
    let uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;
    let store = store_path(&state.data_dir.join(id.to_string()));
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", store.display()))
        .await
        .unwrap();
    sqlx::query("ALTER TABLE elements DROP COLUMN cubic_metres")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let (status, body) = get_as(&state, &format!("{uri}/quantities"), Some(&owner)).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "ELEMENT_STORE_OUTDATED");
}

const LAYERS_FOR_WALLS: &str = "\
#70=IFCMATERIAL('Brick, \"red\"',$,$);
#71=IFCMATERIAL('Insulation',$,$);
#72=IFCMATERIALLAYER(#70,150.,$,$,$,$,$);
#73=IFCMATERIALLAYER(#71,50.,$,$,$,$,$);
#74=IFCMATERIALLAYERSET((#72,#73),'Cavity',$);
#75=IFCRELASSOCIATESMATERIAL('0rel000000000000000011',$,$,$,(#31),#74);
#76=IFCMATERIALLIST((#70,#71));
#77=IFCRELASSOCIATESMATERIAL('0rel000000000000000012',$,$,$,(#34),#76);
ENDSEC;
END-ISO";

async fn text_as(
    state: &Arc<AppState>,
    uri: &str,
    header: Option<(&str, &str)>,
) -> (StatusCode, String) {
    let mut request = Request::builder().uri(uri);
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let response = router(Arc::clone(state))
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn layered_building(state: &Arc<AppState>) -> i64 {
    let (id, ion_id) = create_asset(state, Some(OWNER)).await;
    build_store_with_shapes(
        state.data_dir.join(id.to_string()),
        SMALL_BUILDING_IFC.replace("ENDSEC;\nEND-ISO", LAYERS_FOR_WALLS),
        [OUTER_WALL, INNER_WALL, INJECTION_WALL, DOOR]
            .map(mesh_of)
            .into(),
        ElementShapes {
            cubic_metres_by_express_id: [(30, 6.0), (31, 4.0), (34, 2.0)].into(),
            ..ElementShapes::default()
        },
    )
    .await;
    ion_id
}

#[tokio::test]
async fn the_csv_splits_layers_and_flags_materials_without_shares() {
    let state = test_state().await;
    let ion_id = layered_building(&state).await;
    let uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    let owner = token(OWNER, "editor");
    send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;

    let csv_uri = format!("{uri}/quantities.csv");
    let bearer = format!("Bearer {owner}");
    let (status, csv) = text_as(&state, &csv_uri, Some(("authorization", &bearer))).await;

    assert_eq!(status, StatusCode::OK, "{csv}");
    let expected = [
        "element_id,name,class,storey,group,material,material_share,volume_m3,kg_co2e".to_string(),
        format!("{OUTER_WALL},Exterior Wall,IfcWall,Level 1,Rated,Concrete,1,6,"),
        format!(
            "{INNER_WALL},Interior Wall,IfcWall,Level 2,All walls,\"Brick, \"\"red\"\"\",0.75,3,"
        ),
        format!("{INNER_WALL},Interior Wall,IfcWall,Level 2,All walls,Insulation,0.25,1,"),
        format!("{DOOR},Fire Door,IfcDoor,Level 1,Not grouped,,1,,"),
        format!(
            "{INJECTION_WALL},{INJECTION_NAME},IfcWall,Level 2,All walls,\"Brick, \"\"red\"\"; Insulation\",,2,"
        ),
    ];
    let mut lines: Vec<&str> = csv.trim_end().split("\r\n").collect();
    let mut expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    lines[1..].sort_unstable();
    expected[1..].sort_unstable();
    assert_eq!(lines, expected);

    let api_key = assets_read_key(&state, ion_id).await;
    let in_header = text_as(&state, &csv_uri, Some(("x-api-key", &api_key))).await;
    assert_eq!(in_header, (StatusCode::OK, csv.clone()));
    let in_url = text_as(&state, &format!("{csv_uri}?access_token={api_key}"), None).await;
    assert_eq!(in_url, (StatusCode::OK, csv.clone()));

    let key = tile_key_of(&state, ion_id).await;
    let (status, _) = text_as(&state, &format!("{csv_uri}?tile_key={key}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the share link's key");
}

const COMBINED_MODEL_URI: &str = "/api/v1/combined-models/3f0c1b52-9a4e-4c0e-8d3a-2f7f5a6f1c10";

async fn save_combined(state: &Arc<AppState>, model_ids: &[Uuid]) {
    let body = json!({ "name": "Office", "modelIds": model_ids });
    let owner = token(OWNER, "editor");
    let (status, body) = send_grouping(state, "PUT", COMBINED_MODEL_URI, &owner, &body).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}

async fn id_of(state: &AppState, ion_id: i64) -> Uuid {
    let found = state.db.get_asset_by_ion_id(ion_id).await.unwrap();
    found.unwrap().0.id
}

#[tokio::test]
async fn a_combined_grouping_measures_the_newest_version_of_every_model() {
    let state = test_state().await;
    let owner = token(OWNER, "editor");
    let (first_id, first_ion_id) = measured_building(&state).await;
    let layered_ion_id = layered_building(&state).await;
    let layered_id = id_of(&state, layered_ion_id).await;
    let (untiled_id, _) = create_asset(&state, Some(OWNER)).await;
    save_combined(&state, &[layered_id, first_id, untiled_id]).await;
    let factors = json!({ "factors": [{ "material": "Concrete", "kgCo2ePerCubicMetre": 250.0 }] });
    let factors_uri = format!("/v1/assets/{layered_ion_id}/carbon-factors");
    send_grouping(&state, "PUT", &factors_uri, &owner, &factors).await;

    let uri = format!("{COMBINED_MODEL_URI}/groupings/{GROUPING_ID}");
    let (status, body) = send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let listed = owner_get(&state, &format!("{COMBINED_MODEL_URI}/groupings")).await;
    let mut expected = walls_by_rating();
    expected["id"] = json!(GROUPING_ID);
    assert_eq!(listed, json!({ "items": [expected] }));

    let quantities_uri = format!("{uri}/quantities");
    let quantities = owner_get(&state, &quantities_uri).await;
    let models = quantities["models"].as_array().unwrap();
    let base_ids: Vec<&Value> = models.iter().map(|model| &model["baseAssetId"]).collect();
    assert_eq!(
        base_ids,
        [&json!(layered_id), &json!(first_id), &json!(untiled_id)]
    );
    let volumes_and_carbon = |model: &Value| {
        let rated = &model["quantities"]["groups"][0];
        [&rated["cubicMetres"], &rated["kgCo2e"]].map(|number| number.as_f64().unwrap())
    };
    assert_eq!(volumes_and_carbon(&models[0]), [6.0, 1500.0]);
    assert_eq!(volumes_and_carbon(&models[1]), [6.0, 0.0]);
    assert_eq!(models[1]["quantities"]["groups"][1]["cubicMetres"], 4.5);
    assert_eq!(models[1]["notMeasuredBecause"], Value::Null);
    assert_eq!(models[2]["quantities"], Value::Null);
    let reason = models[2]["notMeasuredBecause"].as_str().unwrap();
    assert!(reason.contains("no tiled version"), "{reason}");

    let second_id = id_of(&state, layered_building(&state).await).await;
    tiletopia_server::model_versions::add_version(&state.db, second_id, first_id)
        .await
        .unwrap();
    let quantities = owner_get(&state, &quantities_uri).await;
    let newest_walls = &quantities["models"][1]["quantities"]["groups"][1];
    assert_eq!(newest_walls["cubicMetres"], 6.0);

    let own_groupings = owner_get(&state, &format!("/v1/assets/{first_ion_id}/groupings")).await;
    assert_eq!(own_groupings["items"], json!([]));
}

#[tokio::test]
async fn the_combined_csv_names_the_model_of_each_row_and_opens_with_a_key() {
    let state = test_state().await;
    let owner = token(OWNER, "editor");
    let (first_id, first_ion_id) = measured_building(&state).await;
    let (untiled_id, _) = create_asset(&state, Some(OWNER)).await;
    save_combined(&state, &[first_id, untiled_id]).await;
    let uri = format!("{COMBINED_MODEL_URI}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &uri, &owner, &walls_by_rating()).await;
    let own_uri = format!("/v1/assets/{first_ion_id}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &own_uri, &owner, &walls_by_rating()).await;

    let bearer = format!("Bearer {owner}");
    let csv_uri = format!("{uri}/quantities.csv");
    let (status, csv) = text_as(&state, &csv_uri, Some(("authorization", &bearer))).await;
    assert_eq!(status, StatusCode::OK, "{csv}");
    let own_csv_uri = format!("{own_uri}/quantities.csv");
    let (_, own_csv) = text_as(&state, &own_csv_uri, Some(("authorization", &bearer))).await;
    let mut own_lines = own_csv.lines();
    let mut expected = vec![format!("model,model_id,{}", own_lines.next().unwrap())];
    expected.extend(own_lines.map(|line| format!("small building,{first_id},{line}")));
    expected.push(format!(",{untiled_id},,,,,Not measured,,,,"));
    assert_eq!(csv.lines().collect::<Vec<_>>(), expected);

    let api_key = assets_read_key(&state, first_ion_id).await;
    let with_key = text_as(&state, &format!("{csv_uri}?access_token={api_key}"), None).await;
    assert_eq!(with_key, (StatusCode::OK, csv));
}

const UNKNOWN_COMBINED_MODEL_URI: &str =
    "/api/v1/combined-models/00000000-9a4e-4c0e-8d3a-2f7f5a6f1c10";

#[tokio::test]
async fn a_guest_with_the_key_of_every_model_reads_their_combined_model() {
    let state = test_state().await;
    let owner = token(OWNER, "editor");
    let (first_id, first_ion_id) = measured_building(&state).await;
    let second_ion_id = layered_building(&state).await;
    let second_id = id_of(&state, second_ion_id).await;
    save_combined(&state, &[second_id, first_id]).await;
    let grouping_uri = format!("{COMBINED_MODEL_URI}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &grouping_uri, &owner, &walls_by_rating()).await;
    let schedule_uri = format!("{COMBINED_MODEL_URI}/schedule");
    put_schedule_at(
        &state,
        &schedule_uri,
        &owner,
        primavera_file(&[("D", "Doors")]),
    )
    .await;

    let first_key = tile_key_of(&state, first_ion_id).await;
    let second_key = tile_key_of(&state, second_ion_id).await;
    let both_keys = format!("tile_key={first_key}&tile_key={second_key}");
    let list_uri = "/api/v1/combined-models";
    let guest_get =
        async |uri: &str, keys: &str| get_as(&state, &format!("{uri}?{keys}"), None).await;
    let (status, listed) = guest_get(list_uri, &both_keys).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed, owner_get(&state, list_uri).await);

    let reads = [
        format!("{COMBINED_MODEL_URI}/groupings"),
        format!("{grouping_uri}/quantities"),
        schedule_uri.clone(),
        format!("{schedule_uri}/elements"),
    ];
    let mut owner_answers = Vec::new();
    for uri in &reads {
        let answer = owner_get(&state, uri).await;
        assert_eq!(
            guest_get(uri, &both_keys).await,
            (StatusCode::OK, answer.clone()),
            "{uri}"
        );
        let stranger = token("someone-else", "editor");
        let with_keys = get_as(&state, &format!("{uri}?{both_keys}"), Some(&stranger)).await;
        assert_eq!(with_keys, (StatusCode::OK, answer.clone()), "{uri}");
        owner_answers.push(answer);
    }

    let unrelated_key = tile_key_of(&state, small_building(&state).await).await;
    for keys in [
        format!("tile_key={first_key}"),
        format!("tile_key={first_key}&tile_key={first_key}"),
        format!("tile_key={second_key}&tile_key={unrelated_key}"),
    ] {
        let (_, listed) = guest_get(list_uri, &keys).await;
        assert_eq!(listed, json!({ "items": [] }), "{keys}");
        for uri in &reads {
            let (status, _) = guest_get(uri, &keys).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} {keys}");
        }
    }
    let unknown_uri = format!("{UNKNOWN_COMBINED_MODEL_URI}/schedule");
    assert_eq!(
        guest_get(&unknown_uri, &both_keys).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_as(&state, list_uri, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let csv_uri = format!("{grouping_uri}/quantities.csv?{both_keys}");
    assert_eq!(
        text_as(&state, &csv_uri, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    for (method, uri) in [
        ("PUT", &grouping_uri),
        ("DELETE", &grouping_uri),
        ("DELETE", &schedule_uri),
    ] {
        let with_keys = format!("{uri}?{both_keys}");
        let (status, _) = send_grouping(
            &state,
            method,
            &with_keys,
            "an-ended-session",
            &walls_by_rating(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    let newer_id = id_of(&state, layered_building(&state).await).await;
    tiletopia_server::model_versions::add_version(&state.db, newer_id, first_id)
        .await
        .unwrap();
    assert_ne!(owner_get(&state, &reads[1]).await, owner_answers[1]);
    let shared_version = guest_get(&reads[1], &both_keys).await;
    assert_eq!(shared_version, (StatusCode::OK, owner_answers[1].clone()));
    let (_, listed) = guest_get(list_uri, &both_keys).await;
    assert_eq!(
        listed["items"][0]["models"][1]["newest"]["id"],
        json!(first_id)
    );
    assert!(
        !listed.to_string().contains(&newer_id.to_string()),
        "{listed}"
    );
}

#[tokio::test]
async fn combined_groupings_are_closed_to_others_and_go_with_the_combined_model() {
    let state = test_state().await;
    let owner = token(OWNER, "editor");
    let (first_id, first_ion_id) = measured_building(&state).await;
    let second_id = id_of(&state, layered_building(&state).await).await;
    save_combined(&state, &[first_id, second_id]).await;
    let uri = format!("{COMBINED_MODEL_URI}/groupings/{GROUPING_ID}");
    let put = async |bearer: &str| {
        send_grouping(&state, "PUT", &uri, bearer, &walls_by_rating())
            .await
            .0
    };
    let stranger = token("someone-else", "editor");
    assert_eq!(put(&stranger).await, StatusCode::NOT_FOUND);
    assert_eq!(put(&token(OWNER, "viewer")).await, StatusCode::FORBIDDEN);
    assert_eq!(put(&owner).await, StatusCode::NO_CONTENT);

    let groupings_uri = format!("{COMBINED_MODEL_URI}/groupings");
    for read_uri in [
        groupings_uri.clone(),
        format!("{uri}/quantities"),
        format!("{uri}/quantities.csv"),
    ] {
        let (status, _) = get_as(&state, &read_uri, Some(&stranger)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{read_uri}");
        let key = tile_key_of(&state, first_ion_id).await;
        let (status, _) = text_as(&state, &format!("{read_uri}?tile_key={key}"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{read_uri}");
    }
    let (status, _) = send_grouping(&state, "DELETE", &uri, &stranger, &Value::Null).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let stored = async || -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM combined_model_groupings")
            .fetch_one(&state.db.pool)
            .await
            .unwrap()
    };
    let (status, _) =
        send_grouping(&state, "DELETE", COMBINED_MODEL_URI, &owner, &Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(stored().await, 0);

    save_combined(&state, &[first_id]).await;
    assert_eq!(owner_get(&state, &groupings_uri).await["items"], json!([]));
    assert_eq!(put(&owner).await, StatusCode::NO_CONTENT);
    tiletopia_server::model_versions::delete_asset(&state.db, &state.data_dir, first_id)
        .await
        .unwrap();
    assert_eq!(stored().await, 0);
}

#[tokio::test]
async fn carbon_counts_only_the_volume_with_a_factor() {
    let state = test_state().await;
    let ion_id = layered_building(&state).await;
    let owner = token(OWNER, "editor");
    let grouping_uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    send_grouping(&state, "PUT", &grouping_uri, &owner, &walls_by_rating()).await;
    let factors_uri = format!("/v1/assets/{ion_id}/carbon-factors");
    let factors = json!([
        { "material": "Concrete", "kgCo2ePerCubicMetre": 250.0 },
        { "material": "Insulation", "kgCo2ePerCubicMetre": -40.0 },
    ]);

    let (status, body) = send_grouping(
        &state,
        "PUT",
        &factors_uri,
        &owner,
        &json!({ "factors": factors }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    assert_eq!(
        owner_get(&state, &factors_uri).await,
        json!({
            "factors": factors,
            "materials": [
                { "material": "Brick, \"red\"", "cubicMetres": 3.0 },
                { "material": "Concrete", "cubicMetres": 6.0 },
                { "material": "Insulation", "cubicMetres": 1.0 },
            ],
        })
    );
    let quantities = owner_get(&state, &format!("{grouping_uri}/quantities")).await;
    let carbon_of = |group: &Value| {
        ["cubicMetres", "cubicMetresWithFactor", "kgCo2e"].map(|key| group[key].as_f64().unwrap())
    };
    assert_eq!(quantities["hasCarbonFactors"], true);
    assert_eq!(carbon_of(&quantities["groups"][0]), [6.0, 6.0, 1500.0]);
    assert_eq!(carbon_of(&quantities["groups"][1]), [6.0, 1.0, -40.0]);
    assert_eq!(carbon_of(&quantities["notGrouped"]), [0.0, 0.0, 0.0]);

    let bearer = format!("Bearer {owner}");
    let csv_uri = format!("{grouping_uri}/quantities.csv");
    let (_, csv) = text_as(&state, &csv_uri, Some(("authorization", &bearer))).await;
    assert!(csv.contains("Concrete,1,6,1500\r\n"), "{csv}");
    assert!(csv.contains("Insulation,0.25,1,-40\r\n"), "{csv}");
    assert!(csv.contains("0.75,3,\r\n"), "{csv}");
}

#[tokio::test]
async fn carbon_factors_are_changed_by_the_owner_only_and_checked() {
    let state = test_state().await;
    let ion_id = layered_building(&state).await;
    let uri = format!("/v1/assets/{ion_id}/carbon-factors");
    let steel = json!({ "material": "Steel", "kgCo2ePerCubicMetre": 12000.0 });
    let one = json!({ "factors": [steel] });

    for (bearer, expected) in [
        (token(OWNER, "viewer"), StatusCode::FORBIDDEN),
        (token("someone-else", "editor"), StatusCode::NOT_FOUND),
    ] {
        let (status, _) = send_grouping(&state, "PUT", &uri, &bearer, &one).await;
        assert_eq!(status, expected);
    }
    let owner = token(OWNER, "editor");
    for refused in [
        json!({ "factors": [steel, steel] }),
        json!({ "factors": [{ "material": " ", "kgCo2ePerCubicMetre": 1.0 }] }),
        json!({ "factors": [{ "material": "Steel", "kgCo2ePerCubicMetre": "12" }] }),
    ] {
        let (status, body) = send_grouping(&state, "PUT", &uri, &owner, &refused).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(body["code"], "INVALID_CARBON_FACTORS");
    }
    let key = tile_key_of(&state, ion_id).await;
    let (status, _) = get_as(&state, &format!("{uri}?tile_key={key}"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(owner_get(&state, &uri).await["factors"], json!([]));
}

fn primavera_file(tasks: &[(&str, &str)]) -> String {
    let rows: String = tasks
        .iter()
        .map(|(code, name)| {
            format!("%R\t1\t{code}\t{name}\t2027-03-01 08:00\t2027-03-12 17:00\r\n")
        })
        .collect();
    format!(
        "ERMHDR\t20.12\r\n%T\tTASK\r\n%F\ttask_id\ttask_code\ttask_name\ttarget_start_date\ttarget_end_date\r\n{rows}%E\r\n"
    )
}

async fn put_schedule(
    state: &Arc<AppState>,
    ion_id: i64,
    bearer: &str,
    file: String,
) -> (StatusCode, Value) {
    put_schedule_at(
        state,
        &format!("/v1/assets/{ion_id}/schedule"),
        bearer,
        file,
    )
    .await
}

async fn put_schedule_at(
    state: &Arc<AppState>,
    uri: &str,
    bearer: &str,
    file: String,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("PUT")
        .uri(format!("{uri}?fileName=house.xer"))
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(file))
        .unwrap();
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, json_body(&bytes))
}

#[tokio::test]
async fn a_schedule_links_elements_by_code_and_by_filter_and_a_guest_reads_them() {
    let state = test_state().await;
    let (_, ion_id) = measured_building(&state).await;
    let owner = token(OWNER, "editor");
    let uri = format!("/v1/assets/{ion_id}/schedule");
    let tasks = [("SENSOR-17", "Outer wall"), ("W", "Walls"), ("R", "Roof")];
    let (status, body) = put_schedule(&state, ion_id, &owner, primavera_file(&tasks)).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let links = json!({
        "taskCodeProperty": "Element.Tag",
        "filters": [
            { "taskId": "W", "filter": { "@classFullName": "IfcWall" } },
            { "taskId": "GONE", "filter": { "@classFullName": "IfcDoor" } },
        ],
    });
    let (status, body) =
        send_grouping(&state, "PUT", &format!("{uri}/links"), &owner, &links).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let stored = owner_get(&state, &uri).await;
    assert_eq!(stored["links"], links);
    assert_eq!(stored["schedule"]["fileName"], "house.xer");
    assert_eq!(stored["schedule"]["tasks"][0]["name"], "Outer wall");
    assert_eq!(
        stored["schedule"]["tasks"][0]["plannedStart"],
        "2027-03-01T08:00:00"
    );

    let mut walls = [OUTER_WALL, INNER_WALL, INJECTION_WALL];
    walls.sort_unstable();
    let key = tile_key_of(&state, ion_id).await;
    let (status, linked) = get_as(&state, &format!("{uri}/elements?tile_key={key}"), None).await;
    assert_eq!(status, StatusCode::OK, "{linked}");
    assert_eq!(
        linked,
        json!({
            "elementsByTask": { "SENSOR-17": [OUTER_WALL], "W": walls },
            "tasksWithoutElements": ["R"],
            "elementsWithoutTask": [DOOR],
            "missingTaskIds": ["GONE"],
        })
    );
}

#[tokio::test]
async fn a_new_schedule_keeps_the_links_and_both_go_with_the_last_version() {
    let state = test_state().await;
    let (first_id, first_ion_id) = measured_building(&state).await;
    let (second_id, second_ion_id) = measured_building(&state).await;
    tiletopia_server::model_versions::add_version(&state.db, second_id, first_id)
        .await
        .unwrap();
    let owner = token(OWNER, "editor");
    put_schedule(
        &state,
        first_ion_id,
        &owner,
        primavera_file(&[("A", "Old")]),
    )
    .await;
    let links = json!({
        "taskCodeProperty": null,
        "filters": [{ "taskId": "A", "filter": { "@classFullName": "IfcDoor" } }],
    });
    let links_uri = format!("/v1/assets/{first_ion_id}/schedule/links");
    send_grouping(&state, "PUT", &links_uri, &owner, &links).await;

    let file = primavera_file(&[("A", "New")]);
    let (status, body) = put_schedule(&state, second_ion_id, &owner, file).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let uri = format!("/v1/assets/{first_ion_id}/schedule");
    let stored = owner_get(&state, &uri).await;
    assert_eq!(stored["schedule"]["tasks"][0]["name"], "New");
    let linked = owner_get(&state, &format!("{uri}/elements")).await;
    assert_eq!(linked["elementsByTask"], json!({ "A": [DOOR] }));

    let stored_rows = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM schedules) + (SELECT COUNT(*) FROM schedule_links)",
        )
        .fetch_one(&state.db.pool)
        .await
        .unwrap()
    };
    for (asset_id, left) in [(first_id, 2), (second_id, 0)] {
        tiletopia_server::model_versions::delete_asset(&state.db, &state.data_dir, asset_id)
            .await
            .unwrap();
        assert_eq!(stored_rows().await, left);
    }
}

#[tokio::test]
async fn a_schedule_is_changed_by_the_owner_only_and_checked() {
    let state = test_state().await;
    let (_, ion_id) = measured_building(&state).await;
    let owner = token(OWNER, "editor");
    let uri = format!("/v1/assets/{ion_id}/schedule");
    let (status, body) = get_as(&state, &format!("{uri}/elements"), Some(&owner)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "SCHEDULE_NOT_FOUND");

    let file = || primavera_file(&[("A", "Walls")]);
    for (bearer, expected) in [
        (token("someone-else", "editor"), StatusCode::NOT_FOUND),
        (token(OWNER, "viewer"), StatusCode::FORBIDDEN),
    ] {
        let (status, _) = put_schedule(&state, ion_id, &bearer, file()).await;
        assert_eq!(status, expected);
    }
    let (status, body) = put_schedule(&state, ion_id, &owner, "a;b;c".to_string()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "INVALID_SCHEDULE");

    let links_uri = format!("{uri}/links");
    let bad_filter = json!({ "filters": [{ "taskId": "A", "filter": { "@floor": "1" } }] });
    let (status, body) = send_grouping(&state, "PUT", &links_uri, &owner, &bad_filter).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "INVALID_SCHEDULE_LINKS");
    assert_eq!(
        owner_get(&state, &uri).await,
        json!({ "schedule": null, "links": { "taskCodeProperty": null, "filters": [] } })
    );
}

#[tokio::test]
async fn one_schedule_links_the_elements_of_every_model_of_a_combined_model() {
    let state = test_state().await;
    let owner = token(OWNER, "editor");
    let (first_id, first_ion_id) = measured_building(&state).await;
    let second_id = id_of(&state, layered_building(&state).await).await;
    let (untiled_id, _) = create_asset(&state, Some(OWNER)).await;
    save_combined(&state, &[first_id, second_id, untiled_id]).await;
    let uri = format!("{COMBINED_MODEL_URI}/schedule");
    let links_uri = format!("{uri}/links");
    let elements_uri = format!("{uri}/elements");
    let (status, body) = get_as(&state, &elements_uri, Some(&owner)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "SCHEDULE_NOT_FOUND");

    let file = || primavera_file(&[("D", "Doors"), ("R", "Roof")]);
    let links = json!({
        "taskCodeProperty": null,
        "filters": [
            { "taskId": "D", "filter": { "@classFullName": "IfcDoor" } },
            { "taskId": "GONE", "filter": { "@classFullName": "IfcWall" } },
        ],
    });
    for (bearer, expected) in [
        (token("someone-else", "editor"), StatusCode::NOT_FOUND),
        (token(OWNER, "viewer"), StatusCode::FORBIDDEN),
        (owner.clone(), StatusCode::NO_CONTENT),
    ] {
        let (status, body) = put_schedule_at(&state, &uri, &bearer, file()).await;
        assert_eq!(status, expected, "{body}");
        let (status, body) = send_grouping(&state, "PUT", &links_uri, &bearer, &links).await;
        assert_eq!(status, expected, "{body}");
    }
    let stored = owner_get(&state, &uri).await;
    assert_eq!(stored["links"], links);
    assert_eq!(stored["schedule"]["tasks"][1]["name"], "Roof");
    let stranger = token("someone-else", "editor");
    for read_uri in [&uri, &elements_uri] {
        let (status, _) = get_as(&state, read_uri, Some(&stranger)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    let answer = owner_get(&state, &elements_uri).await;
    assert_eq!(answer["tasksWithoutElements"], json!(["R"]));
    assert_eq!(answer["missingTaskIds"], json!(["GONE"]));
    let models = answer["models"].as_array().unwrap();
    for (model, asset_id) in models.iter().zip([first_id, second_id]) {
        assert_eq!(model["assetId"], json!(asset_id));
        assert_eq!(model["linked"]["elementsByTask"], json!({ "D": [DOOR] }));
        let without_task = model["linked"]["elementsWithoutTask"].as_array().unwrap();
        assert_eq!(without_task.len(), 3);
    }
    assert_eq!(models[2]["linked"], Value::Null);
    let reason = models[2]["notLinkedBecause"].as_str().unwrap();
    assert!(reason.contains("no tiled version"), "{reason}");
    let own = owner_get(&state, &format!("/v1/assets/{first_ion_id}/schedule")).await;
    assert_eq!(own["schedule"], Value::Null);

    let (status, _) = send_grouping(&state, "DELETE", &uri, &owner, &Value::Null).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    put_schedule_at(&state, &uri, &owner, file()).await;
    let stored_rows = async || -> i64 {
        sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM combined_schedules) + (SELECT COUNT(*) FROM combined_schedule_links)",
        )
        .fetch_one(&state.db.pool)
        .await
        .unwrap()
    };
    assert_eq!(stored_rows().await, 2);
    for asset_id in [first_id, second_id, untiled_id] {
        tiletopia_server::model_versions::delete_asset(&state.db, &state.data_dir, asset_id)
            .await
            .unwrap();
    }
    assert_eq!(stored_rows().await, 0);
}
