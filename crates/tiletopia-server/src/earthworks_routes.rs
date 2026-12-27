use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use axum::extract::{Path as RoutePath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::{Router, routing::get};
use serde::{Deserialize, Serialize};
use tiletopia_ingest::IngestError;
use tiletopia_ingest::ifc_elements::ModelOrigin;
use tiletopia_ingest::landxml_reader::TIN_SURFACE_CLASS;

use crate::alignment::placed_alignments;
use crate::asset_failure::AssetFailure;
use crate::base_terrain::TerrainAccess;
use crate::db::JobRecord;
use crate::dxf_export::{MeshSource, TilesetMeshes, mesh_source};
use crate::earthworks::{
    CutAndFillImage, DesignCells, DesignSide, Earthworks, Interval, Intervals, Road, Triangle,
    cut_and_fill_image, earthworks_of,
};
use crate::element_query::{ElementFilter, RootCondition, RootField, parse_filter};
use crate::element_snap::ModelFrame;
use crate::element_store::{model_origin, shaped_elements};
use crate::elements::{
    element_error, invalid_parameter, open_store_of_asset, permitted_asset, run_past_disconnect,
    server_failure, store_error,
};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::ion_compat::IonError;
use crate::job_queue::{job_with_input_in_asset_dir, main_files};
use crate::raster_files::readable_dems;
use crate::revit::refuse_converted;
use crate::scratch_files::UploadDir;
use crate::source_options::SourceOptions;
use crate::terrain_mosaic::{DemMeaning, MergedDems};
use crate::{AppState, Asset, AssetStatus, AssetType, may_view_asset};

pub fn earthworks_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/assets/{id}/earthworks", get(earthworks))
        .route("/v1/assets/{id}/earthworks.csv", get(earthworks_csv))
}

