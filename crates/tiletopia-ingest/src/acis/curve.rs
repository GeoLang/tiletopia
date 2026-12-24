use super::AcisError;
use super::records::Records;
use super::spline::{SplineCurve, SubtypeScopes};
use crate::mesh_section::{cross, dot, scale, sub, unit};
use std::f64::consts::TAU;

const MOST_VERTEX_GAP_PER_MODEL_SIZE: f64 = 1e-4;
const MAX_HALVINGS: u32 = 12;
const MAX_ARC_STEPS: f64 = 16_384.0;
const MAX_SPLINE_POINTS: usize = 65_536;
const SAME_POINT_PER_MODEL_SIZE: f64 = 1e-7;

#[derive(Clone, Copy)]
pub(super) struct Fineness {
    pub deviation: f64,
    pub turn: f64,
}

impl Fineness {
    pub const BY_TURN: Self = Self {
        deviation: f64::INFINITY,
        turn: 15_f64.to_radians(),
    };

    pub fn halved(self, times: u32) -> Self {
        // chords half as long are a quarter as far from their arc
        Self {
            deviation: self.deviation / 4_f64.powi(times as i32),
            turn: self.turn / 2_f64.powi(times as i32),
        }
    }

    pub fn arc_steps(&self, radius: f64, sweep: f64) -> usize {
        let by_deviation = 2.0 * (1.0 - self.deviation / radius).clamp(-1.0, 1.0).acos();
        let steps = (sweep.abs() / by_deviation.min(self.turn)).ceil();
        steps.clamp(1.0, MAX_ARC_STEPS) as usize
    }
}

pub(super) enum Curve {
    Line {
        origin: [f64; 3],
        direction: [f64; 3],
    },
    Ellipse {
        center: [f64; 3],
        major: [f64; 3],
        minor: [f64; 3],
    },
    Spline {
        spline: Box<SplineCurve>,
        is_reversed: bool,
    },
    Point,
}

impl Curve {
    pub fn read(
        records: &Records,
        scopes: &SubtypeScopes,
        index: Option<usize>,
    ) -> Result<Self, AcisError> {
        // acis edges without a curve are one point, such as the tip of a cone
        let Some(index) = index else {
            return Ok(Self::Point);
        };
        let mut fields = records.fields(index, "curve")?;
        match fields.name {
            "straight" => {
                let origin = fields.vector()?;
                let direction = unit(fields.vector()?).ok_or_else(|| {
                    AcisError::Malformed(format!("line {index} has a zero direction"))
                })?;
                Ok(Self::Line { origin, direction })
            }
            "degenerate_curve" | "degenerate" => Ok(Self::Point),
            "ellipse" => {
                let center = fields.vector()?;
                let normal = fields.vector()?;
                let major = fields.vector()?;
                let ratio = fields.number()?;
                let normal = unit(normal).ok_or_else(|| {
                    AcisError::Malformed(format!("ellipse {index} has a zero normal"))
                })?;
                let minor = scale(cross(normal, major), ratio);
                if dot(major, major) == 0.0 || dot(minor, minor) == 0.0 {
                    return Err(AcisError::Malformed(format!(
                        "ellipse {index} has a zero radius"
                    )));
                }
                Ok(Self::Ellipse {
                    center,
                    major,
                    minor,
                })
            }
            "intcurve" => {
                let is_reversed = fields.sense("reversed", "forward")?;
                Ok(Self::Spline {
                    spline: Box::new(scopes.curve(records, fields)?),
                    is_reversed,
                })
            }
            other => Err(AcisError::Unsupported(format!("a {other} curve"))),
        }
    }

    pub fn extremes(&self) -> Vec<[f64; 3]> {
        match self {
            Self::Ellipse {
                center,
                major,
                minor,
            } => [
                sub(*center, *major),
                sub(*center, scale(*major, -1.0)),
                sub(*center, *minor),
                sub(*center, scale(*minor, -1.0)),
            ]
            .to_vec(),
            _ => Vec::new(),
        }
    }
}

pub(super) struct EdgeSpan {
    pub ends: [[f64; 3]; 2],
    pub is_ring: bool,
    pub is_reversed: bool,
    pub parameters: Option<[f64; 2]>,
}

