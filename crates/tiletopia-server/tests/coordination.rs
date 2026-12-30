mod common;

use std::io::Read;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{test_state, texture_png, token, zip_of};
use serde_json::{Value, json};
use tiletopia_server::db::{JobRecord, JobStatus};
use tiletopia_server::element_store::store_path;
use tiletopia_server::{AppState, Asset, AssetStatus, AssetType, model_versions, router};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "coordination-owner";
const STRANGER: &str = "coordination-stranger";

const PROJECT: &str = "0project00000000000000";
const SITE: &str = "0site00000000000000000";
const BUILDING: &str = "0building0000000000000";
const STOREY: &str = "0storey000000000000000";
const KEPT_WALL: &str = "0keptwall0000000000000";
const CHANGED_WALL: &str = "0changedwall0000000000";
const REMOVED_WALL: &str = "0removedwall0000000000";
const ADDED_WALL: &str = "0addedwall000000000000";
const UNKNOWN_ELEMENT: &str = "3unknown00000000000000";

const TOPIC_GUID: &str = "5a0e0c5e-1b1b-4a2a-8a55-0f3a7c9d1e01";
const VIEWPOINT_GUID: &str = "6b1f1d6f-2c2c-4b3b-9b66-1a4b8dae2f02";
const COMMENT_GUID: &str = "7c2a2e7a-3d3d-4c4c-ac77-2b5c9ebf3a03";
const RELATED_GUID: &str = "8d3b3f8b-4e4e-4d5d-bd88-3c6dafc04b04";

const OFFICIAL_BCF: &[u8] = include_bytes!("fixtures/bcf/component-selection.bcf");
const OFFICIAL_TOPIC_GUID: &str = "647bca1c-cac3-4f16-84a8-912e081edd57";
const OFFICIAL_VIEWPOINT_GUID: &str = "7b2c1bf5-5854-433d-8136-981c957ed910";

struct ModelRevision<'a> {
    fire_rating: &'a str,
    changed_wall_depth: &'a str,
    last_wall_id: &'a str,
    last_wall_name: &'a str,
}

const FIRST_REVISION: ModelRevision<'static> = ModelRevision {
    fire_rating: "REI30",
    changed_wall_depth: "3.0",
    last_wall_id: REMOVED_WALL,
    last_wall_name: "Removed Wall",
};

const SECOND_REVISION: ModelRevision<'static> = ModelRevision {
    fire_rating: "REI90",
    changed_wall_depth: "5.0",
    last_wall_id: ADDED_WALL,
    last_wall_name: "Added Wall",
};

fn model_ifc(revision: &ModelRevision<'_>) -> String {
    let ModelRevision {
        fire_rating,
        changed_wall_depth,
        last_wall_id,
        last_wall_name,
    } = revision;
    format!(
        "ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('model.ifc','2026-11-05',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('{PROJECT}',$,'Model',$,$,$,$,$,$);
#2=IFCSITE('{SITE}',$,'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
#3=IFCBUILDING('{BUILDING}',$,'Main',$,$,$,$,$,.ELEMENT.,$,$,$);
#4=IFCBUILDINGSTOREY('{STOREY}',$,'Ground',$,$,$,$,$,.ELEMENT.,0.);
#5=IFCRELAGGREGATES('0rel1',$,$,$,#1,(#2));
#6=IFCRELAGGREGATES('0rel2',$,$,$,#2,(#3));
#7=IFCRELAGGREGATES('0rel3',$,$,$,#3,(#4));
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#23=IFCEXTRUDEDAREASOLID(#20,#11,#21,{changed_wall_depth});
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#32=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#23));
#33=IFCPRODUCTDEFINITIONSHAPE($,$,(#32));
#40=IFCWALL('{KEPT_WALL}',$,'Kept Wall',$,$,#12,#31,$);
#41=IFCWALL('{CHANGED_WALL}',$,'Changed Wall',$,$,#12,#33,$);
#42=IFCWALL('{last_wall_id}',$,'{last_wall_name}',$,$,#12,#31,$);
#43=IFCRELCONTAINEDINSPATIALSTRUCTURE('0rel4',$,$,$,(#40,#41,#42),#4);
#50=IFCPROPERTYSINGLEVALUE('FireRating',$,IFCLABEL('{fire_rating}'),$);
#51=IFCPROPERTYSET('0pset1',$,'Pset_WallCommon',$,(#50));
#52=IFCRELDEFINESBYPROPERTIES('0rel5',$,$,$,(#41),#51);
ENDSEC;
END-ISO-10303-21;
"
    )
}

const BOUNDARY: &str = "coordinationboundary";

fn multipart_body(text_fields: &[(&str, &str)], file_name: &str, file: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in text_fields {
        body.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    body
}

struct Answer {
    status: StatusCode,
    bytes: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
}

async fn send(state: &Arc<AppState>, request: Request<Body>) -> Answer {
    let response = router(Arc::clone(state)).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        bytes: bytes.to_vec(),
    }
}

fn bearer(subject: &str, role: &str) -> String {
    format!("Bearer {}", token(subject, role))
}

async fn get_as(state: &Arc<AppState>, uri: &str, subject: &str) -> Answer {
    let request = Request::builder()
        .uri(uri)
        .header("authorization", bearer(subject, "viewer"))
        .body(Body::empty())
        .unwrap();
    send(state, request).await
}

async fn owner_get(state: &Arc<AppState>, uri: &str) -> Value {
    let answer = get_as(state, uri, OWNER).await;
    assert_eq!(answer.status, StatusCode::OK, "{uri}: {}", answer.json());
    answer.json()
}

async fn send_json(
    state: &Arc<AppState>,
    method: &str,
    uri: &str,
    subject: &str,
    body: &Value,
) -> Answer {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", bearer(subject, "editor"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(state, request).await
}

async fn upload(
    state: &Arc<AppState>,
    subject: &str,
    revision: &ModelRevision<'_>,
    base_asset_id: Option<&str>,
) -> Answer {
    upload_ifc(state, subject, &model_ifc(revision), base_asset_id).await
}

async fn upload_ifc(
    state: &Arc<AppState>,
    subject: &str,
    ifc: &str,
    base_asset_id: Option<&str>,
) -> Answer {
    upload_file(state, subject, "model.ifc", ifc.as_bytes(), base_asset_id).await
}

async fn upload_file(
    state: &Arc<AppState>,
    subject: &str,
    file_name: &str,
    file: &[u8],
    base_asset_id: Option<&str>,
) -> Answer {
    let base = base_asset_id.map(|base_asset_id| ("base_asset_id", base_asset_id));
    upload_file_with(state, subject, file_name, file, base).await
}

async fn upload_file_with(
    state: &Arc<AppState>,
    subject: &str,
    file_name: &str,
    file: &[u8],
    field: Option<(&str, &str)>,
) -> Answer {
    let mut fields = vec![("longitude", "10"), ("latitude", "20")];
    fields.extend(field);
    upload_file_with_fields(state, subject, file_name, file, &fields).await
}

async fn upload_file_with_fields(
    state: &Arc<AppState>,
    subject: &str,
    file_name: &str,
    file: &[u8],
    fields: &[(&str, &str)],
) -> Answer {
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/assets")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", bearer(subject, "editor"))
        .body(Body::from(multipart_body(fields, file_name, file)))
        .unwrap();
    send(state, request).await
}

struct UploadedModel {
    id: Uuid,
    ion_id: i64,
    input_path: std::path::PathBuf,
}

async fn upload_and_tile(
    state: &Arc<AppState>,
    revision: &ModelRevision<'_>,
    base_asset_id: Option<&str>,
) -> UploadedModel {
    upload_and_tile_ifc(state, &model_ifc(revision), base_asset_id).await
}

async fn upload_and_tile_ifc(
    state: &Arc<AppState>,
    ifc: &str,
    base_asset_id: Option<&str>,
) -> UploadedModel {
    upload_and_tile_file(state, "model.ifc", ifc.as_bytes(), base_asset_id).await
}

async fn upload_and_tile_file(
    state: &Arc<AppState>,
    file_name: &str,
    file: &[u8],
    base_asset_id: Option<&str>,
) -> UploadedModel {
    let answer = upload_file(state, OWNER, file_name, file, base_asset_id).await;
    assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json());
    let id = Uuid::parse_str(answer.json()["id"].as_str().unwrap()).unwrap();
    let job = finished_job(state, id).await;
    assert_eq!(job.status, JobStatus::Done, "error: {:?}", job.error);

    let (_, ion_id) = state.db.get_asset_with_ion_id(id).await.unwrap().unwrap();
    UploadedModel {
        id,
        ion_id,
        input_path: state.data_dir.join(id.to_string()).join(job.input_path),
    }
}

async fn finished_job(state: &Arc<AppState>, id: Uuid) -> JobRecord {
    let worker = Arc::clone(&state.job_queue).start().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let job = loop {
        let jobs = state.db.list_jobs_for_asset(id).await.unwrap();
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

async fn import_bcf(state: &Arc<AppState>, ion_id: i64, subject: &str, bytes: &[u8]) -> Answer {
    let request = Request::builder()
        .method("POST")
        .uri(format!("/v1/assets/{ion_id}/bcf/import"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", bearer(subject, "editor"))
        .body(Body::from(multipart_body(&[], "issues.bcf", bytes)))
        .unwrap();
    send(state, request).await
}

fn version_file() -> Vec<u8> {
    b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><Version VersionId=\"3.0\"/>".to_vec()
}

fn markup_xml() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Markup>
  <Header><Files>
    <File IfcProject="{PROJECT}" IfcSpatialStructureElement="{STOREY}" IsExternal="false">
      <Filename>model.ifc</Filename><Date>2026-11-05T10:00:00Z</Date><Reference>..\model.ifc</Reference>
    </File>
  </Files></Header>
  <Topic Guid="{TOPIC_GUID}" ServerAssignedId="ISSUE-7" TopicType="CLASH" TopicStatus="OPEN">
    <ReferenceLinks><ReferenceLink>https://example.test/issue/7</ReferenceLink></ReferenceLinks>
    <Title>Duct &amp; wall clash</Title>
    <Priority>HIGH</Priority>
    <Index>3</Index>
    <Labels><Label>MEP</Label><Label>Structure</Label></Labels>
    <CreationDate>2026-11-01T09:30:00Z</CreationDate>
    <CreationAuthor>ada@example.test</CreationAuthor>
    <ModifiedDate>2026-11-02T09:30:00Z</ModifiedDate>
    <ModifiedAuthor>grace@example.test</ModifiedAuthor>
    <DueDate>2026-12-01T00:00:00Z</DueDate>
    <AssignedTo>grace@example.test</AssignedTo>
    <Stage>Design</Stage>
    <Description>The duct runs through the wall</Description>
    <BimSnippet SnippetType="IssueSnippet" IsExternal="true">
      <Reference>https://example.test/snippet</Reference>
      <ReferenceSchema>https://example.test/schema</ReferenceSchema>
    </BimSnippet>
    <DocumentReferences>
      <DocumentReference Guid="{RELATED_GUID}"><Url>https://example.test/doc</Url><Description>Spec</Description></DocumentReference>
      <DocumentReference Guid="{COMMENT_GUID}"><DocumentGuid>{VIEWPOINT_GUID}</DocumentGuid></DocumentReference>
    </DocumentReferences>
    <RelatedTopics><RelatedTopic Guid="{RELATED_GUID}"/></RelatedTopics>
    <Comments>
      <Comment Guid="{COMMENT_GUID}">
        <Date>2026-11-03T08:00:00Z</Date>
        <Author>ada@example.test</Author>
        <Comment>Please move the duct</Comment>
        <Viewpoint Guid="{VIEWPOINT_GUID}"/>
        <ModifiedDate>2026-11-03T09:00:00Z</ModifiedDate>
        <ModifiedAuthor>ada@example.test</ModifiedAuthor>
      </Comment>
    </Comments>
    <Viewpoints>
      <ViewPoint Guid="{VIEWPOINT_GUID}">
        <Viewpoint>view.bcfv</Viewpoint>
        <Snapshot>snap.png</Snapshot>
        <Index>1</Index>
      </ViewPoint>
    </Viewpoints>
  </Topic>
</Markup>"#
    )
}

fn visualization_xml() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<VisualizationInfo Guid="{VIEWPOINT_GUID}">
  <Components>
    <Selection>
      <Component IfcGuid="{KEPT_WALL}"/>
      <Component IfcGuid="{UNKNOWN_ELEMENT}"/>
      <Component><AuthoringToolId>revit-42</AuthoringToolId></Component>
    </Selection>
    <Visibility DefaultVisibility="true">
      <ViewSetupHints SpacesVisible="true" SpaceBoundariesVisible="false" OpeningsVisible="true"/>
      <Exceptions><Component IfcGuid="{CHANGED_WALL}"/></Exceptions>
    </Visibility>
    <Coloring>
      <Color Color="FF00FF80">
        <Components>
          <Component IfcGuid="{CHANGED_WALL}">
            <OriginatingSystem>Revit</OriginatingSystem>
            <AuthoringToolId>revit-43</AuthoringToolId>
          </Component>
        </Components>
      </Color>
    </Coloring>
  </Components>
  <PerspectiveCamera>
    <CameraViewPoint><X>1.5</X><Y>-2.25</Y><Z>3.75</Z></CameraViewPoint>
    <CameraDirection><X>0</X><Y>1</Y><Z>0</Z></CameraDirection>
    <CameraUpVector><X>0</X><Y>0</Y><Z>1</Z></CameraUpVector>
    <FieldOfView>60.5</FieldOfView>
    <AspectRatio>1.5</AspectRatio>
  </PerspectiveCamera>
  <Lines>
    <Line>
      <StartPoint><X>0</X><Y>0</Y><Z>0</Z></StartPoint>
      <EndPoint><X>1</X><Y>2</Y><Z>3</Z></EndPoint>
    </Line>
  </Lines>
  <ClippingPlanes>
    <ClippingPlane>
      <Location><X>0.5</X><Y>0.5</Y><Z>1.5</Z></Location>
      <Direction><X>0</X><Y>0</Y><Z>-1</Z></Direction>
    </ClippingPlane>
  </ClippingPlanes>
  <Bitmaps>
    <Bitmap>
      <Format>png</Format>
      <Reference>floor.png</Reference>
      <Location><X>0</X><Y>0</Y><Z>0</Z></Location>
      <Normal><X>0</X><Y>0</Y><Z>1</Z></Normal>
      <Up><X>0</X><Y>1</Y><Z>0</Z></Up>
      <Height>1</Height>
    </Bitmap>
  </Bitmaps>
</VisualizationInfo>"#
    )
}

