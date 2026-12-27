use std::path::{Path, PathBuf};

use tiletopia_capture::{
    CaptureError, CaptureJob, CaptureStats, CaptureWorkers, PlaceModel, PlaceVertices, Placement,
    UpAxis,
};
use tiletopia_core::crs::{CrsDef, SourcePoint};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_core::spatial::GeodeticPosition;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::crs_detect::parse_crs_definition;

use crate::asset_failure::AssetFailure;
use crate::db::{JobRecord, ModelPlacement};
use crate::job_queue::TiledAsset;
use crate::photogrammetry::placement::{GridFrame, source_point_of};

pub(crate) const CAPTURE_FILE: &str = "models.capture";
pub(crate) const CAPTURE_EXTENSION: &str = "capture";
const SCRATCH_DIR: &str = "capture-scratch";
const METADATA_FILE: &str = "metadata.xml";
const MOST_METADATA_BYTES: u64 = 64 * 1024;
const NO_PLACEMENT_ERROR: &str = "nothing places this capture: send options.position or \
    options.inputCrs, or upload the metadata.xml with an SRS that the photogrammetry software wrote";

impl From<CaptureError> for AssetFailure {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::Io(error) => error.into(),
            CaptureError::Input(reason) => Self::UploadedData(reason),
        }
    }
}

#[derive(Debug, PartialEq)]
struct CaptureMetadata {
    srs: String,
    origin: [f64; 3],
}

fn parse_metadata(xml: &str) -> Result<Option<CaptureMetadata>, String> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let (mut srs, mut origin) = (String::new(), String::new());
    loop {
        let event = reader
            .read_event()
            .map_err(|error| format!("{METADATA_FILE}: {error}"))?;
        let quick_xml::events::Event::Start(tag) = event else {
            if matches!(event, quick_xml::events::Event::Eof) {
                break;
            }
            continue;
        };
        let target = match tag.name().as_ref() {
            b"SRS" => &mut srs,
            b"SRSOrigin" => &mut origin,
            _ => continue,
        };
        let text = reader
            .read_text(tag.name())
            .map_err(|error| format!("{METADATA_FILE}: {error}"))?;
        *target = text
            .decode()
            .map_err(|error| format!("{METADATA_FILE}: {error}"))?
            .trim()
            .to_string();
    }
    if srs.is_empty() {
        return Ok(None);
    }
    let origin = if origin.is_empty() {
        [0.0; 3]
    } else {
        parsed_numbers(&origin).ok_or_else(|| {
            format!("{METADATA_FILE}: SRSOrigin {origin} is not three numbers with commas")
        })?
    };
    Ok(Some(CaptureMetadata { srs, origin }))
}

fn parsed_numbers<const COUNT: usize>(text: &str) -> Option<[f64; COUNT]> {
    let numbers: Vec<f64> = text
        .split(',')
        .map(|number| {
            number
                .trim()
                .parse()
                .ok()
                .filter(|value: &f64| value.is_finite())
        })
        .collect::<Option<_>>()?;
    numbers.try_into().ok()
}

// the software writes the file beside the models or in a folder above them
fn read_metadata(model: &Path, upload_dir: &Path) -> Result<Option<CaptureMetadata>, AssetFailure> {
    let beside_or_above = model
        .ancestors()
        .skip(1)
        .take_while(|directory| directory.starts_with(upload_dir))
        .map(|directory| directory.join(METADATA_FILE))
        .find(|path| path.is_file());
    let Some(path) = beside_or_above else {
        return Ok(None);
    };
    if std::fs::metadata(&path)?.len() > MOST_METADATA_BYTES {
        return Err(AssetFailure::UploadedData(format!(
            "{METADATA_FILE} is over {MOST_METADATA_BYTES} bytes"
        )));
    }
    parse_metadata(&std::fs::read_to_string(&path)?).map_err(AssetFailure::UploadedData)
}

enum ModelFrame {
    EastNorthUp {
        origin: GeodeticPosition,
        offset: [f64; 3],
    },
    Projected {
        crs: CrsDef,
        offset: [f64; 3],
    },
}