#[derive(Debug, Deserialize)]
struct EarthworksParameters {
    filter: Option<String>,
    side: Option<DesignSide>,
    surface: Option<String>,
    terrain: Option<String>,
    ground: Option<String>,
    #[serde(rename = "groundSurface")]
    ground_surface: Option<String>,
    alignment: Option<u32>,
    interval: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
struct IntervalsAsked {
    alignment: u32,
    metres: f64,
}

fn intervals_asked(parameters: &EarthworksParameters) -> Result<Option<IntervalsAsked>, IonError> {
    match (parameters.alignment, parameters.interval) {
        (None, None) => Ok(None),
        (Some(alignment), Some(metres)) if metres.is_finite() && metres >= 1.0 => {
            Ok(Some(IntervalsAsked { alignment, metres }))
        }
        (Some(_), Some(metres)) => Err(invalid_parameter(format!(
            "interval {metres} is not a length of 1 metre or more"
        ))),
        _ => Err(invalid_parameter(
            "alignment and interval are given together",
        )),
    }
}

struct Survey {
    job: JobRecord,
    options: SourceOptions,
    access: TerrainAccess,
}

async fn survey(state: &AppState, headers: &HeaderMap, terrain: &str) -> Result<Survey, IonError> {
    if state.global_terrain.is_named_by_ion_id(terrain) {
        return Err(invalid_parameter(
            "terrain is the global terrain, whose cells of 30 metres are too coarse for volumes: upload a survey of the site",
        ));
    }
    let (asset, _) = permitted_asset(state, headers, terrain, may_view_asset).await?;
    if asset.asset_type != AssetType::Terrain {
        return Err(invalid_parameter(format!("asset {terrain} is no terrain")));
    }
    if !matches!(asset.status, AssetStatus::Ready) {
        return Err(element_error(
            StatusCode::CONFLICT,
            "ASSET_NOT_READY",
            format!("asset {terrain} has status {:?}", asset.status),
        ));
    }
    let job = state
        .db
        .list_jobs_for_asset(asset.id)
        .await
        .map_err(|error| server_failure("the terrain's tiling job could not be read", error))?
        .into_iter()
        .next()
        .ok_or_else(|| invalid_parameter(format!("terrain {terrain} has no source file")))?;
    let job = job_with_input_in_asset_dir(&job, &state.data_dir.join(asset.id.to_string()));
    // the base terrain fills the ground the survey does not cover
    let options = SourceOptions {
        base_terrain: None,
        ..job.placement.source_options.clone()
    };
    let access = state
        .terrain_access(&options)
        .await
        .map_err(|error| server_failure("the terrain could not be read", error))?;
    Ok(Survey {
        job,
        options,
        access,
    })
}

struct ChosenElements {
    source: MeshSource,
    ids: HashSet<String>,
    origin: ModelOrigin,
}

struct Design {
    elements: ChosenElements,
    side: DesignSide,
}

enum Ground {
    Terrain(Survey),
    Surface(ChosenElements),
}

enum Failure {
    Model(IngestError),
    Terrain(AssetFailure),
    Refused(String),
}

impl From<IngestError> for Failure {
    fn from(error: IngestError) -> Self {
        Self::Model(error)
    }
}

impl From<AssetFailure> for Failure {
    fn from(error: AssetFailure) -> Self {
        Self::Terrain(error)
    }
}

const MOST_TRIANGLES: usize = JOB_BUDGET_BYTES as usize / 2 / std::mem::size_of::<Triangle>();

fn triangles_of(elements: &ChosenElements) -> Result<Vec<Triangle>, IngestError> {
    let mut triangles: Vec<Triangle> = Vec::new();
    TilesetMeshes::open(
        &elements.source.job,
        &elements.source.extension,
        JOB_BUDGET_BYTES,
    )?
    .for_each_batch(|batch| {
        let chosen = batch
            .iter()
            .filter(|mesh| (mesh.asset_id.as_ref()).is_some_and(|id| elements.ids.contains(id)));
        for mesh in chosen {
            triangles.extend(
                (mesh.indices.as_chunks::<3>().0.iter())
                    .map(|corners| corners.map(|index| mesh.positions[index as usize])),
            );
        }
        if triangles.len() > MOST_TRIANGLES {
            return Err(IngestError::TooLarge(format!(
                "the design or the ground has more than {MOST_TRIANGLES} triangles"
            )));
        }
        Ok(())
    })?;
    Ok(triangles)
}

const MOST_INTERVALS: f64 = 10_000.0;

fn road_of(job: &JobRecord, asked: IntervalsAsked) -> Result<Road, Failure> {
    // ifc-lite-geometry recurses on nested placements, and a stack overflow aborts the server
    let axes = ifc_lite_processing::run_on_geometry_pool(|| placed_alignments(job))
        .map_err(|error| IngestError::Io(std::io::Error::other(error)))??
        .axes;
    let axis = axes
        .into_iter()
        .find(|axis| axis.express_id == asked.alignment)
        .ok_or_else(|| {
            Failure::Refused(format!(
                "the model has no alignment {} with a curve",
                asked.alignment
            ))
        })?;
    let plan: Vec<[f64; 2]> = (axis.samples.iter())
        .map(|sample| [sample.point[0], sample.point[1]])
        .collect();
    let distances = (axis.samples.iter())
        .map(|sample| sample.geometric_horizontal_distance_m)
        .collect();
    let road = Road::new(&plan, distances)
        .ok_or_else(|| Failure::Refused(format!("alignment {} has no length", asked.alignment)))?;
    if road.length() / asked.metres > MOST_INTERVALS {
        return Err(Failure::Refused(format!(
            "an interval of {} metres cuts the alignment into more than {MOST_INTERVALS} parts",
            asked.metres
        )));
    }
    Ok(road)
}

#[derive(Serialize)]
struct EarthworksBody {
    #[serde(flatten)]
    earthworks: Earthworks,
    image: CutAndFillImage,
}

fn metres_above_terrain(
    survey: &Survey,
    places: &[[f64; 2]],
    heights: &[f64],
    scratch: &Path,
) -> Result<Vec<Option<f64>>, AssetFailure> {
    let files = readable_dems(
        main_files(Path::new(&survey.job.input_path))?,
        scratch,
        JOB_BUDGET_BYTES,
    )?;
    let meaning = DemMeaning::of(&survey.options, &survey.access)?;
    let crs = survey.job.placement.crs.as_deref();
    let ground = MergedDems::open(&files, crs, meaning, JOB_BUDGET_BYTES)?.elevations(places)?;
    Ok((heights.iter().zip(ground))
        .map(|(height, ground)| Some(height - ground?))
        .collect())
}

fn ground_triangles_in(
    design_frame: &ModelFrame,
    ground: &ChosenElements,
) -> Result<Vec<Triangle>, IngestError> {
    let ground_frame = ModelFrame::at(ground.origin);
    let mut triangles = triangles_of(ground)?;
    for corner in triangles.iter_mut().flatten() {
        *corner = design_frame.local_of_ecef(ground_frame.ecef_of(*corner));
    }
    Ok(triangles)
}

fn measured(
    design: &Design,
    ground: &Ground,
    asked: Option<IntervalsAsked>,
    scratch: &Path,
) -> Result<EarthworksBody, Failure> {
    let road = asked
        .map(|asked| road_of(&design.elements.source.job, asked))
        .transpose()?;
    let cells = DesignCells::of(&triangles_of(&design.elements)?, design.side);
    let frame = ModelFrame::at(design.elements.origin);
    let (places, design_heights): (Vec<[f64; 2]>, Vec<f64>) = cells
        .points()
        .map(|point| {
            let placed = frame.place(point);
            ([placed.longitude, placed.latitude], placed.height)
        })
        .unzip();
    if places.is_empty() {
        return Err(Failure::Refused(
            "the design has no surface seen from above".to_string(),
        ));
    }

    let above_ground = match ground {
        Ground::Terrain(survey) => metres_above_terrain(survey, &places, &design_heights, scratch)?,
        Ground::Surface(elements) => cells.metres_above(&ground_triangles_in(&frame, elements)?),
    };
    if above_ground.iter().all(Option::is_none) {
        return Err(Failure::Refused(
            "there is no ground under the design surface".to_string(),
        ));
    }
    let along = road.as_ref().zip(asked).map(|(road, asked)| Intervals {
        road,
        metres: asked.metres,
    });
    Ok(EarthworksBody {
        earthworks: earthworks_of(&cells, &above_ground, along),
        image: cut_and_fill_image(&places, &above_ground, cells.cell_metres),
    })
}

async fn chosen_elements(
    state: &AppState,
    asset: &Asset,
    id: &str,
    filter: ElementFilter,
) -> Result<ChosenElements, IonError> {
    let source = mesh_source(state, asset, id).await?;
    let store = open_store_of_asset(state, asset, id).await?;
    let (elements, origin) = run_past_disconnect(store, move |mut connection| async move {
        let elements = shaped_elements(&mut connection, Some(&filter))
            .await
            .map_err(store_error)?;
        let origin = model_origin(&mut connection).await.map_err(store_error)?;
        Ok((elements, origin))
    })
    .await?;
    Ok(ChosenElements {
        source,
        ids: elements.into_iter().map(|element| element.id).collect(),
        origin,
    })
}

async fn chosen_surface(
    state: &AppState,
    asset: &Asset,
    id: &str,
    surface: &str,
) -> Result<ChosenElements, IonError> {
    let equals = |field, text: &str| ElementFilter::Root {
        field,
        condition: RootCondition::Equal(text.to_string()),
    };
    let filter = ElementFilter::All(vec![
        equals(RootField::ClassFullName, TIN_SURFACE_CLASS),
        equals(RootField::Id, surface),
    ]);
    let chosen = chosen_elements(state, asset, id, filter).await?;
    if chosen.ids.is_empty() {
        return Err(invalid_parameter(format!(
            "asset {id} has no LandXML surface {surface:?}"
        )));
    }
    Ok(chosen)
}

async fn design_asked(
    state: &AppState,
    asset: &Asset,
    id: &str,
    parameters: &EarthworksParameters,
) -> Result<Design, IonError> {
    if let Some(surface) = &parameters.surface {
        if parameters.filter.is_some() || parameters.side.is_some() {
            return Err(invalid_parameter(
                "surface is the whole design, so filter and side are not sent with it",
            ));
        }
        return Ok(Design {
            elements: chosen_surface(state, asset, id, surface).await?,
            side: DesignSide::Top,
        });
    }
    let side = (parameters.side)
        .ok_or_else(|| invalid_parameter("side is required, one of top or bottom"))?;
    let filter = (parameters.filter.as_deref()).ok_or_else(|| {
        invalid_parameter(
            "filter or surface is required, the elements or the surface of the design",
        )
    })?;
    let filter = parse_filter(filter)
        .map_err(|message| element_error(StatusCode::BAD_REQUEST, "INVALID_FILTER", message))?;
    let elements = chosen_elements(state, asset, id, filter).await?;
    if elements.ids.is_empty() {
        return Err(invalid_parameter(
            "the filter matches no element with a shape",
        ));
    }
    Ok(Design { elements, side })
}

async fn ground_asked(
    state: &AppState,
    headers: &HeaderMap,
    parameters: &EarthworksParameters,
) -> Result<Ground, IonError> {
    match (
        &parameters.terrain,
        &parameters.ground,
        &parameters.ground_surface,
    ) {
        (Some(terrain), None, None) => survey(state, headers, terrain).await.map(Ground::Terrain),
        (None, Some(ground), Some(surface)) => {
            let (asset, _) = permitted_asset(state, headers, ground, may_view_asset).await?;
            chosen_surface(state, &asset, ground, surface)
                .await
                .map(Ground::Surface)
        }
        _ => Err(invalid_parameter(
            "the ground is required, either terrain, the id of a terrain asset, or both ground, \
             the id of a LandXML asset, and groundSurface, the id of one of its surfaces",
        )),
    }
}

async fn earthworks_from(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    parameters: EarthworksParameters,
) -> Result<EarthworksBody, IonError> {
    let (asset, _) = permitted_asset(state, headers, id, may_view_asset).await?;
    refuse_converted(&asset, "earthworks volumes are not computed from it")?;
    let asked = intervals_asked(&parameters)?;
    let design = design_asked(state, &asset, id, &parameters).await?;
    let ground = ground_asked(state, headers, &parameters).await?;
    if asked.is_some() && design.elements.source.extension != "ifc" {
        return Err(invalid_parameter(format!(
            "asset {id}'s source is a .{}, whose alignments are not read, so alignment and interval do not apply",
            design.elements.source.extension
        )));
    }

    let scratch = UploadDir::new(&state.data_dir)
        .await
        .map_err(|error| server_failure("a scratch directory could not be made", error))?;
    let build_slot = state.elevation_store.build_slot().await;
    tokio::task::spawn_blocking(move || {
        let _build_slot = build_slot;
        measured(&design, &ground, asked, scratch.path())
    })
    .await
    .map_err(|error| server_failure("the earthworks could not be computed", error))?
    .map_err(|failure| match failure {
        Failure::Refused(reason) => invalid_parameter(reason),
        Failure::Model(error) => {
            crate::dxf_export::mesh_read_failure(id, "the surfaces could not be read", error)
        }
        Failure::Terrain(AssetFailure::UploadedData(reason)) => element_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "TERRAIN_NOT_READABLE",
            reason,
        ),
        Failure::Terrain(AssetFailure::Server(reason)) => {
            server_failure("the terrain could not be read", reason)
        }
        Failure::Terrain(AssetFailure::Cancelled) => {
            server_failure("the terrain could not be read", "cancelled")
        }
    })
}

async fn earthworks(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    Query(parameters): Query<EarthworksParameters>,
) -> Result<Json<EarthworksBody>, IonError> {
    earthworks_from(&state, &headers, &id, parameters)
        .await
        .map(Json)
}

const CSV_HEADER: &str = "from_m,to_m,cut_m3,fill_m3,net_m3,area_m2,area_without_ground_m2\r\n";

async fn earthworks_csv(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
    Query(parameters): Query<EarthworksParameters>,
) -> Result<Response, IonError> {
    if parameters.alignment.is_none() {
        return Err(invalid_parameter(
            "the CSV has a row per interval, so it needs alignment and interval",
        ));
    }
    let found = earthworks_from(&state, &headers, &id, parameters).await?;
    let mut csv = CSV_HEADER.to_string();
    for Interval { from, to, volumes } in &found.earthworks.intervals {
        csv.push_str(&format!(
            "{from},{to},{},{},{},{},{}\r\n",
            volumes.cut_cubic_metres,
            volumes.fill_cubic_metres,
            volumes.net_cubic_metres,
            volumes.square_metres,
            volumes.square_metres_without_ground
        ));
    }
    Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], csv).into_response())
}
