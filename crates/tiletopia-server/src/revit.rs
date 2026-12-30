use std::io::Write;
use std::ops::RangeInclusive;
use std::path::Path;

use rvt::RevitFile;
use rvt::control::{CancelToken, WalkerControl};
use rvt::ifc::element_diff::FILE_LOCATION_PROPERTIES;
use rvt::ifc::entities::IfcEntity;
use rvt::ifc::step_writer::{StepOptions, write_step_to};
use rvt::ifc::{ExportOptions, run_export_with_limits_and_control};
use rvt::walker::WalkerLimits;
use tokio_util::sync::CancellationToken;

use crate::asset_failure::AssetFailure;

pub(crate) const REVIT_EXTENSION: &str = "rvt";

const MOST_REVIT_BYTES: u64 = 50_000_000;
// rvt needed 9 to 19 bytes of memory per byte of fifteen models
pub(crate) const REVIT_PEAK_PER_SOURCE_BYTE: u64 = 20;
const REVIT_RELEASES: RangeInclusive<u32> = 2018..=2027;

fn reason_without_path(error: rvt::Error) -> String {
    match error {
        rvt::Error::Cfb { source, .. } => format!("the Revit file is damaged: {source}"),
        error => error.to_string(),
    }
}

pub(crate) fn check_file(path: &Path) -> Result<(), String> {
    let bytes = path.metadata().map_err(|error| error.to_string())?.len();
    if bytes > MOST_REVIT_BYTES {
        return Err(format!(
            "a Revit file can have up to {} MB, this one has {} MB. Upload Revit's IFC export instead",
            MOST_REVIT_BYTES / 1_000_000,
            bytes.div_ceil(1_000_000)
        ));
    }
    let release = RevitFile::open(path)
        .and_then(|mut file| file.basic_file_info())
        .map_err(reason_without_path)?
        .version;
    if !REVIT_RELEASES.contains(&release) {
        return Err(format!(
            "the file was saved by Revit {release}, and Revit {} to {} can be read. Upload Revit's IFC export instead",
            REVIT_RELEASES.start(),
            REVIT_RELEASES.end()
        ));
    }
    Ok(())
}

fn failure_of(error: rvt::Error) -> AssetFailure {
    match error {
        rvt::Error::Cancelled => AssetFailure::Cancelled,
        rvt::Error::Io(error) => error.into(),
        error => AssetFailure::UploadedData(reason_without_path(error)),
    }
}

pub(crate) fn write_ifc(
    revit_path: &Path,
    ifc_path: &Path,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, AssetFailure> {
    let cancel = CancelToken::new();
    let (job_cancellation, export_cancel) = (cancellation.clone(), cancel.clone());
    let control = WalkerControl::new()
        .with_cancel(cancel)
        .with_progress(move |_| {
            if job_cancellation.is_cancelled() {
                export_cancel.cancel();
            }
        });
    let options = ExportOptions::default()
        .with_revit_property_sets(true)
        .with_no_base_quantities(true);
    let mut file = RevitFile::open(revit_path).map_err(failure_of)?;
    let mut export =
        run_export_with_limits_and_control(&mut file, &options, WalkerLimits::default(), &control)
            .map_err(failure_of)?;
    drop(file);
    if export.diagnostics.is_partial() {
        return Err(AssetFailure::UploadedData(format!(
            "{} parts of the Revit file could not be read whole",
            export.unread.len()
        )));
    }
    let mut left_out = Vec::new();
    let boxes = export.diagnostics.exported.bounding_box_bodies;
    if boxes > 0 {
        left_out.push(format!(
            "Elements drawn as boxes, because their shapes could not be read: {boxes}."
        ));
    }
    if let Some(stops) = export.diagnostics.work_budget_stops() {
        let readers: Vec<&str> = stops.keys().map(String::as_str).collect();
        left_out.push(format!(
            "Parts of the Revit file were left out, these readers reached their limit: {}.",
            readers.join(", ")
        ));
    }

    for entity in &mut export.model.entities {
        if let IfcEntity::BuildingElement {
            property_set: Some(set),
            ..
        } = entity
        {
            // revit stores an unchanged element in another stream of the file when it is saved again
            set.properties
                .retain(|property| !FILE_LOCATION_PROPERTIES.contains(&property.name.as_str()));
        }
    }

    let mut ifc = std::io::BufWriter::new(std::fs::File::create(ifc_path)?);
    write_step_to(&export.model, &StepOptions::default(), &mut ifc)?;
    ifc.flush()?;
    Ok(left_out)
}
