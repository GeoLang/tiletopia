//! E57 point cloud reader.

use crate::{IngestError, Point3D};
use e57::CartesianCoordinate;
use std::path::Path;

pub fn point_count(path: &Path) -> Result<u64, IngestError> {
    let reader = e57::E57Reader::from_file(path)
        .map_err(|e| IngestError::ParseError(format!("E57 open error: {e}")))?;
    Ok(reader
        .pointclouds()
        .iter()
        .fold(0, |total, cloud| total.saturating_add(cloud.records)))
}

/// Read an E57 file into a vector of points.
pub fn read(path: &Path) -> Result<Vec<Point3D>, IngestError> {
    let mut reader = e57::E57Reader::from_file(path)
        .map_err(|e| IngestError::ParseError(format!("E57 open error: {e}")))?;

    let mut points = Vec::new();

    for pc in reader.pointclouds() {
        let iter = reader
            .pointcloud_simple(&pc)
            .map_err(|e| IngestError::ParseError(format!("E57 pointcloud error: {e}")))?;

        for p in iter {
            let p = p.map_err(|e| IngestError::ParseError(format!("E57 point error: {e}")))?;

            let (x, y, z) = match p.cartesian {
                CartesianCoordinate::Valid { x, y, z }
                | CartesianCoordinate::Direction { x, y, z } => (x, y, z),
                CartesianCoordinate::Invalid => continue,
            };

            let (r, g, b) = match p.color {
                Some(c) => (
                    (c.red * 255.0) as u8,
                    (c.green * 255.0) as u8,
                    (c.blue * 255.0) as u8,
                ),
                None => (0, 0, 0),
            };

            points.push(Point3D {
                x,
                y,
                z,
                r,
                g,
                b,
                classification: 0,
                intensity: p.intensity.map(|i| (i * 65535.0) as u16).unwrap_or(0),
            });
        }
    }

    tracing::info!("Read {} points from {}", points.len(), path.display());
    Ok(points)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_nonexistent_file() {
        let result = read(Path::new("/tmp/nonexistent_e57_file.e57"));
        assert!(result.is_err());
    }

    #[test]
    fn record_counts_that_add_up_past_u64_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.e57");
        let mut writer = e57::E57Writer::from_file(&path, "file").unwrap();
        for guid in ["first", "second"] {
            let prototype = vec![
                e57::Record::CARTESIAN_X_F64,
                e57::Record::CARTESIAN_Y_F64,
                e57::Record::CARTESIAN_Z_F64,
            ];
            let mut cloud = writer.add_pointcloud(guid, prototype).unwrap();
            for _ in 0..2 {
                cloud
                    .add_point(vec![e57::RecordValue::Double(1.0); 3])
                    .unwrap();
            }
            cloud.finalize().unwrap();
        }
        writer
            .finalize_customized_xml(|xml| {
                assert_eq!(xml.matches("recordCount=\"2\"").count(), 2);
                Ok(xml.replace(
                    "recordCount=\"2\"",
                    &format!("recordCount=\"{}\"", 1_u64 << 63),
                ))
            })
            .unwrap();
        drop(writer);

        let Err(error) = crate::read_located_point_cloud(&path, Some(4978), 1000) else {
            panic!("the counts add up to zero in 64 bits");
        };
        assert!(
            matches!(error, IngestError::PointCloudRefused(_)),
            "{error}"
        );
    }

    #[test]
    fn test_read_fn_signature() {
        // Verify the function accepts a Path and returns the expected type.
        let _: fn(&Path) -> Result<Vec<Point3D>, IngestError> = read;
    }
}