const EXTENSIONS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Extensions>
  <TopicTypes><TopicType>CLASH</TopicType></TopicTypes>
  <TopicStatuses><TopicStatus>OPEN</TopicStatus><TopicStatus>CLOSED</TopicStatus></TopicStatuses>
  <Priorities><Priority>HIGH</Priority><Priority>CRITICAL</Priority></Priorities>
  <TopicLabels><TopicLabel>MEP</TopicLabel></TopicLabels>
  <Users><User>grace@example.test</User></Users>
  <SnippetTypes><SnippetType>IssueSnippet</SnippetType></SnippetTypes>
  <Stages><Stage>Design</Stage></Stages>
</Extensions>"#;

const PROJECT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ProjectInfo><Project ProjectId="project-9"><Name>Tower</Name></Project></ProjectInfo>"#;

const DOCUMENTS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<DocumentInfo><Documents><Document Guid="11111111-1111-4111-8111-111111111111"><Filename>a.pdf</Filename></Document></Documents></DocumentInfo>"#;

fn full_bcf() -> Vec<u8> {
    let markup = markup_xml();
    let visualization = visualization_xml();
    let snapshot = texture_png();
    let markup_path = format!("{TOPIC_GUID}/markup.bcf");
    let viewpoint_path = format!("{TOPIC_GUID}/view.bcfv");
    let snapshot_path = format!("{TOPIC_GUID}/snap.png");
    let version = version_file();
    zip_of(&[
        ("bcf.version", version.as_slice()),
        ("extensions.xml", EXTENSIONS_XML.as_bytes()),
        ("project.bcfp", PROJECT_XML.as_bytes()),
        ("documents.xml", DOCUMENTS_XML.as_bytes()),
        (markup_path.as_str(), markup.as_bytes()),
        (viewpoint_path.as_str(), visualization.as_bytes()),
        (snapshot_path.as_str(), snapshot.as_slice()),
    ])
}

fn zip_entry(bytes: &[u8], name: &str) -> Vec<u8> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let mut entry = archive.by_name(name).unwrap();
    let mut content = Vec::new();
    entry.read_to_end(&mut content).unwrap();
    content
}

#[tokio::test]
async fn a_bcf_file_round_trips_every_stored_field_through_import_and_export() {
    let state = test_state().await;
    let first_model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let second_model = upload_and_tile(&state, &FIRST_REVISION, None).await;

    let answer = import_bcf(&state, first_model.ion_id, OWNER, &full_bcf()).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let report = answer.json();
    assert_eq!(report["topics"], 1);
    assert_eq!(report["created"], 1);
    assert_eq!(report["comments"], 1);
    assert_eq!(report["viewpoints"], 1);
    assert_eq!(report["snapshots"], 1);
    assert_eq!(
        report["elementReferences"],
        json!({ "total": 6, "distinctIds": 5, "unknownIds": 1, "withoutIfcGuid": 1 })
    );
    assert_eq!(report["dropped"]["documents"], 1);
    assert_eq!(report["dropped"]["internalDocumentReferences"], 1);
    assert_eq!(report["dropped"]["bitmaps"], 1);

    let topic_uri = format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", first_model.ion_id);
    let topic = owner_get(&state, &topic_uri).await;
    assert_eq!(topic["title"], "Duct & wall clash");
    assert_eq!(topic["serverAssignedId"], "ISSUE-7");
    assert_eq!(topic["topicType"], "CLASH");
    assert_eq!(topic["labels"], json!(["MEP", "Structure"]));
    assert_eq!(topic["files"][0]["ifcProject"], PROJECT);
    assert_eq!(topic["files"][0]["isExternal"], false);
    assert_eq!(topic["externalBimSnippet"]["snippetType"], "IssueSnippet");
    assert_eq!(
        topic["externalDocuments"][0]["url"],
        "https://example.test/doc"
    );
    assert_eq!(topic["relatedTopics"], json!([RELATED_GUID]));
    assert_eq!(topic["comments"][0]["comment"], "Please move the duct");
    assert_eq!(topic["comments"][0]["viewpointGuid"], VIEWPOINT_GUID);

    let viewpoint = &topic["viewpoints"][0];
    assert_eq!(viewpoint["snapshotFormat"], "png");
    assert_eq!(viewpoint["camera"]["kind"], "perspective");
    assert_eq!(
        viewpoint["camera"]["cameraViewPoint"],
        json!([1.5, -2.25, 3.75])
    );
    assert_eq!(viewpoint["camera"]["fieldOfView"], 60.5);
    assert_eq!(viewpoint["selection"][0]["ifcGuid"], KEPT_WALL);
    assert_eq!(viewpoint["selection"][2]["authoringToolId"], "revit-42");
    assert_eq!(viewpoint["visibility"]["defaultVisibility"], true);
    assert_eq!(viewpoint["visibility"]["openingsVisible"], true);
    assert_eq!(
        viewpoint["visibility"]["exceptions"][0]["ifcGuid"],
        CHANGED_WALL
    );
    assert_eq!(viewpoint["coloring"][0]["color"], "FF00FF80");
    assert_eq!(
        viewpoint["coloring"][0]["components"][0]["originatingSystem"],
        "Revit"
    );
    assert_eq!(viewpoint["lines"][0]["endPoint"], json!([1.0, 2.0, 3.0]));
    assert_eq!(
        viewpoint["clippingPlanes"][0]["direction"],
        json!([0.0, 0.0, -1.0])
    );

    let exported = get_as(
        &state,
        &format!("/v1/assets/{}/bcf/export", first_model.ion_id),
        OWNER,
    )
    .await;
    assert_eq!(exported.status, StatusCode::OK);
    let extensions = String::from_utf8(zip_entry(&exported.bytes, "extensions.xml")).unwrap();
    assert!(
        extensions.contains("<Priority>CRITICAL</Priority>"),
        "{extensions}"
    );
    let version = String::from_utf8(zip_entry(&exported.bytes, "bcf.version")).unwrap();
    assert!(version.contains("VersionId=\"3.0\""), "{version}");
    let project = String::from_utf8(zip_entry(&exported.bytes, "project.bcfp")).unwrap();
    assert!(project.contains("ProjectId=\"project-9\""), "{project}");

    let answer = import_bcf(&state, second_model.ion_id, OWNER, &exported.bytes).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let report = answer.json();
    assert_eq!(report["elementReferences"]["unknownIds"], 1);
    assert_eq!(report["dropped"]["documents"], 0);

    let reimported = owner_get(
        &state,
        &format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", second_model.ion_id),
    )
    .await;
    assert_eq!(reimported, topic);

    let snapshot = get_as(
        &state,
        &format!(
            "/v1/assets/{}/bcf/topics/{TOPIC_GUID}/viewpoints/{VIEWPOINT_GUID}/snapshot",
            second_model.ion_id
        ),
        OWNER,
    )
    .await;
    assert_eq!(snapshot.status, StatusCode::OK);
    assert_eq!(snapshot.bytes, texture_png());
}

#[tokio::test]
async fn an_official_bcf_test_case_keeps_its_viewpoint_state() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;

    let answer = import_bcf(&state, model.ion_id, OWNER, OFFICIAL_BCF).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(
        answer.json()["elementReferences"],
        json!({ "total": 7, "distinctIds": 7, "unknownIds": 7, "withoutIfcGuid": 0 })
    );

    let topic = owner_get(
        &state,
        &format!(
            "/v1/assets/{}/bcf/topics/{OFFICIAL_TOPIC_GUID}",
            model.ion_id
        ),
    )
    .await;
    assert_eq!(topic["title"], "Component Selection");
    assert_eq!(topic["serverAssignedId"], "2");
    assert_eq!(topic["topicType"], "WARNING");
    assert_eq!(topic["files"][1]["filename"], "MEP.ifc");

    let viewpoint = &topic["viewpoints"][0];
    assert_eq!(viewpoint["guid"], OFFICIAL_VIEWPOINT_GUID);
    assert_eq!(viewpoint["camera"]["kind"], "orthogonal");
    let scale = viewpoint["camera"]["viewToWorldScale"].as_f64().unwrap();
    assert!((scale - 18.97427487373352).abs() < 1e-9, "{scale}");
    assert_eq!(viewpoint["selection"].as_array().unwrap().len(), 3);
    assert_eq!(
        viewpoint["selection"][0]["ifcGuid"],
        "0KkZ20so9BsO1d1hFcfLOl"
    );
    assert_eq!(viewpoint["visibility"]["defaultVisibility"], true);
    assert_eq!(viewpoint["visibility"]["spacesVisible"], true);
    assert_eq!(
        viewpoint["visibility"]["exceptions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let snapshot = get_as(
        &state,
        &format!(
            "/v1/assets/{}/bcf/topics/{OFFICIAL_TOPIC_GUID}/viewpoints/{OFFICIAL_VIEWPOINT_GUID}/snapshot",
            model.ion_id
        ),
        OWNER,
    )
    .await;
    assert_eq!(snapshot.status, StatusCode::OK);
    assert_eq!(
        snapshot.bytes,
        zip_entry(
            OFFICIAL_BCF,
            &format!("{OFFICIAL_TOPIC_GUID}/snapshot-{OFFICIAL_VIEWPOINT_GUID}.png")
        )
    );

    let exported = get_as(
        &state,
        &format!("/v1/assets/{}/bcf/export", model.ion_id),
        OWNER,
    )
    .await;
    assert_eq!(exported.status, StatusCode::OK);
    let viewpoint_file = String::from_utf8(zip_entry(
        &exported.bytes,
        &format!("{OFFICIAL_TOPIC_GUID}/Viewpoint_{OFFICIAL_VIEWPOINT_GUID}.bcfv"),
    ))
    .unwrap();
    assert!(
        viewpoint_file.contains("<OrthogonalCamera>"),
        "{viewpoint_file}"
    );
    assert!(
        viewpoint_file.contains("IfcGuid=\"1bbI761TbBCOoIa5Kt6PXt\""),
        "{viewpoint_file}"
    );
}

fn scratch_is_empty(state: &AppState) -> bool {
    match std::fs::read_dir(state.data_dir.join("coordination_scratch")) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[tokio::test]
async fn a_hostile_bcf_file_stores_nothing_and_leaves_no_scratch_files() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;

    let version = version_file();
    let markup_path = format!("{TOPIC_GUID}/markup.bcf");
    let doctype_markup = "<?xml version=\"1.0\"?><!DOCTYPE Markup [<!ENTITY a \"a\">]><Markup/>";
    let escaping_markup = markup_xml().replace("view.bcfv", "../../secret.bcfv");

    let climbing_zip = zip_of(&[
        ("bcf.version", version.as_slice()),
        ("../evil.bcf", "evil".as_bytes()),
    ]);
    let doctype_zip = zip_of(&[
        ("bcf.version", version.as_slice()),
        (markup_path.as_str(), doctype_markup.as_bytes()),
    ]);
    let escaping_zip = zip_of(&[
        ("bcf.version", version.as_slice()),
        (markup_path.as_str(), escaping_markup.as_bytes()),
    ]);
    let old_version_zip = zip_of(&[(
        "bcf.version",
        "<?xml version=\"1.0\"?><Version VersionId=\"2.1\"/>".as_bytes(),
    )]);
    let current_markup = markup_xml();
    let no_version_zip = zip_of(&[(markup_path.as_str(), current_markup.as_bytes())]);

    let cases = [
        ("not a zip", "this is not a zip".as_bytes()),
        ("climbing zip entry", climbing_zip.as_slice()),
        ("document type declaration", doctype_zip.as_slice()),
        (
            "viewpoint outside the topic folder",
            escaping_zip.as_slice(),
        ),
        ("BCF 2.1", old_version_zip.as_slice()),
        ("no bcf.version", no_version_zip.as_slice()),
    ];
    for (name, bytes) in cases {
        let answer = import_bcf(&state, model.ion_id, OWNER, bytes).await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "{name}: {}",
            answer.json()
        );
        assert_eq!(answer.json()["code"], "INVALID_BCF", "{name}");
        assert!(scratch_is_empty(&state), "{name}");
    }
    let topics = owner_get(&state, &format!("/v1/assets/{}/bcf/topics", model.ion_id)).await;
    assert_eq!(topics["total"], 0);
    assert!(
        !state
            .data_dir
            .join("coordination_scratch/evil.bcf")
            .exists()
    );
}

#[tokio::test]
async fn an_import_whose_snapshots_cannot_be_stored_stores_no_topic() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let snapshots = state.data_dir.join("bcf_snapshots");
    std::fs::create_dir_all(&snapshots).unwrap();
    // a file where the model's snapshot folder belongs fails every snapshot write
    std::fs::write(snapshots.join(model.id.to_string()), b"in the way").unwrap();

    let answer = import_bcf(&state, model.ion_id, OWNER, &full_bcf()).await;

    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    let topics = owner_get(&state, &format!("/v1/assets/{}/bcf/topics", model.ion_id)).await;
    assert_eq!(topics["total"], 0);
    assert!(scratch_is_empty(&state));
}

fn minimal_topic(guid: &str, title: &str) -> Value {
    json!({
        "guid": guid,
        "topicType": "ISSUE",
        "topicStatus": "OPEN",
        "title": title,
        "creationDate": "2026-11-05T12:00:00Z",
        "creationAuthor": OWNER,
        "comments": [{
            "guid": COMMENT_GUID,
            "date": "2026-11-05T12:01:00Z",
            "author": OWNER,
            "comment": "first",
        }],
        "viewpoints": [{
            "guid": VIEWPOINT_GUID,
            "camera": {
                "kind": "orthogonal",
                "cameraViewPoint": [1.0, 2.0, 3.0],
                "cameraDirection": [0.0, 1.0, 0.0],
                "cameraUpVector": [0.0, 0.0, 1.0],
                "viewToWorldScale": 10.0,
                "aspectRatio": 1.5,
            },
            "selection": [{ "ifcGuid": KEPT_WALL }],
        }],
    })
}

