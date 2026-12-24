use super::curve::Fineness;
use super::surface::{Chart, Shape};
use super::{AcisError, AcisFace};
use crate::mesh_section::{cross, dot, scale, sub, unit};
use spade::handles::{FixedFaceHandle, FixedVertexHandle, InnerTag};
use spade::{
    ConstrainedDelaunayTriangulation, HasPosition, Point2, PositionInTriangulation, Triangulation,
};
use std::collections::{HashMap, VecDeque};

const MOST_BOUNDARY_GAP_PER_MODEL_SIZE: f64 = 2e-3;
const MAX_REFINEMENTS: usize = 24;
const MAX_CHORD_STEPS: usize = 1024;
const SPHERE_CANDIDATES: usize = 256;
const MAX_BRIDGE_STARTS: usize = 1000;
const MAX_BRIDGES_TRIED: usize = 200;

pub(super) enum FaceError {
    CrossingBoundaries,
    Unbounded,
    TooManyPoints,
    Acis(AcisError),
}

impl From<AcisError> for FaceError {
    fn from(error: AcisError) -> Self {
        Self::Acis(error)
    }
}

pub(super) struct FaceLimits {
    pub fineness: Fineness,
    pub model_size: f64,
    pub max_points: usize,
}

#[derive(Clone, Copy)]
struct ChartPoint {
    at: [f64; 2],
    position: [f64; 3],
}

impl ChartPoint {
    fn moved(self, by: [f64; 2]) -> Self {
        Self {
            at: [self.at[0] + by[0], self.at[1] + by[1]],
            ..self
        }
    }
}

struct ChartLoop {
    points: Vec<ChartPoint>,
    offset_per_turn: [f64; 2],
}

impl ChartLoop {
    fn reversed(&self) -> Self {
        let mut points = self.points.clone();
        points.reverse();
        Self {
            points,
            offset_per_turn: self.offset_per_turn.map(|along| -along),
        }
    }
}

fn area(points: &[ChartPoint]) -> f64 {
    let Some(first) = points.first() else {
        return 0.0;
    };
    let from_first = |point: &ChartPoint| [point.at[0] - first.at[0], point.at[1] - first.at[1]];
    points
        .windows(2)
        .map(|pair| {
            let [start, end] = [from_first(&pair[0]), from_first(&pair[1])];
            (start[0] * end[1] - start[1] * end[0]) / 2.0
        })
        .sum()
}

fn is_inside(polygon: &[ChartPoint], at: [f64; 2]) -> bool {
    let mut inside = false;
    let mut previous = polygon[polygon.len() - 1].at;
    for point in polygon {
        let next = point.at;
        if (next[1] > at[1]) != (previous[1] > at[1])
            && at[0]
                < (previous[0] - next[0]) * (at[1] - next[1]) / (previous[1] - next[1]) + next[0]
        {
            inside = !inside;
        }
        previous = next;
    }
    inside
}

fn side(start: [f64; 2], end: [f64; 2], point: [f64; 2]) -> f64 {
    (end[0] - start[0]) * (point[1] - start[1]) - (end[1] - start[1]) * (point[0] - start[0])
}

fn crosses(line: [[f64; 2]; 2], edge: [[f64; 2]; 2]) -> bool {
    (side(line[0], line[1], edge[0]) > 0.0) != (side(line[0], line[1], edge[1]) > 0.0)
        && side(edge[0], edge[1], line[0]) * side(edge[0], edge[1], line[1]) < 0.0
}

