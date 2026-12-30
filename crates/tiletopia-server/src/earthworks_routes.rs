use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use axum::extract::{Path as RoutePath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::{Router, routing::get};
use serde::Deserialize;
use tiletopia_core::crs::SourcePoint;
use tiletopia_ingest::ifc_elements::ModelOrigin;
use tiletopia_ingest::ifc_reader::mapped_ifc;
use tiletopia_ingest::landxml_reader::{self, TIN_SURFACE_CLASS};
use tiletopia_ingest::{IngestError, MeshData};

use crate::alignment::placed_alignments;
use crate::asset_failure::AssetFailure;
use crate::converted_models::refuse_converted;
use crate::db::JobRecord;
use crate::dxf_export::{MeshSource, TilesetMeshes, mesh_source};
use crate::earthworks::{
    DesignSide, EarthworksAnswer, Interval, Intervals, Road, SurfaceCells, Triangle,
    cut_and_fill_image, earthworks_of,
};
use crate::element_query::{ElementFilter, RootCondition, RootField, parse_filter};
use crate::element_snap::ModelFrame;
use crate::element_store::{GeographicPoint, model_origin, shaped_elements};
use crate::elements::{
    element_error, invalid_parameter, open_store_of_asset, permitted_asset, run_past_disconnect,
    server_failure, store_error,
};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::ion_compat::IonError;
use crate::job_queue::{job_with_input_in_asset_dir, source_points_of_ifc};
use crate::landxml_placement::{self, is_landxml};
use crate::scratch_files::UploadDir;
use crate::source_options::SourceOptions;
use crate::terrain_earthworks::{Survey, earthworks_between, square_metres_not_covered};
use crate::terrain_mosaic::{MergedDems, bounds_around};
use crate::vertical_crs_warning::{HeightSource, VerticalCrs, vertical_crs_warning};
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

fn refuse_global_terrain(state: &AppState, id: &str) -> Result<(), IonError> {
    if state.global_terrain.is_named_by_ion_id(id) {
        return Err(invalid_parameter(format!(
            "terrain {id} is the global terrain, whose cells of 30 metres are too coarse for volumes: upload a survey of the site"
        )));
    }
    Ok(())
}

async fn survey(state: &AppState, asset: &Asset, terrain: &str) -> Result<Survey, IonError> {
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

enum Design {
    ModelElements {
        elements: ChosenElements,
        side: DesignSide,
    },
    Tin(ChosenElements),
    Terrain(Survey),
}

enum Ground {
    Tin(ChosenElements),
    Terrain(Survey),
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

struct ChosenTriangles {
    triangles: Vec<Triangle>,
    vertical_crs: Option<VerticalCrs>,
}

fn vertical_crs_of(
    source_point: Option<&SourcePoint>,
    source: HeightSource,
) -> Option<VerticalCrs> {
    VerticalCrs::of_model(source_point, source).unwrap_or_else(|error| {
        tracing::warn!("no check for a vertical CRS could be made: {error}");
        None
    })
}

fn triangles_of(elements: &ChosenElements) -> Result<ChosenTriangles, IngestError> {
    let mut triangles: Vec<Triangle> = Vec::new();
    let mut add_chosen = |batch: &[MeshData]| {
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
    };
    let MeshSource { job, extension, .. } = &elements.source;
    let input_path = Path::new(&job.input_path);
    let vertical_crs = if is_landxml(extension) {
        let mut land_xml = landxml_reader::read(input_path, JOB_BUDGET_BYTES)?;
        let placement = landxml_placement::place(&mut land_xml, &job.placement)?;
        add_chosen(&land_xml.surfaces)?;
        vertical_crs_of(placement.source_point.as_ref(), HeightSource::LandXml)
    } else {
        TilesetMeshes::open(job, extension, JOB_BUDGET_BYTES)?.for_each_batch(add_chosen)?;
        let source_points = source_points_of_ifc(&job.placement, &mapped_ifc(input_path)?)?;
        vertical_crs_of(source_points.first(), HeightSource::Ifc)
    };
    Ok(ChosenTriangles {
        triangles,
        vertical_crs,
    })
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

fn triangles_in(
    frame: &ModelFrame,
    elements: &ChosenElements,
) -> Result<ChosenTriangles, IngestError> {
    let frame_of_elements = ModelFrame::at(elements.origin);
    let mut found = triangles_of(elements)?;
    for corner in found.triangles.iter_mut().flatten() {
        *corner = frame.local_of_ecef(frame_of_elements.ecef_of(*corner));
    }
    Ok(found)
}

struct ShapedSurface {
    frame: ModelFrame,
    triangles: Vec<Triangle>,
    cells: SurfaceCells,
    places: Vec<[f64; 2]>,
    heights: Vec<f64>,
    vertical_crs: Option<VerticalCrs>,
}

impl ShapedSurface {
    fn of(elements: &ChosenElements, side: DesignSide) -> Result<Self, Failure> {
        let ChosenTriangles {
            triangles,
            vertical_crs,
        } = triangles_of(elements)?;
        let cells = SurfaceCells::of(&triangles, side);
        let frame = ModelFrame::at(elements.origin);
        let (places, heights): (Vec<[f64; 2]>, Vec<f64>) = cells
            .points()
            .map(|point| {
                let placed = frame.place(point);
                ([placed.longitude, placed.latitude], placed.height)
            })
            .unzip();
        if places.is_empty() {
            return Err(Failure::Refused(
                "the design or the ground has no surface seen from above".to_string(),
            ));
        }
        Ok(Self {
            frame,
            triangles,
            cells,
            places,
            heights,
            vertical_crs,
        })
    }

    fn metres_above_terrain(
        &self,
        dems: &MergedDems<'_>,
    ) -> Result<Vec<Option<f64>>, AssetFailure> {
        let ground = dems.measured_elevations(&self.places)?;
        Ok((self.heights.iter().zip(ground))
            .map(|(height, ground)| Some(height - ground?))
            .collect())
    }

    fn square_metres_of_terrain_around(&self, dems: &MergedDems<'_>) -> Result<f64, AssetFailure> {
        let bounds = bounds_around(
            (self.places.iter())
                .map(|&[longitude, latitude]| [longitude, latitude, longitude, latitude]),
        );
        square_metres_not_covered(dems, bounds, |[longitude, latitude], height| {
            let [x, y, _] = self.frame.local(&GeographicPoint {
                longitude,
                latitude,
                height,
            });
            self.cells.covers(x, y)
        })
    }

    fn square_metres_of_tin_around(&self, tin: &[Triangle]) -> f64 {
        let cells = SurfaceCells::of(tin, DesignSide::Top);
        let above = cells.metres_above(&self.triangles);
        earthworks_of(&cells, &above, None)
            .total
            .square_metres_without_ground
    }

    fn answer(
        &self,
        design_above_ground: &[Option<f64>],
        along: Option<Intervals<'_>>,
    ) -> Result<EarthworksAnswer, Failure> {
        if design_above_ground.iter().all(Option::is_none) {
            return Err(no_ground());
        }
        Ok(EarthworksAnswer {
            earthworks: earthworks_of(&self.cells, design_above_ground, along),
            ground_square_metres_without_design: None,
            vertical_crs_warning: None,
            image: cut_and_fill_image(&self.places, design_above_ground, self.cells.cell_metres),
        })
    }
}

fn no_ground() -> Failure {
    Failure::Refused("there is no ground under the design surface".to_string())
}

fn measured(
    design: &Design,
    ground: &Ground,
    asked: Option<IntervalsAsked>,
    scratch: &Path,
) -> Result<EarthworksAnswer, Failure> {
    match (design, ground) {
        (Design::ModelElements { elements, side }, ground) => {
            let road = asked
                .map(|asked| road_of(&elements.source.job, asked))
                .transpose()?;
            let along = road.as_ref().zip(asked).map(|(road, asked)| Intervals {
                road,
                metres: asked.metres,
            });
            let design = ShapedSurface::of(elements, *side)?;
            let (above_ground, ground_vertical_crs) = match ground {
                Ground::Tin(tin) => {
                    let ground = triangles_in(&design.frame, tin)?;
                    let above_ground = design.cells.metres_above(&ground.triangles);
                    (above_ground, ground.vertical_crs)
                }
                Ground::Terrain(survey) => {
                    let ground = survey.dems(scratch)?;
                    (
                        design.metres_above_terrain(&ground)?,
                        Some(ground.vertical_crs()?),
                    )
                }
            };
            Ok(EarthworksAnswer {
                vertical_crs_warning: vertical_crs_warning(
                    design.vertical_crs.as_ref(),
                    ground_vertical_crs.as_ref(),
                ),
                ..design.answer(&above_ground, along)?
            })
        }
        (Design::Tin(design), Ground::Tin(ground)) => {
            let design = ShapedSurface::of(design, DesignSide::Top)?;
            let ground = triangles_in(&design.frame, ground)?;
            let answer = design.answer(&design.cells.metres_above(&ground.triangles), None)?;
            Ok(EarthworksAnswer {
                vertical_crs_warning: vertical_crs_warning(
                    design.vertical_crs.as_ref(),
                    ground.vertical_crs.as_ref(),
                ),
                ground_square_metres_without_design: Some(
                    design.square_metres_of_tin_around(&ground.triangles),
                ),
                ..answer
            })
        }
        (Design::Tin(design), Ground::Terrain(ground)) => {
            let design = ShapedSurface::of(design, DesignSide::Top)?;
            let ground = ground.dems(scratch)?;
            let answer = design.answer(&design.metres_above_terrain(&ground)?, None)?;
            Ok(EarthworksAnswer {
                vertical_crs_warning: vertical_crs_warning(
                    design.vertical_crs.as_ref(),
                    Some(&ground.vertical_crs()?),
                ),
                ground_square_metres_without_design: Some(
                    design.square_metres_of_terrain_around(&ground)?,
                ),
                ..answer
            })
        }
        (Design::Terrain(design), Ground::Tin(ground)) => {
            let ground = ShapedSurface::of(ground, DesignSide::Top)?;
            let design = design.dems(scratch)?;
            let design_above_ground: Vec<Option<f64>> = ground
                .metres_above_terrain(&design)?
                .into_iter()
                .map(|ground_above_design| Some(-ground_above_design?))
                .collect();
            let mut answer = ground.answer(&design_above_ground, None)?;
            let without_other = &mut answer.earthworks.total.square_metres_without_ground;
            let ground_without_design = std::mem::replace(
                without_other,
                ground.square_metres_of_terrain_around(&design)?,
            );
            answer.ground_square_metres_without_design = Some(ground_without_design);
            answer.vertical_crs_warning =
                vertical_crs_warning(Some(&design.vertical_crs()?), ground.vertical_crs.as_ref());
            Ok(answer)
        }
        (Design::Terrain(design), Ground::Terrain(ground)) => {
            let design = design.dems(&scratch.join("design"))?;
            let ground = ground.dems(&scratch.join("ground"))?;
            earthworks_between(&design, &ground)?.ok_or_else(no_ground)
        }
    }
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
    if asset.asset_type == AssetType::Terrain {
        if parameters.filter.is_some() || parameters.side.is_some() || parameters.surface.is_some()
        {
            return Err(invalid_parameter(
                "the whole terrain is the design, so filter, side and surface are not sent with it",
            ));
        }
        return survey(state, asset, id).await.map(Design::Terrain);
    }
    if let Some(surface) = &parameters.surface {
        if parameters.filter.is_some() || parameters.side.is_some() {
            return Err(invalid_parameter(
                "surface is the whole design, so filter and side are not sent with it",
            ));
        }
        return chosen_surface(state, asset, id, surface)
            .await
            .map(Design::Tin);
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
    Ok(Design::ModelElements { elements, side })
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
        (Some(terrain), None, None) => {
            refuse_global_terrain(state, terrain)?;
            let (asset, _) = permitted_asset(state, headers, terrain, may_view_asset).await?;
            survey(state, &asset, terrain).await.map(Ground::Terrain)
        }
        (None, Some(ground), Some(surface)) => {
            let (asset, _) = permitted_asset(state, headers, ground, may_view_asset).await?;
            chosen_surface(state, &asset, ground, surface)
                .await
                .map(Ground::Tin)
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
) -> Result<EarthworksAnswer, IonError> {
    refuse_global_terrain(state, id)?;
    let (asset, _) = permitted_asset(state, headers, id, may_view_asset).await?;
    refuse_converted(&asset, "earthworks volumes are not computed from it")?;
    let asked = intervals_asked(&parameters)?;
    let design = design_asked(state, &asset, id, &parameters).await?;
    let ground = ground_asked(state, headers, &parameters).await?;
    let is_ifc = matches!(&design, Design::ModelElements { elements, .. } if elements.source.extension == "ifc");
    if asked.is_some() && !is_ifc {
        return Err(invalid_parameter(format!(
            "asset {id} is no IFC, and alignments are not read from other files, so alignment and interval do not apply"
        )));
    }

    let scratch = UploadDir::new(&state.data_dir)
        .await
        .map_err(|error| server_failure("a scratch directory could not be made", error))?;
    let build_slot = state.build_slots.take().await;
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
        Failure::Terrain(AssetFailure::Server(reason) | AssetFailure::StorageFull(reason)) => {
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
) -> Result<Json<EarthworksAnswer>, IonError> {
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