#[tokio::test]
async fn a_topic_written_through_the_route_reaches_the_export_and_can_be_deleted() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let topic_uri = format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", model.ion_id);

    let created = send_json(
        &state,
        "PUT",
        &topic_uri,
        OWNER,
        &minimal_topic(TOPIC_GUID, "Written by the viewer"),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json());

    let rewritten = send_json(
        &state,
        "PUT",
        &topic_uri,
        OWNER,
        &minimal_topic(TOPIC_GUID, "Renamed"),
    )
    .await;
    assert_eq!(rewritten.status, StatusCode::OK);

    let listed = owner_get(&state, &format!("/v1/assets/{}/bcf/topics", model.ion_id)).await;
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["items"][0]["title"], "Renamed");
    assert_eq!(listed["items"][0]["commentCount"], 1);

    let wrong_guid = send_json(
        &state,
        "PUT",
        &topic_uri,
        OWNER,
        &minimal_topic(RELATED_GUID, "Other"),
    )
    .await;
    assert_eq!(wrong_guid.status, StatusCode::BAD_REQUEST);

    let blank_title = send_json(
        &state,
        "PUT",
        &topic_uri,
        OWNER,
        &minimal_topic(TOPIC_GUID, " "),
    )
    .await;
    assert_eq!(blank_title.status, StatusCode::BAD_REQUEST);

    let malformed_path_guid = send_json(
        &state,
        "PUT",
        &format!("/v1/assets/{}/bcf/topics/not-a-guid", model.ion_id),
        OWNER,
        &minimal_topic(TOPIC_GUID, "Other"),
    )
    .await;
    assert_eq!(malformed_path_guid.status, StatusCode::BAD_REQUEST);
    assert_eq!(malformed_path_guid.json()["code"], "INVALID_BCF");

    let exported = get_as(
        &state,
        &format!("/v1/assets/{}/bcf/export", model.ion_id),
        OWNER,
    )
    .await;
    let markup = String::from_utf8(zip_entry(
        &exported.bytes,
        &format!("{TOPIC_GUID}/markup.bcf"),
    ))
    .unwrap();
    assert!(markup.contains("<Title>Renamed</Title>"), "{markup}");
    let extensions = String::from_utf8(zip_entry(&exported.bytes, "extensions.xml")).unwrap();
    assert!(
        extensions.contains("<TopicType>ISSUE</TopicType>"),
        "{extensions}"
    );

    let deleted = send(
        &state,
        Request::builder()
            .method("DELETE")
            .uri(&topic_uri)
            .header("authorization", bearer(OWNER, "editor"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        get_as(&state, &topic_uri, OWNER).await.status,
        StatusCode::NOT_FOUND
    );
}

async fn attach(
    state: &Arc<AppState>,
    topic_uri: &str,
    subject: &str,
    file_name: &str,
    content: &[u8],
) -> Answer {
    let request = Request::builder()
        .method("POST")
        .uri(format!("{topic_uri}/documents"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .header("authorization", bearer(subject, "editor"))
        .body(Body::from(multipart_body(
            &[("description", "Site photo")],
            file_name,
            content,
        )))
        .unwrap();
    send(state, request).await
}

#[tokio::test]
async fn a_file_attached_to_a_topic_reaches_another_model_through_a_bcf_file() {
    let state = test_state().await;
    let first_model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let second_model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let topic_on = |ion_id: i64| format!("/v1/assets/{ion_id}/bcf/topics/{TOPIC_GUID}");
    let topic_uri = topic_on(first_model.ion_id);
    let photo = texture_png();

    let without_topic = attach(&state, &topic_uri, OWNER, "photo.png", &photo).await;
    assert_eq!(without_topic.status, StatusCode::NOT_FOUND);

    let topic = minimal_topic(TOPIC_GUID, "Cracked wall");
    send_json(&state, "PUT", &topic_uri, OWNER, &topic).await;
    let attached = attach(&state, &topic_uri, OWNER, "Mur & photo.png", &photo).await;
    assert_eq!(attached.status, StatusCode::CREATED, "{}", attached.json());
    let document = attached.json()["documents"][0].clone();
    assert_eq!(document["filename"], "Mur & photo.png");
    assert_eq!(document["description"], "Site photo");
    let document_guid = document["guid"].as_str().unwrap();

    let by_stranger = attach(&state, &topic_uri, STRANGER, "x.png", &photo).await;
    assert!(by_stranger.status.is_client_error());
    let document_uri = format!("{topic_uri}/documents/{document_guid}");
    let read_by_stranger = get_as(&state, &document_uri, STRANGER).await;
    assert!(read_by_stranger.status.is_client_error());

    // the body has no documents, as from a client that does not know them
    let edited = send_json(&state, "PUT", &topic_uri, OWNER, &topic).await;
    assert_eq!(edited.json()["documents"], json!([document]));
    let downloaded = get_as(&state, &document_uri, OWNER).await;
    assert_eq!(downloaded.status, StatusCode::OK);
    assert_eq!(downloaded.bytes, photo);

    let export_uri = format!("/v1/assets/{}/bcf/export", first_model.ion_id);
    let exported = get_as(&state, &export_uri, OWNER).await;
    assert_eq!(
        zip_entry(&exported.bytes, &format!("Documents/{document_guid}")),
        photo
    );
    let imported = import_bcf(&state, second_model.ion_id, OWNER, &exported.bytes).await;
    assert_eq!(imported.status, StatusCode::OK, "{}", imported.json());
    assert_eq!(imported.json()["documents"], 1);
    assert_eq!(imported.json()["dropped"]["documents"], 0);
    assert_eq!(imported.json()["dropped"]["internalDocumentReferences"], 0);
    let second_uri = topic_on(second_model.ion_id);
    let arrived = owner_get(&state, &second_uri).await;
    assert_eq!(arrived["documents"], json!([document]));
    let copied = get_as(
        &state,
        &format!("{second_uri}/documents/{document_guid}"),
        OWNER,
    )
    .await;
    assert_eq!(copied.bytes, photo);

    let request = Request::builder()
        .method("DELETE")
        .uri(&document_uri)
        .header("authorization", bearer(OWNER, "editor"))
        .body(Body::empty())
        .unwrap();
    let removed = send(&state, request).await;
    assert_eq!(removed.status, StatusCode::OK);
    assert_eq!(removed.json()["documents"], json!([]));
    let gone = get_as(&state, &document_uri, OWNER).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let stored_at = state.data_dir.join("bcf_snapshots").join(format!(
        "{}/{TOPIC_GUID}/documents/{document_guid}",
        first_model.id
    ));
    assert!(!stored_at.exists());
    assert!(scratch_is_empty(&state));
}

async fn wait_for_report(state: &Arc<AppState>, report_id: &str) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let report = owner_get(state, &format!("/v1/change-reports/{report_id}")).await;
        let status = report["status"].as_str().unwrap().to_string();
        if status == "COMPLETE" || status == "ERROR" {
            return report;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the comparison never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_re_upload_is_a_new_version_and_a_comparison_reports_what_changed() {
    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let first_ion_id = first.ion_id.to_string();
    let second = upload_and_tile(&state, &SECOND_REVISION, Some(&first_ion_id)).await;

    let revisions = owner_get(
        &state,
        &format!("/v1/assets/{}/tileset-revisions", first.ion_id),
    )
    .await;
    assert_eq!(revisions["total"], 2);
    assert_eq!(revisions["items"][0]["assetId"], second.ion_id);
    assert_eq!(revisions["items"][0]["versionNumber"], 2);
    assert_eq!(revisions["items"][1]["assetId"], first.ion_id);
    assert_eq!(revisions["items"][1]["versionNumber"], 1);
    assert_eq!(revisions["items"][1]["baseAssetId"], first.id.to_string());
    assert_eq!(revisions["items"][1]["hasElementStore"], true);
    assert_eq!(
        owner_get(
            &state,
            &format!("/v1/assets/{}/tileset-revisions", second.id)
        )
        .await,
        revisions
    );

    let first_dir = state.data_dir.join(first.id.to_string());
    let first_tileset = common::live_tileset_dir(&state, first.id).await;
    assert!(first_tileset.join("tileset.json").is_file());
    assert!(store_path(&first_dir).is_file());
    let old_tileset = get_as(
        &state,
        &format!("/api/v1/assets/{}/tileset.json", first.id),
        OWNER,
    )
    .await;
    assert_eq!(old_tileset.status, StatusCode::OK);
    let old_element = owner_get(
        &state,
        &format!("/v1/assets/{}/elements/{REMOVED_WALL}", first.ion_id),
    )
    .await;
    assert_eq!(old_element["label"], "Removed Wall");

    let stranger_upload = upload(&state, STRANGER, &SECOND_REVISION, Some(&first_ion_id)).await;
    assert_eq!(stranger_upload.status, StatusCode::NOT_FOUND);

    // topics belong to the model
    let put = send_json(
        &state,
        "PUT",
        &format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", first.ion_id),
        OWNER,
        &minimal_topic(TOPIC_GUID, "Across versions"),
    )
    .await;
    assert_eq!(put.status, StatusCode::CREATED);
    let from_second = owner_get(
        &state,
        &format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", second.ion_id),
    )
    .await;
    assert_eq!(from_second["title"], "Across versions");

    let backwards = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        OWNER,
        &json!({ "fromAssetId": second.ion_id, "toAssetId": first.ion_id }),
    )
    .await;
    assert_eq!(backwards.status, StatusCode::BAD_REQUEST);

    let hidden = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        STRANGER,
        &json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id }),
    )
    .await;
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);

    let created = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        OWNER,
        &json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id }),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let metadata = created.json();
    assert_eq!(metadata["type"], "CHANGE_DETECTION");
    let report_id = metadata["id"].as_str().unwrap().to_string();

    let report = wait_for_report(&state, &report_id).await;
    assert_eq!(report["status"], "COMPLETE", "{report}");
    assert_eq!(report["percentComplete"], 100);
    assert_eq!(
        report["summary"],
        json!({ "added": 1, "removed": 1, "changed": 1, "unchanged": 5 })
    );

    let repeated = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        OWNER,
        &json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id }),
    )
    .await;
    assert_eq!(repeated.status, StatusCode::CONFLICT);
    assert!(
        repeated.json()["message"]
            .as_str()
            .unwrap()
            .contains(&report_id),
        "{}",
        repeated.json()
    );

    let changes = owner_get(&state, &format!("/v1/change-reports/{report_id}/changes")).await;
    assert_eq!(changes["items"].as_array().unwrap().len(), 3);

    let added = owner_get(
        &state,
        &format!("/v1/change-reports/{report_id}/changes?kind=added"),
    )
    .await;
    assert_eq!(added["items"][0]["id"], ADDED_WALL);
    assert_eq!(added["items"][0]["label"], "Added Wall");

    let removed = owner_get(
        &state,
        &format!("/v1/change-reports/{report_id}/changes?kind=removed"),
    )
    .await;
    assert_eq!(removed["items"][0]["id"], REMOVED_WALL);

    let changed = owner_get(
        &state,
        &format!("/v1/change-reports/{report_id}/changes?kind=changed"),
    )
    .await;
    let changed_wall = &changed["items"][0];
    assert_eq!(changed_wall["id"], CHANGED_WALL);
    assert_eq!(changed_wall["ifcClass"], "IfcWall");
    assert_eq!(
        changed_wall["changedKeys"],
        json!(["Pset_WallCommon.FireRating"])
    );
    assert_eq!(changed_wall["geometryChanged"], true);
    assert_eq!(changed_wall["locationChanged"], true);

    let page = owner_get(
        &state,
        &format!("/v1/change-reports/{report_id}/changes?top=1"),
    )
    .await;
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    let token_after_first = page["continuationToken"].as_str().unwrap();
    let next_page = owner_get(
        &state,
        &format!(
            "/v1/change-reports/{report_id}/changes?top=2&continuationToken={token_after_first}"
        ),
    )
    .await;
    assert_eq!(next_page["items"].as_array().unwrap().len(), 2);

    let stranger_read = get_as(&state, &format!("/v1/change-reports/{report_id}"), STRANGER).await;
    assert_eq!(stranger_read.status, StatusCode::NOT_FOUND);

    let listed = owner_get(
        &state,
        &format!("/v1/assets/{}/change-reports", second.ion_id),
    )
    .await;
    assert_eq!(listed["items"][0]["id"], report_id.as_str());

    let deleted = send(
        &state,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/assets/{}", first.id))
            .header("authorization", bearer(OWNER, "editor"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert_eq!(
        get_as(&state, &format!("/v1/change-reports/{report_id}"), OWNER)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let remaining_topic = owner_get(
        &state,
        &format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", second.ion_id),
    )
    .await;
    assert_eq!(remaining_topic["title"], "Across versions");
}

#[tokio::test]
async fn a_failed_status_write_ends_the_report_in_error_and_frees_the_pair() {
    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let first_ion_id = first.ion_id.to_string();
    let second = upload_and_tile(&state, &SECOND_REVISION, Some(&first_ion_id)).await;
    let compare = json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id });
    // sqlite checks a new trigger's name against the connection's cached schema, which misses a drop made on another connection
    let mut schema_connection = state.db.pool.acquire().await.unwrap();

    for (refused_status, reason) in [
        ("IN_PROGRESS", "writing the report's progress failed"),
        ("COMPLETE", "writing the report's result failed"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER refuse_status BEFORE UPDATE OF status ON change_reports \
             WHEN NEW.status = '{refused_status}' BEGIN SELECT RAISE(ABORT, 'refused'); END"
        )))
        .execute(&mut *schema_connection)
        .await
        .unwrap();

        let created = send_json(&state, "POST", "/v1/assets/compare", OWNER, &compare).await;
        assert_eq!(created.status, StatusCode::OK, "{}", created.json());
        let report_id = created.json()["id"].as_str().unwrap().to_string();
        let report = wait_for_report(&state, &report_id).await;
        assert_eq!(report["status"], "ERROR", "{report}");
        assert!(
            report["error"].as_str().unwrap().contains(reason),
            "{report}"
        );

        sqlx::query("DROP TRIGGER refuse_status")
            .execute(&mut *schema_connection)
            .await
            .unwrap();
    }

    let created = send_json(&state, "POST", "/v1/assets/compare", OWNER, &compare).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let report = wait_for_report(&state, created.json()["id"].as_str().unwrap()).await;
    assert_eq!(report["status"], "COMPLETE", "{report}");
}

#[tokio::test]
async fn versions_of_the_same_file_report_no_changes() {
    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let first_ion_id = first.ion_id.to_string();
    let second = upload_and_tile(&state, &FIRST_REVISION, Some(&first_ion_id)).await;

    let created = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        OWNER,
        &json!({ "fromAssetId": first.id, "toAssetId": second.id }),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let report_id = created.json()["id"].as_str().unwrap().to_string();
    let report = wait_for_report(&state, &report_id).await;
    assert_eq!(report["status"], "COMPLETE", "{report}");
    assert_eq!(
        report["summary"],
        json!({ "added": 0, "removed": 0, "changed": 0, "unchanged": 7 })
    );
}

#[tokio::test]
async fn a_store_without_geometry_hashes_is_refused_before_a_report_is_queued() {
    use sqlx::{ConnectOptions, Connection};

    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let first_ion_id = first.ion_id.to_string();
    let second = upload_and_tile(&state, &SECOND_REVISION, Some(&first_ion_id)).await;
    let mut store = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(store_path(&state.data_dir.join(second.id.to_string())))
        .connect()
        .await
        .unwrap();
    sqlx::query("ALTER TABLE elements DROP COLUMN mesh_hash")
        .execute(&mut store)
        .await
        .unwrap();
    store.close().await.unwrap();

    let answer = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        OWNER,
        &json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id }),
    )
    .await;

    assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.json());
    assert_eq!(answer.json()["code"], "ELEMENT_STORE_OUTDATED");
    let message = answer.json()["message"].as_str().unwrap().to_string();
    assert!(message.contains(&second.id.to_string()), "{message}");
    assert!(message.contains("re-tile"), "{message}");
    let reports = owner_get(
        &state,
        &format!("/v1/assets/{}/change-reports", second.ion_id),
    )
    .await;
    assert_eq!(reports["items"], json!([]));
}

