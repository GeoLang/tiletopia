use super::AcisError;
use super::curve::Fineness;
use super::records::Records;
use super::spline::{SplineSurface, SubtypeScopes};
use crate::mesh_section::{cross, dot, scale, sub, unit};
use std::f64::consts::TAU;

const NEWTON_STEPS: usize = 30;
const LAYOUT_STEPS: usize = 8;
const MAX_LAYOUT_POINTS: usize = 40_000;

pub(super) enum Shape {
    Plane,
    // acis stores cylinders as cones with a slope of zero
    Cone { slope: f64 },
    Sphere { radius: f64 },
    Torus { major: f64, minor: f64 },
    Spline(Box<SplineSurface>),
}

pub(super) struct Surface {
    pub shape: Shape,
    pub origin: [f64; 3],
    axes: [[f64; 3]; 3],
    points_inward: bool,
}

pub(super) struct Chart {
    pub surface: Surface,
    scale: [f64; 2],
    pub u_direction: f64,
    pub periods: [Option<f64>; 2],
    pub poles: [Option<f64>; 2],
}

fn any_perpendicular(axis: [f64; 3]) -> [f64; 3] {
    let smallest = (0..3)
        .min_by(|&first, &second| axis[first].abs().total_cmp(&axis[second].abs()))
        .unwrap_or(0);
    let mut other = [0.0; 3];
    other[smallest] = 1.0;
    let across = cross(axis, other);
    unit(across).unwrap_or(across)
}

impl Surface {
    pub fn read(
        records: &Records,
        scopes: &SubtypeScopes,
        index: Option<usize>,
    ) -> Result<Self, AcisError> {
        let index =
            index.ok_or_else(|| AcisError::Malformed("a face has no surface".to_string()))?;
        let mut fields = records.fields(index, "surface")?;
        let name = fields.name;
        if name == "spline" {
            let is_reversed = fields.sense("reversed", "forward")?;
            let spline = scopes.surface(records, fields)?;
            return Ok(Self {
                points_inward: is_reversed != spline.is_transposed,
                shape: Shape::Spline(Box::new(spline)),
                origin: [0.0; 3],
                axes: [[0.0; 3]; 3],
            });
        }
        let malformed =
            |problem: &str| AcisError::Malformed(format!("{name} surface {index} has {problem}"));
        let origin = match name {
            "plane" | "cone" | "sphere" | "torus" => fields.vector()?,
            _ => return Err(AcisError::Unsupported(format!("a {name} surface"))),
        };
        if name == "sphere" {
            let radius = fields.number()?;
            if radius == 0.0 {
                return Err(malformed("a radius of zero"));
            }
            return Ok(Self {
                shape: Shape::Sphere {
                    radius: radius.abs(),
                },
                origin,
                axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                points_inward: radius < 0.0,
            });
        }
        let axis = unit(fields.vector()?).ok_or_else(|| malformed("a zero axis"))?;
        let across = any_perpendicular(axis);
        let unit_axes = [across, cross(axis, across), axis];
        let (shape, axes, points_inward) = match name {
            "plane" => (Shape::Plane, unit_axes, false),
            "torus" => {
                let major = fields.number()?;
                let minor = fields.number()?;
                if minor == 0.0 || (major < 0.0 && major.abs() >= minor.abs()) {
                    return Err(malformed("no tube"));
                }
                let shape = Shape::Torus {
                    major,
                    minor: minor.abs(),
                };
                (shape, unit_axes, minor < 0.0)
            }
            _ => {
                let major = fields.vector()?;
                let ratio = fields.number()?;
                if records.format >= 106 {
                    fields.bound()?;
                    fields.bound()?;
                }
                let sine = fields.number()?;
                let cosine = fields.number()?;
                let radius = dot(major, major).sqrt();
                if radius == 0.0 || ratio == 0.0 || cosine == 0.0 {
                    return Err(malformed("no radius or a right half angle"));
                }
                let slope = sine / cosine / radius;
                let minor = scale(cross(axis, major), ratio.abs());
                (Shape::Cone { slope }, [major, minor, axis], cosine < 0.0)
            }
        };
        Ok(Self {
            shape,
            origin,
            axes,
            points_inward,
        })
    }

