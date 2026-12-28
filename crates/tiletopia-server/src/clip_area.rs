use tiletopia_ingest::ifc_elements::ecef_to_geodetic;
use tiletopia_ingest::{IngestError, MeshData};

use crate::cut_limits::Deadline;

const MEAN_EARTH_RADIUS_METRES: f64 = 6_371_008.8;

// 48 bytes of position, normal, texture place and index for each, a third of 1 GiB together
const MOST_CUT_CORNERS: usize = 7_000_000;

// ion's limit on a clip of the caller's own assets
const MOST_SQUARE_KILOMETRES: f64 = 200.0;

const MOST_POLYGON_CORNERS: usize = 10_000;

// 1e-12 degrees is 0.1 micrometres on the ground
const CROSSING_TOLERANCE_DEGREES: f64 = 1e-12;
const MOST_CROSSING_STEPS: usize = 30;

// a straight 50 metre edge leaves the parallel through its ends by 0.05 mm at 47 degrees, and that grows with the square of its length
const LONGEST_CUT_EDGE_METRES: f64 = 50.0;

// triangles that only touch a piece leave slivers as narrow as the crossing tolerance
const NARROWEST_CUT_METRES: f64 = 1e-6;

fn wrapped_degrees(degrees: f64) -> f64 {
    (degrees + 180.0).rem_euclid(360.0) - 180.0
}

