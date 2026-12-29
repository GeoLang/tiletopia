use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::{
    Router,
    extract::{Path as RoutePath, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::Json,
    routing::{get, post, put},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::ifc_elements::ModelOrigin;
use tiletopia_ingest::ifc_reader::{MapConversionPlacement, for_each_mesh_batch, mapped_ifc};
use uuid::Uuid;

use crate::clash::{ClashKind, ClashLimits, Clearance, ElementShape, ModelBounds, clashing_pairs};
use crate::converted_models::refuse_converted;
use crate::db::{Database, JobRecord};
use crate::dxf_export::mesh_source;
use crate::element_query::{ElementFilter, parse_filter};
use crate::element_snap::ModelFrame;
use crate::element_store::{GeographicPoint, ShapedElement, model_origin, shaped_elements};
use crate::elements::{
    ElementReader, element_error, newest_viewable_version, open_store_of_asset, permitted_asset,
    run_past_disconnect, server_failure, store_error, unauthorized, viewable_asset,
};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::groupings::check_name;
use crate::ion_compat::IonError;
use crate::job_queue::east_north_up_placement;
use crate::model_versions::{base_asset_id_of, versions_newest_first};
use crate::{AppState, Asset, may_modify_asset, may_view_asset, users};

const MOST_TESTS_PER_MODEL: i64 = 100;
const MOST_TEST_CHARACTERS: usize = 65_536;
const MOST_OVERLAP_TOLERANCE_METRES: f64 = 1.0;
const MOST_CLEARANCE_METRES: f64 = 10.0;
const MOST_CLASHES: usize = 20_000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FirstElements {
    filter: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SecondElements {
    base_asset_id: Option<Uuid>,
    filter: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ClashTest {
    name: String,
    first: FirstElements,
    second: SecondElements,
    overlap_tolerance_metres: f64,
    clearance_metres: Option<f64>,
    include_touching: bool,
}

impl ClashTest {
    fn limits(&self) -> ClashLimits {
        ClashLimits {
            overlap_tolerance_metres: self.overlap_tolerance_metres,
            clearance: self.clearance_metres.map(|metres| Clearance {
                metres,
                includes_touching: self.include_touching,
            }),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredClash {
    first: ShapedElement,
    second: ShapedElement,
    kind: ClashKind,
    metres: f64,
    position: GeographicPoint,
}

const IN_PROGRESS: &str = "IN_PROGRESS";
const COMPLETE: &str = "COMPLETE";

pub fn clash_test_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/assets/{id}/clash-tests", get(list_tests))
        .route(
            "/v1/assets/{id}/clash-tests/{test_id}",
            put(put_test)
                .delete(delete_test)
                .layer(middleware::from_fn(users::require_editor)),
        )
        .route(
            "/v1/assets/{id}/clash-tests/{test_id}/run",
            post(run_test).layer(middleware::from_fn(users::require_editor)),
        )
        .route(
            "/v1/assets/{id}/clash-tests/{test_id}/clashes",
            get(list_clashes),
        )
        .route(
            "/v1/assets/{id}/clash-tests/{test_id}/accepted/{first_id}/{second_id}",
            put(accept_clash)
                .delete(reopen_clash)
                .layer(middleware::from_fn(users::require_editor)),
        )
}

fn test_refusal(message: impl Into<String>) -> IonError {
    element_error(StatusCode::BAD_REQUEST, "INVALID_CLASH_TEST", message)
}

fn no_test(test_id: &str) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "CLASH_TEST_NOT_FOUND",
        format!("no clash test {test_id} on this model"),
    )
}

fn read_failure(error: sqlx::Error) -> IonError {
    server_failure("the clash tests could not be read", error)
}

fn write_failure(error: sqlx::Error) -> IonError {
    server_failure("the clash test could not be written", error)
}

fn parsed<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, IonError> {
    serde_json::from_str(text).map_err(|error| read_failure(sqlx::Error::Decode(Box::new(error))))
}

fn filter_of(
    side: &str,
    filter: Option<&serde_json::Value>,
) -> Result<Option<ElementFilter>, IonError> {
    filter
        .map(|filter| {
            parse_filter(&filter.to_string())
                .map_err(|message| test_refusal(format!("the filter of the {side} set: {message}")))
        })
        .transpose()
}

fn check_test(test: &ClashTest) -> Result<(), IonError> {
    check_name("a clash test", &test.name).map_err(test_refusal)?;
    if !(0.0..=MOST_OVERLAP_TOLERANCE_METRES).contains(&test.overlap_tolerance_metres) {
        return Err(test_refusal(format!(
            "overlapToleranceMetres takes 0 to {MOST_OVERLAP_TOLERANCE_METRES}"
        )));
    }
    if test
        .clearance_metres
        .is_some_and(|metres| metres <= 0.0 || metres > MOST_CLEARANCE_METRES)
    {
        return Err(test_refusal(format!(
            "clearanceMetres takes more than 0 and up to {MOST_CLEARANCE_METRES}"
        )));
    }
    filter_of("first", test.first.filter.as_ref())?;
    filter_of("second", test.second.filter.as_ref())?;
    Ok(())
}

async fn base_of(state: &AppState, asset: &Asset) -> Result<String, IonError> {
    let base_asset_id = base_asset_id_of(&state.db, asset.id)
        .await
        .map_err(read_failure)?;
    Ok(base_asset_id.to_string())
}

async fn stored_test(
    state: &AppState,
    base_asset_id: &str,
    test_id: &str,
) -> Result<ClashTest, IonError> {
    let text: String =
        sqlx::query_scalar("SELECT test FROM clash_tests WHERE base_asset_id = ? AND test_id = ?")
            .bind(base_asset_id)
            .bind(test_id)
            .fetch_optional(&state.db.pool)
            .await
            .map_err(read_failure)?
            .ok_or_else(|| no_test(test_id))?;
    parsed(&text)
}

async fn newest_name(db: &Database, base_asset_id: Uuid) -> Result<Option<String>, sqlx::Error> {
    let newest = versions_newest_first(db, base_asset_id)
        .await?
        .first()
        .map_or(base_asset_id, |version| version.asset_id);
    Ok(db.get_asset(newest).await?.map(|asset| asset.name))
}

#[derive(sqlx::FromRow)]
struct ListedTest {
    test_id: String,
    test: String,
    status: Option<String>,
    created_at: Option<String>,
    second_asset_id: Option<String>,
    error: Option<String>,
}

async fn list_tests(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let base_asset_id = base_of(&state, &asset).await?;
    let rows: Vec<ListedTest> = sqlx::query_as(
        "SELECT t.test_id, t.test, r.status, r.created_at, r.second_asset_id, r.error FROM clash_tests t \
         LEFT JOIN clash_runs r ON r.base_asset_id = t.base_asset_id AND r.test_id = t.test_id \
         AND r.first_asset_id = ? WHERE t.base_asset_id = ? ORDER BY t.rowid",
    )
    .bind(asset.id.to_string())
    .bind(&base_asset_id)
    .fetch_all(&state.db.pool)
    .await
    .map_err(read_failure)?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let test: ClashTest = parsed(&row.test)?;
        let second_model_name = match test.second.base_asset_id {
            Some(second) => newest_name(&state.db, second).await.map_err(read_failure)?,
            None => None,
        };
        let mut item = json!(test);
        item["id"] = json!(row.test_id);
        item["secondModelName"] = json!(second_model_name);
        item["run"] = match row.status {
            Some(status) => {
                json!({
                    "status": status,
                    "createdAt": row.created_at,
                    "secondAssetId": row.second_asset_id,
                    "error": row.error,
                })
            }
            None => serde_json::Value::Null,
        };
        items.push(item);
    }
    Ok(Json(
        json!({ "baseAssetId": base_asset_id, "items": items }),
    ))
}

async fn put_test(
    State(state): State<Arc<AppState>>,
    RoutePath((id, test_id)): RoutePath<(String, String)>,
    headers: HeaderMap,
    body: Result<Json<ClashTest>, JsonRejection>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let test_id = Uuid::try_parse(&test_id)
        .map_err(|_| test_refusal(format!("{test_id:?} is not a UUID")))?
        .to_string();
    let Json(mut test) = body.map_err(|rejection| test_refusal(rejection.body_text()))?;
    check_test(&test)?;
    let base_asset_id = base_of(&state, &asset).await?;
    if let Some(second_id) = test.second.base_asset_id {
        let (second, _) =
            permitted_asset(&state, &headers, &second_id.to_string(), may_view_asset).await?;
        let second_base = base_asset_id_of(&state.db, second.id)
            .await
            .map_err(read_failure)?;
        test.second.base_asset_id =
            (second_base.to_string() != base_asset_id).then_some(second_base);
    }
    let text = json!(test).to_string();
    if text.chars().count() > MOST_TEST_CHARACTERS {
        return Err(test_refusal(format!(
            "the filters have more than {MOST_TEST_CHARACTERS} characters"
        )));
    }

    // sqlite answers a deferred transaction's first write with SQLITE_BUSY while another connection writes, without waiting
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(write_failure)?;
    let others: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM clash_tests WHERE base_asset_id = ? AND test_id <> ?",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .fetch_one(&mut *transaction)
    .await
    .map_err(read_failure)?;
    if others >= MOST_TESTS_PER_MODEL {
        return Err(test_refusal(format!(
            "a model has up to {MOST_TESTS_PER_MODEL} clash tests"
        )));
    }
    sqlx::query("DELETE FROM clash_runs WHERE base_asset_id = ? AND test_id = ?")
        .bind(&base_asset_id)
        .bind(&test_id)
        .execute(&mut *transaction)
        .await
        .map_err(write_failure)?;
    sqlx::query(
        "INSERT INTO clash_tests (base_asset_id, test_id, test) VALUES (?, ?, ?) \
         ON CONFLICT (base_asset_id, test_id) DO UPDATE SET test = excluded.test",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(text)
    .execute(&mut *transaction)
    .await
    .map_err(write_failure)?;
    transaction.commit().await.map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_test(
    State(state): State<Arc<AppState>>,
    RoutePath((id, test_id)): RoutePath<(String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let base_asset_id = base_of(&state, &asset).await?;
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(write_failure)?;
    let mut deleted = 0;
    for statement in [
        "DELETE FROM clash_runs WHERE base_asset_id = ? AND test_id = ?",
        "DELETE FROM accepted_clashes WHERE base_asset_id = ? AND test_id = ?",
        "DELETE FROM clash_tests WHERE base_asset_id = ? AND test_id = ?",
    ] {
        deleted = sqlx::query(statement)
            .bind(&base_asset_id)
            .bind(&test_id)
            .execute(&mut *transaction)
            .await
            .map_err(write_failure)?
            .rows_affected();
    }
    transaction.commit().await.map_err(write_failure)?;
    if deleted == 0 {
        return Err(no_test(&test_id));
    }
    Ok(StatusCode::NO_CONTENT)
}

struct ClashSide {
    job: JobRecord,
    elements: HashMap<String, ShapedElement>,
    origin: ModelOrigin,
}

async fn side_of(
    state: &AppState,
    asset: &Asset,
    side: &str,
    filter: Option<ElementFilter>,
) -> Result<ClashSide, IonError> {
    refuse_converted(asset, "clash tests do not run on it")?;
    let id = asset.id.to_string();
    let store = open_store_of_asset(state, asset, &id).await?;
    let (elements, origin) = run_past_disconnect(store, move |mut connection| async move {
        let elements = shaped_elements(&mut connection, filter.as_ref())
            .await
            .map_err(store_error)?;
        let origin = model_origin(&mut connection).await.map_err(store_error)?;
        Ok((elements, origin))
    })
    .await?;
    if elements.is_empty() {
        return Err(test_refusal(format!(
            "the {side} set matches no element with a shape"
        )));
    }
    let source = mesh_source(state, asset, &id).await?;
    if source.extension != "ifc" {
        return Err(test_refusal(format!(
            "the {side} set is of asset {id}, whose source is a .{}, and clash tests run on IFC models",
            source.extension
        )));
    }
    Ok(ClashSide {
        job: source.job,
        elements: elements
            .into_iter()
            .map(|element| (element.id.clone(), element))
            .collect(),
        origin,
    })
}

async fn run_test(
    State(state): State<Arc<AppState>>,
    RoutePath((id, test_id)): RoutePath<(String, String)>,
    headers: HeaderMap,
    reader: Result<ElementReader, StatusCode>,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let base_asset_id = base_of(&state, &asset).await?;
    let test = stored_test(&state, &base_asset_id, &test_id).await?;
    let second_asset = match test.second.base_asset_id {
        Some(second) => {
            let reader = reader.map_err(unauthorized)?;
            Some(newest_viewable_version(&state, &reader, second).await?)
        }
        None => None,
    };
    let first_filter = filter_of("first", test.first.filter.as_ref())?;
    let second_filter = filter_of("second", test.second.filter.as_ref())?;
    let first = side_of(&state, &asset, "first", first_filter).await?;
    let second = side_of(
        &state,
        second_asset.as_ref().unwrap_or(&asset),
        "second",
        second_filter,
    )
    .await?;

    let run_id = Uuid::new_v4().to_string();
    let mut transaction = state
        .db
        .pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(write_failure)?;
    sqlx::query(
        "DELETE FROM clash_runs WHERE base_asset_id = ? AND test_id = ? AND first_asset_id = ? \
         AND status <> ?",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(asset.id.to_string())
    .bind(IN_PROGRESS)
    .execute(&mut *transaction)
    .await
    .map_err(write_failure)?;
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO clash_runs \
         (id, base_asset_id, test_id, first_asset_id, second_asset_id, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&run_id)
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(asset.id.to_string())
    .bind(second_asset.as_ref().unwrap_or(&asset).id.to_string())
    .bind(IN_PROGRESS)
    .bind(crate::rfc3339::format(jiff::Timestamp::now()))
    .execute(&mut *transaction)
    .await
    .map_err(write_failure)?;
    transaction.commit().await.map_err(write_failure)?;
    if inserted.rows_affected() == 0 {
        return Err(element_error(
            StatusCode::CONFLICT,
            "CLASH_TEST_RUNNING",
            "this clash test is already running on this version",
        ));
    }

    let limits = test.limits();
    let is_one_model = second_asset.is_none();
    tokio::spawn(async move {
        let build_slot = state.elevation_store.build_slot().await;
        let found = tokio::task::spawn_blocking(move || {
            let _build_slot = build_slot;
            clashes_between(first, second, is_one_model, &limits)
        })
        .await
        .unwrap_or_else(|error| Err(format!("the clash test stopped: {error}")));
        finish_run(&state.db, &run_id, found).await;
    });
    Ok(StatusCode::ACCEPTED)
}

async fn finish_run(db: &Database, run_id: &str, found: Result<Vec<StoredClash>, String>) {
    let (status, clashes, error) = match found {
        Ok(clashes) => (COMPLETE, json!(clashes).to_string(), None),
        Err(reason) => {
            tracing::error!("clash run {run_id} failed: {reason}");
            ("ERROR", "[]".to_string(), Some(reason))
        }
    };
    let written =
        sqlx::query("UPDATE clash_runs SET status = ?, clashes = ?, error = ? WHERE id = ?")
            .bind(status)
            .bind(clashes)
            .bind(error)
            .bind(run_id)
            .execute(&db.pool)
            .await;
    if let Err(error) = written {
        tracing::error!(
            "clash run {run_id} reads as unfinished until the next restart, writing its result failed: {error}"
        );
    }
}

pub(crate) async fn fail_interrupted_runs(db: &Database) -> Result<u64, String> {
    sqlx::query(
        "UPDATE clash_runs SET status = 'ERROR', \
         error = 'the server restarted during this clash test, run it again' WHERE status = ?",
    )
    .bind(IN_PROGRESS)
    .execute(&db.pool)
    .await
    .map(|result| result.rows_affected())
    .map_err(|error| format!("failing the interrupted clash runs failed: {error}"))
}

struct ReadModel {
    ids: Vec<String>,
    shapes: Vec<ElementShape>,
    bounds: ModelBounds,
    placement: Option<MapConversionPlacement>,
}

fn read_model(side: &ClashSide) -> Result<ReadModel, IngestError> {
    let source = mapped_ifc(Path::new(&side.job.input_path))?;
    let mut triangles: BTreeMap<String, Vec<[[f64; 3]; 3]>> = BTreeMap::new();
    let mut bounds = ModelBounds::default();
    let mut placement = None;
    let mut is_first_batch = true;
    // ifc-lite-geometry recurses on nested solids and placements, and a stack overflow aborts the server
    ifc_lite_processing::run_on_geometry_pool(|| {
        for_each_mesh_batch(
            &source,
            JOB_BUDGET_BYTES,
            &TilingProgress::unreported(),
            |_scan, batch| {
                if is_first_batch {
                    placement = east_north_up_placement(&side.job.placement, &source, &batch)?;
                    is_first_batch = false;
                }
                for mesh in &batch.meshes {
                    bounds.include(&mesh.positions);
                    let Some(id) = mesh
                        .asset_id
                        .as_ref()
                        .filter(|id| side.elements.contains_key(*id))
                    else {
                        continue;
                    };
                    triangles.entry(id.clone()).or_default().extend(
                        mesh.indices
                            .as_chunks::<3>()
                            .0
                            .iter()
                            .map(|corners| corners.map(|index| mesh.positions[index as usize])),
                    );
                }
                Ok(())
            },
        )
    })
    .map_err(std::io::Error::other)??;
    let (ids, shapes) = triangles
        .into_iter()
        .filter_map(|(id, triangles)| Some((id, ElementShape::new(triangles)?)))
        .unzip();
    Ok(ReadModel {
        ids,
        shapes,
        bounds,
        placement,
    })
}

fn clashes_between(
    first_side: ClashSide,
    second_side: ClashSide,
    is_one_model: bool,
    limits: &ClashLimits,
) -> Result<Vec<StoredClash>, String> {
    let unreadable = |error: IngestError| format!("the model could not be read: {error}");
    let first = read_model(&first_side).map_err(unreadable)?;
    let second = read_model(&second_side).map_err(unreadable)?;
    let reach = limits.clearance.map_or(0.0, |clearance| clearance.metres);
    if first.bounds.distance_to(&second.bounds) > reach {
        return Err(
            "the two models do not overlap in their files' coordinates, so nothing was compared"
                .to_string(),
        );
    }

    let frame = ModelFrame::at(first_side.origin);
    let mut listed_pairs = HashSet::new();
    let mut clashes = Vec::new();
    for pair in clashing_pairs(&first.shapes, &second.shapes, limits) {
        let first_id = &first.ids[pair.first];
        let second_id = &second.ids[pair.second];
        let is_repeated = is_one_model
            && (first_id == second_id || !listed_pairs.insert(unordered(first_id, second_id)));
        if is_repeated {
            continue;
        }
        if clashes.len() == MOST_CLASHES {
            return Err(format!(
                "the sets have more than {MOST_CLASHES} clashes, narrow them down"
            ));
        }
        let placed = match &first.placement {
            Some(placement) => placement
                .east_north_up_of(pair.clash.point)
                .map_err(unreadable)?,
            None => pair.clash.point,
        };
        clashes.push(StoredClash {
            first: first_side.elements[first_id].clone(),
            second: second_side.elements[second_id].clone(),
            kind: pair.clash.kind,
            metres: pair.clash.metres,
            position: frame.place(placed),
        });
    }
    Ok(clashes)
}

fn unordered<'a>(first_id: &'a str, second_id: &'a str) -> (&'a str, &'a str) {
    (first_id.min(second_id), first_id.max(second_id))
}

async fn list_clashes(
    State(state): State<Arc<AppState>>,
    RoutePath((id, test_id)): RoutePath<(String, String)>,
    reader: Result<ElementReader, StatusCode>,
) -> Result<Json<serde_json::Value>, IonError> {
    let asset = viewable_asset(&state, reader, &id).await?;
    let base_asset_id = base_of(&state, &asset).await?;
    let text: String = sqlx::query_scalar(
        "SELECT clashes FROM clash_runs WHERE base_asset_id = ? AND test_id = ? \
         AND first_asset_id = ? AND status = ?",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(asset.id.to_string())
    .bind(COMPLETE)
    .fetch_optional(&state.db.pool)
    .await
    .map_err(read_failure)?
    .ok_or_else(|| {
        element_error(
            StatusCode::NOT_FOUND,
            "CLASH_RUN_NOT_FOUND",
            format!("clash test {test_id} has no finished run on this version"),
        )
    })?;
    let clashes: Vec<StoredClash> = parsed(&text)?;
    let accepted: HashSet<(String, String)> = sqlx::query_as(
        "SELECT lower_element_id, higher_element_id FROM accepted_clashes \
         WHERE base_asset_id = ? AND test_id = ?",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .fetch_all(&state.db.pool)
    .await
    .map_err(read_failure)?
    .into_iter()
    .collect();
    let items: Vec<serde_json::Value> = clashes
        .into_iter()
        .map(|clash| {
            let (lower, higher) = unordered(&clash.first.id, &clash.second.id);
            let is_accepted = accepted.contains(&(lower.to_string(), higher.to_string()));
            let mut item = json!(clash);
            item["accepted"] = json!(is_accepted);
            item
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

async fn accept_clash(
    State(state): State<Arc<AppState>>,
    RoutePath((id, test_id, first_id, second_id)): RoutePath<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let base_asset_id = base_of(&state, &asset).await?;
    let (lower, higher) = unordered(&first_id, &second_id);
    let is_listed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM clash_runs r, json_each(r.clashes) c \
         WHERE r.base_asset_id = ?1 AND r.test_id = ?2 AND r.first_asset_id = ?3 \
         AND min(c.value ->> '$.first.id', c.value ->> '$.second.id') = ?4 \
         AND max(c.value ->> '$.first.id', c.value ->> '$.second.id') = ?5)",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(asset.id.to_string())
    .bind(lower)
    .bind(higher)
    .fetch_one(&state.db.pool)
    .await
    .map_err(read_failure)?;
    if !is_listed {
        return Err(no_clash(&first_id, &second_id));
    }
    sqlx::query(
        "INSERT OR IGNORE INTO accepted_clashes \
         (base_asset_id, test_id, lower_element_id, higher_element_id) VALUES (?, ?, ?, ?)",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(lower)
    .bind(higher)
    .execute(&state.db.pool)
    .await
    .map_err(write_failure)?;
    Ok(StatusCode::NO_CONTENT)
}

fn no_clash(first_id: &str, second_id: &str) -> IonError {
    element_error(
        StatusCode::NOT_FOUND,
        "CLASH_NOT_FOUND",
        format!("no such clash between {first_id} and {second_id}"),
    )
}

async fn reopen_clash(
    State(state): State<Arc<AppState>>,
    RoutePath((id, test_id, first_id, second_id)): RoutePath<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_modify_asset).await?;
    let base_asset_id = base_of(&state, &asset).await?;
    let (lower, higher) = unordered(&first_id, &second_id);
    let deleted = sqlx::query(
        "DELETE FROM accepted_clashes WHERE base_asset_id = ? AND test_id = ? \
         AND lower_element_id = ? AND higher_element_id = ?",
    )
    .bind(&base_asset_id)
    .bind(&test_id)
    .bind(lower)
    .bind(higher)
    .execute(&state.db.pool)
    .await
    .map_err(write_failure)?
    .rows_affected();
    if deleted == 0 {
        return Err(no_clash(&first_id, &second_id));
    }
    Ok(StatusCode::NO_CONTENT)
}