pub(super) fn points_between(
    curve: &Curve,
    edge: &EdgeSpan,
    model_size: f64,
    fineness: Fineness,
) -> Result<Vec<[f64; 3]>, AcisError> {
    let mut points = curve_points(curve, edge, model_size, fineness)?;
    // knots next to a vertex give points that only rounding tells from it, and the outline then crosses itself
    let is_near = |one: [f64; 3], other: [f64; 3]| {
        let offset = sub(one, other);
        dot(offset, offset).sqrt() <= SAME_POINT_PER_MODEL_SIZE * model_size
    };
    let mut previous = edge.ends[0];
    points.retain(|&point| {
        let is_kept = !is_near(point, previous) && !is_near(point, edge.ends[1]);
        if is_kept {
            previous = point;
        }
        is_kept
    });
    Ok(points)
}

fn curve_points(
    curve: &Curve,
    edge: &EdgeSpan,
    model_size: f64,
    fineness: Fineness,
) -> Result<Vec<[f64; 3]>, AcisError> {
    match curve {
        Curve::Line { .. } if edge.is_ring => Err(AcisError::Malformed(
            "a straight edge ends where it starts".to_string(),
        )),
        Curve::Line { origin, direction } => {
            let on_line = |end: [f64; 3]| {
                let along = dot(sub(end, *origin), *direction);
                std::array::from_fn(|axis| origin[axis] + direction[axis] * along)
            };
            meet_vertices(edge, edge.ends.map(on_line), model_size)?;
            Ok(Vec::new())
        }
        Curve::Point if edge.is_ring => Ok(Vec::new()),
        Curve::Point => Err(AcisError::Malformed(
            "an edge between two vertices has no curve".to_string(),
        )),
        Curve::Ellipse {
            center,
            major,
            minor,
        } => {
            let angle_of = |point: [f64; 3]| {
                let offset = sub(point, *center);
                (dot(offset, *minor) / dot(*minor, *minor))
                    .atan2(dot(offset, *major) / dot(*major, *major))
            };
            let on_ellipse = |angle: f64| {
                std::array::from_fn(|axis| {
                    center[axis] + major[axis] * angle.cos() + minor[axis] * angle.sin()
                })
            };
            let [from, to] = edge.ends.map(angle_of);
            meet_vertices(edge, [from, to].map(on_ellipse), model_size)?;
            let radius = dot(*major, *major).max(dot(*minor, *minor)).sqrt();
            let direction = if edge.is_reversed { -1.0 } else { 1.0 };
            let mut sweep = ((to - from) * direction).rem_euclid(TAU);
            if edge.is_ring {
                sweep = TAU;
            }
            let mut steps = fineness.arc_steps(radius, sweep);
            if edge.is_ring {
                steps = steps.next_multiple_of(4);
            }
            Ok((1..steps)
                .map(|step| on_ellipse(from + direction * sweep * step as f64 / steps as f64))
                .collect())
        }
        Curve::Spline {
            spline,
            is_reversed,
        } => {
            let runs_backwards = edge.is_reversed != *is_reversed;
            let [from, to] = spline_ends(spline, edge, runs_backwards, model_size)?;
            spline_points(spline, from, to, fineness)
        }
    }
}

fn missed_by(edge: &EdgeSpan, ends: [[f64; 3]; 2]) -> f64 {
    ends.into_iter()
        .zip(edge.ends)
        .map(|(end, vertex)| {
            let offset = sub(end, vertex);
            dot(offset, offset).sqrt()
        })
        .fold(0.0, f64::max)
}

fn meet_vertices(edge: &EdgeSpan, ends: [[f64; 3]; 2], model_size: f64) -> Result<(), AcisError> {
    let distance = missed_by(edge, ends);
    if distance > MOST_VERTEX_GAP_PER_MODEL_SIZE * model_size {
        return Err(AcisError::Malformed(format!(
            "an edge passes its vertex at a distance of {distance:e}"
        )));
    }
    Ok(())
}

