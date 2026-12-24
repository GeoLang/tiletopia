use std::f64::consts::FRAC_PI_2;

use geo::{Coord, LineString, MinimumRotatedRect};

type Point = [f64; 2];
type Corner = [f64; 3];

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum RoofShape {
    Flat,
    Skillion,
    Gabled,
    Hipped,
    Pyramidal,
    Dome,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum RoofAxis {
    AlongLongSide,
    AcrossLongSide,
    // clockwise degrees from north, from the high side to the low side
    SlopeBearing(f64),
}

pub(super) struct Volume {
    // metres east and north, counter-clockwise outside and clockwise around holes
    pub outer: Vec<Point>,
    pub holes: Vec<Vec<Point>>,
    pub floor: f64,
    pub top: f64,
    pub roof_height: f64,
    pub roof_shape: RoofShape,
    pub roof_axis: RoofAxis,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Surface {
    Wall,
    Roof,
}

pub(super) struct Triangle {
    pub corners: [Corner; 3],
    pub surface: Surface,
}

fn dot(a: Point, b: Point) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

struct Span {
    direction: Point,
    middle: f64,
    half: f64,
}

impl Span {
    fn new(points: &[Point], direction: Point) -> Self {
        let (low, high) = points
            .iter()
            .map(|&point| dot(point, direction))
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), at| {
                (low.min(at), high.max(at))
            });
        Span {
            direction,
            middle: (low + high) * 0.5,
            half: (high - low) * 0.5,
        }
    }

    fn share_of_half(&self, point: Point) -> f64 {
        self.offset(point) / self.half
    }

    fn offset(&self, point: Point) -> f64 {
        dot(point, self.direction) - self.middle
    }
}

struct Crease {
    normal: Point,
    offset: f64,
}

impl Crease {
    fn side(&self, point: Point) -> f64 {
        dot(point, self.normal) - self.offset
    }
}

enum Slopes {
    Level,
    Skillion(Span),
    Gabled(Span),
    Hipped { across: Span, along: Span },
}

impl Slopes {
    fn share_of_roof_height(&self, point: Point) -> f64 {
        let rise = match self {
            Slopes::Level => 0.0,
            Slopes::Skillion(slope) => (1.0 - slope.share_of_half(point)) * 0.5,
            Slopes::Gabled(across) => 1.0 - across.share_of_half(point).abs(),
            Slopes::Hipped { across, along } => {
                let from_side = across.half - across.offset(point).abs();
                let from_end = along.half - along.offset(point).abs();
                from_side.min(from_end) / across.half
            }
        };
        rise.clamp(0.0, 1.0)
    }

    fn creases(&self) -> Vec<Crease> {
        let ridge = |across: &Span| Crease {
            normal: across.direction,
            offset: across.middle,
        };
        match self {
            Slopes::Level | Slopes::Skillion(_) => Vec::new(),
            Slopes::Gabled(across) => vec![ridge(across)],
            Slopes::Hipped { across, along } => {
                let mut creases = vec![ridge(across)];
                for sign in [-1.0, 1.0] {
                    let normal = [
                        along.direction[0] + sign * across.direction[0],
                        along.direction[1] + sign * across.direction[1],
                    ];
                    let centre = along.middle + sign * across.middle;
                    let ridge_half = along.half - across.half;
                    creases.extend([-1.0, 1.0].map(|end| Crease {
                        normal,
                        offset: centre + end * ridge_half,
                    }));
                }
                creases
            }
        }
    }
}

// a ridge over an L or a star reaches past its walls, so those keep a flat roof
const SMALLEST_RECTANGLE_SHARE: f64 = 0.7;
// 6 steps put a dome of 10 metre radius within 0.09 metres of the round one
const DOME_STEPS: u32 = 6;

impl Volume {
    pub(super) fn triangles(&self) -> Vec<Triangle> {
        if self.roof_height > 0.0 {
            match self.roof_shape {
                RoofShape::Flat => {}
                RoofShape::Pyramidal => {
                    if let Some(centre) = self.apex() {
                        return self.apex_triangles(centre, &[(1.0, 0.0), (0.0, 1.0)]);
                    }
                }
                RoofShape::Dome => {
                    if let Some(centre) = self.apex() {
                        let rings: Vec<(f64, f64)> = (0..=DOME_STEPS)
                            .map(|step| {
                                let angle = FRAC_PI_2 * f64::from(step) / f64::from(DOME_STEPS);
                                (angle.cos(), angle.sin())
                            })
                            .collect();
                        return self.apex_triangles(centre, &rings);
                    }
                }
                RoofShape::Skillion | RoofShape::Gabled | RoofShape::Hipped => {
                    if let Some(slopes) = self.slopes() {
                        return self.sloped_triangles(&slopes, self.top - self.roof_height);
                    }
                }
            }
        }
        self.sloped_triangles(&Slopes::Level, self.top)
    }