#[tokio::test]
async fn assets_that_are_not_versions_of_one_model_cannot_be_compared() {
    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let second = upload_and_tile(&state, &SECOND_REVISION, None).await;
    let answer = send_json(
        &state,
        "POST",
        "/v1/assets/compare",
        OWNER,
        &json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id }),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    let malformed = send_json(&state, "POST", "/v1/assets/compare", OWNER, &json!({})).await;
    assert_eq!(malformed.status, StatusCode::BAD_REQUEST);
}

async fn model_row(state: &Arc<AppState>, status: AssetStatus) -> Uuid {
    let id = Uuid::new_v4();
    state
        .db
        .create_asset(&Asset {
            id,
            name: "version".to_string(),
            asset_type: AssetType::Model,
            status,
            created_at: jiff::Timestamp::now(),
            tile_count: 1,
            size_bytes: 1,
            description: String::new(),
            tags: Vec::new(),
            owner_id: Some(OWNER.to_string()),
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            converted_from: None,
        })
        .await
        .unwrap();
    let asset_dir = state.data_dir.join(id.to_string());
    std::fs::create_dir_all(&asset_dir).unwrap();
    let tileset_dir = common::seed_live_tiling(state, id).await;
    std::fs::write(tileset_dir.join("tileset.json"), b"{}").unwrap();
    id
}

#[tokio::test]
async fn retention_keeps_the_newest_five_ready_versions_and_any_unfinished_one() {
    let state = test_state().await;
    let oldest = model_row(&state, AssetStatus::Ready).await;
    let mut ready = vec![oldest];
    for _ in 0..6 {
        let next = model_row(&state, AssetStatus::Ready).await;
        model_versions::add_version(&state.db, next, oldest)
            .await
            .unwrap();
        ready.push(next);
    }
    let still_uploading = model_row(&state, AssetStatus::Uploading).await;
    model_versions::add_version(&state.db, still_uploading, oldest)
        .await
        .unwrap();

    model_versions::apply_retention(&state.db, &state.data_dir, &state.webhooks, still_uploading)
        .await
        .unwrap();

    for removed in &ready[..2] {
        assert!(state.db.get_asset(*removed).await.unwrap().is_none());
        assert!(!state.data_dir.join(removed.to_string()).exists());
        let tilings = state.data_dir.join("tilings").join(removed.to_string());
        assert!(!tilings.exists());
    }
    for kept in ready[2..].iter().chain([&still_uploading]) {
        assert!(state.db.get_asset(*kept).await.unwrap().is_some());
        assert!(
            common::live_tileset_dir(&state, *kept)
                .await
                .join("tileset.json")
                .is_file()
        );
    }
    assert_eq!(
        model_versions::versions_newest_first(&state.db, oldest)
            .await
            .unwrap()
            .len(),
        6
    );
}

#[tokio::test]
async fn retention_removes_older_versions_past_the_byte_limit_and_never_the_newest() {
    let state = test_state().await;
    let older = model_row(&state, AssetStatus::Ready).await;
    let newest = model_row(&state, AssetStatus::Ready).await;
    model_versions::add_version(&state.db, newest, older)
        .await
        .unwrap();
    // a sparse file has a length past the limit and takes no disk blocks
    let sparse = std::fs::File::create(state.data_dir.join(older.to_string()).join("big")).unwrap();
    // ntfs reserves the whole length of set_len on disk unless the file is marked sparse first
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        let mut bytes_returned = 0;
        let marked = unsafe {
            windows_sys::Win32::System::IO::DeviceIoControl(
                sparse.as_raw_handle(),
                windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            marked,
            0,
            "FSCTL_SET_SPARSE failed: {}",
            std::io::Error::last_os_error()
        );
    }
    sparse.set_len(21 * 1024 * 1024 * 1024).unwrap();

    model_versions::apply_retention(&state.db, &state.data_dir, &state.webhooks, newest)
        .await
        .unwrap();

    assert!(state.db.get_asset(older).await.unwrap().is_none());
    assert!(state.db.get_asset(newest).await.unwrap().is_some());
}

