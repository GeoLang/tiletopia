use tiletopia_core::crs::{Coord3D, CrsDef, SourcePoint, Transformer};
use tiletopia_core::spatial::enu_to_ecef_matrix;
use tiletopia_ingest::crs_detect::{WGS84_GEOGRAPHIC_3D_EPSG, parse_epsg_code, reproject_to_ecef};
use tiletopia_ingest::{IngestError, MeshData};

const UTM_NORTH_EPSG_BASE: u32 = 32600;
const UTM_SOUTH_EPSG_BASE: u32 = 32700;
const UTM_ZONES: std::ops::RangeInclusive<u32> = 1..=60;

pub(crate) fn utm_epsg_at(longitude: f64, latitude: f64) -> u32 {
    let zone = (((longitude + 180.0) / 6.0) as u32 + 1).min(*UTM_ZONES.end());
    let base = if latitude >= 0.0 {
        UTM_NORTH_EPSG_BASE
    } else {
        UTM_SOUTH_EPSG_BASE
    };
    base + zone
}

#[derive(Debug, PartialEq)]
pub(crate) struct Georeference {
    pub(crate) crs: CrsDef,
    pub(crate) east_offset: f64,
    pub(crate) north_offset: f64,
}

pub(super) fn parse_coords(text: &str) -> Result<Georeference, String> {
    let mut lines = text.lines();
    let crs_name = lines
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .ok_or("coords.txt names no CRS")?;
    let crs = CrsDef::Epsg(crs_epsg(crs_name)?);
    let offset = lines.next().ok_or("coords.txt has no offset line")?;
    let numbers: Vec<f64> = offset
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| format!("coords.txt offset {offset:?} is not two numbers"))?;
    let [east_offset, north_offset] = numbers[..] else {
        return Err(format!("coords.txt offset {offset:?} is not two numbers"));
    };
    Ok(Georeference {
        crs,
        east_offset,
        north_offset,
    })
}

fn crs_epsg(crs: &str) -> Result<u32, String> {
    // odm writes "WGS84 UTM <zone><N|S>" for a GPS placed model, and takes EPSG:<code> from a GCP file
    let refused =
        || format!("coords.txt CRS {crs:?}: expected WGS84 UTM <zone><N or S>, or EPSG:<code>");
    if crs
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("EPSG:"))
    {
        return parse_epsg_code(crs).ok_or_else(refused);
    }
    let words: Vec<&str> = crs.split_whitespace().collect();
    let ["WGS84", "UTM", zone] = words[..] else {
        return Err(refused());
    };
    let (zone_number, epsg_base) = if let Some(number) = zone.strip_suffix(['N', 'n']) {
        (number, UTM_NORTH_EPSG_BASE)
    } else if let Some(number) = zone.strip_suffix(['S', 's']) {
        (number, UTM_SOUTH_EPSG_BASE)
    } else {
        return Err(refused());
    };
    let zone_number: u32 = zone_number
        .parse()
        .ok()
        .filter(|number| UTM_ZONES.contains(number))
        .ok_or_else(refused)?;
    Ok(epsg_base + zone_number)
}

fn local_center(meshes: &[MeshData]) -> [f64; 3] {
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    for position in meshes.iter().flat_map(|mesh| &mesh.positions) {
        for axis in 0..3 {
            low[axis] = low[axis].min(position[axis]);
            high[axis] = high[axis].max(position[axis]);
        }
    }
    [0, 1, 2].map(|axis| (low[axis] + high[axis]) / 2.0)
}

pub(crate) fn to_east_north_up(frame: &[f64; 16], ecef: [f64; 3]) -> [f64; 3] {
    let offset = [
        ecef[0] - frame[12],
        ecef[1] - frame[13],
        ecef[2] - frame[14],
    ];
    // enu_to_ecef_matrix is column major: the east, north and up axes, then the origin
    let along = |column: usize| {
        frame[column] * offset[0] + frame[column + 1] * offset[1] + frame[column + 2] * offset[2]
    };
    [along(0), along(4), along(8)]
}

fn difference(to: [f64; 3], from: [f64; 3]) -> [f64; 3] {
    [to[0] - from[0], to[1] - from[1], to[2] - from[2]]
}