pub(super) fn triangulate(
    chart: &mut Chart,
    loops: &[Vec<[f64; 3]>],
    limits: &FaceLimits,
) -> Result<AcisFace, FaceError> {
    if let Shape::Sphere { radius } = chart.surface.shape {
        if loops.iter().all(|points| points.len() < 3) {
            return whole_sphere(chart, radius, limits);
        }
        project_sphere_from_outside(chart, loops);
    }
    let mut chart_loops = Vec::new();
    for points in loops {
        chart_loops.extend(chart_loop(chart, points, limits)?);
    }
    let polygons = match outline(chart, &chart_loops, limits.fineness) {
        // some writers turn every loop the wrong way, and an open surface has one bounded side whichever way they turn
        Err(FaceError::Unbounded) => {
            let turned: Vec<ChartLoop> = chart_loops.iter().map(ChartLoop::reversed).collect();
            outline(chart, &turned, limits.fineness)?
        }
        polygons => polygons?,
    };
    fill(chart, &polygons, limits)
}

fn whole_sphere(
    chart: &mut Chart,
    radius: f64,
    limits: &FaceLimits,
) -> Result<AcisFace, FaceError> {
    let steps = limits
        .fineness
        .arc_steps(radius, std::f64::consts::TAU)
        .next_multiple_of(4);
    let equator: Vec<[f64; 3]> = (0..steps)
        .map(|step| {
            let angle = std::f64::consts::TAU * step as f64 / steps as f64;
            chart.surface.sphere_point([angle.cos(), angle.sin(), 0.0])
        })
        .collect();
    let opposite: Vec<[f64; 3]> = equator.iter().rev().copied().collect();
    let mut whole = AcisFace::default();
    for half in [equator, opposite] {
        whole.append(triangulate(chart, &[half], limits)?);
    }
    Ok(whole)
}

fn project_sphere_from_outside(chart: &mut Chart, loops: &[Vec<[f64; 3]>]) {
    let center = chart.surface.origin;
    let directions: Vec<Vec<[f64; 3]>> = loops
        .iter()
        .map(|points| {
            points
                .iter()
                .filter_map(|&point| unit(sub(point, center)))
                .collect()
        })
        .collect();
    let golden_angle = std::f64::consts::PI * (3.0 - 5_f64.sqrt());
    let spread = (0..SPHERE_CANDIDATES).map(|number| {
        let z = 1.0 - (2.0 * number as f64 + 1.0) / SPHERE_CANDIDATES as f64;
        let angle = golden_angle * number as f64;
        let across = (1.0 - z * z).sqrt();
        [across * angle.cos(), across * angle.sin(), z]
    });
    let middles = directions.iter().filter_map(|points| {
        let mut sum = [0.0; 3];
        for point in points {
            for axis in 0..3 {
                sum[axis] += point[axis];
            }
        }
        unit(sum)
    });
    let mut candidates: Vec<(f64, [f64; 3])> = middles
        .flat_map(|middle| [middle, scale(middle, -1.0)])
        .chain(spread)
        .map(|candidate| {
            let nearest = directions
                .iter()
                .flatten()
                .map(|&point| dot(point, candidate))
                .fold(-1.0, f64::max);
            (nearest, candidate)
        })
        .collect();
    candidates.sort_by(|first, second| first.0.total_cmp(&second.0));
    for (_, candidate) in candidates {
        chart.project_sphere_from(std::array::from_fn(|axis| center[axis] + candidate[axis]));
        let largest = loops
            .iter()
            .map(|points| {
                let mut points: Vec<ChartPoint> = points
                    .iter()
                    .map(|&position| ChartPoint {
                        at: chart.locate(position, None, 0.0).at,
                        position,
                    })
                    .collect();
                points.extend(points.first().copied());
                area(&points)
            })
            .max_by(|first, second| first.abs().total_cmp(&second.abs()));
        if largest.is_some_and(|area| area > 0.0) {
            return;
        }
    }
}