    pub fn kind(&self) -> &'static str {
        match self.shape {
            Shape::Plane => "plane",
            Shape::Cone { .. } => "cone",
            Shape::Sphere { .. } => "sphere",
            Shape::Torus { .. } => "torus",
            Shape::Spline(_) => "spline",
        }
    }

    pub fn extremes(&self) -> Vec<[f64; 3]> {
        let reach = match self.shape {
            Shape::Sphere { radius } => radius,
            Shape::Torus { major, minor } => major.abs() + minor,
            _ => return Vec::new(),
        };
        self.axes
            .iter()
            .flat_map(|&axis| [reach, -reach].map(|reach| sub(self.origin, scale(axis, reach))))
            .collect()
    }

    pub fn sphere_point(&self, direction: [f64; 3]) -> [f64; 3] {
        match self.shape {
            Shape::Sphere { radius } => self.placed(scale(direction, radius)),
            _ => self.origin,
        }
    }

    fn placed(&self, local: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|axis| self.origin[axis] + self.turned(local)[axis])
    }

    fn turned(&self, local: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|axis| {
            (0..3)
                .map(|along| self.axes[along][axis] * local[along])
                .sum()
        })
    }

    fn local(&self, point: [f64; 3]) -> [f64; 3] {
        let offset = sub(point, self.origin);
        self.axes.map(|axis| dot(offset, axis) / dot(axis, axis))
    }

    fn point(&self, uv: [f64; 2]) -> [f64; 3] {
        let [u, v] = uv;
        match &self.shape {
            Shape::Plane => self.placed([u, v, 0.0]),
            Shape::Cone { slope } => {
                let share = 1.0 + slope * v;
                self.placed([share * u.cos(), share * u.sin(), v])
            }
            Shape::Sphere { .. } => self.sphere_point(sphere_direction(uv)),
            Shape::Torus { major, minor } => {
                let reach = major + minor * v.cos();
                self.placed([reach * u.cos(), reach * u.sin(), minor * v.sin()])
            }
            Shape::Spline(spline) => spline.at(uv).point,
        }
    }

    fn normal(&self, uv: [f64; 2]) -> Option<[f64; 3]> {
        let [u, v] = uv;
        match &self.shape {
            Shape::Plane => Some(self.axes[2]),
            Shape::Cone { slope } => {
                let around = self.turned([-u.sin(), u.cos(), 0.0]);
                let along = self.turned([slope * u.cos(), slope * u.sin(), 1.0]);
                unit(cross(around, along))
            }
            Shape::Sphere { .. } => unit(self.turned(sphere_direction(uv))),
            Shape::Torus { .. } => {
                unit(self.turned([v.cos() * u.cos(), v.cos() * u.sin(), v.sin()]))
            }
            Shape::Spline(spline) => {
                let [along_u, along_v] = spline.at(uv).slopes;
                let normal = unit(cross(along_u, along_v))?;
                // slopes are rounding error where the surface narrows to a point
                let least = |axis: usize| 1e-7 * spline.mean_speeds[axis];
                (dot(along_u, along_u).sqrt() > least(0) && dot(along_v, along_v).sqrt() > least(1))
                    .then_some(normal)
            }
        }
    }
}

fn sphere_direction([u, v]: [f64; 2]) -> [f64; 3] {
    let squared = u * u + v * v;
    [
        2.0 * v / (squared + 1.0),
        2.0 * u / (squared + 1.0),
        (squared - 1.0) / (squared + 1.0),
    ]
}

pub(super) struct Located {
    pub at: [f64; 2],
    pub is_pole: bool,
}

impl Chart {
    pub fn new(surface: Surface, is_reversed: bool) -> Self {
        let u_direction = if surface.points_inward == is_reversed {
            1.0
        } else {
            -1.0
        };
        let mut chart = Self {
            surface,
            scale: [1.0; 2],
            u_direction,
            periods: [None; 2],
            poles: [None; 2],
        };
        match &chart.surface.shape {
            Shape::Plane => {}
            Shape::Cone { slope } => {
                let axes = chart.surface.axes;
                let radius = dot(axes[0], axes[0]).max(dot(axes[1], axes[1])).sqrt();
                chart.scale[0] = radius;
                chart.periods[0] = Some(TAU * radius);
                if *slope != 0.0 {
                    let tip = -1.0 / slope;
                    chart.poles[usize::from(tip > 0.0)] = Some(tip);
                }
            }
            Shape::Sphere { radius } => chart.scale = [*radius; 2],
            Shape::Torus { major, minor } => {
                chart.scale = [major.abs().max(*minor), *minor];
                chart.periods = [Some(TAU * chart.scale[0]), Some(TAU * minor)];
                if *minor >= *major {
                    let end = (-major / minor).acos();
                    chart.periods[1] = None;
                    chart.poles = [Some(-end * minor), Some(end * minor)];
                }
            }
            Shape::Spline(spline) => {
                chart.scale = spline.mean_speeds;
                for axis in 0..2 {
                    let [low, high] = spline.knots[axis].domain();
                    if spline.is_closed[axis] {
                        chart.periods[axis] = Some((high - low) * chart.scale[axis]);
                    }
                }
                let v_ends = spline.knots[1].domain();
                for (end, v) in v_ends.into_iter().enumerate() {
                    if spline.is_point_at_v_end[end] {
                        chart.poles[end] = Some(v * chart.scale[1]);
                    }
                }
            }
        }
        chart
    }