    fn slopes(&self) -> Option<Slopes> {
        let long_side = long_side(&self.outer)?;
        let turned = |[x, y]: Point| [-y, x];
        let along = match self.roof_axis {
            RoofAxis::AlongLongSide => long_side,
            RoofAxis::AcrossLongSide => turned(long_side),
            RoofAxis::SlopeBearing(degrees) => {
                let bearing = degrees.to_radians();
                turned([bearing.sin(), bearing.cos()])
            }
        };
        let along = Span::new(&self.outer, along);
        // the slope of a bearing runs clockwise of its ridge
        let across = Span::new(&self.outer, [along.direction[1], -along.direction[0]]);
        if across.half <= 0.0 || along.half <= 0.0 {
            return None;
        }
        if self.roof_shape == RoofShape::Skillion {
            return Some(Slopes::Skillion(across));
        }
        let area = std::iter::once(&self.outer)
            .chain(&self.holes)
            .map(|ring| signed_area(ring))
            .sum::<f64>();
        if area < SMALLEST_RECTANGLE_SHARE * 4.0 * across.half * along.half {
            return None;
        }
        Some(match self.roof_shape {
            RoofShape::Gabled => Slopes::Gabled(across),
            _ if across.half > along.half => Slopes::Hipped {
                across: along,
                along: across,
            },
            _ => Slopes::Hipped { across, along },
        })
    }

    fn sloped_triangles(&self, slopes: &Slopes, eaves: f64) -> Vec<Triangle> {
        let creases = slopes.creases();
        let raised = |point: Point| {
            [
                point[0],
                point[1],
                eaves + slopes.share_of_roof_height(point) * (self.top - eaves),
            ]
        };
        let mut triangles = Vec::new();
        let plan = self.plan_triangles();
        for &triangle in &plan {
            let mut pieces = vec![triangle.to_vec()];
            for crease in &creases {
                pieces = pieces
                    .iter()
                    .flat_map(|piece| [clipped(piece, crease, 1.0), clipped(piece, crease, -1.0)])
                    .filter(|piece| piece.len() >= 3)
                    .collect();
            }
            for piece in pieces {
                for index in 1..piece.len() - 1 {
                    triangles.push(Triangle {
                        corners: [piece[0], piece[index], piece[index + 1]].map(raised),
                        surface: Surface::Roof,
                    });
                }
            }
        }
        for ring in std::iter::once(&self.outer).chain(&self.holes) {
            for (&here, &next) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                let mut stops = vec![0.0, 1.0];
                for crease in &creases {
                    let (from, to) = (crease.side(here), crease.side(next));
                    if from * to < 0.0 {
                        stops.push(from / (from - to));
                    }
                }
                stops.sort_by(f64::total_cmp);
                let at = |share: f64| {
                    raised([
                        here[0] + (next[0] - here[0]) * share,
                        here[1] + (next[1] - here[1]) * share,
                    ])
                };
                for pair in stops.windows(2) {
                    self.push_wall(&mut triangles, at(pair[0]), at(pair[1]));
                }
            }
        }
        self.push_underside(&mut triangles, &plan);
        triangles
    }

    fn push_wall(&self, triangles: &mut Vec<Triangle>, here: Corner, next: Corner) {
        let below = |[x, y, _]: Corner| [x, y, self.floor];
        for corners in [[below(here), below(next), next], [below(here), next, here]] {
            triangles.push(Triangle {
                corners,
                surface: Surface::Wall,
            });
        }
    }

    fn push_underside(&self, triangles: &mut Vec<Triangle>, plan: &[[Point; 3]]) {
        if self.floor <= 0.0 {
            return;
        }
        triangles.extend(plan.iter().map(|&[a, b, c]| Triangle {
            corners: [a, c, b].map(|[x, y]| [x, y, self.floor]),
            surface: Surface::Wall,
        }));
    }

    fn plan_triangles(&self) -> Vec<[Point; 3]> {
        let mut points = self.outer.clone();
        let mut hole_starts = Vec::new();
        for hole in &self.holes {
            hole_starts.push(points.len());
            points.extend(hole);
        }
        let flat: Vec<f64> = points.iter().flatten().copied().collect();
        earcutr::earcut(&flat, &hole_starts, 2)
            .expect("earcut takes finite rings")
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&indices| {
                let [a, b, c] = indices.map(|index| points[index]);
                if signed_area(&[a, b, c]) < 0.0 {
                    [a, c, b]
                } else {
                    [a, b, c]
                }
            })
            .collect()
    }

    fn apex(&self) -> Option<Point> {
        if !self.holes.is_empty() {
            return None;
        }
        let centre = centroid(&self.outer);
        let is_star_shaped = self
            .outer
            .iter()
            .zip(self.outer.iter().cycle().skip(1))
            .all(|(&here, &next)| signed_area(&[centre, here, next]) >= 0.0);
        is_star_shaped.then_some(centre)
    }

    fn apex_triangles(&self, centre: Point, rings: &[(f64, f64)]) -> Vec<Triangle> {
        let eaves = self.top - self.roof_height;
        let at = |[x, y]: Point, (size, rise): (f64, f64)| {
            [
                centre[0] + (x - centre[0]) * size,
                centre[1] + (y - centre[1]) * size,
                eaves + rise * self.roof_height,
            ]
        };
        let mut triangles = Vec::new();
        for (&here, &next) in self.outer.iter().zip(self.outer.iter().cycle().skip(1)) {
            let level = |[x, y]: Point| [x, y, eaves];
            self.push_wall(&mut triangles, level(here), level(next));
            for pair in rings.windows(2) {
                let (low, high) = (pair[0], pair[1]);
                for corners in [
                    [at(here, low), at(next, low), at(next, high)],
                    [at(here, low), at(next, high), at(here, high)],
                ] {
                    triangles.push(Triangle {
                        corners,
                        surface: Surface::Roof,
                    });
                }
            }
        }
        self.push_underside(&mut triangles, &self.plan_triangles());
        triangles
    }
}

