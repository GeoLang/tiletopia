//! LAS/LAZ point cloud reader

use crate::{IngestError, Point3D};
use las::raw;
use las::reader::{LazParallelism, ReaderOptions};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

fn parse_error(error: las::Error) -> IngestError {
    IngestError::ParseError(error.to_string())
}

pub fn check_extended_records<R: Read + Seek>(file: &mut R) -> Result<(), IngestError> {
    const RECORD_HEADER_BYTES: u64 = 60;
    const LENGTH_START: u64 = 20;
    let file_bytes = file.seek(SeekFrom::End(0))?;
    file.rewind()?;
    if let Some(extended) = raw::Header::read_from(&mut *file)
        .map_err(parse_error)?
        .evlr
    {
        let mut start = extended.start_of_first_evlr;
        for number in 1..=extended.number_of_evlrs {
            let mut length = [0; 8];
            if start.saturating_add(RECORD_HEADER_BYTES) <= file_bytes {
                file.seek(SeekFrom::Start(start + LENGTH_START))?;
                file.read_exact(&mut length)?;
            }
            start = start
                .saturating_add(RECORD_HEADER_BYTES)
                .saturating_add(u64::from_le_bytes(length));
            // las::raw::Vlr::read_from takes memory for the claimed length before it reads the record
            if start > file_bytes {
                return Err(IngestError::PointCloudRefused(format!(
                    "extended record {number} goes past the end of the file, so the file is cut off or damaged"
                )));
            }
        }
    }
    file.rewind()?;
    Ok(())
}

pub fn checked_reader<R: Read + Seek + Send + Sync + 'static>(
    mut file: R,
) -> Result<las::Reader, IngestError> {
    check_extended_records(&mut file)?;
    // laz reads files without chunks on one thread only
    let options = ReaderOptions::default().with_laz_parallelism(LazParallelism::No);
    las::Reader::with_options(file, options).map_err(parse_error)
}

pub fn open(path: &Path) -> Result<las::Reader, IngestError> {
    checked_reader(BufReader::new(File::open(path)?))
}

fn read_batch(reader: &mut las::Reader, most_points: u64) -> Result<las::PointData, IngestError> {
    // LAS points have up to 65 535 bytes, and LAZ stores a million equal ones in a small file
    const MOST_BYTES: u64 = 16 << 20;
    let fitting_points = MOST_BYTES / u64::from(reader.header().point_format().len());
    reader
        .read_points(most_points.min(fitting_points))
        .map_err(parse_error)
}

pub fn points(
    reader: &mut las::Reader,
) -> Result<impl Iterator<Item = Result<Point3D, IngestError>>, IngestError> {
    const POINTS_PER_BATCH: u64 = 65_536;
    let color_bits = color_bits(reader)?;
    let batches = std::iter::from_fn(move || match read_batch(reader, POINTS_PER_BATCH) {
        Ok(batch) if batch.is_empty() => None,
        batch => Some(batch),
    });
    Ok(batches.flat_map(move |batch| match batch {
        Ok(batch) => batch
            .points()
            .map(|point| {
                point
                    .map(|point| point_3d(point, color_bits))
                    .map_err(parse_error)
            })
            .collect(),
        Err(error) => vec![Err(error)],
    }))
}

fn color_bits(reader: &mut las::Reader) -> Result<u32, IngestError> {
    const POINTS_CHECKED: u64 = 50_000;
    if !reader.header().point_format().has_color {
        return Ok(16);
    }
    let first_points = read_batch(reader, POINTS_CHECKED)?;
    reader.seek(0).map_err(parse_error)?;
    let brightest = first_points
        .rgb()
        .into_iter()
        .flatten()
        .flat_map(|(red, green, blue)| [red, green, blue])
        .max();
    // some programs write 8-bit colors into the 16-bit fields unscaled
    Ok(match brightest {
        Some(1..=255) => 8,
        _ => 16,
    })
}

/// Read a LAS/LAZ file into a vector of points.
pub fn read(path: &Path) -> Result<Vec<Point3D>, IngestError> {
    let points = points(&mut open(path)?)?.collect::<Result<Vec<Point3D>, IngestError>>()?;
    tracing::info!("Read {} points from {}", points.len(), path.display());
    Ok(points)
}