pub(crate) fn source_point_of(
    crs: CrsDef,
    offset: [f64; 3],
    local_center: [f64; 3],
) -> SourcePoint {
    let [x, y, z] = std::array::from_fn(|axis| local_center[axis] + offset[axis]);
    SourcePoint {
        crs,
        position: Coord3D { x, y, z },
    }
}

pub(crate) struct GridFrame {
    pub(crate) source_origin: SourcePoint,
    offset: [f64; 3],
    pub(crate) east_north_up_to_ecef: [f64; 16],
}

impl GridFrame {
    pub(crate) fn around(
        crs: CrsDef,
        offset: [f64; 3],
        local_center: [f64; 3],
    ) -> Result<Self, String> {
        let source_origin = source_point_of(crs, offset, local_center);
        let crs = &source_origin.crs;
        let origin = Transformer::new(crs.clone(), CrsDef::Epsg(WGS84_GEOGRAPHIC_3D_EPSG))
            .transform(source_origin.position)
            .map_err(|e| format!("{crs:?} to WGS84: {e}"))?;
        Ok(Self {
            source_origin,
            offset,
            east_north_up_to_ecef: enu_to_ecef_matrix(
                origin.y.to_radians(),
                origin.x.to_radians(),
                origin.z,
            ),
        })
    }

    pub(crate) fn place(&self, positions: &mut [[f64; 3]]) -> Result<(), String> {
        for position in positions.iter_mut() {
            *position = std::array::from_fn(|axis| position[axis] + self.offset[axis]);
        }
        let crs = &self.source_origin.crs;
        reproject_to_ecef(positions, crs.clone()).map_err(|e| format!("{crs:?} to ECEF: {e}"))?;
        for position in positions {
            *position = to_east_north_up(&self.east_north_up_to_ecef, *position);
        }
        Ok(())
    }
}

pub(crate) fn convert_metres_to_units_of(
    meshes: &mut [MeshData],
    crs: &CrsDef,
) -> Result<(), IngestError> {
    let metres_per_unit = crs.axis_units()?.metres_per_projected_unit.ok_or_else(|| {
        IngestError::ParseError(
            "the crs is not projected, and the file's coordinates are easting, northing and height"
                .to_string(),
        )
    })?;
    let metres_per_height_unit = crs.metres_per_height_unit()?;
    for mesh in meshes {
        for [x, y, z] in &mut mesh.positions {
            *x /= metres_per_unit;
            *y /= metres_per_unit;
            *z /= metres_per_height_unit;
        }
        // place_in_east_north_up turns a normal's x and y by one unit of the crs, and its z by one metre
        for [x, y, _] in &mut mesh.normals {
            *x /= metres_per_unit as f32;
            *y /= metres_per_unit as f32;
        }
    }
    Ok(())
}