fn cross(origin: [f64; 2], first: [f64; 2], second: [f64; 2]) -> f64 {
    (first[0] - origin[0]) * (second[1] - origin[1])
        - (first[1] - origin[1]) * (second[0] - origin[0])
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PlanBounds {
    pub(crate) low: [f64; 2],
    pub(crate) high: [f64; 2],
}

impl PlanBounds {
    fn around(points: &[[f64; 2]]) -> Self {
        let empty = PlanBounds {
            low: [f64::INFINITY; 2],
            high: [f64::NEG_INFINITY; 2],
        };
        points.iter().fold(empty, |bounds, point| PlanBounds {
            low: std::array::from_fn(|axis| bounds.low[axis].min(point[axis])),
            high: std::array::from_fn(|axis| bounds.high[axis].max(point[axis])),
        })
    }

    fn touches(&self, other: &PlanBounds, margin: f64) -> bool {
        (0..2).all(|axis| {
            self.low[axis] <= other.high[axis] + margin
                && self.high[axis] >= other.low[axis] - margin
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct PlanEdge {
    start: [f64; 2],
    direction: [f64; 2],
}

impl PlanEdge {
    // positive on the left of the edge, which is the inside of a counter-clockwise ring
    fn degrees_inside(&self, plan: [f64; 2]) -> f64 {
        self.direction[0] * (plan[1] - self.start[1])
            - self.direction[1] * (plan[0] - self.start[0])
    }
}

#[derive(Debug, Clone)]
struct ConvexPiece {
    edges: Vec<PlanEdge>,
    bounds: PlanBounds,
}

impl ConvexPiece {
    fn new(counter_clockwise_corners: &[[f64; 2]]) -> Self {
        let corners = counter_clockwise_corners;
        let edges = (0..corners.len())
            .map(|index| {
                let start = corners[index];
                let end = corners[(index + 1) % corners.len()];
                let offset = [end[0] - start[0], end[1] - start[1]];
                let length = offset[0].hypot(offset[1]);
                PlanEdge {
                    start,
                    direction: [offset[0] / length, offset[1] / length],
                }
            })
            .collect();
        ConvexPiece {
            edges,
            bounds: PlanBounds::around(corners),
        }
    }

    fn contains(&self, plan: [f64; 2], margin: f64) -> bool {
        self.edges
            .iter()
            .all(|edge| edge.degrees_inside(plan) >= margin - CROSSING_TOLERANCE_DEGREES)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ClipArea {
    centre_longitude: f64,
    pieces: Vec<ConvexPiece>,
    bounds: PlanBounds,
}

fn square_kilometres_of(ring: &[[f64; 2]]) -> f64 {
    let twice_area: f64 = (0..ring.len())
        .map(|index| {
            let [longitude, latitude] = ring[index].map(f64::to_radians);
            let [next_longitude, next_latitude] =
                ring[(index + 1) % ring.len()].map(f64::to_radians);
            (next_longitude - longitude) * (latitude.sin() + next_latitude.sin())
        })
        .sum();
    twice_area.abs() / 2.0 * (MEAN_EARTH_RADIUS_METRES / 1000.0).powi(2)
}

impl ClipArea {
    pub(crate) fn from_rectangle_radians(rectangle: [f64; 4]) -> Result<Self, String> {
        let [west, south, east, north] = rectangle.map(f64::to_degrees);
        let half_turn = 180.0 + 1e-9;
        let on_the_globe = [west, east]
            .iter()
            .all(|longitude| longitude.abs() <= half_turn)
            && [south, north]
                .iter()
                .all(|latitude| latitude.abs() <= 90.0 + 1e-9);
        if !on_the_globe {
            return Err(
                "clipRegion is [west, south, east, north] in radians, each on the globe"
                    .to_string(),
            );
        }
        // rectangles across the antimeridian have west above east
        let width = if east < west {
            east + 360.0 - west
        } else {
            east - west
        };
        if width <= 0.0 || south >= north {
            return Err("clipRegion covers no ground: south must be below north, and west and east must differ".to_string());
        }
        let centre_longitude = wrapped_degrees(west + width / 2.0);
        let half_width = width / 2.0;
        let corners = [
            [-half_width, south],
            [half_width, south],
            [half_width, north],
            [-half_width, north],
        ];
        Self::from_pieces(
            centre_longitude,
            vec![ConvexPiece::new(&corners)],
            square_kilometres_of(&corners),
        )
    }

    pub(crate) fn from_polygon_degrees(rings: &[Vec<[f64; 2]>]) -> Result<Self, String> {
        let corner_count: usize = rings.iter().map(Vec::len).sum();
        if corner_count > MOST_POLYGON_CORNERS {
            return Err(format!(
                "clipPolygon has {corner_count} corners, and {MOST_POLYGON_CORNERS} is the most"
            ));
        }
        let on_the_globe = rings.iter().flatten().all(|[longitude, latitude]| {
            (-180.0..=180.0).contains(longitude) && (-90.0..=90.0).contains(latitude)
        });
        if !on_the_globe {
            return Err("clipPolygon has a corner off the globe, its coordinates are longitude and latitude in degrees".to_string());
        }
        let Some(first_corner) = rings.first().and_then(|outer| outer.first()) else {
            return Err("clipPolygon has no ring".to_string());
        };
        let first_longitude = first_corner[0];
        let open_rings = rings
            .iter()
            .map(|ring| {
                let mut ring = ring.clone();
                if ring.first() == ring.last() {
                    ring.pop();
                }
                if ring.len() < 3 {
                    return Err("clipPolygon has a ring of fewer than three corners".to_string());
                }
                for corner in &mut ring {
                    corner[0] = wrapped_degrees(corner[0] - first_longitude);
                }
                Ok(ring)
            })
            .collect::<Result<Vec<_>, String>>()?;

        let mut flat = Vec::with_capacity(corner_count * 2);
        let mut hole_starts = Vec::new();
        for (index, ring) in open_rings.iter().enumerate() {
            if index > 0 {
                hole_starts.push(flat.len() / 2);
            }
            flat.extend(ring.iter().flatten());
        }
        let triangles = earcutr::earcut(&flat, &hole_starts, 2)
            .map_err(|error| format!("clipPolygon could not be read: {error}"))?;
        let corner = |index: usize| [flat[index * 2], flat[index * 2 + 1]];
        let mut triangulated_degrees = 0.0;
        let mut pieces = Vec::with_capacity(triangles.len() / 3);
        for triangle in triangles.as_chunks::<3>().0 {
            let [first, second, third] = triangle.map(corner);
            let twice_area = cross(first, second, third);
            triangulated_degrees += twice_area.abs() / 2.0;
            if twice_area > 0.0 {
                pieces.push(ConvexPiece::new(&[first, second, third]));
            } else if twice_area < 0.0 {
                pieces.push(ConvexPiece::new(&[first, third, second]));
            }
        }
        let plan_area = |ring: &[[f64; 2]]| {
            (1..ring.len() - 1)
                .map(|index| cross(ring[0], ring[index], ring[index + 1]) / 2.0)
                .sum::<f64>()
                .abs()
        };
        let mut ring_degrees = open_rings.iter().map(|ring| plan_area(ring));
        let polygon_degrees = ring_degrees.next().unwrap_or(0.0) - ring_degrees.sum::<f64>();
        // earcut returns triangles of another area when a ring crosses itself
        if pieces.is_empty()
            || (triangulated_degrees - polygon_degrees).abs() > 1e-6 * triangulated_degrees
        {
            return Err(
                "clipPolygon crosses itself, has a hole outside it, or covers no ground"
                    .to_string(),
            );
        }
        let mut ring_kilometres = open_rings.iter().map(|ring| square_kilometres_of(ring));
        let square_kilometres =
            ring_kilometres.next().unwrap_or(0.0) - ring_kilometres.sum::<f64>();
        Self::from_pieces(first_longitude, pieces, square_kilometres)
    }

    fn from_pieces(
        centre_longitude: f64,
        pieces: Vec<ConvexPiece>,
        square_kilometres: f64,
    ) -> Result<Self, String> {
        if square_kilometres > MOST_SQUARE_KILOMETRES {
            return Err(format!(
                "the clip covers {square_kilometres:.1} square kilometres, and {MOST_SQUARE_KILOMETRES} is the most"
            ));
        }
        let corners: Vec<[f64; 2]> = pieces
            .iter()
            .flat_map(|piece| [piece.bounds.low, piece.bounds.high])
            .collect();
        Ok(ClipArea {
            centre_longitude,
            bounds: PlanBounds::around(&corners),
            pieces,
        })
    }

    pub(crate) fn contains_ecef(&self, position: [f64; 3]) -> bool {
        self.contains(self.plan_of_ecef(position))
    }

    pub(crate) fn plan_bounds(&self) -> PlanBounds {
        self.bounds
    }

    pub(crate) fn longitude_of(&self, plan_longitude: f64) -> f64 {
        wrapped_degrees(self.centre_longitude + plan_longitude)
    }

    pub(crate) fn centre_degrees(&self) -> [f64; 2] {
        let PlanBounds { low, high } = self.bounds;
        [
            self.longitude_of((low[0] + high[0]) / 2.0),
            (low[1] + high[1]) / 2.0,
        ]
    }

    fn plan_of_ecef(&self, position: [f64; 3]) -> [f64; 2] {
        let (latitude, longitude, _) = ecef_to_geodetic(position);
        [
            wrapped_degrees(longitude.to_degrees() - self.centre_longitude),
            latitude.to_degrees(),
        ]
    }

    fn contains(&self, plan: [f64; 2]) -> bool {
        self.pieces.iter().any(|piece| piece.contains(plan, 0.0))
    }
}

pub(crate) fn transformed(matrix: &[f64; 16], [x, y, z]: [f64; 3]) -> [f64; 3] {
    [0, 1, 2]
        .map(|row| matrix[row] * x + matrix[row + 4] * y + matrix[row + 8] * z + matrix[row + 12])
}

#[derive(Clone, Copy)]
struct Corner {
    position: [f64; 3],
    plan: [f64; 2],
    normal: [f32; 3],
    texcoord: [f32; 2],
}

fn between<const WIDTH: usize>(
    first: [f32; WIDTH],
    second: [f32; WIDTH],
    along: f64,
) -> [f32; WIDTH] {
    std::array::from_fn(|axis| {
        (f64::from(first[axis]) + along * (f64::from(second[axis]) - f64::from(first[axis]))) as f32
    })
}

fn position_between(first: &Corner, second: &Corner, along: f64) -> [f64; 3] {
    std::array::from_fn(|axis| {
        first.position[axis] + along * (second.position[axis] - first.position[axis])
    })
}

fn height_over_longest_edge(triangle: &[Corner; 3]) -> f64 {
    let [first, second, third] = triangle.map(|corner| corner.position);
    let along = |to: [f64; 3]| [0, 1, 2].map(|axis| to[axis] - first[axis]);
    let ([ax, ay, az], [bx, by, bz]) = (along(second), along(third));
    let twice_area = (ay * bz - az * by)
        .hypot(az * bx - ax * bz)
        .hypot(ax * by - ay * bx);
    twice_area / longest_edge(triangle).metres.max(f64::MIN_POSITIVE)
}

struct LongestEdge {
    from: usize,
    metres: f64,
}

fn longest_edge(triangle: &[Corner; 3]) -> LongestEdge {
    let length = |from: usize| {
        let (start, end) = (triangle[from].position, triangle[(from + 1) % 3].position);
        (0..3)
            .map(|axis| (end[axis] - start[axis]).powi(2))
            .sum::<f64>()
            .sqrt()
    };
    let from = (0..3)
        .max_by(|first, second| length(*first).total_cmp(&length(*second)))
        .expect("a triangle has three edges");
    LongestEdge {
        from,
        metres: length(from),
    }
}

struct CutMesh {
    mesh: MeshData,
    has_normals: bool,
    has_texcoords: bool,
}

impl CutMesh {
    fn push(&mut self, corner: &Corner) -> u32 {
        self.mesh.positions.push(corner.position);
        if self.has_normals {
            self.mesh.normals.push(corner.normal);
        }
        if self.has_texcoords {
            self.mesh.texcoords.push(corner.texcoord);
        }
        self.mesh.positions.len() as u32 - 1
    }

    fn push_fan(&mut self, corners: &[Corner]) {
        let indices: Vec<u32> = corners.iter().map(|corner| self.push(corner)).collect();
        for next in 1..indices.len().saturating_sub(1) {
            let triangle = [corners[0], corners[next], corners[next + 1]];
            if height_over_longest_edge(&triangle) < NARROWEST_CUT_METRES {
                continue;
            }
            self.mesh
                .indices
                .extend([indices[0], indices[next], indices[next + 1]]);
        }
    }
}

pub(crate) struct MeshClipper<'a> {
    pub(crate) area: &'a ClipArea,
    pub(crate) to_ecef: [f64; 16],
    pub(crate) deadline: Deadline,
}

impl MeshClipper<'_> {
    fn plan_of(&self, position: [f64; 3]) -> [f64; 2] {
        self.area.plan_of_ecef(transformed(&self.to_ecef, position))
    }

    fn crossing(&self, inside: &Corner, outside: &Corner, edge: &PlanEdge) -> Corner {
        // longitude and latitude are not linear along a straight edge, so the crossing is searched for
        let (mut low, mut low_distance) = (0.0, edge.degrees_inside(inside.plan));
        let (mut high, mut high_distance) = (1.0, edge.degrees_inside(outside.plan));
        let mut along = low_distance / (low_distance - high_distance);
        for _ in 0..MOST_CROSSING_STEPS {
            let distance =
                edge.degrees_inside(self.plan_of(position_between(inside, outside, along)));
            if distance.abs() <= CROSSING_TOLERANCE_DEGREES {
                break;
            }
            if distance > 0.0 {
                (low, low_distance) = (along, distance);
            } else {
                (high, high_distance) = (along, distance);
            }
            along = low + (high - low) * low_distance / (low_distance - high_distance);
        }
        self.corner_between(inside, outside, along)
    }

    fn corner_between(&self, first: &Corner, second: &Corner, along: f64) -> Corner {
        let position = position_between(first, second, along);
        Corner {
            position,
            plan: self.plan_of(position),
            normal: between(first.normal, second.normal, along),
            texcoord: between(first.texcoord, second.texcoord, along),
        }
    }

    fn part_in_piece(&self, triangle: [Corner; 3], piece: &ConvexPiece) -> Vec<Corner> {
        let mut kept = triangle.to_vec();
        for edge in &piece.edges {
            let corners = std::mem::take(&mut kept);
            for (index, current) in corners.iter().enumerate() {
                let next = &corners[(index + 1) % corners.len()];
                let current_is_inside =
                    edge.degrees_inside(current.plan) >= -CROSSING_TOLERANCE_DEGREES;
                let next_is_inside = edge.degrees_inside(next.plan) >= -CROSSING_TOLERANCE_DEGREES;
                if current_is_inside {
                    kept.push(*current);
                }
                match (current_is_inside, next_is_inside) {
                    (true, false) => kept.push(self.crossing(current, next, edge)),
                    (false, true) => kept.push(self.crossing(next, current, edge)),
                    _ => {}
                }
            }
            if kept.len() < 3 {
                return Vec::new();
            }
        }
        kept
    }

    fn clip_into(&self, cut: &mut CutMesh, triangle: [Corner; 3], pieces: &[ConvexPiece]) {
        let bounds = PlanBounds::around(&triangle.map(|corner| corner.plan));
        let longest = longest_edge(&triangle);
        // edges bend away from the corners' longitudes and latitudes by an eighth of this times the latitude's tangent
        let margin = 2.0
            * (longest.metres / MEAN_EARTH_RADIUS_METRES)
                .powi(2)
                .to_degrees();
        for (index, piece) in pieces.iter().enumerate() {
            if !bounds.touches(&piece.bounds, margin) {
                continue;
            }
            let is_long = longest.metres > LONGEST_CUT_EDGE_METRES;
            let inset = if is_long { margin } else { 0.0 };
            if triangle
                .iter()
                .all(|corner| piece.contains(corner.plan, inset))
            {
                cut.push_fan(&triangle);
                return;
            }
            if is_long {
                let start = triangle[longest.from];
                let end = triangle[(longest.from + 1) % 3];
                let opposite = triangle[(longest.from + 2) % 3];
                let middle = self.corner_between(&start, &end, 0.5);
                self.clip_into(cut, [start, middle, opposite], &pieces[index..]);
                self.clip_into(cut, [middle, end, opposite], &pieces[index..]);
                return;
            }
            cut.push_fan(&self.part_in_piece(triangle, piece));
        }
    }

    pub(crate) fn clip(&self, mesh: &MeshData) -> Result<Option<MeshData>, IngestError> {
        let vertex_count = mesh.positions.len();
        let mut cut = CutMesh {
            has_normals: mesh.normals.len() == vertex_count,
            has_texcoords: mesh.texcoords.len() == vertex_count,
            mesh: MeshData {
                positions: Vec::new(),
                normals: Vec::new(),
                texcoords: Vec::new(),
                indices: Vec::new(),
                name: mesh.name.clone(),
                material: None,
                asset_id: mesh.asset_id.clone(),
                class: mesh.class.clone(),
                storey: mesh.storey.clone(),
                element_color: mesh.element_color,
                drawing: mesh.drawing.clone(),
                double_sided: mesh.double_sided,
            },
        };
        let plans: Vec<[f64; 2]> = mesh
            .positions
            .iter()
            .map(|position| self.plan_of(*position))
            .collect();
        let mut kept_vertices: Vec<Option<u32>> = vec![None; vertex_count];
        for triangle in mesh.indices.as_chunks::<3>().0 {
            self.deadline.check()?;
            if cut.mesh.positions.len() > MOST_CUT_CORNERS {
                return Err(IngestError::TooLarge(format!(
                    "the cut piece has over {MOST_CUT_CORNERS} corners: cut a smaller area, or an area with fewer corners"
                )));
            }
            let corners = triangle.map(|vertex| {
                let vertex = vertex as usize;
                Corner {
                    position: mesh.positions[vertex],
                    plan: plans[vertex],
                    normal: if cut.has_normals {
                        mesh.normals[vertex]
                    } else {
                        [0.0; 3]
                    },
                    texcoord: if cut.has_texcoords {
                        mesh.texcoords[vertex]
                    } else {
                        [0.0; 2]
                    },
                }
            });
            let is_finite = corners
                .iter()
                .all(|corner| corner.plan.iter().all(|degrees| degrees.is_finite()));
            if !is_finite {
                continue;
            }
            let is_short = longest_edge(&corners).metres <= LONGEST_CUT_EDGE_METRES;
            let is_whole = is_short
                && self.area.pieces.iter().any(|piece| {
                    corners
                        .iter()
                        .all(|corner| piece.contains(corner.plan, 0.0))
                });
            if !is_whole {
                self.clip_into(&mut cut, corners, &self.area.pieces);
                continue;
            }
            for (vertex, corner) in triangle.iter().zip(&corners) {
                let kept = &mut kept_vertices[*vertex as usize];
                let index = *kept.get_or_insert_with(|| cut.push(corner));
                cut.mesh.indices.push(index);
            }
        }
        if cut.mesh.indices.is_empty() {
            return Ok(None);
        }
        cut.mesh.material = mesh.material.clone();
        Ok(Some(cut.mesh))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiletopia_core::spatial::enu_to_ecef_matrix;

    const LONGITUDE: f64 = 7.5;
    const LATITUDE: f64 = 46.9;

    fn square_mesh(half_side_metres: f64) -> MeshData {
        let side = half_side_metres;
        MeshData {
            positions: vec![
                [-side, -side, 5.0],
                [side, -side, 5.0],
                [side, side, 5.0],
                [-side, side, 5.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            texcoords: vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]],
            indices: vec![0, 1, 2, 0, 2, 3],
            name: "square".to_string(),
            material: None,
            asset_id: None,
            class: None,
            storey: None,
            element_color: None,
            drawing: None,
            double_sided: false,
        }
    }

    fn frame() -> [f64; 16] {
        enu_to_ecef_matrix(LATITUDE.to_radians(), LONGITUDE.to_radians(), 0.0)
    }

    fn degrees_at([east, north]: [f64; 2]) -> [f64; 2] {
        let (latitude, longitude, _) = ecef_to_geodetic(transformed(&frame(), [east, north, 5.0]));
        [longitude.to_degrees(), latitude.to_degrees()]
    }

    fn plan_area(mesh: &MeshData) -> f64 {
        mesh.indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|triangle| {
                let [first, second, third] = triangle.map(|vertex| {
                    let [x, y, _] = mesh.positions[vertex as usize];
                    [x, y]
                });
                cross(first, second, third) / 2.0
            })
            .sum()
    }

    fn clipped(area: &ClipArea, mesh: &MeshData) -> Option<MeshData> {
        MeshClipper {
            area,
            to_ecef: frame(),
            deadline: Deadline::from_now(),
        }
        .clip(mesh)
        .unwrap()
    }

    #[test]
    fn a_polygon_with_a_notch_and_a_hole_keeps_its_own_area() {
        let ring = |corners: &[[f64; 2]]| -> Vec<[f64; 2]> {
            corners.iter().map(|corner| degrees_at(*corner)).collect()
        };
        // an L of 300 square metres with a 4 metre square hole
        let outer = ring(&[
            [-10.0, -10.0],
            [10.0, -10.0],
            [10.0, 0.0],
            [0.0, 0.0],
            [0.0, 10.0],
            [-10.0, 10.0],
        ]);
        let hole = ring(&[[-8.0, -8.0], [-4.0, -8.0], [-4.0, -4.0], [-8.0, -4.0]]);
        let area = ClipArea::from_polygon_degrees(&[outer, hole]).unwrap();

        let mesh = clipped(&area, &square_mesh(50.0)).unwrap();

        assert!(
            (plan_area(&mesh) - 284.0).abs() < 1e-3,
            "{}",
            plan_area(&mesh)
        );
        assert_eq!(mesh.normals.len(), mesh.positions.len());
        // texture coordinates stay a linear function of the position
        for (position, texcoord) in mesh.positions.iter().zip(&mesh.texcoords) {
            assert!((f64::from(texcoord[0]) - (position[0] + 50.0) / 100.0).abs() < 1e-6);
            assert!((f64::from(texcoord[1]) - (50.0 - position[1]) / 100.0).abs() < 1e-6);
        }
    }

    #[test]
    fn a_long_edge_is_cut_on_the_boundary_and_not_beside_it() {
        let [west, _] = degrees_at([-1000.0, 0.0]);
        let [east, _] = degrees_at([3000.0, 0.0]);
        let area = ClipArea::from_rectangle_radians(
            [west, LATITUDE - 0.01, east, LATITUDE + 0.01].map(f64::to_radians),
        )
        .unwrap();

        let mesh = clipped(&area, &square_mesh(20_000.0)).unwrap();

        let bounds = PlanBounds::around(
            &mesh
                .positions
                .iter()
                .map(|position| area.plan_of_ecef(transformed(&frame(), *position)))
                .collect::<Vec<_>>(),
        );
        for axis in 0..2 {
            assert!((bounds.low[axis] - area.bounds.low[axis]).abs() < 1e-9);
            assert!((bounds.high[axis] - area.bounds.high[axis]).abs() < 1e-9);
        }
    }

    #[test]
    fn meshes_outside_the_area_are_dropped_and_ones_inside_keep_their_vertices() {
        let [west, south] = degrees_at([-60.0, -60.0]);
        let [east, north] = degrees_at([60.0, 60.0]);
        let around =
            ClipArea::from_rectangle_radians([west, south, east, north].map(f64::to_radians))
                .unwrap();
        let beside = ClipArea::from_rectangle_radians(
            [east, south, east + 0.001, north].map(f64::to_radians),
        )
        .unwrap();
        let mesh = square_mesh(15.0);

        assert_eq!(clipped(&around, &mesh).unwrap().positions, mesh.positions);
        assert!(clipped(&beside, &mesh).is_none());
    }

    #[test]
    fn a_rectangle_across_the_antimeridian_has_both_sides_inside() {
        let area =
            ClipArea::from_rectangle_radians([179.99, -17.01, -179.99, -17.0].map(f64::to_radians))
                .unwrap();
        let at = |longitude: f64| {
            tiletopia_core::spatial::geodetic_to_ecef(
                (-17.005f64).to_radians(),
                longitude.to_radians(),
                0.0,
            )
        };
        assert!(area.contains_ecef(at(179.995)));
        assert!(area.contains_ecef(at(-179.995)));
        assert!(!area.contains_ecef(at(179.98)));
        assert!(!area.contains_ecef(at(0.0)));
    }

    #[test]
    fn areas_over_the_limit_and_rings_that_cross_themselves_are_refused() {
        let too_large =
            ClipArea::from_rectangle_radians([7.0, 46.0, 7.5, 46.5].map(f64::to_radians))
                .unwrap_err();
        assert!(too_large.contains("square kilometres"), "{too_large}");
        let bow_tie = vec![[7.0, 46.0], [7.01, 46.01], [7.01, 46.0], [7.0, 46.01]];
        let crossed = ClipArea::from_polygon_degrees(&[bow_tie]).unwrap_err();
        assert!(crossed.contains("crosses itself"), "{crossed}");
    }

    #[test]
    fn a_cut_past_its_deadline_is_refused() {
        let corners = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0]].map(degrees_at);
        let area = ClipArea::from_polygon_degrees(&[corners.to_vec()]).unwrap();
        let clipper = MeshClipper {
            area: &area,
            to_ecef: frame(),
            deadline: Deadline::passed(),
        };
        assert!(matches!(
            clipper.clip(&square_mesh(10.0)),
            Err(IngestError::TooLarge(_))
        ));
    }
}