#[tokio::test]
async fn deleting_the_last_version_deletes_the_topics_and_their_snapshots() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let answer = import_bcf(&state, model.ion_id, OWNER, &full_bcf()).await;
    assert_eq!(answer.status, StatusCode::OK);
    let snapshots = state
        .data_dir
        .join("bcf_snapshots")
        .join(model.id.to_string());
    assert!(snapshots.is_dir());

    let deleted = send(
        &state,
        Request::builder()
            .method("DELETE")
            .uri(format!("/api/v1/assets/{}", model.id))
            .header("authorization", bearer(OWNER, "editor"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    assert!(!snapshots.exists());
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bcf_topics")
        .fetch_one(&state.db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn an_ion_create_with_base_asset_id_adds_a_version() {
    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let body = json!({
        "name": "second",
        "type": "3DTILES",
        "options": {
            "sourceType": "BIM_CAD",
            "baseAssetId": first.ion_id,
            "existingFileBehavior": "KEEP",
        },
    });
    let created = send_json(&state, "POST", "/v1/assets", OWNER, &body).await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let new_ion_id = created.json()["assetMetadata"]["id"].clone();

    let revisions = owner_get(
        &state,
        &format!("/v1/assets/{}/tileset-revisions", first.ion_id),
    )
    .await;
    assert_eq!(revisions["total"], 2);
    assert_eq!(revisions["items"][0]["assetId"], new_ion_id);
    assert_eq!(revisions["items"][0]["status"], "uploading");

    let stranger = send_json(&state, "POST", "/v1/assets", STRANGER, &body).await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);

    let no_behavior = json!({
        "name": "third",
        "type": "3DTILES",
        "options": { "sourceType": "BIM_CAD", "baseAssetId": first.ion_id },
    });
    let refused = send_json(&state, "POST", "/v1/assets", OWNER, &no_behavior).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);

    let wrong_source = json!({
        "name": "fourth",
        "type": "3DTILES",
        "options": {
            "sourceType": "3D_MODEL",
            "baseAssetId": first.ion_id,
            "existingFileBehavior": "KEEP",
        },
    });
    let refused = send_json(&state, "POST", "/v1/assets", OWNER, &wrong_source).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_version_of_an_ownerless_model_has_no_owner() {
    let state = test_state().await;
    let base_id = Uuid::new_v4();
    let base_ion_id = state
        .db
        .create_asset(&Asset {
            id: base_id,
            name: "ownerless".to_string(),
            asset_type: AssetType::Model,
            status: AssetStatus::Ready,
            created_at: jiff::Timestamp::now(),
            tile_count: 1,
            size_bytes: 1,
            description: String::new(),
            tags: Vec::new(),
            owner_id: None,
            tile_access: tiletopia_server::asset_tiles::TileAccess::private(),
            converted_from: None,
        })
        .await
        .unwrap();
    let body = json!({
        "name": "second",
        "type": "3DTILES",
        "options": {
            "sourceType": "BIM_CAD",
            "baseAssetId": base_ion_id,
            "existingFileBehavior": "KEEP",
        },
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/assets")
        .header("authorization", bearer("an-admin", "admin"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let created = send(&state, request).await;

    assert_eq!(created.status, StatusCode::OK, "{}", created.json());
    let version_ion_id = created.json()["assetMetadata"]["id"].as_i64().unwrap();
    let (version, _) = state
        .db
        .get_asset_by_ion_id(version_ion_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(version.owner_id, None);
}

struct Extents {
    minimum: [f64; 3],
    maximum: [f64; 3],
    triangles: usize,
}

fn extents_of(meshes: &[tiletopia_ingest::MeshData]) -> Extents {
    let mut extents = Extents {
        minimum: [f64::INFINITY; 3],
        maximum: [f64::NEG_INFINITY; 3],
        triangles: 0,
    };
    for mesh in meshes {
        extents.triangles += mesh.indices.len() / 3;
        for index in &mesh.indices {
            let position = mesh.positions[*index as usize];
            for (axis, coordinate) in position.into_iter().enumerate() {
                extents.minimum[axis] = extents.minimum[axis].min(coordinate);
                extents.maximum[axis] = extents.maximum[axis].max(coordinate);
            }
        }
    }
    extents
}

fn read_dxf_back(bytes: &[u8]) -> Extents {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("exported.dxf");
    std::fs::write(&path, bytes).unwrap();
    let meshes = tiletopia_ingest::dxf_reader::read(&path, u64::MAX, None).unwrap();
    extents_of(&meshes)
}

#[tokio::test]
async fn a_dxf_export_reads_back_with_the_source_meshes_and_a_cut_stays_below_its_height() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let source = tiletopia_ingest::read_mesh(&model.input_path, u64::MAX).unwrap();
    let source_extents = extents_of(&source);
    assert!(source_extents.triangles > 0);

    let whole = get_as(&state, &format!("/v1/assets/{}/dxf", model.ion_id), OWNER).await;
    assert_eq!(whole.status, StatusCode::OK, "{}", whole.json());
    let text = std::str::from_utf8(&whole.bytes).unwrap();
    assert!(text.contains("\n9\n$ACADVER\n1\nAC1015\n"));
    assert!(text.contains("\n9\n$INSUNITS\n70\n6\n"));
    let lines: Vec<&str> = text.lines().collect();
    let groups: Vec<(&str, &str)> = lines.chunks(2).map(|pair| (pair[0], pair[1])).collect();
    let header_end = groups
        .iter()
        .position(|&group| group == ("0", "ENDSEC"))
        .unwrap();
    let handles: Vec<&str> = groups[header_end..]
        .iter()
        .filter(|(code, _)| *code == "5" || *code == "105")
        .map(|(_, handle)| *handle)
        .collect();
    let faces = groups
        .iter()
        .filter(|&&group| group == ("0", "3DFACE"))
        .count();
    assert!(faces > 0);
    assert!(handles.len() > faces);
    let unique: std::collections::HashSet<&str> = handles.iter().copied().collect();
    assert_eq!(unique.len(), handles.len());
    let exported = read_dxf_back(&whole.bytes);
    assert_eq!(exported.triangles, source_extents.triangles);
    for axis in 0..3 {
        assert!((exported.minimum[axis] - source_extents.minimum[axis]).abs() < 1e-9);
        assert!((exported.maximum[axis] - source_extents.maximum[axis]).abs() < 1e-9);
    }

    let cut_height = (source_extents.minimum[2] + source_extents.maximum[2]) / 2.0;
    let cut = get_as(
        &state,
        &format!("/v1/assets/{}/dxf?cutHeight={cut_height}", model.ion_id),
        OWNER,
    )
    .await;
    assert_eq!(cut.status, StatusCode::OK, "{}", cut.json());
    let below = read_dxf_back(&cut.bytes);
    assert!((below.maximum[2] - cut_height).abs() < 1e-9);
    assert!((below.minimum[2] - source_extents.minimum[2]).abs() < 1e-9);

    let nothing_below = get_as(
        &state,
        &format!(
            "/v1/assets/{}/dxf?cutHeight={}",
            model.ion_id,
            source_extents.minimum[2] - 1.0
        ),
        OWNER,
    )
    .await;
    assert_eq!(nothing_below.status, StatusCode::BAD_REQUEST);
    let not_a_number = get_as(
        &state,
        &format!("/v1/assets/{}/dxf?cutHeight=NaN", model.ion_id),
        OWNER,
    )
    .await;
    assert_eq!(not_a_number.status, StatusCode::BAD_REQUEST);
    assert!(scratch_is_empty(&state));
}

#[tokio::test]
async fn every_route_needs_a_bearer_token_from_someone_who_may_view_the_asset() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let ion_id = model.ion_id;
    let read_uris = [
        format!("/v1/assets/{ion_id}/tileset-revisions"),
        format!("/v1/assets/{ion_id}/change-reports"),
        format!("/v1/assets/{ion_id}/dxf"),
        format!("/v1/assets/{ion_id}/section"),
        format!("/v1/assets/{ion_id}/bcf/export"),
        format!("/v1/assets/{ion_id}/bcf/topics"),
        format!("/v1/assets/{ion_id}/bcf/topics/{TOPIC_GUID}"),
        format!("/v1/assets/{ion_id}/bcf/topics/{TOPIC_GUID}/viewpoints/{VIEWPOINT_GUID}/snapshot"),
        format!("/v1/assets/{ion_id}/element-edits"),
        format!("/v1/assets/{ion_id}/elements/{KEPT_WALL}/volume"),
    ];
    for uri in &read_uris {
        let stranger = get_as(&state, uri, STRANGER).await;
        assert_eq!(stranger.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(stranger.json()["code"], "ResourceNotFound", "{uri}");

        let anonymous = send(
            &state,
            Request::builder().uri(uri).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{uri}");

        let query_token = send(
            &state,
            Request::builder()
                .uri(format!("{uri}?access_token={}", token(OWNER, "viewer")))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(query_token.status, StatusCode::UNAUTHORIZED, "{uri}");
    }

    let stranger_import = import_bcf(&state, ion_id, STRANGER, &full_bcf()).await;
    assert_eq!(stranger_import.status, StatusCode::NOT_FOUND);

    let stranger_put = send_json(
        &state,
        "PUT",
        &format!("/v1/assets/{ion_id}/bcf/topics/{TOPIC_GUID}"),
        STRANGER,
        &minimal_topic(TOPIC_GUID, "Hidden"),
    )
    .await;
    assert_eq!(stranger_put.status, StatusCode::NOT_FOUND);

    let stranger_delete = send_json(
        &state,
        "DELETE",
        &format!("/v1/assets/{ion_id}/bcf/topics/{TOPIC_GUID}"),
        STRANGER,
        &json!({}),
    )
    .await;
    assert_eq!(stranger_delete.status, StatusCode::NOT_FOUND);

    let stranger_edit = send_json(
        &state,
        "POST",
        &format!("/v1/assets/{ion_id}/edits"),
        STRANGER,
        &json!({ "kind": "delete", "elementId": KEPT_WALL }),
    )
    .await;
    assert_eq!(stranger_edit.status, StatusCode::NOT_FOUND);
    assert!(
        std::fs::read_to_string(&model.input_path)
            .unwrap()
            .contains(KEPT_WALL)
    );

    let topics = owner_get(&state, &format!("/v1/assets/{ion_id}/bcf/topics")).await;
    assert_eq!(topics["total"], 0);
}

struct WriteRoute {
    method: &'static str,
    uri: String,
    content_type: String,
    body: Vec<u8>,
    success: StatusCode,
}

fn owner_write(route: &WriteRoute, role: &str) -> Request<Body> {
    Request::builder()
        .method(route.method)
        .uri(route.uri.as_str())
        .header("authorization", bearer(OWNER, role))
        .header("content-type", route.content_type.as_str())
        .body(Body::from(route.body.clone()))
        .unwrap()
}

#[tokio::test]
async fn an_owner_with_the_viewer_role_is_refused_every_write_an_editor_may_make() {
    let state = test_state().await;
    let first = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let first_ion_id = first.ion_id.to_string();
    let second = upload_and_tile(&state, &SECOND_REVISION, Some(&first_ion_id)).await;

    let multipart = format!("multipart/form-data; boundary={BOUNDARY}");
    let json_type = "application/json".to_string();
    let topic_uri = format!("/v1/assets/{}/bcf/topics/{TOPIC_GUID}", first.ion_id);
    let routes = [
        WriteRoute {
            method: "POST",
            uri: format!("/v1/assets/{}/bcf/import", first.ion_id),
            content_type: multipart.clone(),
            body: multipart_body(&[], "issues.bcf", &full_bcf()),
            success: StatusCode::OK,
        },
        WriteRoute {
            method: "PUT",
            uri: topic_uri.clone(),
            content_type: json_type.clone(),
            body: minimal_topic(TOPIC_GUID, "Edited").to_string().into_bytes(),
            success: StatusCode::OK,
        },
        WriteRoute {
            method: "DELETE",
            uri: topic_uri,
            content_type: json_type.clone(),
            body: Vec::new(),
            success: StatusCode::NO_CONTENT,
        },
        WriteRoute {
            method: "POST",
            uri: "/v1/assets/compare".to_string(),
            content_type: json_type.clone(),
            body: json!({ "fromAssetId": first.ion_id, "toAssetId": second.ion_id })
                .to_string()
                .into_bytes(),
            success: StatusCode::OK,
        },
        WriteRoute {
            method: "POST",
            uri: "/api/v1/assets".to_string(),
            content_type: multipart,
            body: multipart_body(
                &[
                    ("longitude", "10"),
                    ("latitude", "20"),
                    ("base_asset_id", first_ion_id.as_str()),
                ],
                "model.ifc",
                model_ifc(&SECOND_REVISION).as_bytes(),
            ),
            success: StatusCode::CREATED,
        },
        WriteRoute {
            method: "POST",
            uri: "/v1/assets".to_string(),
            content_type: json_type,
            body: json!({
                "name": "third",
                "type": "3DTILES",
                "options": {
                    "sourceType": "BIM_CAD",
                    "baseAssetId": first.ion_id,
                    "existingFileBehavior": "KEEP",
                },
            })
            .to_string()
            .into_bytes(),
            success: StatusCode::OK,
        },
        WriteRoute {
            method: "POST",
            uri: format!("/v1/assets/{}/edits", first.ion_id),
            content_type: "application/json".to_string(),
            body: json!({ "kind": "delete", "elementId": REMOVED_WALL })
                .to_string()
                .into_bytes(),
            success: StatusCode::OK,
        },
    ];
    for route in &routes {
        let viewer = send(&state, owner_write(route, "viewer")).await;
        assert_eq!(
            viewer.status,
            StatusCode::FORBIDDEN,
            "{} {}",
            route.method,
            route.uri
        );
        let editor = send(&state, owner_write(route, "editor")).await;
        assert_eq!(
            editor.status,
            route.success,
            "{} {}: {}",
            route.method,
            route.uri,
            editor.json()
        );
    }
}

#[tokio::test]
async fn a_model_with_no_element_store_refuses_a_bcf_import() {
    let state = test_state().await;
    let id = model_row(&state, AssetStatus::Ready).await;
    let (_, ion_id) = state.db.get_asset_with_ion_id(id).await.unwrap().unwrap();
    let answer = import_bcf(&state, ion_id, OWNER, &full_bcf()).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.json()["code"], "ASSET_HAS_NO_ELEMENT_STORE");
}

async fn post_edit(state: &Arc<AppState>, ion_id: i64, edit: Value) -> Answer {
    send_json(
        state,
        "POST",
        &format!("/v1/assets/{ion_id}/edits"),
        OWNER,
        &edit,
    )
    .await
}

async fn put_fire_rating(state: &Arc<AppState>, ion_id: i64, rating: &str) -> Answer {
    send_json(
        state,
        "PUT",
        &format!("/v1/assets/{ion_id}/elements/{CHANGED_WALL}/properties"),
        OWNER,
        &json!({ "key": "Pset_WallCommon.FireRating", "value": rating }),
    )
    .await
}

async fn parent_path(state: &Arc<AppState>, ion_id: i64, element_id: &str) -> Vec<String> {
    let parents = owner_get(
        state,
        &format!("/v1/assets/{ion_id}/tree/parents?elementId={element_id}"),
    )
    .await;
    parents["path"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_string())
        .collect()
}

async fn snapped_longitude(state: &Arc<AppState>, ion_id: i64, center: &Value) -> f64 {
    let mut far_west = center.clone();
    far_west["longitude"] = json!(center["longitude"].as_f64().unwrap() - 1e-3);
    let body = json!({ "testPoint": far_west, "snapMode": 2 });
    let answer = send_json(
        state,
        "POST",
        &format!("/v1/assets/{ion_id}/elements/{KEPT_WALL}/snap"),
        OWNER,
        &body,
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    answer.json()["snapPoint"]["longitude"].as_f64().unwrap()
}

#[tokio::test]
async fn edits_move_delete_and_relate_elements_and_the_volume_reads_the_mesh() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let ion_id = model.ion_id;

    let volume = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{CHANGED_WALL}/volume"),
    )
    .await;
    assert!(
        (volume["volume"].as_f64().unwrap() - 6.0).abs() < 1.0e-6,
        "{volume}"
    );
    let unknown = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{UNKNOWN_ELEMENT}/volume"),
        OWNER,
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.json()["code"], "ELEMENT_HAS_NO_MESH");

    let empty = owner_get(&state, &format!("/v1/assets/{ion_id}/element-edits")).await;
    assert_eq!(empty["edits"], json!([]));

    let kept = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{KEPT_WALL}")).await;
    let above = &kept["location"]["center"];
    let first_corner = snapped_longitude(&state, ion_id, above).await;
    let moved = post_edit(
        &state,
        ion_id,
        json!({ "kind": "translate", "elementId": KEPT_WALL, "delta": [1.0, 0.0, 0.0] }),
    )
    .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.json());
    assert_eq!(moved.json()["drawn"], true);
    let metres_east = (snapped_longitude(&state, ion_id, above).await - first_corner).to_radians()
        * 6_378_137.0
        * above["latitude"].as_f64().unwrap().to_radians().cos();
    assert!((metres_east - 1.0).abs() < 0.01, "{metres_east}");
    let source = std::fs::read_to_string(&model.input_path).unwrap();
    assert!(
        source.contains("IFCCARTESIANPOINT((1.0,0.0,0.0))"),
        "{source}"
    );

    let deleted = post_edit(
        &state,
        ion_id,
        json!({ "kind": "delete", "elementId": REMOVED_WALL }),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.json());
    let gone = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{REMOVED_WALL}"),
        OWNER,
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    let edits = owner_get(&state, &format!("/v1/assets/{ion_id}/element-edits")).await;
    let edits = edits["edits"].as_array().unwrap();
    assert_eq!(edits.len(), 2, "{edits:?}");
    assert_eq!(edits[0]["elementId"], KEPT_WALL);
    assert_eq!(edits[0]["kind"], "translate");
    assert_eq!(edits[0]["hideOriginal"], true);
    assert!(!edits[0]["positions"].as_array().unwrap().is_empty());
    assert_eq!(edits[1]["elementId"], REMOVED_WALL);
    assert_eq!(edits[1]["kind"], "delete");

    let contained = [PROJECT, SITE, BUILDING, STOREY, CHANGED_WALL];
    assert_eq!(parent_path(&state, ion_id, CHANGED_WALL).await, contained);
    let twice = post_edit(
        &state,
        ion_id,
        json!({ "kind": "relation", "elementId": CHANGED_WALL, "relationId": 43, "add": true }),
    )
    .await;
    assert_eq!(twice.status, StatusCode::CONFLICT);
    assert_eq!(twice.json()["code"], "ALREADY_RELATED");

    let removed = post_edit(
        &state,
        ion_id,
        json!({ "kind": "relation", "elementId": CHANGED_WALL, "relationId": 43, "add": false }),
    )
    .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.json());
    assert_eq!(
        parent_path(&state, ion_id, CHANGED_WALL).await,
        [PROJECT, CHANGED_WALL]
    );
    let restored = post_edit(
        &state,
        ion_id,
        json!({ "kind": "relation", "elementId": CHANGED_WALL, "relationId": 43, "add": true }),
    )
    .await;
    assert_eq!(restored.status, StatusCode::OK, "{}", restored.json());
    assert_eq!(parent_path(&state, ion_id, CHANGED_WALL).await, contained);
}

#[tokio::test]
async fn an_unreadable_edit_file_answers_500_and_is_kept() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let edits_path = state
        .data_dir
        .join(model.id.to_string())
        .join("element-edits.json");
    std::fs::write(&edits_path, b"{ not json").unwrap();
    let source = std::fs::read(&model.input_path).unwrap();

    let listed = get_as(
        &state,
        &format!("/v1/assets/{}/element-edits", model.ion_id),
        OWNER,
    )
    .await;
    assert_eq!(listed.status, StatusCode::INTERNAL_SERVER_ERROR);

    let moved = post_edit(
        &state,
        model.ion_id,
        json!({ "kind": "translate", "elementId": KEPT_WALL, "delta": [1.0, 0.0, 0.0] }),
    )
    .await;
    assert_eq!(moved.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(std::fs::read(&edits_path).unwrap(), b"{ not json");
    assert_eq!(std::fs::read(&model.input_path).unwrap(), source);
}

#[tokio::test]
async fn writes_to_one_model_wait_for_each_other_and_both_land() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let ion_id = model.ion_id;

    let other_write = tiletopia_server::edits::lock_asset_writes(model.id).await;
    let edit = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            post_edit(
                &state,
                ion_id,
                json!({ "kind": "translate", "elementId": KEPT_WALL, "delta": [1.0, 0.0, 0.0] }),
            )
            .await
        }
    });
    let property = tokio::spawn({
        let state = Arc::clone(&state);
        async move { put_fire_rating(&state, ion_id, "REI99").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!edit.is_finished());
    assert!(!property.is_finished());

    drop(other_write);
    let edit = edit.await.unwrap();
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.json());
    let property = property.await.unwrap();
    assert_eq!(property.status, StatusCode::OK, "{}", property.json());
    let source = std::fs::read_to_string(&model.input_path).unwrap();
    assert!(source.contains("IFCLABEL('REI99')"), "{source}");
    assert!(
        source.contains("IFCCARTESIANPOINT((1.0,0.0,0.0))"),
        "{source}"
    );
}

async fn disconnect_once_the_ifc_changes(
    state: &Arc<AppState>,
    model: &UploadedModel,
    request: Request<Body>,
) {
    let before = std::fs::read(&model.input_path).unwrap();
    let mut answer = Box::pin(router(Arc::clone(state)).oneshot(request));
    while std::fs::read(&model.input_path).unwrap() == before {
        assert!(
            futures::poll!(&mut answer).is_pending(),
            "the request was answered with the IFC unchanged"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    drop(answer);
    drop(tiletopia_server::edits::lock_asset_writes(model.id).await);
}

#[tokio::test]
async fn an_edit_whose_client_leaves_reaches_the_previews_and_the_element_store() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let ion_id = model.ion_id;
    let write = |method: &str, uri: String, body: Value| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", bearer(OWNER, "editor"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    let translate = write(
        "POST",
        format!("/v1/assets/{ion_id}/edits"),
        json!({ "kind": "translate", "elementId": KEPT_WALL, "delta": [1.0, 0.0, 0.0] }),
    );
    disconnect_once_the_ifc_changes(&state, &model, translate).await;
    let edits = owner_get(&state, &format!("/v1/assets/{ion_id}/element-edits")).await;
    assert_eq!(edits["edits"][0]["elementId"], KEPT_WALL, "{edits}");

    let delete = write(
        "POST",
        format!("/v1/assets/{ion_id}/edits"),
        json!({ "kind": "delete", "elementId": REMOVED_WALL }),
    );
    disconnect_once_the_ifc_changes(&state, &model, delete).await;
    let removed = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{REMOVED_WALL}"),
        OWNER,
    )
    .await;
    assert_eq!(removed.status, StatusCode::NOT_FOUND);

    let property = write(
        "PUT",
        format!("/v1/assets/{ion_id}/elements/{CHANGED_WALL}/properties"),
        json!({ "key": "Pset_WallCommon.FireRating", "value": "REI99" }),
    );
    disconnect_once_the_ifc_changes(&state, &model, property).await;
    let changed = owner_get(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{CHANGED_WALL}"),
    )
    .await;
    assert!(changed.to_string().contains("REI99"), "{changed}");
}