pub(crate) fn place_in_east_north_up(
    meshes: &mut [MeshData],
    georeference: &Georeference,
) -> Result<GridFrame, String> {
    let origin = local_center(meshes);
    let frame = GridFrame::around(
        georeference.crs.clone(),
        [georeference.east_offset, georeference.north_offset, 0.0],
        origin,
    )?;

    let mut placed: Vec<[f64; 3]> = meshes
        .iter()
        .flat_map(|mesh| &mesh.positions)
        .copied()
        .collect();
    let vertex_count = placed.len();
    // normals turn by the same rotation as one metre east and one metre north on the grid
    placed.extend([
        origin,
        [origin[0] + 1.0, origin[1], origin[2]],
        [origin[0], origin[1] + 1.0, origin[2]],
    ]);
    frame.place(&mut placed)?;
    let grid_east = difference(placed[vertex_count + 1], placed[vertex_count]);
    let grid_north = difference(placed[vertex_count + 2], placed[vertex_count]);

    let mut next_vertex = 0;
    for mesh in meshes.iter_mut() {
        for position in &mut mesh.positions {
            *position = placed[next_vertex];
            next_vertex += 1;
        }
        for normal in &mut mesh.normals {
            let [x, y, z] = normal.map(f64::from);
            let turned = [
                x * grid_east[0] + y * grid_north[0],
                x * grid_east[1] + y * grid_north[1],
                x * grid_east[2] + y * grid_north[2] + z,
            ];
            let length =
                (turned[0] * turned[0] + turned[1] * turned[1] + turned[2] * turned[2]).sqrt();
            if length > 0.0 {
                *normal = turned.map(|value| (value / length) as f32);
            }
        }
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiletopia_core::spatial::WGS84_A;

    #[test]
    fn a_utm_zone_is_the_one_under_the_place() {
        assert_eq!(utm_epsg_at(7.5, 46.5), 32632);
        assert_eq!(utm_epsg_at(12.1, 46.5), 32633);
        assert_eq!(utm_epsg_at(151.25, -33.75), 32756);
        assert_eq!(utm_epsg_at(-179.75, 10.5), 32601);
        assert_eq!(utm_epsg_at(180.0, 10.5), 32660);
    }

    #[test]
    fn coords_name_a_utm_zone_and_an_offset() {
        assert_eq!(
            parse_coords("WGS84 UTM 32N\n500123.5 5316456\n").unwrap(),
            Georeference {
                crs: CrsDef::Epsg(32632),
                east_offset: 500_123.5,
                north_offset: 5_316_456.0,
            }
        );
        assert_eq!(
            parse_coords("WGS84 UTM 18S\n0 0").unwrap().crs,
            CrsDef::Epsg(32718)
        );
        assert_eq!(
            parse_coords("EPSG:32633\n1 2").unwrap().crs,
            CrsDef::Epsg(32633)
        );
    }

    #[test]
    fn coords_odm_could_write_that_this_cannot_place_are_refused() {
        for (text, named) in [
            ("+proj=utm +zone=32 +datum=WGS84 +units=m\n0 0", "+proj"),
            ("WGS84 UTM 61N\n0 0", "61N"),
            ("WGS84 UTM 32X\n0 0", "32X"),
            ("WGS84 UTM 32N\n", "no offset"),
            ("WGS84 UTM 32N\n500000", "500000"),
            ("", "no CRS"),
        ] {
            let error = parse_coords(text).unwrap_err();
            assert!(error.contains(named), "{text:?}: {error}");
        }
    }

    // utm 32N's central meridian is 9 degrees east, where grid distances are 0.9996 of true ones
    const CENTRAL_MERIDIAN_DEGREES: f64 = 9.0;
    const CENTRAL_SCALE_FACTOR: f64 = 0.9996;
    const HEIGHT: f64 = 15.0;

    fn diamond() -> MeshData {
        MeshData {
            positions: vec![
                [-10.0, 5.0, HEIGHT],
                [10.0, 5.0, HEIGHT],
                [0.0, -5.0, HEIGHT],
                [0.0, 15.0, HEIGHT],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            texcoords: Vec::new(),
            indices: vec![0, 1, 3, 0, 2, 1],
            name: "diamond".to_string(),
            material: None,
            asset_id: None,
            class: None,
            storey: None,
            element_color: None,
            drawing: None,
            double_sided: false,
        }
    }

    #[test]
    fn a_model_on_the_central_meridian_is_placed_by_its_offset_and_the_grid_scale() {
        let georeference = Georeference {
            crs: CrsDef::Epsg(32632),
            east_offset: 500_000.0,
            north_offset: 5.0,
        };
        let mut meshes = vec![diamond()];

        let frame = place_in_east_north_up(&mut meshes, &georeference)
            .unwrap()
            .east_north_up_to_ecef;

        // the centre is 10 grid metres north of the equator on the central meridian
        let longitude = CENTRAL_MERIDIAN_DEGREES.to_radians();
        let radius = WGS84_A + HEIGHT;
        let expected = [
            radius * longitude.cos(),
            radius * longitude.sin(),
            10.0 / CENTRAL_SCALE_FACTOR,
        ];
        for axis in 0..3 {
            assert!(
                (frame[12 + axis] - expected[axis]).abs() < 0.01,
                "origin {:?}, expected {expected:?}",
                &frame[12..15]
            );
        }

        let true_ten_metres = 10.0 / CENTRAL_SCALE_FACTOR;
        let expected_vertices = [
            [-true_ten_metres, 0.0, 0.0],
            [true_ten_metres, 0.0, 0.0],
            [0.0, -true_ten_metres, 0.0],
            [0.0, true_ten_metres, 0.0],
        ];
        for (placed, expected) in meshes[0].positions.iter().zip(expected_vertices) {
            for axis in 0..3 {
                assert!(
                    (placed[axis] - expected[axis]).abs() < 0.001,
                    "{placed:?}, expected {expected:?}"
                );
            }
        }
        for normal in &meshes[0].normals {
            assert!((normal[2] - 1.0).abs() < 1e-6, "{normal:?}");
        }
    }
}
