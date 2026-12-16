use std::sync::Arc;

use axum::{
    Router,
    extract::{Path as RoutePath, State},
    http::HeaderMap,
    response::Json,
    routing::get,
};
use ifc_lite_geometry::{
    AlignmentSamplingOptions, AlignmentSamplingReport, SampledAlignmentAxis, sample_alignment_axes,
};
use serde::Serialize;
use tiletopia_ingest::ifc_reader::{map_conversion_placement, mapped_ifc};

use crate::dxf_export::mesh_source;
use crate::elements::{invalid_parameter, permitted_asset, server_failure};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::{AppState, may_view_asset};

pub fn alignment_routes() -> Router<Arc<AppState>> {
    Router::new().route("/v1/assets/{id}/alignments", get(get_alignments))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlignmentsBody {
    alignments: Vec<AlignmentBody>,
    unreadable: Vec<UnreadableAlignmentBody>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlignmentBody {
    express_id: u32,
    name: Option<String>,
    length: f64,
    stations: Vec<StationBody>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StationBody {
    distance: f64,
    position: [f64; 3],
    tangent: [f64; 3],
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UnreadableAlignmentBody {
    express_id: Option<u32>,
    reason: String,
}

async fn get_alignments(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<String>,
    headers: HeaderMap,
) -> Result<Json<AlignmentsBody>, crate::ion_compat::IonError> {
    let (asset, _) = permitted_asset(&state, &headers, &id, may_view_asset).await?;
    let source = mesh_source(&state, &asset, &id).await?;
    if source.extension != "ifc" {
        return Err(invalid_parameter(format!(
            "asset {id}'s source is a .{}, which has no alignments",
            source.extension
        )));
    }
    let job = source.job;
    let build_slot = state.elevation_store.build_slot().await;
    let alignments = tokio::task::spawn_blocking(move || {
        let _build_slot = build_slot;
        // ifc-lite-geometry recurses on nested placements, and a stack overflow aborts the server
        ifc_lite_processing::run_on_geometry_pool(|| alignments_in_frame(&job))
    })
    .await
    .map_err(|error| server_failure("the alignments could not be read", error))?
    .map_err(|error| server_failure("the geometry threads could not be started", error))?
    .map_err(|reason| server_failure("the alignments could not be read", reason))?;
    Ok(Json(alignments))
}

fn alignments_in_frame(job: &crate::db::JobRecord) -> Result<AlignmentsBody, String> {
    let path = std::path::Path::new(&job.input_path);
    let bytes = mapped_ifc(path).map_err(|error| error.to_string())?;
    let AlignmentSamplingReport {
        mut axes,
        diagnostics,
        ..
    } = sample_alignment_axes(&bytes, AlignmentSamplingOptions::default())
        .map_err(|error| error.to_string())?;
    place_axes(job, &bytes, &mut axes)?;
    // ifc-lite also reports the axes it samples coarsely or approximately
    let unreadable = diagnostics
        .into_iter()
        .filter(|diagnostic| {
            axes.iter()
                .all(|axis| Some(axis.express_id) != diagnostic.express_id)
        })
        .map(|diagnostic| UnreadableAlignmentBody {
            express_id: diagnostic.express_id,
            reason: diagnostic.message,
        })
        .collect();
    let alignments = axes
        .into_iter()
        .map(|axis| AlignmentBody {
            express_id: axis.express_id,
            name: axis.Name,
            length: axis.geometric_horizontal_length_m,
            stations: axis
                .samples
                .into_iter()
                .map(|sample| StationBody {
                    distance: sample.geometric_horizontal_distance_m,
                    position: sample.point,
                    tangent: sample.tangent,
                })
                .collect(),
        })
        .collect();
    Ok(AlignmentsBody {
        alignments,
        unreadable,
    })
}

fn place_axes(
    job: &crate::db::JobRecord,
    source: &[u8],
    axes: &mut [SampledAlignmentAxis],
) -> Result<(), String> {
    let upload_places = job.placement.longitude.is_some() && job.placement.latitude.is_some();
    if upload_places {
        return Ok(());
    }
    let Some(placement) = map_conversion_placement(source).map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    let path = std::path::Path::new(&job.input_path);
    let meshes =
        tiletopia_ingest::read_mesh(path, JOB_BUDGET_BYTES).map_err(|error| error.to_string())?;
    if placement
        .flat_frame_is_within_tolerance(&meshes)
        .map_err(|error| error.to_string())?
    {
        return Ok(());
    }
    for sample in axes.iter_mut().flat_map(|axis| &mut axis.samples) {
        let stepped: [f64; 3] =
            std::array::from_fn(|axis| sample.point[axis] + sample.tangent[axis] * 0.01);
        let point = placement
            .east_north_up_of(sample.point)
            .map_err(|error| error.to_string())?;
        let stepped = placement
            .east_north_up_of(stepped)
            .map_err(|error| error.to_string())?;
        let delta: [f64; 3] = std::array::from_fn(|axis| stepped[axis] - point[axis]);
        let span = delta.iter().map(|axis| axis * axis).sum::<f64>().sqrt();
        sample.point = point;
        if span > 1.0e-9 {
            sample.tangent = std::array::from_fn(|axis| delta[axis] / span);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::place_axes;
    use crate::db::{JobRecord, JobStatus, ModelPlacement};
    use ifc_lite_geometry::{AlignmentSample, SampledAlignmentAxis};

    fn job(longitude: Option<f64>, latitude: Option<f64>) -> JobRecord {
        JobRecord {
            id: uuid::Uuid::nil(),
            asset_id: uuid::Uuid::nil(),
            status: JobStatus::Done,
            progress: 1.0,
            input_path: String::new(),
            output_format: "3dtiles".to_string(),
            created_at: jiff::Timestamp::now(),
            started_at: None,
            completed_at: None,
            error: None,
            points_processed: 0,
            tiles_written: 0,
            placement: ModelPlacement {
                longitude,
                latitude,
                ..ModelPlacement::default()
            },
            mesh_compression: Default::default(),
            texture_compression: Default::default(),
            photogrammetry_preset: Default::default(),
        }
    }

    fn axis() -> SampledAlignmentAxis {
        SampledAlignmentAxis {
            express_id: 1,
            GlobalId: None,
            Name: None,
            geometric_horizontal_length_m: 1.0,
            samples: vec![AlignmentSample {
                geometric_horizontal_distance_m: 0.0,
                point: [1.0, 2.0, 3.0],
                tangent: [1.0, 0.0, 0.0],
            }],
        }
    }

    const BARE_IFC: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_SCHEMA(('IFC4X3'));\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";

    #[test]
    fn an_upload_that_placed_the_model_keeps_the_file_stations() {
        let mut axes = vec![axis()];
        place_axes(&job(Some(-71.0), Some(42.0)), b"", &mut axes).unwrap();
        assert_eq!(axes[0].samples[0].point, [1.0, 2.0, 3.0]);
        assert_eq!(axes[0].samples[0].tangent, [1.0, 0.0, 0.0]);
    }

    #[test]
    fn a_file_with_no_map_conversion_keeps_the_file_stations() {
        let mut axes = vec![axis()];
        place_axes(&job(None, None), BARE_IFC, &mut axes).unwrap();
        assert_eq!(axes[0].samples[0].point, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn one_coordinate_is_not_an_upload_placement() {
        let mut axes = vec![axis()];
        place_axes(&job(Some(-71.0), None), BARE_IFC, &mut axes).unwrap();
        assert_eq!(axes[0].samples[0].point, [1.0, 2.0, 3.0]);
        assert_eq!(axes[0].samples[0].tangent, [1.0, 0.0, 0.0]);
    }
}