fn signed_area(ring: &[Point]) -> f64 {
    let origin = ring[0];
    ring.iter()
        .zip(ring.iter().cycle().skip(1))
        .map(|(here, next)| {
            (here[0] - origin[0]) * (next[1] - origin[1])
                - (next[0] - origin[0]) * (here[1] - origin[1])
        })
        .sum::<f64>()
        * 0.5
}

fn centroid(ring: &[Point]) -> Point {
    let origin = ring[0];
    let area = signed_area(ring);
    let mut weighted = [0.0, 0.0];
    for (here, next) in ring.iter().zip(ring.iter().cycle().skip(1)) {
        let twice_area = (here[0] - origin[0]) * (next[1] - origin[1])
            - (next[0] - origin[0]) * (here[1] - origin[1]);
        for axis in 0..2 {
            weighted[axis] += twice_area * (here[axis] + next[axis] - 2.0 * origin[axis]);
        }
    }
    [
        origin[0] + weighted[0] / (6.0 * area),
        origin[1] + weighted[1] / (6.0 * area),
    ]
}

fn long_side(ring: &[Point]) -> Option<Point> {
    let line: LineString<f64> = ring.iter().copied().collect();
    let rectangle = line.minimum_rotated_rect()?;
    let side = |line: geo::Line<f64>| -> Coord<f64> { line.delta() };
    let longest = rectangle
        .exterior()
        .lines()
        .map(side)
        .max_by(|a, b| a.x.hypot(a.y).total_cmp(&b.x.hypot(b.y)))?;
    let length = longest.x.hypot(longest.y);
    (length > 0.0).then_some([longest.x / length, longest.y / length])
}

