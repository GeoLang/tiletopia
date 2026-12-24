use tiletopia_core::spatial::geodetic_to_ecef;

use crate::global_dem::{TerrainMesh, TerrainTileCoord, grid_triangles};

pub fn terrain_tile_with_normals(
    coord: &TerrainTileCoord,
    grid_size: u32,
    elevation_at: impl Fn(f64, f64) -> f64,
) -> TerrainMesh {
    let elevations: Vec<f64> = vertices_and_ring(coord, grid_size)
        .into_iter()
        .map(|vertex| {
            vertex.map_or(0.0, |[longitude, latitude]| {
                elevation_at(latitude, longitude)
            })
        })
        .collect();
    terrain_tile_from_ring(coord, grid_size, &elevations)
}

// longitudes and latitudes west to east in rows from the south, none for a ring vertex past a pole
pub fn vertices_and_ring(coord: &TerrainTileCoord, grid_size: u32) -> Vec<Option<[f64; 2]>> {
    let lattice = LevelLattice::new(coord, grid_size);
    let last = i64::from(grid_size);
    (-1..=last)
        .flat_map(|row| (-1..=last).map(move |column| (row, column)))
        .map(|(row, column)| {
            let row = lattice.first_row + row;
            (0..=lattice.rows).contains(&row).then(|| {
                [
                    lattice.longitude(lattice.first_column + column),
                    lattice.latitude(row),
                ]
            })
        })
        .collect()
}

pub fn terrain_tile_from_ring(
    coord: &TerrainTileCoord,
    grid_size: u32,
    elevations: &[f64],
) -> TerrainMesh {
    let lattice = LevelLattice::new(coord, grid_size);
    let side = grid_size as usize + 2;
    let ring = vertices_and_ring(coord, grid_size);
    let positions: Vec<[f64; 3]> = ring
        .iter()
        .zip(elevations)
        .map(|(vertex, &elevation)| {
            vertex.map_or([0.0; 3], |[longitude, latitude]| {
                geodetic_to_ecef(latitude.to_radians(), longitude.to_radians(), elevation)
            })
        })
        .collect();

    let mut vertices = Vec::with_capacity((side - 2) * (side - 2));
    let mut normals = Vec::with_capacity(vertices.capacity());
    for row in 1..side - 1 {
        let row_index = lattice.first_row + row as i64 - 1;
        for column in 1..side - 1 {
            let at = row * side + column;
            let [longitude, latitude] = ring[at].expect("only the ring reaches past a pole");
            vertices.push([longitude, latitude, elevations[at]]);
            normals.push(if row_index == 0 {
                [0.0, 0.0, -1.0]
            } else if row_index == lattice.rows {
                [0.0, 0.0, 1.0]
            } else {
                unit_cross(
                    difference(positions[at + 1], positions[at - 1]),
                    difference(positions[at + side], positions[at - side]),
                )
            });
        }
    }
    TerrainMesh {
        vertices,
        indices: grid_triangles(grid_size),
        earth_centred_normals: Some(normals),
        bounds: coord.bounds(),
        zoom: coord.zoom,
    }
}

struct LevelLattice {
    columns: i64,
    rows: i64,
    first_column: i64,
    first_row: i64,
}

impl LevelLattice {
    fn new(coord: &TerrainTileCoord, grid_size: u32) -> Self {
        let steps = i64::from(grid_size - 1);
        let (x_tiles, y_tiles) = TerrainTileCoord::grid_at_zoom(coord.zoom);
        LevelLattice {
            columns: i64::from(x_tiles) * steps,
            rows: i64::from(y_tiles) * steps,
            first_column: i64::from(coord.x) * steps,
            first_row: i64::from(coord.y) * steps,
        }
    }

    fn longitude(&self, column: i64) -> f64 {
        column as f64 * 360.0 / self.columns as f64 - 180.0
    }

    fn latitude(&self, row: i64) -> f64 {
        row as f64 * 180.0 / self.rows as f64 - 90.0
    }
}

fn difference(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn unit_cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    let cross = [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ];
    let length = cross.iter().map(|part| part * part).sum::<f64>().sqrt();
    cross.map(|part| part / length)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRID: u32 = 9;

    fn rough_ground(latitude: f64, longitude: f64) -> f64 {
        let longitude = longitude.to_radians();
        3000.0 * (7.0 * longitude).sin() * (latitude * 0.3).cos() + 500.0 * (31.0 * longitude).cos()
    }

    fn tile(zoom: u32, x: u32, y: u32) -> TerrainMesh {
        terrain_tile_with_normals(&TerrainTileCoord { zoom, x, y }, GRID, rough_ground)
    }

    fn normal(mesh: &TerrainMesh, row: u32, column: u32) -> [f64; 3] {
        mesh.earth_centred_normals.as_ref().unwrap()[(row * GRID + column) as usize]
    }

    fn assert_same(a: [f64; 3], b: [f64; 3]) {
        for axis in 0..3 {
            assert!((a[axis] - b[axis]).abs() < 1e-9, "{a:?} and {b:?}");
        }
    }

    #[test]
    fn neighbouring_tiles_have_the_same_normals_on_their_shared_edge() {
        let last = GRID - 1;
        let (x_tiles, _) = TerrainTileCoord::grid_at_zoom(5);
        for (west, east) in [(33, 34), (x_tiles - 1, 0)] {
            let (west, east) = (tile(5, west, 20), tile(5, east, 20));
            for row in 0..GRID {
                assert_same(normal(&west, row, last), normal(&east, row, 0));
            }
        }
        let (south, north) = (tile(5, 33, 20), tile(5, 33, 21));
        for column in 0..GRID {
            assert_same(normal(&south, last, column), normal(&north, 0, column));
        }
    }

    #[test]
    fn a_slope_up_to_the_east_leans_west_and_the_poles_point_along_the_axis() {
        let coord = TerrainTileCoord {
            zoom: 8,
            x: 256,
            y: 128,
        };
        // the first vertex is at longitude 0 and latitude 0, where x is up and y is east
        let metres_per_degree = 111_319.49;
        let mesh =
            terrain_tile_with_normals(&coord, GRID, |_, longitude| longitude * metres_per_degree);
        let [up, east, north] = normal(&mesh, 0, 0);
        let half = std::f64::consts::FRAC_1_SQRT_2;
        assert!((up - half).abs() < 1e-3, "{up}");
        assert!((east + half).abs() < 1e-3, "{east}");
        assert!(north.abs() < 1e-3, "{north}");

        for column in 0..GRID {
            assert_same(normal(&tile(2, 3, 0), 0, column), [0.0, 0.0, -1.0]);
            assert_same(normal(&tile(2, 3, 3), GRID - 1, column), [0.0, 0.0, 1.0]);
        }
    }
}
