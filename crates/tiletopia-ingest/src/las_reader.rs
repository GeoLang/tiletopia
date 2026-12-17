//! LAS/LAZ point cloud reader

use crate::{IngestError, Point3D};
use std::path::Path;

fn parse_error(error: las::Error) -> IngestError {
    IngestError::ParseError(error.to_string())
}

pub fn open(path: &Path) -> Result<las::Reader, IngestError> {
    las::Reader::from_path(path).map_err(parse_error)
}

pub fn points(
    reader: &mut las::Reader,
) -> Result<impl Iterator<Item = Result<Point3D, IngestError>>, IngestError> {
    let color_bits = color_bits(reader)?;
    Ok(reader.points().map(move |point| {
        point
            .map(|point| point_3d(point, color_bits))
            .map_err(parse_error)
    }))
}

fn color_bits(reader: &mut las::Reader) -> Result<u32, IngestError> {
    const POINTS_CHECKED: u64 = 50_000;
    if !reader.header().point_format().has_color {
        return Ok(16);
    }
    let first_points = reader.read_points(POINTS_CHECKED).map_err(parse_error)?;
    reader.seek(0).map_err(parse_error)?;
    let brightest = first_points
        .iter()
        .filter_map(|point| point.color)
        .flat_map(|color| [color.red, color.green, color.blue])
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
    fn colors_read_the_same_from_8_bit_and_16_bit_values() {
        let expected = [200, 120, 40];
        assert_eq!(color_read_back(las::Color::new(200, 120, 40)), expected);
        assert_eq!(
            color_read_back(las::Color::new(200 << 8, 120 << 8, 40 << 8)),
            expected
        );
    }
}