fn spline_ends(
    spline: &SplineCurve,
    edge: &EdgeSpan,
    runs_backwards: bool,
    model_size: f64,
) -> Result<[f64; 2], AcisError> {
    let direction = if runs_backwards { -1.0 } else { 1.0 };
    let miss =
        |parameters: [f64; 2]| missed_by(edge, parameters.map(|parameter| spline.point(parameter)));
    let [low, high] = spline.knots.domain();
    let whole = if runs_backwards {
        [high, low]
    } else {
        [low, high]
    };
    if let Some(stored) = edge.parameters {
        let stored = stored.map(|parameter| parameter * direction);
        if (stored[1] - stored[0]) * direction > 0.0
            && miss(stored) <= MOST_VERTEX_GAP_PER_MODEL_SIZE * model_size
        {
            return Ok(stored);
        }
    }
    if edge.is_ring && miss(whole) <= MOST_VERTEX_GAP_PER_MODEL_SIZE * model_size {
        return Ok(whole);
    }
    let mut found = edge.ends.map(|end| spline.nearest_parameter(end));
    if (found[1] - found[0]) * direction <= 0.0 && spline.is_closed {
        found[1] += direction * (high - low);
    }
    meet_vertices(
        edge,
        found.map(|parameter| spline.point(parameter)),
        model_size,
    )?;
    if (found[1] - found[0]) * direction <= 0.0 {
        return Err(AcisError::Malformed(
            "a spline edge runs from its end to its start".to_string(),
        ));
    }
    Ok(found)
}

fn spline_points(
    spline: &SplineCurve,
    from: f64,
    to: f64,
    fineness: Fineness,
) -> Result<Vec<[f64; 3]>, AcisError> {
    let [low, high] = spline.knots.domain();
    let period = high - low;
    let [first, last] = [from.min(to), from.max(to)];
    let turns = if spline.is_closed { -1..=1 } else { 0..=0 };
    let mut stops: Vec<f64> = turns
        .flat_map(|turn| {
            spline
                .knots
                .distinct()
                .map(move |knot| knot + period * f64::from(turn))
        })
        .filter(|knot| *knot > first && *knot < last)
        .chain([first, last])
        .collect();
    stops.sort_by(f64::total_cmp);
    stops.dedup();
    let mut points = Vec::new();
    if stops.len() > MAX_SPLINE_POINTS {
        return Err(too_many_points());
    }
    for pair in stops.windows(2) {
        // symmetric spans have parallel ends, so only their middle shows how far they turn
        let middle = f64::midpoint(pair[0], pair[1]);
        halve(spline, pair[0], middle, fineness, 0, &mut points);
        points.push(spline.point(middle));
        halve(spline, middle, pair[1], fineness, 0, &mut points);
        if pair[1] < last {
            points.push(spline.point(pair[1]));
        }
    }
    if points.len() > MAX_SPLINE_POINTS {
        return Err(too_many_points());
    }
    if from > to {
        points.reverse();
    }
    Ok(points)
}

fn too_many_points() -> AcisError {
    AcisError::Unsupported(format!(
        "a spline edge that needs more than {MAX_SPLINE_POINTS} points"
    ))
}

fn halve(
    spline: &SplineCurve,
    from: f64,
    to: f64,
    fineness: Fineness,
    halvings: u32,
    points: &mut Vec<[f64; 3]>,
) {
    let (start, start_slope) = spline.point_and_slope(from);
    let (end, end_slope) = spline.point_and_slope(to);
    let chord = sub(end, start);
    let chord_squared = dot(chord, chord);
    let strays = [0.25, 0.5, 0.75].into_iter().any(|share| {
        let offset = sub(spline.point(from + (to - from) * share), start);
        let along = if chord_squared > 0.0 {
            (dot(offset, chord) / chord_squared).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let away = sub(offset, scale(chord, along));
        dot(away, away) > fineness.deviation * fineness.deviation
    });
    let turns = match (unit(start_slope), unit(end_slope)) {
        (Some(first), Some(second)) => {
            chord_squared > fineness.deviation * fineness.deviation
                && dot(first, second) < fineness.turn.cos()
        }
        _ => false,
    };
    if halvings == MAX_HALVINGS || points.len() > MAX_SPLINE_POINTS || !(strays || turns) {
        return;
    }
    let middle = f64::midpoint(from, to);
    halve(spline, from, middle, fineness, halvings + 1, points);
    points.push(spline.point(middle));
    halve(spline, middle, to, fineness, halvings + 1, points);
}
