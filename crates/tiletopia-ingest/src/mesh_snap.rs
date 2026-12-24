use std::collections::HashMap;
use std::ops::Range;

use crate::mesh_section::{WELD_DISTANCE_METRES, cross, dot, scale, sub, unit};

type Point = [f64; 3];

const MOST_FLAT_FOLD_DEGREES: f64 = 1.0;
// boolean cuts leave slivers that lie on their face within two degrees, and ramps rise by five
const SAME_DIRECTION_DEGREES: f64 = 3.0;
// twelve-sided cylinders fold by 30 degrees, give or take the rounding of f32 vertices
const LEAST_SHARP_FOLD_DEGREES: f64 = 29.99;
const LEAST_ARC_SEGMENTS: usize = 3;
// ifc-lite draws circles under one metre in radius with eight sides, which fold and turn by 45 degrees
const LEAST_ROUND_POLYGON_SIDES: usize = 5;
const MOST_SIDE_LENGTH_RATIO: f64 = 1.01;
const MOST_SPLIT_CHECKS_PER_ELEMENT: usize = 50_000_000;
const MOST_SPLIT_PIECES_PER_ELEMENT: usize = 1_000_000;
// f64 steps by 15 nanometres at this distance, far under the weld distance
const FARTHEST_VERTEX_METRES: f64 = 1e8;
const MOST_EDGES_TESTED_FOR_SIGHT: usize = 16;
const LEAST_COVER_DISTANCE_METRES: f64 = 2e-3;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SnapMesh {
    positions: Vec<Point>,
    triangles: Vec<[u32; 3]>,
    face_ends: Vec<u32>,
    piece_vertices: Vec<u32>,
    piece_ends: Vec<u32>,
    chain_ends: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapMode {
    Nearest,
    NearestKeyPoint,
    Midpoint,
    Center,
    Bisector,
    Intersection,
}

#[derive(Debug, Clone, Copy)]
pub struct SnapRequest {
    pub mode: SnapMode,
    pub test_point: Point,
    pub close_point: Point,
    pub world_to_view: Option<[[f64; 4]; 4]>,
    pub aperture: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SnappedGeometry {
    Segment([Point; 2]),
    Arc {
        center: Point,
        radius: f64,
        start: Point,
        middle: Point,
        end: Point,
    },
    Surface,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Snap {
    pub point: Point,
    pub hit_point: Point,
    pub normal: Option<Point>,
    pub is_within_aperture: bool,
    pub geometry: SnappedGeometry,
}

#[derive(Debug, Clone, Copy)]
struct Circle {
    center: Point,
    radius: f64,
    axis: Point,
}

fn plus(left: Point, right: Point) -> Point {
    std::array::from_fn(|axis| left[axis] + right[axis])
}

fn between(start: Point, end: Point, along: f64) -> Point {
    std::array::from_fn(|axis| start[axis] + along * (end[axis] - start[axis]))
}

fn distance_squared(left: Point, right: Point) -> f64 {
    let offset = sub(left, right);
    dot(offset, offset)
}

fn distance(left: Point, right: Point) -> f64 {
    distance_squared(left, right).sqrt()
}

fn along_segment(point: Point, [start, end]: [Point; 2]) -> f64 {
    let direction = sub(end, start);
    let length_squared = dot(direction, direction);
    if length_squared == 0.0 {
        return 0.0;
    }
    (dot(sub(point, start), direction) / length_squared).clamp(0.0, 1.0)
}

fn closest_on_segment(point: Point, segment: [Point; 2]) -> Point {
    between(segment[0], segment[1], along_segment(point, segment))
}

fn closest_on_triangle(point: Point, [a, b, c]: [Point; 3]) -> Point {
    let (ab, ac) = (sub(b, a), sub(c, a));
    let from_a = sub(point, a);
    let (d1, d2) = (dot(ab, from_a), dot(ac, from_a));
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let from_b = sub(point, b);
    let (d3, d4) = (dot(ab, from_b), dot(ac, from_b));
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let across_c = d1 * d4 - d3 * d2;
    if across_c <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return between(a, b, d1 / (d1 - d3));
    }
    let from_c = sub(point, c);
    let (d5, d6) = (dot(ab, from_c), dot(ac, from_c));
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let across_b = d5 * d2 - d1 * d6;
    if across_b <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return between(a, c, d2 / (d2 - d6));
    }
    let across_a = d3 * d6 - d5 * d4;
    if across_a <= 0.0 && d4 >= d3 && d5 >= d6 {
        return between(b, c, (d4 - d3) / ((d4 - d3) + (d5 - d6)));
    }
    let total = across_a + across_b + across_c;
    plus(
        a,
        plus(scale(ab, across_b / total), scale(ac, across_c / total)),
    )
}

fn closest_between_segments(first: [Point; 2], second: [Point; 2]) -> [Point; 2] {
    let (along_first, along_second) = (sub(first[1], first[0]), sub(second[1], second[0]));
    let offset = sub(first[0], second[0]);
    let (a, e) = (
        dot(along_first, along_first),
        dot(along_second, along_second),
    );
    let (b, c, f) = (
        dot(along_first, along_second),
        dot(along_first, offset),
        dot(along_second, offset),
    );
    let spread = a * e - b * b;
    let start = if spread > 1e-12 * a * e {
        ((b * f - c * e) / spread).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let on_second = closest_on_segment(between(first[0], first[1], start), second);
    [closest_on_segment(on_second, first), on_second]
}

fn welded(points: &[Point]) -> (Vec<Point>, Vec<u32>) {
    const CELL_METRES: f64 = 2.0 * WELD_DISTANCE_METRES;
    let mut kept: Vec<Point> = Vec::new();
    let mut by_bits: HashMap<[u64; 3], u32> = HashMap::new();
    let mut by_cell: HashMap<[i64; 3], Vec<u32>> = HashMap::new();
    let cell = |coordinate: f64| (coordinate / CELL_METRES).floor() as i64;
    let vertices = points
        .iter()
        .map(|&point| {
            *by_bits
                .entry(point.map(|coordinate| (coordinate + 0.0).to_bits()))
                .or_insert_with(|| {
                    let lowest = point.map(|coordinate| cell(coordinate - WELD_DISTANCE_METRES));
                    let highest = point.map(|coordinate| cell(coordinate + WELD_DISTANCE_METRES));
                    for x in lowest[0]..=highest[0] {
                        for y in lowest[1]..=highest[1] {
                            for z in lowest[2]..=highest[2] {
                                let near = by_cell.get(&[x, y, z]).into_iter().flatten();
                                for &vertex in near {
                                    if distance(kept[vertex as usize], point)
                                        <= WELD_DISTANCE_METRES
                                    {
                                        return vertex;
                                    }
                                }
                            }
                        }
                    }
                    let vertex = kept.len() as u32;
                    kept.push(point);
                    by_cell.entry(point.map(cell)).or_default().push(vertex);
                    vertex
                })
        })
        .collect();
    (kept, vertices)
}

fn has_height(corners: [Point; 3]) -> bool {
    let doubled_area = cross(sub(corners[1], corners[0]), sub(corners[2], corners[0]));
    let longest = (0..3)
        .map(|corner| distance_squared(corners[corner], corners[(corner + 1) % 3]))
        .fold(0.0, f64::max);
    dot(doubled_area, doubled_area) > WELD_DISTANCE_METRES * WELD_DISTANCE_METRES * longest
}

#[derive(Clone, Copy)]
struct EdgeSide {
    ends: [u32; 2],
    triangle: u32,
    direction_into_triangle: [f32; 3],
}

fn ordered(first: u32, second: u32) -> [u32; 2] {
    [first.min(second), first.max(second)]
}

fn edge_sides(positions: &[Point], triangles: &[[u32; 3]]) -> Vec<EdgeSide> {
    let mut sides = Vec::with_capacity(triangles.len() * 3);
    for (index, corners) in triangles.iter().enumerate() {
        for corner in 0..3 {
            let (start, end) = (corners[corner], corners[(corner + 1) % 3]);
            let apex = positions[corners[(corner + 2) % 3] as usize];
            let (from, to) = (positions[start as usize], positions[end as usize]);
            let direction = unit(sub(to, from)).expect("welded corners are apart");
            let to_apex = sub(apex, from);
            let inward = unit(sub(to_apex, scale(direction, dot(to_apex, direction))))
                .expect("triangles without height are dropped");
            sides.push(EdgeSide {
                ends: ordered(start, end),
                triangle: index as u32,
                direction_into_triangle: inward.map(|component| component as f32),
            });
        }
    }
    sides
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeKind {
    Border,
    Flat,
    Smooth,
    Sharp,
}

fn cosine_of(left: [f32; 3], right: [f32; 3]) -> f64 {
    dot(left.map(f64::from), right.map(f64::from))
}

fn edge_kind(sides: &[EdgeSide]) -> EdgeKind {
    let same = SAME_DIRECTION_DEGREES.to_radians().cos();
    let first = sides[0].direction_into_triangle;
    let mut second = None;
    for side in &sides[1..] {
        if cosine_of(side.direction_into_triangle, first) >= same {
            continue;
        }
        match second {
            None => second = Some(side.direction_into_triangle),
            Some(second) if cosine_of(side.direction_into_triangle, second) >= same => {}
            Some(_) => return EdgeKind::Sharp,
        }
    }
    let Some(second) = second else {
        return EdgeKind::Border;
    };
    let fold_cosine = -cosine_of(first, second);
    if fold_cosine >= MOST_FLAT_FOLD_DEGREES.to_radians().cos() {
        EdgeKind::Flat
    } else if fold_cosine > LEAST_SHARP_FOLD_DEGREES.to_radians().cos() {
        EdgeKind::Smooth
    } else {
        EdgeKind::Sharp
    }
}

fn by_edge(sides: &[EdgeSide]) -> impl Iterator<Item = &[EdgeSide]> {
    sides.chunk_by(|left, right| left.ends == right.ends)
}

struct VerticesByAxis {
    sorted: [Vec<(f64, u32)>; 3],
}

impl VerticesByAxis {
    fn new(positions: &[Point], vertices: &[u32]) -> Self {
        let sorted = std::array::from_fn(|axis| {
            let mut along: Vec<(f64, u32)> = vertices
                .iter()
                .map(|&vertex| (positions[vertex as usize][axis], vertex))
                .collect();
            along.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
            along
        });
        Self { sorted }
    }

    fn near(&self, [start, end]: [Point; 2]) -> &[(f64, u32)] {
        (0..3)
            .map(|axis| {
                let along = &self.sorted[axis];
                let lowest = start[axis].min(end[axis]) - WELD_DISTANCE_METRES;
                let highest = start[axis].max(end[axis]) + WELD_DISTANCE_METRES;
                let first = along.partition_point(|(coordinate, _)| *coordinate < lowest);
                let past = along.partition_point(|(coordinate, _)| *coordinate <= highest);
                &along[first..past]
            })
            .min_by_key(|candidates| candidates.len())
            .expect("a point has three axes")
    }
}

fn split_at_vertices_between(positions: &[Point], sides: Vec<EdgeSide>) -> Vec<EdgeSide> {
    // boolean cuts leave vertices in the middle of a neighbour's edge, which then has triangles on one side only
    let mut border_vertices: Vec<u32> = by_edge(&sides)
        .filter(|group| edge_kind(group) == EdgeKind::Border)
        .flat_map(|group| group[0].ends)
        .collect();
    border_vertices.sort_unstable();
    border_vertices.dedup();
    let by_axis = VerticesByAxis::new(positions, &border_vertices);

    let mut checks_left = MOST_SPLIT_CHECKS_PER_ELEMENT;
    let mut pieces_left = MOST_SPLIT_PIECES_PER_ELEMENT;
    let mut split = Vec::with_capacity(sides.len());
    for group in by_edge(&sides) {
        let ends = group[0].ends;
        let segment = ends.map(|vertex| positions[vertex as usize]);
        let candidates = match edge_kind(group) {
            EdgeKind::Border => by_axis.near(segment),
            _ => &[],
        };
        if candidates.len() > checks_left {
            split.extend_from_slice(group);
            continue;
        }
        checks_left -= candidates.len();
        let mut inside: Vec<(f64, u32)> = candidates
            .iter()
            .filter(|(_, vertex)| !ends.contains(vertex))
            .filter_map(|&(_, vertex)| {
                let point = positions[vertex as usize];
                let along = along_segment(point, segment);
                let gap = distance(point, between(segment[0], segment[1], along));
                (gap <= WELD_DISTANCE_METRES && along > 0.0 && along < 1.0)
                    .then_some((along, vertex))
            })
            .collect();
        let pieces_added = inside.len() * group.len();
        if pieces_added > pieces_left {
            split.extend_from_slice(group);
            continue;
        }
        pieces_left -= pieces_added;
        inside.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut start = ends[0];
        for end in inside
            .iter()
            .map(|&(_, vertex)| vertex)
            .chain(std::iter::once(ends[1]))
        {
            split.extend(group.iter().map(|side| EdgeSide {
                ends: ordered(start, end),
                ..*side
            }));
            start = end;
        }
    }
    split
}

fn root_of(parents: &mut [u32], mut index: u32) -> u32 {
    while parents[index as usize] != index {
        parents[index as usize] = parents[parents[index as usize] as usize];
        index = parents[index as usize];
    }
    index
}

struct SharpEdges<'a> {
    positions: &'a [Point],
    neighbour_starts: Vec<u32>,
    neighbours: Vec<u32>,
}

fn turns_sharply(before: Point, at: Point, after: Point) -> bool {
    let (Some(arriving), Some(leaving)) = (unit(sub(at, before)), unit(sub(after, at))) else {
        return false;
    };
    dot(arriving, leaving) <= LEAST_SHARP_FOLD_DEGREES.to_radians().cos()
}

impl<'a> SharpEdges<'a> {
    fn new(positions: &'a [Point], edges: &[[u32; 2]]) -> Self {
        let mut neighbour_starts = vec![0u32; positions.len() + 1];
        for vertex in edges.iter().flatten() {
            neighbour_starts[*vertex as usize + 1] += 1;
        }
        for vertex in 0..positions.len() {
            neighbour_starts[vertex + 1] += neighbour_starts[vertex];
        }
        let mut next = neighbour_starts.clone();
        let mut neighbours = vec![0; edges.len() * 2];
        for &[start, end] in edges {
            for (from, to) in [(start, end), (end, start)] {
                neighbours[next[from as usize] as usize] = to;
                next[from as usize] += 1;
            }
        }
        Self {
            positions,
            neighbour_starts,
            neighbours,
        }
    }

    fn slots(&self, vertex: u32) -> Range<usize> {
        self.neighbour_starts[vertex as usize] as usize
            ..self.neighbour_starts[vertex as usize + 1] as usize
    }

    fn is_corner(&self, vertex: u32) -> bool {
        let &[before, after] = &self.neighbours[self.slots(vertex)] else {
            return true;
        };
        let [before, at, after] =
            [before, vertex, after].map(|vertex| self.positions[vertex as usize]);
        turns_sharply(before, at, after)
    }

    fn walk(&self, start: u32, first_slot: usize, walked: &mut [bool]) -> Vec<u32> {
        let mut chain = vec![start];
        let mut slot = first_slot;
        loop {
            let from = *chain.last().expect("a chain starts with a vertex");
            let to = self.neighbours[slot];
            walked[slot] = true;
            let slots = self.slots(to);
            let back = slots.start
                + self.neighbours[slots]
                    .binary_search(&from)
                    .expect("both ends of an edge list it, in ascending order");
            walked[back] = true;
            chain.push(to);
            if to == start || self.is_corner(to) {
                return chain;
            }
            slot = self
                .slots(to)
                .find(|&slot| slot != back)
                .expect("only corners have other than two edges");
        }
    }

    fn chains(&self) -> Vec<Vec<u32>> {
        let mut walked = vec![false; self.neighbours.len()];
        let mut chains = Vec::new();
        for corners_first in [true, false] {
            for vertex in 0..self.positions.len() as u32 {
                if corners_first && !self.is_corner(vertex) {
                    continue;
                }
                for slot in self.slots(vertex) {
                    if walked[slot] {
                        continue;
                    }
                    let chain = self.walk(vertex, slot, &mut walked);
                    chains.push(match corners_first {
                        true => chain,
                        false => self.started_at_a_bend(chain),
                    });
                }
            }
        }
        chains
    }

    fn started_at_a_bend(&self, mut closed: Vec<u32>) -> Vec<u32> {
        closed.pop();
        let count = closed.len();
        let point = |index: usize| self.positions[closed[index % count] as usize];
        let longest = (0..count)
            .max_by(|&left, &right| {
                let length = |index: usize| distance_squared(point(index), point(index + 1));
                length(left).total_cmp(&length(right))
            })
            .expect("a closed chain has edges");
        let start = (0..count)
            .map(|step| (longest + count - step) % count)
            .find(|&index| {
                let neighbours = [point(index + count - 1), point(index + 1)];
                distance(point(index), closest_on_segment(point(index), neighbours))
                    > WELD_DISTANCE_METRES
            })
            .unwrap_or(longest);
        closed.rotate_left(start);
        closed.push(closed[0]);
        closed
    }
}

fn circle_through([a, b, c]: [Point; 3]) -> Option<Circle> {
    let (ab, ac) = (sub(b, a), sub(c, a));
    let normal = cross(ab, ac);
    let normal_squared = dot(normal, normal);
    let axis = unit(normal)?;
    let to_center = scale(
        plus(
            scale(cross(normal, ab), dot(ac, ac)),
            scale(cross(ac, normal), dot(ab, ab)),
        ),
        1.0 / (2.0 * normal_squared),
    );
    let radius = dot(to_center, to_center).sqrt();
    radius.is_finite().then(|| Circle {
        center: plus(a, to_center),
        radius,
        axis,
    })
}

impl Circle {
    fn of_arc(points: &[Point]) -> Option<Circle> {
        let last = points.len() - 1;
        circle_through([0, (last / 3).max(1), (2 * last / 3).max(2)].map(|index| points[index]))
    }

    fn passes(&self, point: Point) -> bool {
        let offset = sub(point, self.center);
        let off_plane = dot(offset, self.axis);
        off_plane.abs() <= WELD_DISTANCE_METRES
            && (dot(offset, offset).sqrt() - self.radius).abs() <= WELD_DISTANCE_METRES
    }
}

fn without_straight_vertices(positions: &[Point], chain: &[u32]) -> Vec<u32> {
    let point = |vertex: u32| positions[vertex as usize];
    let mut kept = vec![chain[0]];
    for (index, &vertex) in chain.iter().enumerate().skip(1) {
        let previous = chain[index - 1];
        let anchor = *kept.last().expect("the first vertex is kept");
        if previous != anchor {
            let nearest = closest_on_segment(point(previous), [point(anchor), point(vertex)]);
            if distance(point(previous), nearest) > WELD_DISTANCE_METRES {
                kept.push(previous);
            }
        }
    }
    kept.push(*chain.last().expect("a chain has vertices"));
    kept
}

fn segments_near_one_circle(points: &[Point]) -> usize {
    let mut last = 2;
    while last + 1 < points.len()
        && Circle::of_arc(&points[..=last]).is_some_and(|circle| circle.passes(points[last + 1]))
    {
        last += 1;
    }
    last
}

fn pieces_of(positions: &[Point], chain: &[u32]) -> Vec<Vec<u32>> {
    let vertices = without_straight_vertices(positions, chain);
    let points: Vec<Point> = vertices
        .iter()
        .map(|&vertex| positions[vertex as usize])
        .collect();
    let mut pieces = Vec::new();
    let mut start = 0;
    while start + 1 < vertices.len() {
        let rest = &points[start..];
        let segments = match rest.len() > LEAST_ARC_SEGMENTS {
            true => segments_near_one_circle(rest),
            false => 0,
        };
        if segments < LEAST_ARC_SEGMENTS {
            pieces.push(vertices[start..=start + 1].to_vec());
            start += 1;
            continue;
        }
        let run = start..=start + segments;
        let is_arc = Circle::of_arc(&points[run.clone()]).is_some_and(|circle| {
            points[run.clone()]
                .iter()
                .all(|&point| circle.passes(point))
        });
        if is_arc {
            pieces.push(vertices[run].to_vec());
        } else {
            pieces.extend(vertices[run].windows(2).map(<[u32]>::to_vec));
        }
        start += segments;
    }
    pieces
}

fn ranges(ends: &[u32]) -> impl Iterator<Item = Range<usize>> {
    ends.iter().enumerate().map(|(index, &end)| {
        let start = index.checked_sub(1).map_or(0, |before| ends[before]);
        start as usize..end as usize
    })
}

fn segments(points: &[Point]) -> impl Iterator<Item = [Point; 2]> {
    points.array_windows::<2>().copied()
}

fn halfway(points: &[Point]) -> Point {
    let half = segments(points)
        .map(|[start, end]| distance(start, end))
        .sum::<f64>()
        / 2.0;
    let mut walked = 0.0;
    for [start, end] in segments(points) {
        let length = distance(start, end);
        if length > 0.0 && walked + length >= half {
            return between(start, end, (half - walked) / length);
        }
        walked += length;
    }
    points[points.len() - 1]
}

fn goes_round(points: &[Point]) -> bool {
    let last = points.len() - 1;
    points[0] == points[last] && !turns_sharply(points[last - 1], points[0], points[1])
}

struct ClosestEdge {
    chain: usize,
    piece: usize,
    segment: [Point; 2],
    point: Point,
    distance_squared: f64,
}

struct LineOfSight {
    towards_viewer: Point,
    length: f64,
}

impl LineOfSight {
    fn is_blocked_by(&self, point: Point, [a, b, c]: [Point; 3]) -> bool {
        let (ab, ac) = (sub(b, a), sub(c, a));
        let across = cross(self.towards_viewer, ac);
        let determinant = dot(ab, across);
        if determinant == 0.0 {
            return false;
        }
        let from_a = sub(point, a);
        let along_ab = dot(from_a, across) / determinant;
        let turned = cross(from_a, ab);
        let along_ac = dot(self.towards_viewer, turned) / determinant;
        let away = dot(ac, turned) / determinant;
        along_ab >= 0.0
            && along_ac >= 0.0
            && along_ab + along_ac <= 1.0
            && away > LEAST_COVER_DISTANCE_METRES
            && away < self.length
    }
}

struct ClosestSurface {
    triangle: usize,
    point: Point,
}

fn determinant([a, b, c]: [Point; 3]) -> f64 {
    dot(a, cross(b, c))
}

impl SnapRequest {
    fn line_of_sight_from(&self, point: Point) -> Option<LineOfSight> {
        let rows = self.world_to_view?;
        let without_column = |column: usize| {
            [rows[0], rows[1], rows[3]].map(|row| {
                let mut kept = row.into_iter().enumerate().filter(|(at, _)| *at != column);
                std::array::from_fn(|_| kept.next().expect("three of four columns").1)
            })
        };
        // the viewer is the one homogeneous point whose x, y and w in the view are all zero
        let viewer: Point = std::array::from_fn(|column| {
            let sign = if column % 2 == 0 { 1.0 } else { -1.0 };
            sign * determinant(without_column(column))
        });
        let weight = -determinant(without_column(3));
        if weight != 0.0 {
            let offset = sub(scale(viewer, 1.0 / weight), point);
            return Some(LineOfSight {
                towards_viewer: unit(offset)?,
                length: distance(offset, [0.0; 3]),
            });
        }
        let towards = unit(viewer)?;
        let [x, y, z, _] = rows[2];
        // cesiumjs depth grows away from the camera
        let is_away = dot([x, y, z], towards) > 0.0;
        Some(LineOfSight {
            towards_viewer: scale(towards, if is_away { -1.0 } else { 1.0 }),
            length: f64::INFINITY,
        })
    }

    fn in_view(&self, point: Point) -> Option<[f64; 3]> {
        let rows = self.world_to_view?;
        let row = |index: usize| {
            let [x, y, z, w]: [f64; 4] = rows[index];
            x * point[0] + y * point[1] + z * point[2] + w
        };
        Some([row(0), row(1), row(3)])
    }

    fn is_within_aperture(&self, point: Point) -> bool {
        let Some(aperture) = self.aperture else {
            return true;
        };
        let away = match (self.in_view(point), self.in_view(self.test_point)) {
            (Some([x, y, w]), Some([test_x, test_y, test_w])) => {
                // cesiumjs view matrices give points behind the camera a negative w
                if w <= 0.0 || test_w <= 0.0 {
                    return false;
                }
                (x / w - test_x / test_w).hypot(y / w - test_y / test_w)
            }
            _ => distance(point, self.test_point),
        };
        away <= aperture
    }

    fn closest_in_view(&self, segment: [Point; 2]) -> Option<Point> {
        let [test_x, test_y, test_w] = self.in_view(self.test_point)?;
        let ends = segment.map(|end| self.in_view(end));
        let [Some(start), Some(end)] = ends else {
            return None;
        };
        let least_w = test_w * 1e-6;
        if least_w <= 0.0 || start[2].max(end[2]) <= least_w {
            return None;
        }
        let clipped = |from: [f64; 3], to: [f64; 3]| {
            if from[2] >= least_w {
                0.0
            } else {
                (least_w - from[2]) / (to[2] - from[2])
            }
        };
        let (first, last) = (clipped(start, end), 1.0 - clipped(end, start));
        let at = |along: f64| -> [f64; 3] { between(start, end, along) };
        let (near, far) = (at(first), at(last));
        let flat = |[x, y, w]: [f64; 3]| [x / w, y / w, 0.0];
        let along = along_segment(
            [test_x / test_w, test_y / test_w, 0.0],
            [flat(near), flat(far)],
        );
        // equal steps on screen are longer in the world where the edge is farther away
        let along = along * near[2] / (along * near[2] + (1.0 - along) * far[2]);
        Some(between(
            segment[0],
            segment[1],
            first + along * (last - first),
        ))
    }
}

impl SnapMesh {
    pub fn new(points: &[Point], indices: &[u32]) -> Self {
        let is_in_range = |vertex: u32| {
            points[vertex as usize]
                .iter()
                .all(|component| component.abs() <= FARTHEST_VERTEX_METRES)
        };
        let corners: Vec<[u32; 3]> = indices
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|corners| corners.iter().all(|&vertex| is_in_range(vertex)))
            .copied()
            .collect();
        let corner_points: Vec<Point> = corners
            .iter()
            .flatten()
            .map(|&vertex| points[vertex as usize])
            .collect();
        let (positions, vertices) = welded(&corner_points);
        let mut triangles = vertices.as_chunks::<3>().0.to_vec();
        triangles.retain(|corners| {
            let [a, b, c] = *corners;
            a != b
                && b != c
                && c != a
                && has_height(corners.map(|vertex| positions[vertex as usize]))
        });

        let mut sides = edge_sides(&positions, &triangles);
        sides.sort_unstable_by_key(|side| (side.ends, side.triangle));
        let mut sides = split_at_vertices_between(&positions, sides);
        sides.sort_unstable_by_key(|side| (side.ends, side.triangle));

        let mut parents: Vec<u32> = (0..triangles.len() as u32).collect();
        let mut sharp = Vec::new();
        for group in by_edge(&sides) {
            match edge_kind(group) {
                EdgeKind::Border | EdgeKind::Sharp => sharp.push(group[0].ends),
                EdgeKind::Smooth => {}
                EdgeKind::Flat => {
                    let first = root_of(&mut parents, group[0].triangle);
                    for side in &group[1..] {
                        let root = root_of(&mut parents, side.triangle);
                        parents[root as usize] = first;
                    }
                }
            }
        }
        drop(sides);

        let mut by_face: Vec<(u32, [u32; 3])> = triangles
            .iter()
            .enumerate()
            .map(|(index, &corners)| (root_of(&mut parents, index as u32), corners))
            .collect();
        by_face.sort_by_key(|(face, _)| *face);
        let mut triangle_count = 0;
        let face_ends = by_face
            .chunk_by(|left, right| left.0 == right.0)
            .map(|face| {
                triangle_count += face.len() as u32;
                triangle_count
            })
            .collect();

        let mut piece_vertices = Vec::new();
        let mut piece_ends = Vec::new();
        let mut chain_ends = Vec::new();
        for chain in SharpEdges::new(&positions, &sharp).chains() {
            for piece in pieces_of(&positions, &chain) {
                piece_vertices.extend(piece);
                piece_ends.push(piece_vertices.len() as u32);
            }
            chain_ends.push(piece_ends.len() as u32);
        }
        Self {
            positions,
            triangles: by_face.into_iter().map(|(_, corners)| corners).collect(),
            face_ends,
            piece_vertices,
            piece_ends,
            chain_ends,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let bounds = |pick: fn(f64, f64) -> f64, from: f64| {
            self.positions
                .iter()
                .fold([from; 3], |bound: Point, position| {
                    std::array::from_fn(|axis| pick(bound[axis], position[axis]))
                })
        };
        let origin = match self.positions.is_empty() {
            true => [0.0; 3],
            false => between(
                bounds(f64::min, f64::INFINITY),
                bounds(f64::max, f64::NEG_INFINITY),
                0.5,
            ),
        };
        let lists = [
            self.triangles.as_flattened(),
            &self.face_ends,
            &self.piece_vertices,
            &self.piece_ends,
            &self.chain_ends,
        ];
        let mut bytes = Vec::new();
        bytes.extend(origin.iter().flat_map(|component| component.to_le_bytes()));
        bytes.extend((self.positions.len() as u32).to_le_bytes());
        for list in lists {
            bytes.extend((list.len() as u32).to_le_bytes());
        }
        for position in &self.positions {
            // f32 offsets from the middle of a 100 m element are exact to 4 micrometres
            let offset = sub(*position, origin).map(|component| component as f32);
            bytes.extend(offset.iter().flat_map(|component| component.to_le_bytes()));
        }
        for list in lists {
            bytes.extend(list.iter().flat_map(|number| number.to_le_bytes()));
        }
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (origin, rest) = bytes.split_first_chunk::<24>()?;
        let origin: Point =
            std::array::from_fn(|axis| f64::from_le_bytes(origin.as_chunks::<8>().0[axis]));
        let (words, []) = rest.as_chunks::<4>() else {
            return None;
        };
        let (counts, mut words) = words.split_first_chunk::<6>()?;
        let mut take = |count: usize| {
            let (taken, rest) = words.split_at_checked(count)?;
            words = rest;
            Some(taken)
        };
        let [positions, lists @ ..] = counts.map(|count| u32::from_le_bytes(count) as usize);
        let positions = take(positions.checked_mul(3)?)?
            .as_chunks::<3>()
            .0
            .iter()
            .map(|offset| {
                std::array::from_fn(|axis| {
                    origin[axis] + f64::from(f32::from_le_bytes(offset[axis]))
                })
            })
            .collect();
        let mut numbers = |count: usize| -> Option<Vec<u32>> {
            Some(
                take(count)?
                    .iter()
                    .copied()
                    .map(u32::from_le_bytes)
                    .collect(),
            )
        };
        let [triangles, face_ends, piece_vertices, piece_ends, chain_ends] = lists;
        Some(Self {
            positions,
            triangles: numbers(triangles)?.as_chunks::<3>().0.to_vec(),
            face_ends: numbers(face_ends)?,
            piece_vertices: numbers(piece_vertices)?,
            piece_ends: numbers(piece_ends)?,
            chain_ends: numbers(chain_ends)?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.triangles.is_empty()
    }

    fn corners(&self, triangle: usize) -> [Point; 3] {
        self.triangles[triangle].map(|vertex| self.positions[vertex as usize])
    }

    fn vertices_of_piece(&self, piece: usize) -> &[u32] {
        let start = piece
            .checked_sub(1)
            .map_or(0, |before| self.piece_ends[before]);
        &self.piece_vertices[start as usize..self.piece_ends[piece] as usize]
    }

    fn piece_points(&self, piece: usize) -> Vec<Point> {
        self.vertices_of_piece(piece)
            .iter()
            .map(|&vertex| self.positions[vertex as usize])
            .collect()
    }

    fn chain_points(&self, chain: usize) -> Vec<Point> {
        let first = chain
            .checked_sub(1)
            .map_or(0, |before| self.chain_ends[before]);
        let mut points: Vec<Point> = (first..self.chain_ends[chain])
            .flat_map(|piece| self.piece_points(piece as usize))
            .collect();
        // each piece starts where the one before it ends
        points.dedup();
        points
    }

    fn for_each_segment(&self, mut visit: impl FnMut(usize, usize, [Point; 2])) {
        let mut pieces = ranges(&self.piece_ends).enumerate();
        for (chain, range) in ranges(&self.chain_ends).enumerate() {
            for (piece, vertices) in pieces.by_ref().take(range.len()) {
                for &[start, end] in self.piece_vertices[vertices].array_windows::<2>() {
                    let segment = [start, end].map(|vertex| self.positions[vertex as usize]);
                    visit(chain, piece, segment);
                }
            }
        }
    }

    fn closest_edge(&self, point: Point) -> Option<ClosestEdge> {
        let mut closest: Option<ClosestEdge> = None;
        self.for_each_segment(|chain, piece, segment| {
            let on_edge = closest_on_segment(point, segment);
            let distance_squared = distance_squared(on_edge, point);
            if closest
                .as_ref()
                .is_none_or(|edge| distance_squared < edge.distance_squared)
            {
                closest = Some(ClosestEdge {
                    chain,
                    piece,
                    segment,
                    point: on_edge,
                    distance_squared,
                });
            }
        });
        closest
    }

    fn closest_visible_edge(&self, request: &SnapRequest) -> Option<ClosestEdge> {
        let mut within = Vec::new();
        self.for_each_segment(|chain, piece, segment| {
            let Some(point) = request.closest_in_view(segment) else {
                return;
            };
            if request.is_within_aperture(point) {
                within.push(ClosestEdge {
                    chain,
                    piece,
                    segment,
                    point,
                    distance_squared: distance_squared(point, request.close_point),
                });
            }
        });
        within.sort_by(|left, right| left.distance_squared.total_cmp(&right.distance_squared));
        within
            .into_iter()
            .take(MOST_EDGES_TESTED_FOR_SIGHT)
            .find(|edge| {
                request
                    .line_of_sight_from(edge.point)
                    .is_none_or(|sight| !self.is_covered(edge.point, &sight))
            })
    }

    fn is_covered(&self, point: Point, sight: &LineOfSight) -> bool {
        (0..self.triangles.len()).any(|triangle| sight.is_blocked_by(point, self.corners(triangle)))
    }

    fn edge_within_aperture(&self, request: &SnapRequest) -> Option<ClosestEdge> {
        if request.world_to_view.is_some() {
            return self.closest_visible_edge(request);
        }
        self.closest_edge(request.close_point)
            .filter(|edge| request.is_within_aperture(edge.point))
    }

    fn closest_surface(&self, point: Point) -> Option<ClosestSurface> {
        let mut closest = None;
        let mut least = f64::INFINITY;
        for triangle in 0..self.triangles.len() {
            let on_triangle = closest_on_triangle(point, self.corners(triangle));
            let away = distance_squared(on_triangle, point);
            if away < least {
                least = away;
                closest = Some(ClosestSurface {
                    triangle,
                    point: on_triangle,
                });
            }
        }
        closest
    }

    fn face_center(&self, triangle: usize) -> Point {
        let face = self
            .face_ends
            .partition_point(|&end| end as usize <= triangle);
        let first = face
            .checked_sub(1)
            .map_or(0, |before| self.face_ends[before]);
        let mut weighted = [0.0; 3];
        let mut total = 0.0;
        for triangle in first..self.face_ends[face] {
            let [a, b, c] = self.corners(triangle as usize);
            let doubled_area = cross(sub(b, a), sub(c, a));
            let area = dot(doubled_area, doubled_area).sqrt();
            weighted = plus(weighted, scale(plus(a, plus(b, c)), area / 3.0));
            total += area;
        }
        scale(weighted, 1.0 / total)
    }

    fn face_outline_through(&self, face: &[[u32; 3]], [first, second]: [u32; 2]) -> Vec<u32> {
        let mut triangles_at: HashMap<[u32; 2], usize> = HashMap::new();
        for corners in face {
            for corner in 0..3 {
                let edge = ordered(corners[corner], corners[(corner + 1) % 3]);
                *triangles_at.entry(edge).or_default() += 1;
            }
        }
        let mut neighbours: HashMap<u32, Vec<u32>> = HashMap::new();
        for ([start, end], _) in triangles_at.into_iter().filter(|(_, count)| *count == 1) {
            neighbours.entry(start).or_default().push(end);
            neighbours.entry(end).or_default().push(start);
        }
        let mut outline = vec![first, second];
        loop {
            let [.., before, at] = outline[..] else {
                unreachable!("an outline starts with two vertices");
            };
            let Some(&[one, other]) = neighbours.get(&at).map(Vec::as_slice) else {
                return Vec::new();
            };
            let next = if one == before { other } else { one };
            outline.push(next);
            if next == first {
                return outline;
            }
            // outlines that cross themselves never come back to the first vertex
            if outline.len() > neighbours.len() + 1 {
                return Vec::new();
            }
        }
    }

    fn round_polygon_through(&self, edge: [u32; 2]) -> Option<SnappedGeometry> {
        ranges(&self.face_ends)
            .map(|range| &self.triangles[range])
            .filter(|face| {
                face.iter()
                    .any(|corners| edge.iter().all(|vertex| corners.contains(vertex)))
            })
            .find_map(|face| {
                let outline = self.face_outline_through(face, edge);
                if outline.len() <= LEAST_ROUND_POLYGON_SIDES {
                    return None;
                }
                let points: Vec<Point> = without_straight_vertices(&self.positions, &outline)
                    .into_iter()
                    .map(|vertex| self.positions[vertex as usize])
                    .collect();
                let sides = || segments(&points).map(|[start, end]| distance(start, end));
                let shortest = sides().fold(f64::INFINITY, f64::min);
                let longest = sides().fold(0.0, f64::max);
                if points.len() <= LEAST_ROUND_POLYGON_SIDES
                    || longest > shortest * MOST_SIDE_LENGTH_RATIO
                {
                    return None;
                }
                let circle = Circle::of_arc(&points)?;
                points
                    .iter()
                    .all(|&point| circle.passes(point))
                    .then(|| SnappedGeometry::Arc {
                        center: circle.center,
                        radius: circle.radius,
                        start: points[0],
                        middle: halfway(&points),
                        end: points[0],
                    })
            })
    }

    fn piece_geometry(&self, piece: usize) -> SnappedGeometry {
        let points = self.piece_points(piece);
        let (start, end) = (points[0], points[points.len() - 1]);
        let circle = (points.len() > 2)
            .then(|| Circle::of_arc(&points))
            .flatten();
        match circle {
            Some(circle) => SnappedGeometry::Arc {
                center: circle.center,
                radius: circle.radius,
                start,
                middle: halfway(&points),
                end,
            },
            None => SnappedGeometry::Segment([start, end]),
        }
    }

    fn closest_key_point(&self, point: Point) -> Option<(usize, Point)> {
        let mut closest = None;
        let mut least = f64::INFINITY;
        for piece in 0..self.piece_ends.len() {
            let points = self.piece_points(piece);
            let (start, end) = (points[0], points[points.len() - 1]);
            if start == end {
                continue;
            }
            for key_point in [start, halfway(&points), end] {
                let away = distance_squared(key_point, point);
                if away < least {
                    least = away;
                    closest = Some((piece, key_point));
                }
            }
        }
        closest
    }

    fn closest_meeting(&self, edge: &ClosestEdge, point: Point) -> Option<Point> {
        let points = self.piece_points(edge.piece);
        let ends = [points[0], points[points.len() - 1]];
        let mut closest = None;
        let mut least = f64::INFINITY;
        self.for_each_segment(|_, piece, segment| {
            if piece == edge.piece {
                return;
            }
            let [on_edge, on_other] = closest_between_segments(edge.segment, segment);
            let meetings = [
                [on_edge, on_other],
                [ends[0], closest_on_segment(ends[0], segment)],
                [ends[1], closest_on_segment(ends[1], segment)],
            ];
            for [meeting, on_other] in meetings {
                let away = distance_squared(meeting, point);
                if distance(meeting, on_other) <= WELD_DISTANCE_METRES && away < least {
                    least = away;
                    closest = Some(meeting);
                }
            }
        });
        closest
    }

    pub fn snap(&self, request: &SnapRequest) -> Option<Snap> {
        let surface = self.closest_surface(request.close_point)?;
        let near_edge = self.edge_within_aperture(request);
        if near_edge.is_none() && !request.is_within_aperture(surface.point) {
            return None;
        }
        let hit_point = near_edge.as_ref().map_or(surface.point, |edge| edge.point);
        let near_piece = near_edge
            .as_ref()
            .map(|edge| self.piece_geometry(edge.piece));

        let (point, geometry) = match request.mode {
            SnapMode::Nearest => (hit_point, near_piece.unwrap_or(SnappedGeometry::Surface)),
            SnapMode::Center => {
                let round_edge = match near_piece {
                    Some(SnappedGeometry::Segment(_)) => near_edge.as_ref().and_then(|edge| {
                        let vertices = self.vertices_of_piece(edge.piece);
                        self.round_polygon_through([vertices[0], vertices[1]])
                    }),
                    arc => arc,
                };
                match round_edge {
                    Some(arc @ SnappedGeometry::Arc { center, .. }) => (center, arc),
                    _ => (self.face_center(surface.triangle), SnappedGeometry::Surface),
                }
            }
            SnapMode::NearestKeyPoint => {
                let (piece, key_point) = self.closest_key_point(request.close_point)?;
                (key_point, self.piece_geometry(piece))
            }
            SnapMode::Midpoint | SnapMode::Bisector | SnapMode::Intersection => {
                let edge = near_edge.or_else(|| self.closest_edge(request.close_point))?;
                let point = match request.mode {
                    SnapMode::Intersection => self.closest_meeting(&edge, request.close_point)?,
                    mode => {
                        let points = match mode {
                            SnapMode::Midpoint => self.piece_points(edge.piece),
                            _ => self.chain_points(edge.chain),
                        };
                        if goes_round(&points) {
                            return None;
                        }
                        halfway(&points)
                    }
                };
                (point, self.piece_geometry(edge.piece))
            }
        };
        let [a, b, c] = self.corners(surface.triangle);
        Some(Snap {
            point,
            hit_point,
            normal: unit(cross(sub(b, a), sub(c, a))),
            is_within_aperture: request.is_within_aperture(point),
            geometry,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(left: Point, right: Point) -> bool {
        distance(left, right) < 1e-3
    }

    fn quads(corners: &[Point], faces: &[[u32; 4]]) -> SnapMesh {
        let indices: Vec<u32> = faces
            .iter()
            .flat_map(|&[a, b, c, d]| [a, b, c, a, c, d])
            .collect();
        SnapMesh::new(corners, &indices)
    }

    fn block(width: f64, depth: f64, height: f64) -> SnapMesh {
        let corners: Vec<Point> = [0.0, height]
            .into_iter()
            .flat_map(|z| {
                [
                    [0.0, 0.0, z],
                    [width, 0.0, z],
                    [width, depth, z],
                    [0.0, depth, z],
                ]
            })
            .collect();
        quads(
            &corners,
            &[
                [3, 2, 1, 0],
                [4, 5, 6, 7],
                [0, 1, 5, 4],
                [1, 2, 6, 5],
                [2, 3, 7, 6],
                [3, 0, 4, 7],
            ],
        )
    }

    fn cylinder(radius: f64, height: f64, sides: u32) -> SnapMesh {
        let mut points = Vec::new();
        for z in [0.0, height] {
            for side in 0..sides {
                let angle = f64::from(side) / f64::from(sides) * std::f64::consts::TAU;
                points.push([radius * angle.cos(), radius * angle.sin(), z]);
            }
        }
        let mut indices = Vec::new();
        for side in 0..sides {
            let next = (side + 1) % sides;
            indices.extend([side, next, next + sides, side, next + sides, side + sides]);
        }
        for side in 1..sides - 1 {
            indices.extend([0, side + 1, side, sides, sides + side, sides + side + 1]);
        }
        SnapMesh::new(&points, &indices)
    }

    fn request(mode: SnapMode, point: Point) -> SnapRequest {
        SnapRequest {
            mode,
            test_point: point,
            close_point: point,
            world_to_view: None,
            aperture: None,
        }
    }

    #[test]
    fn a_block_has_twelve_edges_and_none_across_its_faces() {
        let block = block(4.0, 1.0, 3.0);
        assert_eq!(block.piece_ends.len(), 12);
        assert_eq!(block.face_ends.len(), 6);
        let center_of_front = [2.0, 0.0, 1.5];
        let snap = block
            .snap(&request(SnapMode::Nearest, center_of_front))
            .unwrap();
        // the diagonal of the front passes through its centre
        assert!(distance(snap.point, center_of_front) > 1.4, "{snap:?}");
        assert!(matches!(snap.geometry, SnappedGeometry::Segment(_)));
    }

    #[test]
    fn each_mode_answers_its_point_of_a_block() {
        let block = block(4.0, 1.0, 3.0);
        let near_front_top = [3.2, 0.0, 2.9];
        for (mode, expected) in [
            (SnapMode::Nearest, [3.2, 0.0, 3.0]),
            (SnapMode::NearestKeyPoint, [4.0, 0.0, 3.0]),
            (SnapMode::Midpoint, [2.0, 0.0, 3.0]),
            (SnapMode::Bisector, [2.0, 0.0, 3.0]),
            (SnapMode::Center, [2.0, 0.0, 1.5]),
            (SnapMode::Intersection, [4.0, 0.0, 3.0]),
        ] {
            let snap = block.snap(&request(mode, near_front_top)).unwrap();
            assert!(close(snap.point, expected), "{mode:?}: {snap:?}");
            assert!(close(snap.normal.unwrap(), [0.0, -1.0, 0.0]), "{snap:?}");
        }
    }

    #[test]
    fn a_vertex_in_the_middle_of_a_neighbours_edge_adds_no_edge() {
        // two unit squares above one square of 2 by 1, all in one plane
        let corners = [
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
            [2.0, 2.0, 0.0],
            [1.0, 2.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        let sheet = quads(&corners, &[[0, 1, 2, 3], [3, 4, 6, 7], [4, 2, 5, 6]]);
        assert_eq!(sheet.piece_ends.len(), 4);
        assert_eq!(sheet.face_ends.len(), 1);
        let snap = sheet
            .snap(&request(SnapMode::Midpoint, [1.4, 0.1, 0.0]))
            .unwrap();
        assert!(close(snap.point, [1.0, 0.0, 0.0]), "{snap:?}");
        let snap = sheet
            .snap(&request(SnapMode::Center, [0.2, 0.9, 0.0]))
            .unwrap();
        assert!(close(snap.point, [1.0, 1.0, 0.0]), "{snap:?}");
    }

    #[test]
    fn a_rim_is_one_arc_with_a_centre_and_the_barrel_has_no_edges() {
        let cylinder = cylinder(0.5, 2.0, 24);
        assert_eq!(cylinder.piece_ends.len(), 2);
        let near_top_rim = [0.5, 0.02, 1.95];
        let snap = cylinder
            .snap(&request(SnapMode::Center, near_top_rim))
            .unwrap();
        assert!(close(snap.point, [0.0, 0.0, 2.0]), "{snap:?}");
        let SnappedGeometry::Arc { radius, .. } = snap.geometry else {
            panic!("{snap:?}");
        };
        assert!((radius - 0.5).abs() < 1e-6);
        assert!(
            cylinder
                .snap(&request(SnapMode::Midpoint, near_top_rim))
                .is_none()
        );
    }

    #[test]
    fn a_circle_drawn_with_eight_sides_has_its_centre() {
        let pipe = cylinder(0.05, 3.0, 8);
        assert_eq!(pipe.piece_ends.len(), 24);
        let on_barrel_near_rim = [0.045, 0.012, 2.99];
        let within_two_centimetres = SnapRequest {
            aperture: Some(0.02),
            ..request(SnapMode::Center, on_barrel_near_rim)
        };
        let snap = pipe.snap(&within_two_centimetres).unwrap();
        assert!(close(snap.point, [0.0, 0.0, 3.0]), "{snap:?}");
        assert!(matches!(snap.geometry, SnappedGeometry::Arc { .. }));
        let block = block(1.0, 1.0, 3.0)
            .snap(&request(SnapMode::Center, [0.5, 0.0, 2.9]))
            .unwrap();
        assert_eq!(block.geometry, SnappedGeometry::Surface);
    }

    #[test]
    fn a_slot_is_two_lines_and_two_arcs_wherever_its_outline_starts() {
        let mut outline: Vec<Point> = Vec::new();
        for (middle, first) in [(2.0, -90.0f64), (0.0, 90.0)] {
            for step in 0..=9 {
                let angle = (first + 20.0 * f64::from(step)).to_radians();
                outline.push([middle + angle.cos(), angle.sin(), 0.0]);
            }
        }
        for start in [0, 4, 13] {
            outline.rotate_left(start);
            let count = outline.len() as u32;
            let indices: Vec<u32> = (1..count - 1).flat_map(|at| [0, at, at + 1]).collect();
            let slot = SnapMesh::new(&outline, &indices);
            assert_eq!(slot.piece_ends.len(), 4, "{slot:?}");
            let snap = slot
                .snap(&request(SnapMode::Center, [2.97, 0.0, 0.0]))
                .unwrap();
            assert!(close(snap.point, [2.0, 0.0, 0.0]), "{snap:?}");
        }
    }

    #[test]
    fn the_aperture_chooses_between_an_edge_and_the_surface() {
        let block = block(4.0, 1.0, 3.0);
        let on_front = [2.0, 0.0, 2.8];
        let within = |aperture: f64, point: Point| {
            block.snap(&SnapRequest {
                aperture: Some(aperture),
                ..request(SnapMode::Nearest, point)
            })
        };
        let edge = within(0.3, on_front).unwrap();
        assert!(close(edge.point, [2.0, 0.0, 3.0]));
        let surface = within(0.1, on_front).unwrap();
        assert!(close(surface.point, on_front));
        assert_eq!(surface.geometry, SnappedGeometry::Surface);
        assert!(within(0.1, [2.0, -5.0, 2.8]).is_none());
    }

    #[test]
    fn a_view_measures_the_aperture_in_pixels_and_skips_the_hidden_edge() {
        let block = block(4.0, 1.0, 3.0);
        // a camera at y -10 looking along +y, 100 pixels a metre at 1 m from it
        let world_to_view = [
            [100.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, -100.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 10.0],
        ];
        let at_corner_of_front = [3.7, 0.0, 1.0];
        let snap = |aperture: f64| {
            block
                .snap(&SnapRequest {
                    world_to_view: Some(world_to_view),
                    aperture: Some(aperture),
                    ..request(SnapMode::Nearest, at_corner_of_front)
                })
                .unwrap()
        };
        // the front edge at x 4 is 3 pixels away, and the back edge behind the face is 0.6
        assert!(close(snap(4.0).point, [4.0, 0.0, 1.0]));
        assert_eq!(snap(0.7).geometry, SnappedGeometry::Surface);
    }

    #[test]
    fn a_parallel_view_covers_the_edges_behind_too() {
        let block = block(4.0, 1.0, 3.0);
        let looking_along_y = |depth_of_y: f64| SnapRequest {
            world_to_view: Some([
                [100.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, -100.0, 0.0],
                [0.0, depth_of_y, 0.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ]),
            aperture: Some(5.0),
            ..request(SnapMode::Nearest, [3.99, 0.5, 1.0])
        };
        for (depth_of_y, visible_y) in [(1.0, 0.0), (-1.0, 1.0)] {
            let near_visible_face = [3.99, visible_y * 0.2 + 0.4, 1.0];
            let snap = block
                .snap(&SnapRequest {
                    close_point: near_visible_face,
                    ..looking_along_y(depth_of_y)
                })
                .unwrap();
            assert!(close(snap.point, [4.0, visible_y, 1.0]), "{snap:?}");
            let nearer_the_hidden_face = SnapRequest {
                close_point: [3.99, 0.6 - visible_y * 0.2, 1.0],
                ..looking_along_y(depth_of_y)
            };
            let snap = block.snap(&nearer_the_hidden_face).unwrap();
            assert!(close(snap.point, [4.0, visible_y, 1.0]), "{snap:?}");
        }
    }

    #[test]
    fn a_stored_mesh_reads_back_and_damaged_bytes_do_not() {
        let mesh = cylinder(0.25, 1.0, 20);
        let bytes = mesh.to_bytes();
        let read = SnapMesh::from_bytes(&bytes).unwrap();
        assert_eq!(read.triangles, mesh.triangles);
        assert_eq!(read.chain_ends, mesh.chain_ends);
        for (read, written) in read.positions.iter().zip(&mesh.positions) {
            assert!(distance(*read, *written) < 1e-6);
        }
        assert!(SnapMesh::from_bytes(&bytes[..bytes.len() - 4]).is_none());
        assert!(SnapMesh::from_bytes(&[]).is_none());
    }

    #[test]
    fn edges_that_overlap_on_one_line_are_split_into_a_bounded_number_of_pieces() {
        const EDGES: u32 = 1500;
        let mut positions: Vec<Point> = (0..2 * EDGES)
            .map(|step| [f64::from(step) * 0.01, 0.0, 0.0])
            .collect();
        positions.extend((0..EDGES).map(|edge| {
            let along = f64::from(edge) * 0.01;
            [along, 1.0 + along, along]
        }));
        let triangles: Vec<[u32; 3]> = (0..EDGES)
            .map(|edge| [edge, edge + EDGES, edge + 2 * EDGES])
            .collect();
        let mut sides = edge_sides(&positions, &triangles);
        sides.sort_unstable_by_key(|side| (side.ends, side.triangle));
        let unsplit = sides.len();

        let split = split_at_vertices_between(&positions, sides);

        assert!(split.len() > unsplit);
        assert!(split.len() <= unsplit + MOST_SPLIT_PIECES_PER_ELEMENT);
    }

    #[test]
    fn broken_triangles_are_left_out() {
        let points = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [f64::NAN, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [0.0, 1e30, 0.0],
        ];
        let mesh = SnapMesh::new(&points, &[0, 1, 2, 0, 1, 3, 0, 1, 4, 0, 0, 1, 0, 1, 5]);
        assert_eq!(mesh.triangles.len(), 1);
        assert!(SnapMesh::new(&points, &[0, 1, 4]).is_empty());
        assert!(
            SnapMesh::default()
                .snap(&request(SnapMode::Nearest, [0.0; 3]))
                .is_none()
        );
    }
}