fn chart_loop(
    chart: &Chart,
    positions: &[[f64; 3]],
    limits: &FaceLimits,
) -> Result<Option<ChartLoop>, FaceError> {
    let same_point = 1e-6 * limits.model_size;
    let mut positions = positions.to_vec();
    positions.dedup();
    while positions.len() > 1 && positions.first() == positions.last() {
        positions.pop();
    }
    let mut near = None;
    let mut located = Vec::with_capacity(positions.len());
    for position in positions {
        let found = chart.locate(position, near, same_point);
        let offset = sub(chart.point(found.at), position);
        let distance = dot(offset, offset).sqrt();
        if distance.is_nan() || distance > MOST_BOUNDARY_GAP_PER_MODEL_SIZE * limits.model_size {
            return Err(AcisError::Malformed(format!(
                "a {} face's boundary is {distance:e} away from its surface",
                chart.surface.kind()
            ))
            .into());
        }
        if !found.is_pole {
            near = Some(found.at);
        }
        located.push((found, position));
    }
    let Some(first) = located.iter().position(|(found, _)| !found.is_pole) else {
        return Ok(None);
    };
    located.rotate_left(first);

    let start = ChartPoint {
        at: located[0].0.at,
        position: located[0].1,
    };
    let mut points = vec![start];
    let mut previous = start.at;
    let mut pole = None;
    for (found, position) in located.iter().skip(1).chain(located.first()) {
        if found.is_pole {
            pole = Some(ChartPoint {
                at: found.at,
                position: *position,
            });
            continue;
        }
        let mut at = found.at;
        if let Some(pole) = pole.take() {
            at[0] = previous[0] + turn_at_pole(chart, pole.at[1], at[0] - previous[0]);
            points.extend(pole_points(
                chart,
                pole,
                [previous[0], at[0]],
                limits.fineness,
            ));
        } else {
            for axis in 0..2 {
                if let Some(period) = chart.periods[axis] {
                    at[axis] -= period * ((at[axis] - previous[axis]) / period).round();
                }
            }
        }
        points.push(ChartPoint {
            at,
            position: *position,
        });
        previous = at;
    }
    points.pop();
    let offset_per_turn = std::array::from_fn(|axis| {
        chart.periods[axis].map_or(0.0, |period| {
            period * ((previous[axis] - start.at[axis]) / period).round()
        })
    });
    Ok(Some(ChartLoop {
        points,
        offset_per_turn,
    }))
}

fn turn_at_pole(chart: &Chart, pole: f64, change: f64) -> f64 {
    let Some(period) = chart.periods[0] else {
        return change;
    };
    // acis faces are on the left of their loops, so a loop passes a high pole towards lower coordinates
    let direction = if chart.poles[1] == Some(pole) {
        -1.0
    } else {
        1.0
    };
    let turn = (change * direction).rem_euclid(period);
    let is_whole = turn < 1e-6 * period || turn > (1.0 - 1e-6) * period;
    direction * if is_whole { period } else { turn }
}

fn pole_points(
    chart: &Chart,
    pole: ChartPoint,
    ends: [f64; 2],
    fineness: Fineness,
) -> Vec<ChartPoint> {
    let width = ends[1] - ends[0];
    let whole = chart.periods[0].unwrap_or(width.abs());
    let turn = std::f64::consts::TAU * width.abs() / whole;
    let steps = (turn / fineness.turn).ceil().max(1.0) as usize;
    (0..=steps)
        .map(|step| ChartPoint {
            at: [ends[0] + width * step as f64 / steps as f64, pole.at[1]],
            position: pole.position,
        })
        .collect()
}

fn points_along(
    chart: &Chart,
    from: [f64; 2],
    to: [f64; 2],
    fineness: Fineness,
) -> Vec<ChartPoint> {
    let between = |step: usize, steps: usize| {
        let share = step as f64 / steps as f64;
        [
            from[0] + (to[0] - from[0]) * share,
            from[1] + (to[1] - from[1]) * share,
        ]
    };
    let mut steps = 1;
    while steps < MAX_CHORD_STEPS
        && (0..steps).any(|step| {
            chart.chord_strays(between(step, steps), between(step + 1, steps), fineness)
        })
    {
        steps *= 2;
    }
    (1..steps)
        .map(|step| {
            let at = between(step, steps);
            ChartPoint {
                at,
                position: chart.point(at),
            }
        })
        .collect()
}