fn model_frame(
    placement: &ModelPlacement,
    metadata: Option<CaptureMetadata>,
) -> Result<ModelFrame, String> {
    if let Some(origin) = placement.position() {
        return Ok(ModelFrame::EastNorthUp {
            origin,
            offset: [0.0; 3],
        });
    }
    let offset = metadata.as_ref().map_or([0.0; 3], |found| found.origin);
    let srs = match (&placement.crs, metadata) {
        (Some(crs), _) => crs.clone(),
        (None, Some(found)) => found.srs,
        (None, None) => return Err(NO_PLACEMENT_ERROR.to_string()),
    };
    if let Some(origin) = srs.strip_prefix("ENU:") {
        let [latitude, longitude] = parsed_numbers(origin)
            .filter(|[latitude, longitude]: &[f64; 2]| {
                latitude.abs() <= 90.0 && longitude.abs() <= 180.0
            })
            .ok_or_else(|| format!("SRS {srs}: expected ENU:latitude,longitude"))?;
        return Ok(ModelFrame::EastNorthUp {
            origin: GeodeticPosition {
                longitude_degrees: longitude,
                latitude_degrees: latitude,
                ellipsoid_height: 0.0,
            },
            offset,
        });
    }
    let crs = parse_crs_definition(&srs)
        .map_err(|reason| format!("SRS {reason}, or ENU:latitude,longitude"))?;
    Ok(ModelFrame::Projected { crs, offset })
}

fn placement_in(frame: &ModelFrame, center: [f64; 3]) -> Result<Placement, String> {
    match frame {
        ModelFrame::EastNorthUp { origin, offset } => {
            let offset = *offset;
            let add_offset: Box<PlaceVertices> = Box::new(move |positions| {
                for position in positions {
                    *position = std::array::from_fn(|axis| position[axis] + offset[axis]);
                }
                Ok(())
            });
            Ok(Placement {
                root_transform: origin.east_north_up_to_ecef(),
                place_vertices: (offset != [0.0; 3]).then_some(add_offset),
            })
        }
        ModelFrame::Projected { crs, offset } => {
            let frame = GridFrame::around(crs.clone(), *offset, center)?;
            Ok(Placement {
                root_transform: frame.east_north_up_to_ecef,
                place_vertices: Some(Box::new(move |positions| frame.place(positions))),
            })
        }
    }
}

pub(crate) struct CaptureModels<'a> {
    pub(crate) files: &'a [PathBuf],
    pub(crate) obj_up_axis: UpAxis,
    pub(crate) refuses_untextured: bool,
    pub(crate) place: &'a PlaceModel<'a>,
    pub(crate) workers: CaptureWorkers,
}

pub(crate) fn tile_models(
    models: &CaptureModels<'_>,
    mesh_compression: MeshCompression,
    texture_compression: TextureCompression,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<CaptureStats, AssetFailure> {
    let scratch_dir = output_dir.join(SCRATCH_DIR);
    std::fs::create_dir_all(&scratch_dir)?;
    let capture_job = CaptureJob {
        model_files: models.files,
        obj_up_axis: models.obj_up_axis,
        output_dir,
        scratch_dir: &scratch_dir,
        mesh_compression,
        texture_compression,
        refuses_untextured: models.refuses_untextured,
        workers: models.workers,
        place: models.place,
    };
    let tiled = tiletopia_capture::tile_capture(&capture_job, progress);
    std::fs::remove_dir_all(&scratch_dir)?;
    let stats = tiled?;
    tracing::info!("tiled a capture: {stats:?}");
    Ok(stats)
}

pub struct CaptureUpload<'a> {
    pub upload_dir: &'a Path,
    pub model_files: &'a [PathBuf],
    pub obj_up_axis: UpAxis,
    pub placement: &'a ModelPlacement,
    pub workers: CaptureWorkers,
}

