use crate::splat_georeference::Georeference;
use crate::{
    IngestError, lowercase_extension, splat_compressed_ply_reader, splat_ply_reader,
    splat_spz_reader,
};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use tiletopia_core::spatial::GeodeticPosition;
use tiletopia_core::splat_store::SplatCollector;
use tiletopia_core::splat_tiler::tile_splats;
use tiletopia_core::tiling_progress::TilingProgress;

// where the capture's x, y and z axes point, as east, north and up
pub(crate) type AxisDirections = [[f64; 3]; 3];
pub(crate) const SPLAT_PLY_AXES: AxisDirections =
    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

pub(crate) fn parse_error(path: &Path, message: impl std::fmt::Display) -> IngestError {
    IngestError::ParseError(format!("{}: {message}", path.display()))
}

pub(crate) fn splat_count_within(
    path: &Path,
    splat_count: u64,
    maximum_splats: u64,
) -> Result<u64, IngestError> {
    if splat_count <= maximum_splats {
        return Ok(splat_count);
    }
    Err(IngestError::SplatRefused(format!(
        "{}: the capture holds {splat_count} splats, over the {maximum_splats} a tiling job takes",
        path.display()
    )))
}

pub fn is_splat_capture(path: &Path) -> Result<bool, IngestError> {
    match lowercase_extension(path).as_deref() {
        Some("spz") => Ok(true),
        Some("ply") => {
            let header =
                splat_ply_reader::read_header(path, &mut BufReader::new(File::open(path)?))?;
            Ok(header.element("vertex").is_some_and(|vertex| {
                splat_ply_reader::is_splat_vertex(vertex)
                    || splat_compressed_ply_reader::is_compressed_vertex(vertex)
            }))
        }
        _ => Ok(false),
    }
}

// tiling 12 million splats of a ply peaked at 46 MB, and 100 million splats add 18 MB of sort buffers
const BYTES_HELD_BY_TILING: u64 = 72 * 1024 * 1024;
// ruzstd refuses an spz 4 stream with a larger window
const LARGEST_ZSTD_WINDOW_BYTES: u64 = 128 * 1024 * 1024;

pub fn bytes_held_by_tiling(path: &Path) -> u64 {
    match lowercase_extension(path).as_deref() {
        Some("spz") => BYTES_HELD_BY_TILING + LARGEST_ZSTD_WINDOW_BYTES,
        _ => BYTES_HELD_BY_TILING,
    }
}

struct CollectedCapture {
    collector: SplatCollector,
    axes: AxisDirections,
    georeference: Option<Result<Georeference, String>>,
}

fn collect(
    path: &Path,
    maximum_splats: u64,
    output_dir: &Path,
    reading: &TilingProgress<'_>,
) -> Result<CollectedCapture, IngestError> {
    if lowercase_extension(path).as_deref() == Some("spz") {
        let capture = splat_spz_reader::read(path, maximum_splats, output_dir, reading)?;
        return Ok(CollectedCapture {
            collector: capture.collector,
            axes: capture.axes,
            georeference: capture.georeference,
        });
    }
    let mut reader = BufReader::new(File::open(path)?);
    let header = splat_ply_reader::read_header(path, &mut reader)?;
    let is_compressed = header
        .element("vertex")
        .is_some_and(splat_compressed_ply_reader::is_compressed_vertex);
    let collector = if is_compressed {
        splat_compressed_ply_reader::read(path, &header, maximum_splats, output_dir, reading)?
    } else {
        splat_ply_reader::read(path, &header, reader, maximum_splats, output_dir, reading)?
    };
    Ok(CollectedCapture {
        collector,
        axes: SPLAT_PLY_AXES,
        georeference: None,
    })
}

fn root_transform(
    path: &Path,
    position: Option<&GeodeticPosition>,
    capture: &CollectedCapture,
) -> Result<[f64; 16], IngestError> {
    if let Some(position) = position {
        return Ok(on_axes(&position.east_north_up_to_ecef(), capture.axes));
    }
    let from_the_file = match &capture.georeference {
        Some(Ok(georeference)) => georeference.to_ecef(capture.axes),
        Some(Err(reason)) => Err(reason.clone()),
        None => Err("it has no georeference".to_string()),
    };
    from_the_file.map_err(|reason| {
        IngestError::SplatRefused(format!(
            "{}: {reason}, so upload it with a longitude and latitude",
            path.display()
        ))
    })
}

pub fn tile(
    path: &Path,
    position: Option<&GeodeticPosition>,
    maximum_splats: u64,
    output_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<usize, IngestError> {
    let collected = collect(path, maximum_splats, output_dir, &progress.part(0.0..0.3))?;
    let root_transform = root_transform(path, position, &collected)?;
    let capture = collected.collector.sort(&progress.part(0.3..0.5))?;
    Ok(tile_splats(
        &capture,
        output_dir,
        root_transform,
        &progress.part(0.5..1.0),
    )?)
}

pub fn tile_splats_inside(
    path: &Path,
    position: Option<&GeodeticPosition>,
    maximum_splats: u64,
    output_dir: &Path,
    contains_ecef: impl Fn([f64; 3]) -> bool,
) -> Result<usize, IngestError> {
    let progress = TilingProgress::unreported();
    let collected = collect(path, maximum_splats, output_dir, &progress)?;
    let to_ecef = root_transform(path, position, &collected)?;
    let kept = collected.collector.retain(|[x, y, z]| {
        contains_ecef([0, 1, 2].map(|row| {
            to_ecef[row] * x + to_ecef[row + 4] * y + to_ecef[row + 8] * z + to_ecef[row + 12]
        }))
    })?;
    if kept.is_empty() {
        return Ok(0);
    }
    Ok(tile_splats(
        &kept.sort(&progress)?,
        output_dir,
        to_ecef,
        &progress,
    )?)
}

pub(crate) fn on_axes(frame: &[f64; 16], axes: AxisDirections) -> [f64; 16] {
    let mut transform = *frame;
    for (axis, direction) in axes.into_iter().enumerate() {
        for row in 0..3 {
            transform[axis * 4 + row] = (0..3)
                .map(|column| frame[column * 4 + row] * direction[column])
                .sum();
        }
    }
    transform
}

pub fn may_have_georeference(path: &Path) -> Result<bool, IngestError> {
    if lowercase_extension(path).as_deref() != Some("spz") {
        return Ok(false);
    }
    splat_spz_reader::may_have_georeference(path)
}