fn closed(points: &[ChartPoint]) -> Vec<ChartPoint> {
    let mut points = points.to_vec();
    points.extend(points.first().copied());
    points
}

fn outline(
    chart: &Chart,
    loops: &[ChartLoop],
    fineness: Fineness,
) -> Result<Vec<Vec<ChartPoint>>, FaceError> {
    let (around, plain): (Vec<&ChartLoop>, Vec<&ChartLoop>) = loops
        .iter()
        .partition(|chart_loop| chart_loop.offset_per_turn != [0.0; 2]);
    let plain: Vec<Vec<ChartPoint>> = plain
        .iter()
        .map(|chart_loop| closed(&chart_loop.points))
        .collect();
    let unbounded = || FaceError::Unbounded;
    let (mut outer, holes): (Vec<_>, Vec<_>) =
        plain.into_iter().partition(|points| area(points) > 0.0);
    match around.as_slice() {
        [] if outer.is_empty() => {
            outer.push(whole_chart(chart, &holes, fineness).ok_or_else(unbounded)?)
        }
        [] => {}
        [going_round] => {
            let end = usize::from(going_round.offset_per_turn[0] > 0.0);
            let Some(pole) = chart.poles[end].filter(|_| going_round.offset_per_turn[1] == 0.0)
            else {
                return Err(unbounded());
            };
            let from = going_round.points[0].at[0] + going_round.offset_per_turn[0];
            let to = going_round.points[0].at[0];
            let at = [from, pole];
            let pole = ChartPoint {
                at,
                position: chart.point(at),
            };
            let mut points = pole_points(chart, pole, [from, to], fineness);
            points.pop();
            let tip = ChartLoop {
                points,
                offset_per_turn: [-going_round.offset_per_turn[0], 0.0],
            };
            outer.push(bridged(chart, going_round, &tip, &holes, fineness).ok_or_else(unbounded)?);
        }
        [first, second] if first.offset_per_turn == second.offset_per_turn.map(|along| -along) => {
            outer.push(bridged(chart, first, second, &holes, fineness).ok_or_else(unbounded)?);
        }
        _ => return Err(unbounded()),
    }
    let holes: Vec<Vec<ChartPoint>> = holes
        .into_iter()
        .map(|hole| moved_into(chart, hole, &outer))
        .collect();
    outer.extend(holes);
    Ok(outer)
}

fn repeats(period: Option<f64>, most: i32) -> impl Iterator<Item = f64> + Clone {
    let period_or_zero = period.unwrap_or(0.0);
    let most = if period.is_some() { most } else { 0 };
    (-most..=most).map(move |turn| f64::from(turn) * period_or_zero)
}

fn moved_into(chart: &Chart, hole: Vec<ChartPoint>, outer: &[Vec<ChartPoint>]) -> Vec<ChartPoint> {
    for x in repeats(chart.periods[0], 3) {
        for y in repeats(chart.periods[1], 3) {
            // holes can touch the outer loop at one point
            let inside = [0, hole.len() / 3, hole.len() / 2]
                .into_iter()
                .filter(|&number| {
                    let at = hole[number].moved([x, y]).at;
                    outer.iter().any(|polygon| is_inside(polygon, at))
                })
                .count();
            if inside >= 2 {
                return hole.into_iter().map(|point| point.moved([x, y])).collect();
            }
        }
    }
    hole
}