#[tokio::test]
async fn an_edit_waiting_while_a_re_tile_starts_is_refused_and_writes_nothing() {
    let state = test_state().await;
    let model = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let ion_id = model.ion_id;
    let before = std::fs::read(&model.input_path).unwrap();

    let job_start = tiletopia_server::edits::lock_asset_writes(model.id).await;
    let edit = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            post_edit(
                &state,
                ion_id,
                json!({ "kind": "translate", "elementId": KEPT_WALL, "delta": [1.0, 0.0, 0.0] }),
            )
            .await
        }
    });
    let property = tokio::spawn({
        let state = Arc::clone(&state);
        async move { put_fire_rating(&state, ion_id, "REI99").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let mut asset = state.db.get_asset(model.id).await.unwrap().unwrap();
    asset.status = tiletopia_server::AssetStatus::Tiling;
    state.db.update_asset(&asset).await.unwrap();
    drop(job_start);

    for answer in [edit.await.unwrap(), property.await.unwrap()] {
        assert_eq!(answer.status, StatusCode::CONFLICT, "{}", answer.json());
        assert_eq!(answer.json()["code"], "ASSET_NOT_READY");
    }
    assert_eq!(std::fs::read(&model.input_path).unwrap(), before);
}

#[tokio::test]
async fn reads_and_writes_of_the_whole_model_wait_for_a_build_slot() {
    let state = test_state().await;
    let ion_id = upload_and_tile(&state, &FIRST_REVISION, None).await.ion_id;
    let other_ion_id = upload_and_tile(&state, &FIRST_REVISION, None).await.ion_id;

    let mut held_slots = Vec::new();
    while let Ok(slot) = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        state.elevation_store.build_slot(),
    )
    .await
    {
        held_slots.push(slot);
    }
    assert!(!held_slots.is_empty());

    let spawn_get = |uri: String| {
        let state = Arc::clone(&state);
        tokio::spawn(async move { get_as(&state, &uri, OWNER).await })
    };
    let volume = spawn_get(format!(
        "/v1/assets/{ion_id}/elements/{CHANGED_WALL}/volume"
    ));
    let alignments = spawn_get(format!("/v1/assets/{ion_id}/alignments"));
    let edit = tokio::spawn({
        let state = Arc::clone(&state);
        async move {
            post_edit(
                &state,
                ion_id,
                json!({ "kind": "delete", "elementId": REMOVED_WALL }),
            )
            .await
        }
    });
    let property = tokio::spawn({
        let state = Arc::clone(&state);
        async move { put_fire_rating(&state, other_ion_id, "REI99").await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let requests = [
        ("volume", volume),
        ("alignments", alignments),
        ("edit", edit),
        ("property", property),
    ];
    for (name, request) in &requests {
        assert!(!request.is_finished(), "{name}");
    }

    drop(held_slots);
    for (name, request) in requests {
        let answer = request.await.unwrap();
        assert_eq!(answer.status, StatusCode::OK, "{name}: {}", answer.json());
    }
}

struct BoxElement {
    class: &'static str,
    id: &'static str,
    center: [f64; 2],
    bottom: f64,
    size: [f64; 3],
}

const CLASH_WALL: BoxElement = BoxElement {
    class: "IFCWALL",
    id: "0clashwall000000000000",
    center: [0.0, 0.0],
    bottom: 0.0,
    size: [5.0, 0.2, 3.0],
};
const CLASH_SLAB: BoxElement = BoxElement {
    class: "IFCSLAB",
    id: "0clashslab000000000000",
    center: [0.0, 0.0],
    bottom: -0.3,
    size: [8.0, 8.0, 0.3],
};
const CLASH_BEAM: BoxElement = BoxElement {
    class: "IFCBEAM",
    id: "0clashbeam000000000000",
    center: [1.0, 0.0],
    bottom: 2.0,
    size: [0.3, 4.0, 0.3],
};
const NEAR_COLUMN: BoxElement = BoxElement {
    class: "IFCCOLUMN",
    id: "0nearcolumn00000000000",
    center: [0.0, 0.33],
    bottom: 0.5,
    size: [0.4, 0.4, 2.0],
};

fn boxes_ifc(boxes: &[BoxElement]) -> String {
    let mut elements = String::new();
    let mut references = Vec::new();
    for (index, element) in boxes.iter().enumerate() {
        let first = 100 + 10 * index;
        let [point, axes, placement, profile, solid, body, shape, product] =
            std::array::from_fn(|offset| first + offset);
        let BoxElement {
            class,
            id,
            center: [x, y],
            bottom,
            size: [length, width, height],
        } = element;
        elements.push_str(&format!(
            "#{point}=IFCCARTESIANPOINT(({x:?},{y:?},{bottom:?}));
#{axes}=IFCAXIS2PLACEMENT3D(#{point},$,$);
#{placement}=IFCLOCALPLACEMENT($,#{axes});
#{profile}=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,{length:?},{width:?});
#{solid}=IFCEXTRUDEDAREASOLID(#{profile},#11,#21,{height:?});
#{body}=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#{solid}));
#{shape}=IFCPRODUCTDEFINITIONSHAPE($,$,(#{body}));
#{product}={class}('{id}',$,'{class}',$,$,#{placement},#{shape},$);
"
        ));
        references.push(format!("#{product}"));
    }
    format!(
        "ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('model.ifc','2026-12-26',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('{PROJECT}',$,'Model',$,$,$,$,$,$);
#4=IFCBUILDINGSTOREY('{STOREY}',$,'Ground',$,$,$,$,$,.ELEMENT.,0.);
#5=IFCRELAGGREGATES('0rel1',$,$,$,#1,(#4));
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#21=IFCDIRECTION((0.,0.,1.));
{elements}#43=IFCRELCONTAINEDINSPATIALSTRUCTURE('0rel4',$,$,$,({}),#4);
ENDSEC;
END-ISO-10303-21;
",
        references.join(",")
    )
}

const CLASH_TEST_ID: &str = "9e4c4a9c-5f5f-4e6e-8e99-4d7eb0d15c05";

fn walls_against(second: Value) -> Value {
    json!({
        "name": "Walls",
        "first": { "filter": { "@classFullName": "IfcWall" } },
        "second": second,
        "overlapToleranceMetres": 0.01,
        "clearanceMetres": 0.05,
        "includeTouching": false,
    })
}

async fn save_clash_test(state: &Arc<AppState>, ion_id: i64, test: &Value) {
    let uri = format!("/v1/assets/{ion_id}/clash-tests/{CLASH_TEST_ID}");
    let saved = send_json(state, "PUT", &uri, OWNER, test).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT, "{}", saved.json());
}

async fn finished_clash_run(state: &Arc<AppState>, ion_id: i64) -> Value {
    let uri = format!("/v1/assets/{ion_id}/clash-tests/{CLASH_TEST_ID}/run");
    let started = send_json(state, "POST", &uri, OWNER, &json!({})).await;
    assert_eq!(started.status, StatusCode::ACCEPTED, "{}", started.json());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let listed = owner_get(state, &format!("/v1/assets/{ion_id}/clash-tests")).await;
        let run = listed["items"][0]["run"].clone();
        if run["status"] != "IN_PROGRESS" {
            return run;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the clash test never settled"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn clashes_of(state: &Arc<AppState>, ion_id: i64) -> Vec<Value> {
    let uri = format!("/v1/assets/{ion_id}/clash-tests/{CLASH_TEST_ID}/clashes");
    owner_get(state, &uri).await["items"]
        .as_array()
        .unwrap()
        .clone()
}

fn second_ids(clashes: &[Value]) -> Vec<&str> {
    clashes
        .iter()
        .map(|clash| clash["second"]["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_clash_test_lists_overlaps_and_gaps_and_an_accepted_pair_stays_accepted() {
    let state = test_state().await;
    let ifc = boxes_ifc(&[CLASH_WALL, CLASH_SLAB, CLASH_BEAM, NEAR_COLUMN]);
    let first = upload_and_tile_ifc(&state, &ifc, None).await;
    let everything = json!({ "baseAssetId": null, "filter": null });
    save_clash_test(&state, first.ion_id, &walls_against(everything.clone())).await;
    let run = finished_clash_run(&state, first.ion_id).await;
    assert_eq!(run["status"], "COMPLETE", "{run}");

    let clashes = clashes_of(&state, first.ion_id).await;
    assert_eq!(second_ids(&clashes), [CLASH_BEAM.id, NEAR_COLUMN.id]);
    let [through, near] = [&clashes[0], &clashes[1]];
    assert_eq!(through["kind"], "overlap");
    assert!((through["metres"].as_f64().unwrap() - 0.2).abs() < 1e-3);
    assert_eq!(through["first"]["class"], "IfcWall");
    assert_eq!(through["accepted"], false);
    let metres_east = (through["position"]["longitude"].as_f64().unwrap() - 10.0)
        * 111_320.0
        * 20.0_f64.to_radians().cos();
    assert!((metres_east - 1.0).abs() < 0.2, "{through}");
    assert_eq!(near["kind"], "clearance");
    assert!((near["metres"].as_f64().unwrap() - 0.03).abs() < 1e-3);

    let accepted_uri = |ion_id: i64, second: &str| {
        format!(
            "/v1/assets/{ion_id}/clash-tests/{CLASH_TEST_ID}/accepted/{second}/{}",
            CLASH_WALL.id
        )
    };
    let accept = async |ion_id: i64, method: &str, second: &str| {
        let uri = accepted_uri(ion_id, second);
        send_json(&state, method, &uri, OWNER, &json!({}))
            .await
            .status
    };
    assert_eq!(
        accept(first.ion_id, "PUT", CLASH_BEAM.id).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        accept(first.ion_id, "PUT", CLASH_SLAB.id).await,
        StatusCode::NOT_FOUND
    );

    let without_column = boxes_ifc(&[CLASH_WALL, CLASH_SLAB, CLASH_BEAM]);
    let first_id = first.id.to_string();
    let second = upload_and_tile_ifc(&state, &without_column, Some(&first_id)).await;
    let listed = owner_get(&state, &format!("/v1/assets/{}/clash-tests", second.ion_id)).await;
    assert_eq!(listed["items"][0]["run"], Value::Null);
    finished_clash_run(&state, second.ion_id).await;
    let clashes = clashes_of(&state, second.ion_id).await;
    assert_eq!(second_ids(&clashes), [CLASH_BEAM.id]);
    assert_eq!(clashes[0]["accepted"], true);
    assert_eq!(clashes_of(&state, first.ion_id).await.len(), 2);

    assert_eq!(
        accept(second.ion_id, "DELETE", CLASH_BEAM.id).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        clashes_of(&state, second.ion_id).await[0]["accepted"],
        false
    );

    let mut touching = walls_against(everything);
    touching["includeTouching"] = json!(true);
    save_clash_test(&state, second.ion_id, &touching).await;
    finished_clash_run(&state, second.ion_id).await;
    let clashes = clashes_of(&state, second.ion_id).await;
    assert_eq!(second_ids(&clashes), [CLASH_BEAM.id, CLASH_SLAB.id]);

    for asset_id in [first.id, second.id] {
        model_versions::delete_asset(&state.db, &state.data_dir, asset_id)
            .await
            .unwrap();
    }
    for table in ["clash_tests", "clash_runs", "accepted_clashes"] {
        let left: i64 =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                .fetch_one(&state.db.pool)
                .await
                .unwrap();
        assert_eq!(left, 0, "{table}");
    }
}

#[tokio::test]
async fn a_clash_test_between_two_models_reads_the_newest_one_and_refuses_models_that_lie_apart() {
    let state = test_state().await;
    let walls = upload_and_tile_ifc(&state, &boxes_ifc(&[CLASH_WALL]), None).await;
    let beams = upload_and_tile_ifc(&state, &boxes_ifc(&[NEAR_COLUMN]), None).await;
    let beams_id = beams.id.to_string();
    upload_and_tile_ifc(&state, &boxes_ifc(&[CLASH_BEAM]), Some(&beams_id)).await;
    let far_beam = BoxElement {
        center: [500.0, 0.0],
        ..CLASH_BEAM
    };
    let far = upload_and_tile_ifc(&state, &boxes_ifc(&[far_beam]), None).await;

    let against = |model: Uuid| walls_against(json!({ "baseAssetId": model, "filter": null }));
    save_clash_test(&state, walls.ion_id, &against(beams.id)).await;
    let run = finished_clash_run(&state, walls.ion_id).await;
    assert_eq!(run["status"], "COMPLETE", "{run}");
    assert_eq!(
        second_ids(&clashes_of(&state, walls.ion_id).await),
        [CLASH_BEAM.id]
    );

    let (asset, _) = state
        .db
        .get_asset_with_ion_id(walls.id)
        .await
        .unwrap()
        .unwrap();
    let clashes_uri = format!(
        "/v1/assets/{}/clash-tests/{CLASH_TEST_ID}/clashes",
        walls.ion_id
    );
    let as_guest = |key: &str| {
        Request::builder()
            .uri(format!("{clashes_uri}?tile_key={key}"))
            .body(Body::empty())
            .unwrap()
    };
    let guest = send(&state, as_guest(asset.tile_access.tile_key.as_str())).await;
    assert_eq!(guest.status, StatusCode::OK);
    assert_eq!(guest.json(), owner_get(&state, &clashes_uri).await);
    assert_eq!(
        send(&state, as_guest("0")).await.status,
        StatusCode::UNAUTHORIZED
    );

    save_clash_test(&state, walls.ion_id, &against(far.id)).await;
    let run = finished_clash_run(&state, walls.ion_id).await;
    assert_eq!(run["status"], "ERROR");
    assert!(run["error"].as_str().unwrap().contains("do not overlap"));

    let no_roofs = json!({ "baseAssetId": null, "filter": { "@classFullName": "IfcRoof" } });
    save_clash_test(&state, walls.ion_id, &walls_against(no_roofs)).await;
    let test_uri = format!("/v1/assets/{}/clash-tests/{CLASH_TEST_ID}", walls.ion_id);
    let run_uri = format!("{test_uri}/run");
    let refused = send_json(&state, "POST", &run_uri, OWNER, &json!({})).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.json()["code"], "INVALID_CLASH_TEST");

    let stranger = send_json(&state, "POST", &run_uri, STRANGER, &json!({})).await;
    assert_eq!(stranger.status, StatusCode::NOT_FOUND);
    let mut no_clearance = against(beams.id);
    no_clearance["clearanceMetres"] = json!(0);
    let refused = send_json(&state, "PUT", &test_uri, OWNER, &no_clearance).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
}

const COMBINED_MODELS: &str = "/api/v1/combined-models";
const COMBINED_MODEL_URI: &str = "/api/v1/combined-models/3f0c1b52-9a4e-4c0e-8d3a-2f7f5a6f1c10";

async fn combined_models_of(state: &Arc<AppState>, subject: &str) -> Vec<Value> {
    let answer = get_as(state, COMBINED_MODELS, subject).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    answer.json()["items"].as_array().unwrap().clone()
}

fn newest_ids(combined: &Value) -> Vec<Option<&str>> {
    let models = combined["models"].as_array().unwrap();
    models
        .iter()
        .map(|model| model["newest"]["id"].as_str())
        .collect()
}

#[tokio::test]
async fn a_combined_model_lists_the_newest_ready_version_of_each_model_in_order() {
    let state = test_state().await;
    let walls = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let beams = upload_and_tile_ifc(&state, &boxes_ifc(&[CLASH_BEAM]), None).await;
    let body = json!({ "name": "Office", "modelIds": [beams.id, walls.id] });
    let saved = send_json(&state, "PUT", COMBINED_MODEL_URI, OWNER, &body).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT, "{}", saved.json());

    let walls_id = walls.id.to_string();
    let newer = upload_and_tile(&state, &SECOND_REVISION, Some(&walls_id)).await;
    // a version that is not tiled yet
    let unfinished = upload(&state, OWNER, &FIRST_REVISION, Some(&walls_id)).await;
    assert_eq!(unfinished.status, StatusCode::CREATED);

    let listed = combined_models_of(&state, OWNER).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["name"], "Office");
    assert_eq!(
        newest_ids(&listed[0]),
        [
            Some(beams.id.to_string().as_str()),
            Some(newer.id.to_string().as_str())
        ]
    );
    assert_eq!(
        listed[0]["models"][1]["otherVersionIds"],
        json!([walls_id, unfinished.json()["id"]])
    );
    assert_eq!(listed[0]["models"][0]["otherVersionIds"], json!([]));
    let key = &listed[0]["models"][1]["newest"]["tileKey"];
    let (asset, _) = state
        .db
        .get_asset_with_ion_id(newer.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(key, asset.tile_access.tile_key.as_str());

    let from_a_later_version = json!({ "name": "Office 2", "modelIds": [newer.id] });
    let saved = send_json(
        &state,
        "PUT",
        COMBINED_MODEL_URI,
        OWNER,
        &from_a_later_version,
    )
    .await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT);
    let listed = combined_models_of(&state, OWNER).await;
    assert_eq!(listed[0]["name"], "Office 2");
    assert_eq!(listed[0]["models"][0]["baseAssetId"], walls_id);
    assert_eq!(listed[0]["models"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_combined_model_is_refused_to_strangers_and_with_a_repeated_model() {
    let state = test_state().await;
    let walls = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let walls_id = walls.id.to_string();
    let newer = upload_and_tile(&state, &SECOND_REVISION, Some(&walls_id)).await;
    let body = json!({ "name": "Office", "modelIds": [walls.id] });

    let put = async |subject: &str, body: &Value| {
        send_json(&state, "PUT", COMBINED_MODEL_URI, subject, body)
            .await
            .status
    };
    assert_eq!(put(STRANGER, &body).await, StatusCode::NOT_FOUND);
    let same_model_twice = json!({ "name": "Office", "modelIds": [walls.id, newer.id] });
    assert_eq!(put(OWNER, &same_model_twice).await, StatusCode::BAD_REQUEST);
    let empty = json!({ "name": "Office", "modelIds": [] });
    assert_eq!(put(OWNER, &empty).await, StatusCode::BAD_REQUEST);
    assert!(combined_models_of(&state, OWNER).await.is_empty());

    assert_eq!(put(OWNER, &body).await, StatusCode::NO_CONTENT);
    assert!(combined_models_of(&state, STRANGER).await.is_empty());
    let by_viewer = Request::builder()
        .method("DELETE")
        .uri(COMBINED_MODEL_URI)
        .header("authorization", bearer(OWNER, "viewer"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&state, by_viewer).await.status, StatusCode::FORBIDDEN);
    let delete = async |subject: &str| {
        send_json(&state, "DELETE", COMBINED_MODEL_URI, subject, &json!({}))
            .await
            .status
    };
    assert_eq!(delete(STRANGER).await, StatusCode::NOT_FOUND);
    assert_eq!(combined_models_of(&state, OWNER).await.len(), 1);
    assert_eq!(delete(OWNER).await, StatusCode::NO_CONTENT);
    assert!(combined_models_of(&state, OWNER).await.is_empty());
}

#[tokio::test]
async fn deleting_every_version_of_a_model_takes_it_out_of_the_combined_model() {
    let state = test_state().await;
    let walls = upload_and_tile(&state, &FIRST_REVISION, None).await;
    let beams = upload_and_tile_ifc(&state, &boxes_ifc(&[CLASH_BEAM]), None).await;
    let body = json!({ "name": "Office", "modelIds": [walls.id, beams.id] });
    let saved = send_json(&state, "PUT", COMBINED_MODEL_URI, OWNER, &body).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT);
    let delete = async |model: Uuid| {
        let asset_uri = format!("/api/v1/assets/{model}");
        let deleted = send_json(&state, "DELETE", &asset_uri, OWNER, &json!({})).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    };
    delete(walls.id).await;
    let listed = combined_models_of(&state, OWNER).await;
    assert_eq!(
        newest_ids(&listed[0]),
        [Some(beams.id.to_string().as_str())]
    );
    delete(beams.id).await;
    assert!(combined_models_of(&state, OWNER).await.is_empty());
}

const NAVISWORKS_WALLS: &[u8] = include_bytes!("fixtures/navisworks/walls.nwc");
const NAVISWORKS_TWO_MODELS: &[u8] = include_bytes!("fixtures/navisworks/two-models.nwc");
const NAVISWORKS_REVIT_LEVELS: &[u8] = include_bytes!("fixtures/navisworks/revit-levels.nwc");
const NAVISWORKS_SAVED_VIEWS: &[u8] = include_bytes!("fixtures/navisworks/saved-views.nwc");
const NAVISWORKS_WITHOUT_UNIT: &[u8] = include_bytes!("fixtures/navisworks/walls-without-unit.nwc");
const NAVISWORKS_CHAIR: &[u8] = include_bytes!("fixtures/navisworks/Chair.nwd");

fn has_navisworks_converter() -> bool {
    let is_set = std::env::var_os("TILETOPIA_NAVISWORKS_CONVERTER").is_some();
    let is_required = std::env::var("TILETOPIA_REQUIRE_NAVISWORKS").as_deref() == Ok("1");
    assert!(is_set || !is_required, "no Navisworks converter is set");
    is_set
}

#[tokio::test]
async fn a_navisworks_file_is_viewed_with_its_ids_and_is_refused_where_solids_are_needed() {
    if !has_navisworks_converter() {
        return;
    }
    let state = test_state().await;
    let model = upload_and_tile_file(&state, "walls.nwc", NAVISWORKS_WALLS, None).await;
    let ion_id = model.ion_id;

    assert_eq!(model.input_path.file_name().unwrap(), "walls.ifc");
    assert!(!model.input_path.with_extension("nwc").exists());
    let source = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/source")).await;
    assert_eq!(
        source,
        json!({ "convertedFrom": "navisworks", "viewpoints": [] })
    );

    let ifc = std::fs::read_to_string(&model.input_path).unwrap();
    assert_eq!(
        wall_ids(&ifc),
        ["0Wall10000000000000000", "0Wall20000000000000000"]
    );
    let wall = "0Wall20000000000000000";
    let element = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{wall}")).await;
    let text = element.to_string();
    for expected in ["Wall 2", "Brick 200", "FireRating", "60"] {
        assert!(text.contains(expected), "{expected}: {text}");
    }

    for path in ["dxf".to_string(), format!("elements/{wall}/volume")] {
        let answer = get_as(&state, &format!("/v1/assets/{ion_id}/{path}"), OWNER).await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{path}");
        assert_eq!(answer.json()["code"], "CONVERTED_MODEL", "{path}");
    }
}

#[tokio::test]
async fn elements_without_ids_keep_the_same_ids_in_a_renamed_navisworks_file() {
    if !has_navisworks_converter() {
        return;
    }
    let state = test_state().await;
    let first = upload_and_tile_file(&state, "chair.nwd", NAVISWORKS_CHAIR, None).await;
    let renamed = upload_and_tile_file(&state, "chair-2.nwd", NAVISWORKS_CHAIR, None).await;
    let [ids, renamed_ids] = [&first, &renamed].map(|model| {
        let ifc = std::fs::read_to_string(&model.input_path).unwrap();
        ifc.lines()
            .filter(|line| line.contains("=IFCBUILDINGELEMENTPROXY"))
            .map(|line| line.split('\'').nth(1).unwrap().to_string())
            .collect::<Vec<_>>()
    });
    assert!(ids.len() > 5, "{ids:?}");
    assert_eq!(ids, renamed_ids);
}

#[tokio::test]
async fn models_that_repeat_a_storey_in_a_navisworks_file_share_it() {
    if !has_navisworks_converter() {
        return;
    }
    let state = test_state().await;
    let model = upload_and_tile_file(&state, "project.nwd", NAVISWORKS_TWO_MODELS, None).await;
    let ifc = std::fs::read_to_string(&model.input_path).unwrap();
    let ids_of = |class: &str| {
        ifc.lines()
            .filter(|line| line.contains(&format!("={class}(")))
            .map(|line| line.split('\'').nth(1).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids_of("IFCBUILDINGSTOREY"), ["0Storey00000000000000A"]);
    let walls = ids_of("IFCWALL");
    assert_eq!(walls.len(), 4, "{walls:?}");
    for original in [
        "0WallShared0000000000A",
        "0WallArchitect0000000A",
        "0WallStructure0000000A",
    ] {
        assert_eq!(walls.iter().filter(|id| **id == original).count(), 1);
    }
}

#[tokio::test]
async fn levels_of_a_revit_export_are_storeys_with_their_elevation() {
    if !has_navisworks_converter() {
        return;
    }
    let state = test_state().await;
    let model = upload_and_tile_file(&state, "house.nwc", NAVISWORKS_REVIT_LEVELS, None).await;
    let ifc = std::fs::read_to_string(&model.input_path).unwrap();
    let entities_of = |class: &str| {
        ifc.lines()
            .filter(|line| line.contains(&format!("={class}(")))
            .collect::<Vec<_>>()
    };
    let id_of = |entity: &str| entity.split('=').next().unwrap().to_owned();

    let storeys = entities_of("IFCBUILDINGSTOREY");
    let walls = entities_of("IFCWALL");
    let contained = entities_of("IFCRELCONTAINEDINSPATIALSTRUCTURE");
    assert_eq!(storeys.len(), 2, "{storeys:?}");
    assert_eq!(walls.len(), 2, "{walls:?}");
    for (index, (name, elevation)) in [("Level 1", 0.0), ("Level 2", 3.048)].iter().enumerate() {
        assert!(storeys[index].contains(&format!("'{name}'")), "{storeys:?}");
        let written = storeys[index].rsplit([',', ')']).nth(1).unwrap();
        let metres: f64 = written.parse().unwrap();
        assert!((metres - elevation).abs() < 1e-9, "{}", storeys[index]);
        let members = format!("({}),{})", id_of(walls[index]), id_of(storeys[index]));
        assert!(
            contained.iter().any(|relation| relation.contains(&members)),
            "{contained:?}"
        );
    }
    // the groups of a revit export are not elements, and an element without a level is in the building
    let others = entities_of("IFCBUILDINGELEMENTPROXY");
    assert_eq!(others.len(), 1, "{others:?}");
    assert!(others[0].contains("0Element21000000000000"), "{others:?}");
}

#[tokio::test]
async fn saved_viewpoints_of_a_navisworks_file_are_in_the_metres_of_its_ifc() {
    if !has_navisworks_converter() {
        return;
    }
    let state = test_state().await;
    let model = upload_and_tile_file(&state, "house.nwc", NAVISWORKS_SAVED_VIEWS, None).await;
    let path = format!("/v1/assets/{}/elements/source", model.ion_id);
    let source = owner_get(&state, &path).await;
    let viewpoints = source["viewpoints"].as_array().unwrap();
    let summaries: Vec<_> = viewpoints
        .iter()
        .map(|viewpoint| (&viewpoint["name"], &viewpoint["kind"]))
        .collect();
    assert_eq!(
        summaries,
        [
            (&json!("From above"), &json!("orthogonal")),
            (&json!("Front door"), &json!("perspective")),
        ]
    );
    let is_near = |field: &str, expected: [f64; 3]| {
        let vector: [f64; 3] = serde_json::from_value(viewpoints[1][field].clone()).unwrap();
        for (written, expected) in vector.iter().zip(expected) {
            assert!((written - expected).abs() < 1e-9, "{field}: {vector:?}");
        }
    };
    // the file has the camera 10 feet in front of the origin, looking along y
    is_near("cameraViewPoint", [0.0, -3.048, 0.0]);
    is_near("cameraDirection", [0.0, 1.0, 0.0]);
    is_near("cameraUpVector", [0.0, 0.0, 1.0]);
}

#[tokio::test]
async fn a_navisworks_file_that_cannot_be_converted_is_refused_at_the_upload() {
    if !has_navisworks_converter() {
        return;
    }
    let state = test_state().await;
    let cut = &NAVISWORKS_CHAIR[..NAVISWORKS_CHAIR.len() / 2];
    let too_large = vec![0; 50_000_001];
    let refused = [
        (NAVISWORKS_WITHOUT_UNIT, None, "units=millimetres"),
        (
            NAVISWORKS_WALLS,
            Some(("units", "metres")),
            "length unit is feet",
        ),
        (
            NAVISWORKS_WITHOUT_UNIT,
            Some(("units", "parsecs")),
            "can be inches, feet",
        ),
        (cut, None, "could not be read"),
        (&b"not a Navisworks file"[..], None, "#LcUStream"),
        (&too_large[..], None, "up to 50 MB, this one has 51 MB"),
    ];
    for (file, field, reason) in refused {
        let answer = upload_file_with(&state, OWNER, "walls.nwc", file, field).await;
        let message = String::from_utf8(answer.bytes).unwrap();
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{message}");
        assert!(message.contains(reason), "{message}");
    }
    let accepted = upload_file_with(
        &state,
        OWNER,
        "walls.nwc",
        NAVISWORKS_WITHOUT_UNIT,
        Some(("units", "millimetres")),
    )
    .await;
    assert_eq!(accepted.status, StatusCode::CREATED);

    let base = accepted.json()["id"].as_str().unwrap().to_string();
    let version = upload_file(
        &state,
        OWNER,
        "walls-2.nwc",
        NAVISWORKS_WITHOUT_UNIT,
        Some(&base),
    )
    .await;
    assert_eq!(version.status, StatusCode::CREATED, "{}", version.json());
    let version_id = Uuid::parse_str(version.json()["id"].as_str().unwrap()).unwrap();
    let jobs = state.db.list_jobs_for_asset(version_id).await.unwrap();
    assert_eq!(jobs[0].placement.units.as_deref(), Some("millimetres"));
}

const REVIT_MODEL: &[u8] = include_bytes!("fixtures/revit/rooms-lshape-2020.rvt");
const REVIT_IFC_EXPORT: &str = include_str!("fixtures/revit/rooms-lshape-2020.ifc");
const GROUPING_ID: &str = "af5d5bad-6a6a-4f7f-9faa-5e8fc1e26d06";

fn wall_ids(ifc: &str) -> Vec<&str> {
    ifc.lines()
        .filter(|line| line.contains("=IFCWALL") || line.contains("= IFCWALL"))
        .filter(|line| !line.contains("IFCWALLTYPE"))
        .map(|line| line.split('\'').nth(1).unwrap())
        .collect()
}

#[tokio::test]
async fn a_revit_file_is_viewed_as_an_ifc_and_is_refused_where_its_shapes_have_to_be_exact() {
    let state = test_state().await;
    let model = upload_and_tile_file(&state, "rooms.rvt", REVIT_MODEL, None).await;
    let ion_id = model.ion_id;

    assert_eq!(model.input_path.file_name().unwrap(), "rooms.ifc");
    assert!(model.input_path.is_file());
    assert!(!model.input_path.with_extension("rvt").exists());
    let converted = std::fs::read_to_string(&model.input_path).unwrap();
    assert!(converted.contains("'RevitClass'"));
    assert!(!converted.contains("'SourceStream'"));
    let asset = owner_get(&state, &format!("/api/v1/assets/{}", model.id)).await;
    assert_eq!(asset["name"], "rooms.rvt");
    assert_eq!(asset["converted_from"], "revit");
    let source = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/source")).await;
    assert_eq!(
        source,
        json!({ "convertedFrom": "revit", "viewpoints": [] })
    );

    let revit_wall_ids = wall_ids(REVIT_IFC_EXPORT);
    assert_eq!(revit_wall_ids.len(), 6);
    for wall_id in &revit_wall_ids {
        owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{wall_id}")).await;
    }

    let grouping = json!({
        "name": "Walls",
        "groups": [{ "name": "Walls", "filter": { "@classFullName": "IfcWall" } }],
    });
    let grouping_uri = format!("/v1/assets/{ion_id}/groupings/{GROUPING_ID}");
    let saved = send_json(&state, "PUT", &grouping_uri, OWNER, &grouping).await;
    assert_eq!(saved.status, StatusCode::NO_CONTENT, "{}", saved.json());
    save_clash_test(&state, ion_id, &walls_against(json!({}))).await;

    let wall = revit_wall_ids[0];
    let refused_reads = [
        format!("groupings/{GROUPING_ID}/quantities"),
        format!("groupings/{GROUPING_ID}/quantities.csv"),
        "carbon-factors".to_string(),
        "dxf".to_string(),
        "drawing?axis=z".to_string(),
        format!("elements/{wall}/volume"),
    ];
    for path in refused_reads {
        let answer = get_as(&state, &format!("/v1/assets/{ion_id}/{path}"), OWNER).await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{path}");
        assert_eq!(answer.json()["code"], "CONVERTED_MODEL", "{path}");
    }
    let refused_writes = [
        (
            "POST",
            format!("clash-tests/{CLASH_TEST_ID}/run"),
            json!({}),
        ),
        (
            "POST",
            "edits".to_string(),
            json!({ "kind": "delete", "elementId": wall }),
        ),
        (
            "PUT",
            format!("elements/{wall}/properties"),
            json!({ "key": "Pset_WallCommon.Reference", "value": "W1" }),
        ),
    ];
    for (method, path, body) in refused_writes {
        let uri = format!("/v1/assets/{ion_id}/{path}");
        let answer = send_json(&state, method, &uri, OWNER, &body).await;
        assert_eq!(answer.status, StatusCode::CONFLICT, "{path}");
        assert_eq!(answer.json()["code"], "CONVERTED_MODEL", "{path}");
    }

    let other = upload_and_tile_ifc(&state, &boxes_ifc(&[CLASH_WALL]), None).await;
    let against_revit = walls_against(json!({ "baseAssetId": model.id }));
    save_clash_test(&state, other.ion_id, &against_revit).await;
    let uri = format!(
        "/v1/assets/{}/clash-tests/{CLASH_TEST_ID}/run",
        other.ion_id
    );
    let answer = send_json(&state, "POST", &uri, OWNER, &json!({})).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert_eq!(answer.json()["code"], "CONVERTED_MODEL");
}

#[tokio::test]
async fn revits_ifc_export_as_the_next_version_has_quantities_and_the_same_walls() {
    let state = test_state().await;
    let converted = upload_and_tile_file(&state, "rooms.rvt", REVIT_MODEL, None).await;
    let base = converted.id.to_string();
    let exported = upload_and_tile_ifc(&state, REVIT_IFC_EXPORT, Some(&base)).await;

    let uri = format!("/v1/assets/{}/tileset-revisions", exported.ion_id);
    let revisions = owner_get(&state, &uri).await;
    let marks: Vec<&Value> = revisions["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|version| &version["convertedFrom"])
        .collect();
    assert_eq!(marks, [&Value::Null, &json!("revit")]);

    let pair = json!({ "fromAssetId": converted.ion_id, "toAssetId": exported.ion_id });
    let compared = send_json(&state, "POST", "/v1/assets/compare", OWNER, &pair).await;
    assert_eq!(compared.status, StatusCode::CONFLICT);
    assert_eq!(compared.json()["code"], "CONVERTED_MODEL");

    let materials = owner_get(
        &state,
        &format!("/v1/assets/{}/carbon-factors", exported.ion_id),
    )
    .await;
    assert!(!materials["materials"].as_array().unwrap().is_empty());
    for wall_id in wall_ids(REVIT_IFC_EXPORT) {
        for ion_id in [converted.ion_id, exported.ion_id] {
            owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{wall_id}")).await;
        }
    }
}

#[tokio::test]
async fn a_revit_file_that_cannot_be_converted_is_refused_at_the_upload() {
    let state = test_state().await;
    let utf16 =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let (release, older_release) = (utf16("2020"), utf16("2016"));
    let mut saved_by_revit_2016 = REVIT_MODEL.to_vec();
    for start in 0..saved_by_revit_2016.len() - release.len() {
        if saved_by_revit_2016[start..].starts_with(&release) {
            saved_by_revit_2016[start..start + release.len()].copy_from_slice(&older_release);
        }
    }

    let mut damaged = REVIT_MODEL.to_vec();
    for byte in damaged[512..].iter_mut().step_by(97) {
        *byte = !*byte;
    }

    for (file, reason) in [
        (b"not a Revit file".to_vec(), "Not a Revit file"),
        (damaged, "the Revit file is damaged"),
        (saved_by_revit_2016, "saved by Revit 2016"),
        (vec![0; 50_000_001], "up to 50 MB, this one has 51 MB"),
    ] {
        let answer = upload_file(&state, OWNER, "rooms.rvt", &file, None).await;
        let message = String::from_utf8(answer.bytes).unwrap();
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{message}");
        assert!(message.contains(reason), "{message}");
        assert!(!message.contains("coordination_scratch"), "{message}");
    }
}

const IDENTITY: [f64; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
const DGN_UNITS_PER_METRE: f64 = 1000.0;

fn dgn_box(id: u64, metres: [f64; 3], place: [f64; 3]) -> Vec<Vec<u8>> {
    use dgn_read::synth::{v8, xt};
    let body = v8::body_elements(&xt::cuboid(xt::Schema::S12006, metres), usize::MAX);
    let mut cell = v8::smart_solid_cell(
        5,
        body.len() as u32,
        IDENTITY,
        place.map(|value| value * DGN_UNITS_PER_METRE),
        0.0,
    );
    cell[0x10..0x18].copy_from_slice(&id.to_le_bytes());
    [vec![cell], body].concat()
}

fn dgn_file(boxes: &[Vec<Vec<u8>>]) -> Vec<u8> {
    use dgn_read::synth::v8;
    let mut file = v8::File::new(DGN_UNITS_PER_METRE, 1.0, 1.0, [0.0; 3]);
    file.header = v8::model_header_stream_of_solids(DGN_UNITS_PER_METRE, 1e6);
    file.table(v8::level_entry(5, "Walls Brick"));
    for element in boxes.iter().flatten() {
        file.graphic(element.clone());
    }
    let line = v8::doubles(&[0.0, 0.0, 0.0, 1000.0, 0.0, 0.0]);
    file.graphic(v8::element(3, 0x1000, 5, v8::shown(0x0800, 0), &line, &[]));
    file.bytes()
}

async fn located_elements(state: &Arc<AppState>, ion_id: i64) -> Vec<Value> {
    let page = owner_get(state, &format!("/v1/assets/{ion_id}/elements")).await;
    let items = page["items"].as_array().unwrap().clone();
    items
        .into_iter()
        .filter(|item| !item["location"].is_null())
        .collect()
}

#[tokio::test]
async fn a_dgn_file_is_viewed_with_its_levels_and_keeps_its_ids_in_the_next_version() {
    let state = test_state().await;
    let (wall, beam) = (
        dgn_box(41, [2.0, 3.0, 4.0], [0.0; 3]),
        dgn_box(42, [1.0; 3], [10.0, 0.0, 0.0]),
    );
    let first = dgn_file(std::slice::from_ref(&wall));
    let model = upload_and_tile_file(&state, "walls.dgn", &first, None).await;
    let ion_id = model.ion_id;

    assert_eq!(model.input_path.file_name().unwrap(), "walls.ifc");
    assert!(!model.input_path.with_extension("dgn").exists());
    let source = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/source")).await;
    assert_eq!(source, json!({ "convertedFrom": "dgn", "viewpoints": [] }));
    let jobs = state.db.list_jobs_for_asset(model.id).await.unwrap();
    let note = jobs[0].error.as_deref().unwrap_or_default();
    assert!(
        note.contains("Lines, texts and dimensions were left out: 1."),
        "{note}"
    );

    let elements = located_elements(&state, ion_id).await;
    assert_eq!(elements.len(), 1, "{elements:?}");
    let wall_id = elements[0]["id"].as_str().unwrap();
    let element = owner_get(&state, &format!("/v1/assets/{ion_id}/elements/{wall_id}")).await;
    let text = element.to_string();
    for expected in ["Smart Solid", "Walls Brick", "41"] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    let volume = get_as(
        &state,
        &format!("/v1/assets/{ion_id}/elements/{wall_id}/volume"),
        OWNER,
    )
    .await;
    assert_eq!(volume.status, StatusCode::CONFLICT);
    assert_eq!(volume.json()["code"], "CONVERTED_MODEL");

    let base = model.id.to_string();
    let second = dgn_file(&[beam, wall]);
    let version = upload_and_tile_file(&state, "walls-2.dgn", &second, Some(&base)).await;
    let ids: Vec<Value> = located_elements(&state, version.ion_id)
        .await
        .into_iter()
        .map(|element| element["id"].clone())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&elements[0]["id"]), "{ids:?}");
}

#[tokio::test]
async fn a_dgn_file_in_map_coordinates_is_placed_by_its_crs_and_not_by_a_point() {
    let state = test_state().await;
    // 500 km east is the central meridian of zone 32, 9 degrees east
    let file = dgn_file(&[dgn_box(41, [2.0, 3.0, 4.0], [500_000.0, 5_000_000.0, 0.0])]);

    let at_a_point = upload_file(&state, OWNER, "site.dgn", &file, None).await;
    assert_eq!(at_a_point.status, StatusCode::CREATED);
    let id = Uuid::parse_str(at_a_point.json()["id"].as_str().unwrap()).unwrap();
    let job = finished_job(&state, id).await;
    assert_eq!(job.status, JobStatus::Failed);
    let reason = job.error.unwrap();
    assert!(reason.contains("Upload it with their crs"), "{reason}");

    let crs = [("crs", "EPSG:32632")];
    let placed = upload_file_with_fields(&state, OWNER, "site.dgn", &file, &crs).await;
    assert_eq!(placed.status, StatusCode::CREATED, "{}", placed.json());
    let id = Uuid::parse_str(placed.json()["id"].as_str().unwrap()).unwrap();
    let job = finished_job(&state, id).await;
    assert_eq!(job.status, JobStatus::Done, "error: {:?}", job.error);
    let (_, ion_id) = state.db.get_asset_with_ion_id(id).await.unwrap().unwrap();
    let location = located_elements(&state, ion_id).await[0]["location"].clone();
    let text = location.to_string();
    let longitude = location["center"]["longitude"].as_f64().expect(&text);
    let latitude = location["center"]["latitude"].as_f64().expect(&text);
    assert!((longitude - 9.0).abs() < 1e-4, "{text}");
    assert!((latitude - 45.153_4).abs() < 1e-3, "{text}");
}

#[tokio::test]
async fn a_file_that_is_not_a_dgn_or_too_large_is_refused_at_the_upload() {
    let state = test_state().await;
    let too_large = vec![0; 50_000_001];
    for (file, reason) in [
        (&b"not a DGN file"[..], "this is not a DGN file"),
        (&too_large[..], "up to 50 MB, this one has 51 MB"),
    ] {
        let answer = upload_file(&state, OWNER, "walls.dgn", file, None).await;
        let message = String::from_utf8(answer.bytes).unwrap();
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{message}");
        assert!(message.contains(reason), "{message}");
    }
}

fn ifc_with_site_position() -> String {
    let without_position = model_ifc(&FIRST_REVISION);
    let ifc = without_position.replace(
        "'Plot',$,$,$,$,$,.ELEMENT.,$,$,$,$,$)",
        "'Plot',$,$,$,$,$,.ELEMENT.,(45,27,0),(12,21,0),0.,$,$)",
    );
    assert_ne!(ifc, without_position);
    ifc
}

#[tokio::test]
async fn an_ifc_after_a_dgn_in_map_coordinates_has_the_place_of_its_site() {
    let state = test_state().await;
    let on_a_map = dgn_file(&[dgn_box(41, [1.0; 3], [500_000.0, 5_000_000.0, 0.0])]);
    let crs = [("crs", "EPSG:32632")];
    let first = upload_file_with_fields(&state, OWNER, "site.dgn", &on_a_map, &crs).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.json());
    let base = first.json()["id"].as_str().unwrap().to_string();

    let ifc = ifc_with_site_position();
    let fields = [("base_asset_id", base.as_str())];
    let second = upload_file_with_fields(&state, OWNER, "site.ifc", ifc.as_bytes(), &fields).await;
    assert_eq!(second.status, StatusCode::CREATED, "{}", second.json());
    let id = Uuid::parse_str(second.json()["id"].as_str().unwrap()).unwrap();
    let job = finished_job(&state, id).await;
    assert_eq!(job.status, JobStatus::Done, "{:?}", job.error);
    let (_, ion_id) = state.db.get_asset_with_ion_id(id).await.unwrap().unwrap();
    let location = located_elements(&state, ion_id).await[0]["location"].clone();
    let longitude = location["center"]["longitude"].as_f64().unwrap();
    assert!((longitude - 12.35).abs() < 1e-3, "{location}");
}

#[tokio::test]
async fn a_version_without_a_place_takes_the_place_of_the_earlier_one() {
    let state = test_state().await;
    let on_a_map = dgn_file(&[dgn_box(41, [1.0; 3], [500_000.0, 5_000_000.0, 0.0])]);
    let crs = [("crs", "EPSG:32632")];
    let near_its_origin = dgn_file(&[dgn_box(41, [1.0; 3], [0.0; 3])]);
    let point = [("longitude", "10"), ("latitude", "20"), ("height", "7")];
    let without_site_position = boxes_ifc(&[CLASH_WALL]);
    let with_site_position = ifc_with_site_position();
    let mut models = vec![
        ("site.dgn", &on_a_map[..], &crs[..]),
        ("house.dgn", &near_its_origin[..], &point[..]),
        ("rooms.rvt", REVIT_MODEL, &point[..]),
        ("walls.ifc", without_site_position.as_bytes(), &point[..]),
        ("plot.ifc", with_site_position.as_bytes(), &point[..]),
        ("own-place.ifc", with_site_position.as_bytes(), &point[..0]),
    ];
    if has_navisworks_converter() {
        models.push(("walls.nwc", NAVISWORKS_WALLS, &point[..]));
    }
    for (name, file, place) in models {
        let first = upload_file_with_fields(&state, OWNER, name, file, place).await;
        assert_eq!(first.status, StatusCode::CREATED, "{}", first.json());
        let base = first.json()["id"].as_str().unwrap().to_string();
        let first_job = finished_job(&state, Uuid::parse_str(&base).unwrap()).await;
        let fields = [("base_asset_id", base.as_str())];
        let second = upload_file_with_fields(&state, OWNER, name, file, &fields).await;
        assert_eq!(second.status, StatusCode::CREATED, "{}", second.json());
        let id = Uuid::parse_str(second.json()["id"].as_str().unwrap()).unwrap();
        let job = finished_job(&state, id).await;
        assert_eq!(job.status, JobStatus::Done, "{name}: {:?}", job.error);
        assert_eq!(job.placement, first_job.placement, "{name}");
    }
}