fn clipped(convex: &[Point], crease: &Crease, keep: f64) -> Vec<Point> {
    let mut kept = Vec::with_capacity(convex.len() + 1);
    for (&here, &next) in convex.iter().zip(convex.iter().cycle().skip(1)) {
        let (from, to) = (crease.side(here) * keep, crease.side(next) * keep);
        if from >= 0.0 {
            kept.push(here);
        }
        if from * to < 0.0 {
            let share = from / (from - to);
            kept.push([
                here[0] + (next[0] - here[0]) * share,
                here[1] + (next[1] - here[1]) * share,
            ]);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(roof_shape: RoofShape, roof_axis: RoofAxis) -> Volume {
        Volume {
            outer: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 20.0], [0.0, 20.0]],
            holes: Vec::new(),
            floor: 0.0,
            top: 12.0,
            roof_height: 4.0,
            roof_shape,
            roof_axis,
        }
    }

    fn enclosed(triangles: &[Triangle]) -> f64 {
        // the divergence theorem gives the volume of a closed surface whose triangles all face out
        triangles
            .iter()
            .map(|Triangle { corners, .. }| {
                let [a, b, c] = *corners;
                (a[0] * (b[1] * c[2] - b[2] * c[1]) - a[1] * (b[0] * c[2] - b[2] * c[0])
                    + a[2] * (b[0] * c[1] - b[1] * c[0]))
                    / 6.0
            })
            .sum()
    }

    fn roof_height_at(volume: &Volume, point: Point) -> f64 {
        volume
            .triangles()
            .iter()
            .filter(|triangle| triangle.surface == Surface::Roof)
            .find_map(|Triangle { corners, .. }| {
                let [a, b, c] = corners.map(|[x, y, _]| [x, y]);
                let area = signed_area(&[a, b, c]);
                let shares = [
                    signed_area(&[point, b, c]) / area,
                    signed_area(&[a, point, c]) / area,
                    signed_area(&[a, b, point]) / area,
                ];
                (area > 1e-9 && shares.iter().all(|&share| share >= -1e-9)).then(|| {
                    shares
                        .iter()
                        .zip(corners)
                        .map(|(share, corner)| share * corner[2])
                        .sum()
                })
            })
            .unwrap()
    }

    fn assert_near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn each_roof_encloses_its_volume() {
        use RoofAxis::AlongLongSide;
        let walls = 10.0 * 20.0 * 8.0;
        for (shape, roof) in [
            (RoofShape::Flat, 200.0 * 4.0),
            (RoofShape::Skillion, 200.0 * 2.0),
            (RoofShape::Gabled, 200.0 * 2.0),
            // a 10 m long prism between two half pyramids
            (RoofShape::Hipped, 100.0 * 2.0 + 100.0 * 4.0 / 3.0),
            (RoofShape::Pyramidal, 200.0 * 4.0 / 3.0),
        ] {
            assert_near(
                enclosed(&block(shape, AlongLongSide).triangles()),
                walls + roof,
            );
        }
        let dome = enclosed(&block(RoofShape::Dome, AlongLongSide).triangles()) - walls;
        let round = 200.0 * 4.0 * 2.0 / 3.0;
        assert!(dome < round && dome > 0.95 * round, "{dome} of {round}");
    }

    #[test]
    fn a_courtyard_and_a_raised_floor_leave_the_volume_out() {
        let mut volume = block(RoofShape::Flat, RoofAxis::AlongLongSide);
        volume.holes = vec![vec![[4.0, 5.0], [4.0, 15.0], [6.0, 15.0], [6.0, 5.0]]];
        volume.floor = 5.0;
        assert_near(enclosed(&volume.triangles()), 180.0 * 7.0);
    }

    #[test]
    fn the_axis_turns_the_roof() {
        let along = block(RoofShape::Gabled, RoofAxis::AlongLongSide);
        assert_near(roof_height_at(&along, [5.0, 2.0]), 12.0);
        assert_near(roof_height_at(&along, [0.0, 10.0]), 8.0);
        let across = block(RoofShape::Gabled, RoofAxis::AcrossLongSide);
        assert_near(roof_height_at(&across, [1.0, 10.0]), 12.0);
        assert_near(roof_height_at(&across, [5.0, 0.0]), 8.0);
        let falls_east = block(RoofShape::Skillion, RoofAxis::SlopeBearing(90.0));
        assert_near(roof_height_at(&falls_east, [0.0, 10.0]), 12.0);
        assert_near(roof_height_at(&falls_east, [10.0, 10.0]), 8.0);
        let falls_south = block(RoofShape::Skillion, RoofAxis::SlopeBearing(180.0));
        assert_near(roof_height_at(&falls_south, [5.0, 20.0]), 12.0);
        assert_near(roof_height_at(&falls_south, [5.0, 0.0]), 8.0);
    }

    #[test]
    fn an_l_shape_keeps_a_flat_roof() {
        let mut volume = block(RoofShape::Gabled, RoofAxis::AlongLongSide);
        volume.outer = vec![
            [0.0, 0.0],
            [20.0, 0.0],
            [20.0, 5.0],
            [5.0, 5.0],
            [5.0, 20.0],
            [0.0, 20.0],
        ];
        assert_near(enclosed(&volume.triangles()), 175.0 * 12.0);
    }
}