fn free_coordinate(loops: &[Vec<ChartPoint>], axis: usize, period: f64) -> Option<f64> {
    let mut ranges: Vec<[f64; 2]> = loops
        .iter()
        .map(|points| {
            let values = || points.iter().map(|point| point.at[axis]);
            let low = values().fold(f64::INFINITY, f64::min);
            let high = values().fold(f64::NEG_INFINITY, f64::max);
            let start = low.rem_euclid(period);
            [start, start + high - low]
        })
        .collect();
    ranges.sort_by(|first, second| first[0].total_cmp(&second[0]));
    let Some(first) = ranges.first().copied() else {
        return Some(0.0);
    };
    let mut reached = ranges
        .iter()
        .map(|range| range[1] - period)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut widest = (0.0, None);
    for range in ranges.iter().copied().chain([[first[0] + period; 2]]) {
        if range[0] - reached > widest.0 && reached.is_finite() {
            widest = (range[0] - reached, Some(f64::midpoint(reached, range[0])));
        }
        reached = reached.max(range[1]);
    }
    widest.1
}

fn whole_chart(
    chart: &Chart,
    holes: &[Vec<ChartPoint>],
    fineness: Fineness,
) -> Option<Vec<ChartPoint>> {
    let width = chart.periods[0]?;
    let left = free_coordinate(holes, 0, width)?;
    let right = left + width;
    let is_tube = chart.periods[1].is_some();
    let [low, high] = match (chart.periods[1], chart.poles) {
        (Some(height), _) => {
            let low = free_coordinate(holes, 1, height)?;
            [low, low + height]
        }
        (None, [Some(low), Some(high)]) => [low, high],
        _ => return None,
    };
    let corner = |at: [f64; 2]| ChartPoint {
        at,
        position: chart.point(at),
    };
    let bottom = if is_tube {
        let mut points = vec![corner([left, low])];
        points.extend(points_along(chart, [left, low], [right, low], fineness));
        points.push(ChartPoint {
            at: [right, low],
            ..points[0]
        });
        points
    } else {
        pole_points(chart, corner([left, low]), [left, right], fineness)
    };
    let top: Vec<ChartPoint> = if is_tube {
        bottom
            .iter()
            .map(|point| point.moved([0.0, high - low]))
            .collect()
    } else {
        pole_points(chart, corner([left, high]), [left, right], fineness)
    };
    let left_side = points_along(chart, [left, low], [left, high], fineness);
    let mut points = bottom;
    points.extend(left_side.iter().map(|point| point.moved([width, 0.0])));
    points.extend(top.into_iter().rev());
    points.extend(left_side.into_iter().rev());
    Some(closed(&points))
}

fn bridged(
    chart: &Chart,
    first: &ChartLoop,
    second: &ChartLoop,
    holes: &[Vec<ChartPoint>],
    fineness: Fineness,
) -> Option<Vec<ChartPoint>> {
    let unrolled = |chart_loop: &ChartLoop| {
        let mut points = chart_loop.points.clone();
        points.push(points[0].moved(chart_loop.offset_per_turn));
        points
    };
    let [first_line, second_line] = [unrolled(first), unrolled(second)];
    let stride = |count: usize| count.div_ceil(MAX_BRIDGE_STARTS);
    let mut bridges = Vec::new();
    for from in (0..first.points.len()).step_by(stride(first.points.len())) {
        let start = first.points[from].at;
        let mut nearest: [Option<(f64, usize, [f64; 2])>; 2] = [None; 2];
        for to in (0..second.points.len()).step_by(stride(second.points.len())) {
            let end = second.points[to].at;
            let turns = |axis: usize, round: fn(f64) -> f64| {
                chart.periods[axis].map_or(0.0, |period| {
                    -period * round((end[axis] - start[axis]) / period)
                })
            };
            for (side, round) in [f64::floor as fn(f64) -> f64, f64::ceil]
                .into_iter()
                .enumerate()
            {
                let shift = if first.offset_per_turn[1] == 0.0 {
                    [turns(0, f64::round), turns(1, round)]
                } else {
                    [turns(0, round), turns(1, f64::round)]
                };
                let distance = (end[0] + shift[0] - start[0]).hypot(end[1] + shift[1] - start[1]);
                if nearest[side].is_none_or(|(least, _, _)| distance < least) {
                    nearest[side] = Some((distance, to, shift));
                }
            }
        }
        bridges.extend(
            nearest
                .into_iter()
                .flatten()
                .map(|(distance, to, shift)| (distance, from, to, shift)),
        );
    }
    bridges.sort_by(|one, other| one.0.total_cmp(&other.0));
    bridges
        .into_iter()
        .take(MAX_BRIDGES_TRIED)
        .find_map(|(_, from, to, shift)| {
            let line = [first.points[from].at, second.points[to].moved(shift).at];
            let is_crossed = [&first_line, &second_line]
                .into_iter()
                .chain(holes)
                .any(|points| crosses_any_repeat(chart, line, points));
            if is_crossed {
                return None;
            }
            let far = [0, 1].map(|axis| shift[axis] + first.offset_per_turn[axis]);
            let mut points = one_turn_from(first, from, [0.0; 2]);
            let bridge = points_along(chart, line[0], line[1], fineness);
            points.extend(
                bridge
                    .iter()
                    .map(|point| point.moved(first.offset_per_turn)),
            );
            points.extend(one_turn_from(second, to, far));
            points.extend(bridge.into_iter().rev());
            let points = closed(&points);
            (area(&points) > 0.0).then_some(points)
        })
}