fn point_3d(point: las::Point, color_bits: u32) -> Point3D {
    let [r, g, b] = point.color.map_or([0; 3], |color| {
        [color.red, color.green, color.blue].map(|channel| (channel >> (color_bits - 8)) as u8)
    });
    Point3D {
        x: point.x,
        y: point.y,
        z: point.z,
        r,
        g,
        b,
        classification: point.classification.into(),
        intensity: point.intensity,
    }
}

#[cfg(test)]
mod tests {
    use super::read;

    fn color_read_back(written: las::Color) -> [u8; 3] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        let mut builder = las::Builder::from((1, 2));
        builder.point_format = las::point::Format::new(2).unwrap();
        let mut writer = las::Writer::from_path(&path, builder.into_header().unwrap()).unwrap();
        writer
            .write_point(las::Point {
                color: Some(written),
                ..Default::default()
            })
            .unwrap();
        writer.close().unwrap();
        let points = read(&path).unwrap();
        assert_eq!(points.len(), 1);
        [points[0].r, points[0].g, points[0].b]
    }

    #[test]
    fn a_cloud_over_the_byte_budget_is_refused_from_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let written = dir.path().join("scan.las");
        let header = las::Builder::from((1, 2)).into_header().unwrap();
        let mut writer = las::Writer::from_path(&written, header).unwrap();
        for _ in 0..2 {
            writer.write_point(las::Point::default()).unwrap();
        }
        writer.close().unwrap();
        // the extension is matched in any case
        let path = dir.path().join("SCAN.LAS");
        std::fs::rename(written, &path).unwrap();

        let fits = crate::read_located_point_cloud(&path, Some(4978), 2 * 26).unwrap();
        assert_eq!(fits.cloud.points().len(), 2);
        let Err(error) = crate::read_located_point_cloud(&path, Some(4978), 2 * 26 - 1) else {
            panic!("two points were read into the budget of one");
        };
        let message = error.to_string();
        assert!(message.contains("2 points"), "{message}");
        assert!(message.contains("at most 1 "), "{message}");

        let fits = crate::read_point_cloud_wgs84(&path, &Default::default(), 2 * 32).unwrap();
        assert_eq!(fits.points.len(), 2);
        let Err(error) = crate::read_point_cloud_wgs84(&path, &Default::default(), 2 * 32 - 1)
        else {
            panic!("two points were exported within the budget of one");
        };
        let message = error.to_string();
        assert!(message.contains("an export"), "{message}");
        assert!(message.contains("at most 1 "), "{message}");
    }

    #[test]
    fn an_extended_record_that_ends_after_the_file_is_refused() {
        const LENGTH_IN_A_RECORD: usize = 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.las");
        let mut builder = las::Builder::from((1, 4));
        builder.evlrs.push(las::Vlr::default());
        let mut writer = las::Writer::from_path(&path, builder.into_header().unwrap()).unwrap();
        writer.write_point(las::Point::default()).unwrap();
        writer.close().unwrap();
        assert_eq!(read(&path).unwrap().len(), 1);

        let mut file = std::fs::read(&path).unwrap();
        let record = file.len() - 60;
        for claimed_bytes in [1u64, 70 << 40, u64::MAX] {
            file[record + LENGTH_IN_A_RECORD..][..8].copy_from_slice(&claimed_bytes.to_le_bytes());
            std::fs::write(&path, &file).unwrap();
            let reason = read(&path).unwrap_err().to_string();
            assert!(
                reason.starts_with("extended record 1 goes past the end"),
                "{reason}"
            );
        }
    }

    #[test]
    fn colors_read_the_same_from_8_bit_and_16_bit_values() {
        let expected = [200, 120, 40];
        assert_eq!(color_read_back(las::Color::new(200, 120, 40)), expected);
        assert_eq!(
            color_read_back(las::Color::new(200 << 8, 120 << 8, 40 << 8)),
            expected
        );
    }
}
