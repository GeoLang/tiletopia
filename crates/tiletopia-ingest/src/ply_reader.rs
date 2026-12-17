//! PLY point cloud reader.

use crate::{IngestError, Point3D};
use ply_rs::parser::Parser;
use ply_rs::ply::{Header, Property, PropertyAccess};
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

const VERTEX: &str = "vertex";

fn coordinate(property: &Property) -> f64 {
    match property {
        Property::Float(value) => f64::from(*value),
        Property::Double(value) => *value,
        _ => 0.0,
    }
}

fn color_channel(property: &Property) -> u8 {
    match property {
        Property::UChar(value) => *value,
        Property::UInt(value) => *value as u8,
        Property::Float(value) => *value as u8,
        _ => 0,
    }
}

impl PropertyAccess for Point3D {
    fn new() -> Self {
        Point3D {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            r: 0,
            g: 0,
            b: 0,
            classification: 0,
            intensity: 0,
        }
    }

    fn set_property(&mut self, name: String, property: Property) {
        match name.as_str() {
            "x" => self.x = coordinate(&property),
            "y" => self.y = coordinate(&property),
            "z" => self.z = coordinate(&property),
            "red" => self.r = color_channel(&property),
            "green" => self.g = color_channel(&property),
            "blue" => self.b = color_channel(&property),
            _ => {}
        }
    }
}

fn parse_error(error: std::io::Error) -> IngestError {
    IngestError::ParseError(format!("PLY parse error: {error}"))
}

fn no_vertices() -> IngestError {
    IngestError::ParseError("PLY: no vertex element found".to_string())
}

fn open(path: &Path) -> Result<(Header, BufReader<File>), IngestError> {
    let mut reader = BufReader::new(File::open(path)?);
    let header = Parser::<Point3D>::new()
        .read_header(&mut reader)
        .map_err(parse_error)?;
    Ok((header, reader))
}

pub fn point_count(path: &Path) -> Result<u64, IngestError> {
    let (header, _) = open(path)?;
    let vertices = header.elements.get(VERTEX).ok_or_else(no_vertices)?;
    Ok(vertices.count as u64)
}

/// Read a PLY file into a vector of points.
pub fn read(path: &Path) -> Result<Vec<Point3D>, IngestError> {
    let (header, mut reader) = open(path)?;
    let parser = Parser::<Point3D>::new();
    for (name, element) in &header.elements {
        let points = parser
            .read_payload_for_element(&mut reader, element, &header)
            .map_err(parse_error)?;
        if name == VERTEX {
            tracing::info!("Read {} points from {}", points.len(), path.display());
            return Ok(points);
        }
    }
    Err(no_vertices())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_minimal_ply() {
        let dir = std::env::temp_dir().join("tiletopia_ply_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.ply");

        let ply_content = "\
ply\r
format ascii 1.0\r
element vertex 3\r
property float x\r
property float y\r
property float z\r
property uchar red\r
property uchar green\r
property uchar blue\r
end_header\r
1.0 2.0 3.0 255 0 0\r
4.0 5.0 6.0 0 255 0\r
7.0 8.0 9.0 0 0 255\r
";
        std::fs::write(&path, ply_content).unwrap();

        let points = read(&path).unwrap();
        assert_eq!(points.len(), 3);
        assert!((points[0].x - 1.0).abs() < 1e-6);
        assert!((points[0].y - 2.0).abs() < 1e-6);
        assert!((points[0].z - 3.0).abs() < 1e-6);
        assert_eq!(points[0].r, 255);
        assert_eq!(points[0].g, 0);
        assert_eq!(points[0].b, 0);
        assert_eq!(points[2].b, 255);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_read_nonexistent_ply() {
        let result = read(Path::new("/tmp/nonexistent_ply_file.ply"));
        assert!(result.is_err());
    }
}