fn one_turn_from(chart_loop: &ChartLoop, start: usize, shift: [f64; 2]) -> Vec<ChartPoint> {
    let count = chart_loop.points.len();
    (start..=start + count)
        .map(|number| {
            let turns = (number / count) as f64;
            chart_loop.points[number % count].moved([
                shift[0] + chart_loop.offset_per_turn[0] * turns,
                shift[1] + chart_loop.offset_per_turn[1] * turns,
            ])
        })
        .collect()
}

fn crosses_any_repeat(chart: &Chart, line: [[f64; 2]; 2], points: &[ChartPoint]) -> bool {
    points.windows(2).any(|pair| {
        let to_line = [0, 1].map(|axis| {
            chart.periods[axis].map_or(0.0, |period| {
                period * ((line[0][axis] - pair[0].at[axis]) / period).round()
            })
        });
        repeats(chart.periods[0], 1).any(|x| {
            repeats(chart.periods[1], 1).any(|y| {
                let by = [to_line[0] + x, to_line[1] + y];
                crosses(line, [pair[0].moved(by).at, pair[1].moved(by).at])
            })
        })
    })
}

struct PlanePoint(Point2<f64>);

impl HasPosition for PlanePoint {
    type Scalar = f64;

    fn position(&self) -> Point2<f64> {
        self.0
    }
}

type Triangles = ConstrainedDelaunayTriangulation<PlanePoint>;

struct Fill {
    triangles: Triangles,
    points: Vec<ChartPoint>,
    net_passes: HashMap<(FixedVertexHandle, FixedVertexHandle), i32>,
}

impl Fill {
    fn add(&mut self, point: ChartPoint) -> Result<FixedVertexHandle, FaceError> {
        // spade refuses coordinates nearer to zero than 2^-142
        let [x, y] = point
            .at
            .map(|value| if value.abs() < 1e-40 { 0.0 } else { value });
        let handle = self
            .triangles
            .insert(PlanePoint(Point2::new(x, y)))
            .map_err(|error| {
                AcisError::Malformed(format!("a face has a point off its chart: {error}"))
            })?;
        if handle.index() == self.points.len() {
            self.points.push(point);
        }
        Ok(handle)
    }

    fn count_pass(&mut self, from: FixedVertexHandle, to: FixedVertexHandle) {
        *self.net_passes.entry((from, to)).or_default() += 1;
        *self.net_passes.entry((to, from)).or_default() -= 1;
    }