    fn uv(&self, at: [f64; 2]) -> [f64; 2] {
        [
            at[0] / self.scale[0] * self.u_direction,
            at[1] / self.scale[1],
        ]
    }

    fn laid_out(&self, uv: [f64; 2]) -> [f64; 2] {
        [
            uv[0] * self.scale[0] * self.u_direction,
            uv[1] * self.scale[1],
        ]
    }

    pub fn point(&self, at: [f64; 2]) -> [f64; 3] {
        self.surface.point(self.uv(at))
    }

    pub fn normal(&self, at: [f64; 2]) -> Option<[f64; 3]> {
        self.surface
            .normal(self.uv(at))
            .map(|normal| scale(normal, self.u_direction))
    }

    pub fn project_sphere_from(&mut self, outside: [f64; 3]) {
        let axis = unit(sub(outside, self.surface.origin)).unwrap_or([0.0, 0.0, 1.0]);
        let across = any_perpendicular(axis);
        self.surface.axes = [across, cross(axis, across), axis];
    }

    pub fn locate(&self, point: [f64; 3], near: Option<[f64; 2]>, same_point: f64) -> Located {
        let mut is_pole = false;
        let uv = match &self.surface.shape {
            Shape::Plane => {
                let [u, v, _] = self.surface.local(point);
                [u, v]
            }
            Shape::Cone { .. } => {
                let [x, y, v] = self.surface.local(point);
                [y.atan2(x), v]
            }
            Shape::Sphere { .. } => {
                let direction = unit(self.surface.local(point)).unwrap_or([0.0, 0.0, -1.0]);
                let share = 1.0 - direction[2];
                [direction[1] / share, direction[0] / share]
            }
            Shape::Torus { major, .. } => {
                let [x, y, z] = self.surface.local(point);
                [y.atan2(x), z.atan2(x.hypot(y) - major)]
            }
            Shape::Spline(spline) => {
                self.nearest_on_spline(spline, point, near.map(|at| self.uv(at)), same_point)
            }
        };
        let mut at = self.laid_out(uv);
        for pole in self.poles.into_iter().flatten() {
            let offset = sub(self.point([at[0], pole]), point);
            if dot(offset, offset) <= same_point * same_point {
                at[1] = pole;
                is_pole = true;
            }
        }
        Located { at, is_pole }
    }

    fn nearest_on_spline(
        &self,
        spline: &SplineSurface,
        target: [f64; 3],
        near: Option<[f64; 2]>,
        close_enough: f64,
    ) -> [f64; 2] {
        let mut best = (f64::INFINITY, [0.0; 2]);
        if let Some(near) = near {
            best = descend(spline, target, near);
            if best.0 <= close_enough {
                return best.1;
            }
        }
        let mut starts: Vec<(f64, [f64; 2])> = spline
            .scan
            .iter()
            .map(|(uv, point)| {
                let offset = sub(*point, target);
                (dot(offset, offset), *uv)
            })
            .collect();
        starts.sort_by(|first, second| first.0.total_cmp(&second.0));
        for (_, start) in starts.into_iter().take(6) {
            let found = descend(spline, target, start);
            if found.0 < best.0 {
                best = found;
            }
            if best.0 <= close_enough {
                break;
            }
        }
        best.1
    }

