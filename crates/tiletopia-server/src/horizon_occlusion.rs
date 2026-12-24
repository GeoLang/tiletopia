use tiletopia_core::spatial::{WGS84_A, WGS84_F};

// quantized-mesh has no value for a tile that no point can occlude, and cesium draws a tile whose point is nan
pub(crate) const NEVER_OCCLUDED: [f64; 3] = [f64::NAN; 3];

pub(crate) fn horizon_occlusion_point(
    earth_centred_direction: [f64; 3],
    earth_centred_positions: impl Iterator<Item = [f64; 3]>,
) -> Option<[f64; 3]> {
    let direction = scaled_to(1.0, on_unit_sphere(earth_centred_direction));
    let mut farthest: f64 = 0.0;
    for position in earth_centred_positions {
        let scaled = on_unit_sphere(position);
        // ground below the ellipsoid is hidden no later than ground on it
        let distance = length(scaled).max(1.0);
        let towards = scaled_to(1.0, scaled);
        let cos_from_direction = dot(towards, direction);
        let sin_from_direction = length(cross(towards, direction));
        let cos_to_horizon = 1.0 / distance;
        let sin_to_horizon = (distance * distance - 1.0).sqrt() / distance;
        let cos_of_both = cos_from_direction * cos_to_horizon - sin_from_direction * sin_to_horizon;
        if cos_of_both <= 0.0 {
            return None;
        }
        farthest = farthest.max(1.0 / cos_of_both);
    }
    Some(direction.map(|part| part * farthest))
}

pub(crate) fn on_unit_sphere([x, y, z]: [f64; 3]) -> [f64; 3] {
    let polar_radius = WGS84_A * (1.0 - WGS84_F);
    [x / WGS84_A, y / WGS84_A, z / polar_radius]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn length(vector: [f64; 3]) -> f64 {
    dot(vector, vector).sqrt()
}

fn scaled_to(wanted: f64, vector: [f64; 3]) -> [f64; 3] {
    let factor = wanted / length(vector);
    vector.map(|part| part * factor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain_api::{TERRAIN_GRID_SIZE, encode_quantized_mesh};
    use tiletopia_core::spatial::geodetic_to_ecef;
    use tiletopia_terrain::global_dem::{TerrainMesh, TerrainTileCoord};
    use tiletopia_terrain::vertex_normals::terrain_tile_with_normals;

    // the quantized-mesh header has a centre of 24 bytes, two heights of 4 and a sphere of 32 before it
    const POINT_OFFSET: usize = 24 + 8 + 32;

    fn encoded_point(mesh: &TerrainMesh, coord: &TerrainTileCoord) -> [f64; 3] {
        let bytes = encode_quantized_mesh(mesh, coord);
        [0, 1, 2].map(|axis| {
            let at = POINT_OFFSET + axis * 8;
            f64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
        })
    }

    // the unit sphere hides a point when the segment from the camera to it goes through the sphere
    fn is_below_horizon(camera: [f64; 3], point: [f64; 3]) -> bool {
        let towards = [0, 1, 2].map(|axis| point[axis] - camera[axis]);
        let along = -dot(camera, towards) / dot(towards, towards);
        if along >= 1.0 {
            return false;
        }
        let nearest = [0, 1, 2].map(|axis| camera[axis] + along * towards[axis]);
        along > 0.0 && length(nearest) < 1.0
    }

    fn cameras() -> impl Iterator<Item = [f64; 3]> {
        (-17..=17).flat_map(|latitude| {
            (0..72).flat_map(move |longitude| {
                [500.0, 9_000.0, 300_000.0, 20_000_000.0].map(|height| {
                    let (latitude, longitude) =
                        (f64::from(latitude) * 5.0, f64::from(longitude) * 5.0);
                    on_unit_sphere(geodetic_to_ecef(
                        latitude.to_radians(),
                        longitude.to_radians(),
                        height,
                    ))
                })
            })
        })
    }

    #[test]
    fn a_tile_whose_point_is_below_the_horizon_is_wholly_below_it() {
        let ground = |latitude: f64, longitude: f64| {
            4000.0 * (longitude * 9.0).to_radians().sin() * (latitude * 11.0).to_radians().cos()
                + 3500.0
        };
        for (zoom, x, y) in [
            (1, 2, 1),
            (3, 8, 5),
            (5, 33, 24),
            (6, 66, 48),
            (10, 1064, 778),
        ] {
            let coord = TerrainTileCoord { zoom, x, y };
            let mesh = terrain_tile_with_normals(&coord, TERRAIN_GRID_SIZE, ground);
            let point = encoded_point(&mesh, &coord);
            let vertices: Vec<[f64; 3]> = mesh
                .vertices
                .iter()
                .map(|&[longitude, latitude, height]| {
                    on_unit_sphere(geodetic_to_ecef(
                        latitude.to_radians(),
                        longitude.to_radians(),
                        height,
                    ))
                })
                .collect();

            let (mut hidden, mut out_of_sight) = (0, 0);
            for camera in cameras() {
                let is_out_of_sight = vertices
                    .iter()
                    .all(|&vertex| is_below_horizon(camera, vertex));
                out_of_sight += usize::from(is_out_of_sight);
                if is_below_horizon(camera, point) {
                    hidden += 1;
                    assert!(is_out_of_sight, "{zoom}/{x}/{y} from {camera:?}");
                }
            }
            // a point far out in space also passes the check above, and hides about half as often as it could
            assert!(
                hidden * 10 > out_of_sight * 7,
                "{zoom}/{x}/{y}: {hidden} of {out_of_sight}"
            );
        }
    }

    #[test]
    fn a_flat_tile_has_its_point_where_the_tangents_of_its_corners_meet() {
        let coord = TerrainTileCoord {
            zoom: 5,
            x: 32,
            y: 16,
        };
        let mesh = terrain_tile_with_normals(&coord, TERRAIN_GRID_SIZE, |_, _| 0.0);
        let point = encoded_point(&mesh, &coord);
        let [west, south, east, north] = coord.bounds();
        let unit = |latitude: f64, longitude: f64| {
            on_unit_sphere(geodetic_to_ecef(
                latitude.to_radians(),
                longitude.to_radians(),
                0.0,
            ))
        };
        let centre = scaled_to(1.0, unit((south + north) / 2.0, (west + east) / 2.0));
        let farthest_corner = dot(unit(south, east), centre).min(dot(unit(north, east), centre));
        assert!(
            (length(point) - 1.0 / farthest_corner).abs() < 1e-9,
            "{point:?}"
        );
    }

    #[test]
    fn half_a_globe_with_relief_on_its_rim_is_never_occluded() {
        let coord = TerrainTileCoord {
            zoom: 0,
            x: 1,
            y: 0,
        };
        let mesh = terrain_tile_with_normals(&coord, TERRAIN_GRID_SIZE, |_, _| 2000.0);
        assert!(
            encoded_point(&mesh, &coord)
                .iter()
                .all(|part| part.is_nan())
        );
    }
}