    fn inside(&self) -> Result<Vec<FixedFaceHandle<InnerTag>>, FaceError> {
        let mut windings: Vec<Option<i32>> = vec![None; self.triangles.num_all_faces()];
        let mut inside = Vec::new();
        let mut waiting: VecDeque<_> = self
            .triangles
            .directed_edges()
            .filter(|edge| edge.rev().face().is_outer())
            .map(|edge| (edge, 0))
            .collect();
        while let Some((edge, right)) = waiting.pop_front() {
            let Some(face) = edge.face().as_inner() else {
                continue;
            };
            let passes = self
                .net_passes
                .get(&(edge.from().fix(), edge.to().fix()))
                .copied()
                .unwrap_or(0);
            let winding = right + passes;
            match windings[face.index()] {
                Some(known) if known == winding => continue,
                Some(_) => return Err(FaceError::CrossingBoundaries),
                None => windings[face.index()] = Some(winding),
            }
            match winding {
                0 => {}
                1 => inside.push(face.fix()),
                _ => return Err(FaceError::CrossingBoundaries),
            }
            waiting.extend(
                face.adjacent_edges()
                    .into_iter()
                    .map(|edge| (edge.rev(), winding)),
            );
        }
        Ok(inside)
    }
}

fn fill(
    chart: &Chart,
    polygons: &[Vec<ChartPoint>],
    limits: &FaceLimits,
) -> Result<AcisFace, FaceError> {
    let mut fill = Fill {
        triangles: Triangles::new(),
        points: Vec::new(),
        net_passes: HashMap::new(),
    };
    if polygons.iter().map(Vec::len).sum::<usize>() > limits.max_points {
        return Err(FaceError::TooManyPoints);
    }
    let mut handles = Vec::with_capacity(polygons.len());
    for polygon in polygons {
        let added: Vec<FixedVertexHandle> = polygon
            .iter()
            .map(|&point| fill.add(point))
            .collect::<Result<_, _>>()?;
        handles.push(added);
    }
    for polygon in handles {
        for pair in polygon.windows(2).filter(|pair| pair[0] != pair[1]) {
            let edges = fill.triangles.try_add_constraint(pair[0], pair[1]);
            if edges.is_empty() {
                return Err(FaceError::CrossingBoundaries);
            }
            for edge in edges {
                let edge = fill.triangles.directed_edge(edge);
                let (from, to) = (edge.from().fix(), edge.to().fix());
                fill.count_pass(from, to);
            }
        }
    }

    if !matches!(chart.surface.shape, Shape::Plane) {
        refine(chart, &mut fill, limits)?;
    }
    face_from(chart, &fill)
}

fn refine(chart: &Chart, fill: &mut Fill, limits: &FaceLimits) -> Result<(), FaceError> {
    let corner = |pick: fn(f64, f64) -> f64, start: f64| {
        fill.points.iter().fold([start; 2], |corner, point| {
            [pick(corner[0], point.at[0]), pick(corner[1], point.at[1])]
        })
    };
    let [low, high] = [
        corner(f64::min, f64::INFINITY),
        corner(f64::max, f64::NEG_INFINITY),
    ];
    let layout = chart.layout(low, high, limits.fineness);
    let inside = is_inside_each(fill)?;
    let starts: Vec<[f64; 2]> = layout
        .into_iter()
        .filter(|at| {
            matches!(
                fill.triangles.locate(Point2::new(at[0], at[1])),
                PositionInTriangulation::OnFace(face) if inside[face.index()]
            )
        })
        .collect();
    add_all(chart, fill, starts, limits)?;

    for _ in 0..MAX_REFINEMENTS {
        let mut wanted = Vec::new();
        for face in fill.inside()? {
            let face = fill.triangles.face(face);
            let corners = face
                .vertices()
                .map(|vertex| fill.points[vertex.fix().index()]);
            let mut splits_an_edge = false;
            for edge in face.adjacent_edges() {
                if edge.is_constraint_edge() {
                    continue;
                }
                let [from, to] =
                    [edge.from(), edge.to()].map(|vertex| fill.points[vertex.fix().index()]);
                if from.position == to.position {
                    continue;
                }
                if chart.strays(
                    from.at,
                    to.at,
                    [from.position, to.position],
                    limits.fineness,
                ) {
                    splits_an_edge = true;
                    if edge.from().fix() < edge.to().fix() {
                        wanted.push([0, 1].map(|axis| f64::midpoint(from.at[axis], to.at[axis])));
                    }
                }
            }
            if !splits_an_edge && middle_strays(chart, &corners, limits.fineness) {
                wanted.push(
                    [0, 1].map(|axis| {
                        corners.iter().map(|corner| corner.at[axis]).sum::<f64>() / 3.0
                    }),
                );
            }
        }
        if add_all(chart, fill, wanted, limits)? == 0 {
            break;
        }
    }
    Ok(())
}

