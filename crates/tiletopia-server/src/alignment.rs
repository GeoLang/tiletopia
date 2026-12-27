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
use tiletopia_ingest::IngestError;
use tiletopia_ingest::ifc_reader::{first_mesh_batch, mapped_ifc};
use tiletopia_ingest::ifc_stations::named_stations;

use crate::dxf_export::{mesh_read_failure, mesh_source};
use crate::elements::{invalid_parameter, permitted_asset, server_failure};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::job_queue::map_conversion_of_unplaced_upload;
use crate::{AppState, may_view_asset};

pub fn alignment_routes() -> Router<Arc<AppState>> {
    Router::new().route("/v1/assets/{id}/alignments", get(get_alignments))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AlignmentsBody {
    length_unit_metres: f64,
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
    named_stations: Vec<NamedStationBody>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NamedStationBody {
    express_id: u32,
    name: Option<String>,
    distance: Option<f64>,
    value: Option<f64>,
    values_decrease: bool,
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
    .map_err(|error| mesh_read_failure(&id, "the alignments could not be read", error))?;
    Ok(Json(alignments))
}

pub(crate) fn placed_alignments(
    job: &crate::db::JobRecord,
) -> Result<AlignmentSamplingReport, IngestError> {
    let bytes = mapped_ifc(std::path::Path::new(&job.input_path))?;
    let mut report = sample_alignment_axes(&bytes, AlignmentSamplingOptions::default())
        .map_err(|error| IngestError::ParseError(error.to_string()))?;
    place_axes(job, &bytes, &mut report.axes, JOB_BUDGET_BYTES)?;
    Ok(report)
}

fn alignments_in_frame(job: &crate::db::JobRecord) -> Result<AlignmentsBody, IngestError> {
    let AlignmentSamplingReport {
        axes, diagnostics, ..
    } = placed_alignments(job)?;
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
    let mut named = named_stations(&mapped_ifc(std::path::Path::new(&job.input_path))?)?;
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
            named_stations: named
                .by_alignment
                .remove(&axis.express_id)
                .unwrap_or_default()
                .into_iter()
                .map(|station| NamedStationBody {
                    express_id: station.express_id,
                    name: station.name,
                    distance: station.distance_metres,
                    value: station.value_metres,
                    values_decrease: station.values_decrease,
                })
                .collect(),
        })
        .collect();
    Ok(AlignmentsBody {
        length_unit_metres: named.length_unit_metres,
        alignments,
        unreadable,
    })
}

fn place_axes(
    job: &crate::db::JobRecord,
    source: &[u8],
    axes: &mut [SampledAlignmentAxis],
    max_batch_bytes: u64,
) -> Result<(), IngestError> {
    let Some(placement) = map_conversion_of_unplaced_upload(&job.placement, source)? else {
        return Ok(());
    };
    if placement.flat_frame_places(&first_mesh_batch(source, max_batch_bytes)?)? {
        return Ok(());
    }
    for sample in axes.iter_mut().flat_map(|axis| &mut axis.samples) {
        let stepped: [f64; 3] =
            std::array::from_fn(|axis| sample.point[axis] + sample.tangent[axis] * 0.01);
        let point = placement.east_north_up_of(sample.point)?;
        let stepped = placement.east_north_up_of(stepped)?;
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
    use tiletopia_ingest::ifc_reader::map_conversion_placement;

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

    #[test]
    fn stations_turn_with_a_model_read_in_batches_and_stay_in_the_flat_frame_of_one_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("boxes.ifc");
        let source = crate::job_queue::tests::two_boxes_ifc(20.0);
        std::fs::write(&path, &source).unwrap();
        let mut placed_by_the_file = job(None, None);
        placed_by_the_file.input_path = path.to_string_lossy().into_owned();
        let batch_bytes = crate::dxf_export::tests::one_element_bytes(&placed_by_the_file);

        let mut one_read = vec![axis()];
        place_axes(
            &placed_by_the_file,
            source.as_bytes(),
            &mut one_read,
            u64::MAX,
        )
        .unwrap();
        assert_eq!(one_read[0].samples[0].point, [1.0, 2.0, 3.0]);

        let mut batches = vec![axis()];
        place_axes(
            &placed_by_the_file,
            source.as_bytes(),
            &mut batches,
            batch_bytes,
        )
        .unwrap();
        let expected = map_conversion_placement(source.as_bytes(), None)
            .unwrap()
            .expect("a map conversion")
            .east_north_up_of([1.0, 2.0, 3.0])
            .unwrap();
        assert_eq!(batches[0].samples[0].point, expected);
        assert!((expected[0] - 1.0).abs() > 0.1, "{expected:?}");
    }

    const BARE_IFC: &[u8] = b"ISO-10303-21;\nHEADER;\nFILE_SCHEMA(('IFC4X3'));\nENDSEC;\nDATA;\nENDSEC;\nEND-ISO-10303-21;\n";

    #[test]
    fn an_upload_that_placed_the_model_keeps_the_file_stations() {
        let mut axes = vec![axis()];
        place_axes(&job(Some(-71.0), Some(42.0)), b"", &mut axes, u64::MAX).unwrap();
        assert_eq!(axes[0].samples[0].point, [1.0, 2.0, 3.0]);
        assert_eq!(axes[0].samples[0].tangent, [1.0, 0.0, 0.0]);
    }

    #[test]
    fn a_file_with_no_map_conversion_keeps_the_file_stations() {
        let mut axes = vec![axis()];
        place_axes(&job(None, None), BARE_IFC, &mut axes, u64::MAX).unwrap();
        assert_eq!(axes[0].samples[0].point, [1.0, 2.0, 3.0]);
    }

    #[test]
    fn one_coordinate_is_not_an_upload_placement() {
        let mut axes = vec![axis()];
        place_axes(&job(Some(-71.0), None), BARE_IFC, &mut axes, u64::MAX).unwrap();
        assert_eq!(axes[0].samples[0].point, [1.0, 2.0, 3.0]);
        assert_eq!(axes[0].samples[0].tangent, [1.0, 0.0, 0.0]);
    }
}