    pub fn layout(&self, low: [f64; 2], high: [f64; 2], fineness: Fineness) -> Vec<[f64; 2]> {
        let Shape::Spline(spline) = &self.surface.shape else {
            return Vec::new();
        };
        let mut stops: [Vec<f64>; 2] = [Vec::new(), Vec::new()];
        for axis in 0..2 {
            let ends = [low, high].map(|corner| corner[axis]);
            let scale = if axis == 0 {
                self.scale[0] * self.u_direction
            } else {
                self.scale[1]
            };
            stops[axis] = spline.knots[axis]
                .distinct()
                .map(|knot| knot * scale)
                .filter(|stop| *stop > ends[0] && *stop < ends[1])
                .collect();
            stops[axis].extend(ends);
            stops[axis].sort_by(f64::total_cmp);
        }
        for axis in 0..2 {
            let other = &stops[1 - axis];
            let mut finer = Vec::new();
            for pair in stops[axis].windows(2) {
                let mut steps = 1;
                while steps < LAYOUT_STEPS
                    && other.windows(2).any(|across| {
                        let middle = f64::midpoint(across[0], across[1]);
                        (0..steps).any(|step| {
                            let along = [step, step + 1].map(|step| {
                                pair[0] + (pair[1] - pair[0]) * step as f64 / steps as f64
                            });
                            let ends = along.map(|along| {
                                if axis == 0 {
                                    [along, middle]
                                } else {
                                    [middle, along]
                                }
                            });
                            self.chord_strays(ends[0], ends[1], fineness)
                        })
                    })
                {
                    steps *= 2;
                }
                finer.extend(
                    (0..steps)
                        .map(|step| pair[0] + (pair[1] - pair[0]) * step as f64 / steps as f64),
                );
            }
            finer.push(stops[axis][stops[axis].len() - 1]);
            stops[axis] = finer;
        }
        let [across, along] = &stops;
        if across.len() * along.len() > MAX_LAYOUT_POINTS {
            return Vec::new();
        }
        along
            .iter()
            .flat_map(|&y| across.iter().map(move |&x| [x, y]))
            .collect()
    }

    pub fn chord_strays(&self, from: [f64; 2], to: [f64; 2], fineness: Fineness) -> bool {
        let ends = [self.point(from), self.point(to)];
        self.strays(from, to, ends, fineness)
    }

    pub fn strays(
        &self,
        from: [f64; 2],
        to: [f64; 2],
        ends: [[f64; 3]; 2],
        fineness: Fineness,
    ) -> bool {
        [0.5, 0.25, 0.75].into_iter().any(|share| {
            let between = |axis: usize| from[axis] + (to[axis] - from[axis]) * share;
            let at = [between(0), between(1)];
            let on_chord: [f64; 3] =
                std::array::from_fn(|axis| ends[0][axis] + (ends[1][axis] - ends[0][axis]) * share);
            let offset = sub(self.point(at), on_chord);
            match self.normal(at) {
                Some(normal) => dot(offset, normal).abs() > fineness.deviation,
                None => dot(offset, offset) > fineness.deviation * fineness.deviation,
            }
        })
    }
}

fn descend(spline: &SplineSurface, target: [f64; 3], start: [f64; 2]) -> (f64, [f64; 2]) {
    let domains = [spline.knots[0].domain(), spline.knots[1].domain()];
    let mut uv = start;
    let mut best = (f64::INFINITY, start);
    for _ in 0..NEWTON_STEPS {
        let at = spline.at(uv);
        let offset = sub(target, at.point);
        let distance = dot(offset, offset).sqrt();
        if distance < best.0 {
            best = (distance, uv);
        }
        let [along_u, along_v] = at.slopes;
        let (uu, vv, mixed) = (
            dot(along_u, along_u),
            dot(along_v, along_v),
            dot(along_u, along_v),
        );
        let (u_pull, v_pull) = (dot(along_u, offset), dot(along_v, offset));
        let determinant = uu * vv - mixed * mixed;
        let step = if determinant > 1e-12 * uu * vv {
            [
                (u_pull * vv - v_pull * mixed) / determinant,
                (v_pull * uu - u_pull * mixed) / determinant,
            ]
        } else if vv > 0.0 {
            [0.0, v_pull / vv]
        } else if uu > 0.0 {
            [u_pull / uu, 0.0]
        } else {
            break;
        };
        let mut moved = 0.0_f64;
        for axis in 0..2 {
            let [low, high] = domains[axis];
            let mut next = uv[axis] + step[axis].clamp((low - high) / 4.0, (high - low) / 4.0);
            if !spline.is_closed[axis] {
                next = next.clamp(low, high);
            }
            moved = moved.max((next - uv[axis]).abs() / (high - low));
            uv[axis] = next;
        }
        if moved < 1e-14 {
            break;
        }
    }
    best
}