fn middle_strays(chart: &Chart, corners: &[ChartPoint; 3], fineness: Fineness) -> bool {
    let [first, second, third] = corners.map(|corner| corner.position);
    let Some(flat) = unit(cross(sub(second, first), sub(third, first))) else {
        return false;
    };
    let middle = [0, 1].map(|axis| corners.iter().map(|corner| corner.at[axis]).sum::<f64>() / 3.0);
    dot(sub(chart.point(middle), first), flat).abs() > fineness.deviation
}

fn is_inside_each(fill: &Fill) -> Result<Vec<bool>, FaceError> {
    let mut inside = vec![false; fill.triangles.num_all_faces()];
    for face in fill.inside()? {
        inside[face.index()] = true;
    }
    Ok(inside)
}

fn add_all(
    chart: &Chart,
    fill: &mut Fill,
    points: Vec<[f64; 2]>,
    limits: &FaceLimits,
) -> Result<usize, FaceError> {
    if fill.points.len() + points.len() > limits.max_points {
        return Err(FaceError::TooManyPoints);
    }
    let before = fill.points.len();
    for at in points {
        // points added on the outline are in one face and not in its neighbour, which leaves a crack
        let is_free = match fill.triangles.locate(Point2::new(at[0], at[1])) {
            PositionInTriangulation::OnFace(_) => true,
            PositionInTriangulation::OnEdge(edge) => {
                !fill.triangles.directed_edge(edge).is_constraint_edge()
            }
            _ => false,
        };
        if is_free {
            fill.add(ChartPoint {
                at,
                position: chart.point(at),
            })?;
        }
    }
    Ok(fill.points.len() - before)
}

fn face_from(chart: &Chart, fill: &Fill) -> Result<AcisFace, FaceError> {
    let mut face = AcisFace::default();
    let mut numbers: Vec<Option<u32>> = vec![None; fill.points.len()];
    let mut without_normal = Vec::new();
    for triangle in fill.inside()? {
        let corners = fill
            .triangles
            .face(triangle)
            .vertices()
            .map(|vertex| vertex.fix().index());
        let [first, second, third] = corners.map(|corner| fill.points[corner].position);
        if first == second || second == third || third == first {
            continue;
        }
        let triangle = corners.map(|corner| {
            *numbers[corner].get_or_insert_with(|| {
                let number = face.positions.len() as u32;
                let point = fill.points[corner];
                face.positions.push(point.position);
                let normal = chart.normal(point.at);
                if normal.is_none() {
                    without_normal.push(number);
                }
                face.normals.push(normal.unwrap_or_default());
                number
            })
        });
        face.triangles.push(triangle);
    }
    if !without_normal.is_empty() {
        let mut sums = vec![[0.0; 3]; face.positions.len()];
        for triangle in &face.triangles {
            let [first, second, third] = triangle.map(|corner| face.positions[corner as usize]);
            let normal = cross(sub(second, first), sub(third, first));
            for corner in triangle {
                for axis in 0..3 {
                    sums[*corner as usize][axis] += normal[axis];
                }
            }
        }
        for number in without_normal {
            face.normals[number as usize] = unit(sums[number as usize]).unwrap_or([0.0, 0.0, 1.0]);
        }
    }
    Ok(face)
}