fn tile_placed_by_upload(
    upload: &CaptureUpload<'_>,
    mesh_compression: MeshCompression,
    texture_compression: TextureCompression,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<(CaptureStats, Option<SourcePoint>), AssetFailure> {
    let metadata = match upload.model_files.first() {
        Some(model) => read_metadata(model, upload.upload_dir)?,
        None => None,
    };
    let frame = model_frame(upload.placement, metadata).map_err(AssetFailure::UploadedData)?;
    let stats = tile_models(
        &CaptureModels {
            files: upload.model_files,
            obj_up_axis: upload.obj_up_axis,
            refuses_untextured: false,
            place: &|center| placement_in(&frame, center),
            workers: upload.workers,
        },
        mesh_compression,
        texture_compression,
        output_dir,
        progress,
    )?;
    let source_point = match frame {
        ModelFrame::Projected { crs, offset } => {
            Some(source_point_of(crs, offset, stats.model_center))
        }
        ModelFrame::EastNorthUp { .. } => None,
    };
    Ok((stats, source_point))
}

pub fn tile_folder(
    upload: &CaptureUpload<'_>,
    mesh_compression: MeshCompression,
    texture_compression: TextureCompression,
    output_dir: &Path,
) -> Result<CaptureStats, String> {
    tile_placed_by_upload(
        upload,
        mesh_compression,
        texture_compression,
        output_dir,
        &TilingProgress::unreported(),
    )
    .map(|(stats, _)| stats)
    .map_err(|failure| failure.to_string())
}

pub(crate) fn tile_job(
    job: &JobRecord,
    model_files: &[PathBuf],
    obj_up_axis: UpAxis,
    output_dir: &Path,
    memory_bytes: u64,
    progress: &TilingProgress<'_>,
) -> Result<TiledAsset, AssetFailure> {
    let input_path = Path::new(&job.input_path);
    let upload = CaptureUpload {
        upload_dir: input_path.parent().unwrap_or(input_path),
        model_files,
        obj_up_axis,
        placement: &job.placement,
        workers: CaptureWorkers::that_fit(memory_bytes, job.texture_compression),
    };
    let (stats, source_point) = tile_placed_by_upload(
        &upload,
        job.mesh_compression,
        job.texture_compression,
        output_dir,
        progress,
    )?;
    Ok(TiledAsset {
        tiles_written: stats.tile_count,
        dropped_elements: None,
        source_points: source_point.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTEXT_CAPTURE_METADATA: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<ModelMetadata version="1">
	<!--Spatial Reference System-->
	<SRS>EPSG:28355+5773</SRS>
	<!--Origin in Spatial Reference System-->
	<SRSOrigin>319000,5813000,0</SRSOrigin>
	<Texture><ColorSource>Visible</ColorSource></Texture>
</ModelMetadata>"#;

    fn unplaced() -> ModelPlacement {
        ModelPlacement::default()
    }

    #[test]
    fn metadata_xml_places_a_model_at_its_srs_origin() {
        let metadata = parse_metadata(CONTEXT_CAPTURE_METADATA).unwrap();
        let frame = model_frame(&unplaced(), metadata).unwrap();
        let placement = placement_in(&frame, [2000.0, -1500.0, 30.0]).unwrap();
        // the ECEF position of 144.966 E, 37.8213 S is in Melbourne's centre
        let origin = &placement.root_transform[12..15];
        let longitude = origin[1].atan2(origin[0]).to_degrees();
        assert!((longitude - 144.967).abs() < 0.01, "{longitude}");
        let mut center = [[2000.0, -1500.0, 30.0], [2001.0, -1500.0, 30.0]];
        placement.place_vertices.unwrap()(&mut center).unwrap();
        assert!(center[0].iter().all(|value| value.abs() < 1e-6));
        let east = center[1][0];
        assert!((east - 1.0).abs() < 1e-3, "{east}");
    }

    #[test]
    fn a_position_wins_over_metadata_and_nothing_at_all_is_refused() {
        let placement = ModelPlacement {
            longitude: Some(7.0),
            latitude: Some(43.0),
            ..unplaced()
        };
        let metadata = parse_metadata(CONTEXT_CAPTURE_METADATA).unwrap();
        assert!(matches!(
            model_frame(&placement, metadata).unwrap(),
            ModelFrame::EastNorthUp { offset, .. } if offset == [0.0; 3]
        ));
        assert!(model_frame(&unplaced(), None).is_err());
        let local = CaptureMetadata {
            srs: "LOCAL_CS[\"local\"]".to_string(),
            origin: [0.0; 3],
        };
        assert!(model_frame(&unplaced(), Some(local)).is_err());
    }
}
