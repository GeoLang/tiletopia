use super::AcisError;
use super::records::{Fields, Records, Token};
use crate::mesh_section::{cross, dot, scale, sub, unit};
use std::f64::consts::{FRAC_PI_2, TAU};

const MAX_DEGREE: usize = 25;
const SCAN_STEPS: usize = 24;
const SURFACE_SCAN_STEPS: usize = 16;
const NEWTON_STEPS: usize = 30;

const SAME_POINT_PER_SPLINE_SIZE: f64 = 1e-7;

pub(super) struct Knots {
    degree: usize,
    values: Vec<f64>,
}

impl Knots {
    fn read(fields: &mut Fields, degree: usize, distinct: usize) -> Result<Self, AcisError> {
        if degree == 0 || degree > MAX_DEGREE || distinct < 2 {
            return Err(AcisError::Malformed(format!(
                "record {} has a spline of degree {degree} with {distinct} knots",
                fields.record
            )));
        }
        let mut values: Vec<f64> = Vec::new();
        for number in 0..distinct {
            let knot = fields.number()?;
            let mut repeats = fields.count()?;
            // sat stores the end knots one repeat short
            if number == 0 || number + 1 == distinct {
                repeats = degree + 1;
            }
            if repeats > degree + 1 || values.last().is_some_and(|&last| last >= knot) {
                return Err(AcisError::Malformed(format!(
                    "record {} has a knot out of order",
                    fields.record
                )));
            }
            values.extend(std::iter::repeat_n(knot, repeats));
        }
        Ok(Self { degree, values })
    }

    fn poles(&self) -> usize {
        self.values.len() - self.degree - 1
    }

    pub fn domain(&self) -> [f64; 2] {
        [self.values[0], self.values[self.values.len() - 1]]
    }

    pub fn distinct(&self) -> impl Iterator<Item = f64> {
        self.values
            .chunk_by(|first, second| first == second)
            .map(|repeats| repeats[0])
    }

    fn span(&self, parameter: f64) -> usize {
        let last = self.poles() - 1;
        self.values
            .partition_point(|&knot| knot <= parameter)
            .clamp(self.degree + 1, last + 1)
            - 1
    }

    fn basis(&self, span: usize, parameter: f64) -> ([f64; MAX_DEGREE + 1], [f64; MAX_DEGREE + 1]) {
        let mut weights = [0.0; MAX_DEGREE + 1];
        let mut lower_weights = [0.0; MAX_DEGREE + 1];
        weights[0] = 1.0;
        for degree in 1..=self.degree {
            if degree == self.degree {
                lower_weights = weights;
            }
            let mut carried = 0.0;
            for (pole, weight) in weights.iter_mut().enumerate().take(degree) {
                let right = self.values[span + pole + 1];
                let left = self.values[span + 1 + pole - degree];
                let share = *weight / (right - left);
                *weight = carried + (right - parameter) * share;
                carried = (parameter - left) * share;
            }
            weights[degree] = carried;
        }
        let mut slopes = [0.0; MAX_DEGREE + 1];
        for pole in 0..self.degree {
            let right = self.values[span + pole + 1];
            let left = self.values[span + 1 + pole - self.degree];
            let share = self.degree as f64 * lower_weights[pole] / (right - left);
            slopes[pole] -= share;
            slopes[pole + 1] += share;
        }
        (weights, slopes)
    }

    fn wrapped(&self, parameter: f64, is_closed: bool) -> f64 {
        let [low, high] = self.domain();
        if is_closed && !(low..=high).contains(&parameter) {
            low + (parameter - low).rem_euclid(high - low)
        } else {
            parameter.clamp(low, high)
        }
    }
}

fn read_poles(
    fields: &mut Fields,
    count: usize,
    is_rational: bool,
) -> Result<Vec<[f64; 4]>, AcisError> {
    let numbers = if is_rational { 4 } else { 3 };
    if count > (fields.tokens.len() - fields.position) / numbers {
        return Err(AcisError::Malformed(format!(
            "record {} ends inside the poles of a spline",
            fields.record
        )));
    }
    (0..count)
        .map(|_| {
            let [x, y, z] = fields.vector()?;
            let weight = if is_rational { fields.number()? } else { 1.0 };
            if weight <= 0.0 {
                return Err(AcisError::Malformed(format!(
                    "record {} has a pole of weight {weight}",
                    fields.record
                )));
            }
            Ok(weighted([x, y, z], weight))
        })
        .collect()
}

fn closed_word(fields: &mut Fields) -> Result<(), AcisError> {
    match fields.peek() {
        Some(Token::Number(_) | Token::Word(_)) => {
            fields.position += 1;
            Ok(())
        }
        _ => fields.number().map(|_| ()),
    }
}

fn is_spline_word(token: Option<Token>) -> Option<bool> {
    match token {
        Some(Token::Word("nubs")) => Some(false),
        Some(Token::Word("nurbs")) => Some(true),
        _ => None,
    }
}

fn euclidean(pole: [f64; 4]) -> [f64; 3] {
    [pole[0], pole[1], pole[2]].map(|component| component / pole[3])
}

fn weighted(at: [f64; 3], weight: f64) -> [f64; 4] {
    [at[0] * weight, at[1] * weight, at[2] * weight, weight]
}

fn size_of(poles: &[[f64; 4]]) -> f64 {
    let first = euclidean(poles[0]);
    poles
        .iter()
        .map(|&pole| {
            let offset = sub(euclidean(pole), first);
            dot(offset, offset)
        })
        .fold(0.0, f64::max)
        .sqrt()
}

fn distance(first: [f64; 3], second: [f64; 3]) -> f64 {
    let offset = sub(first, second);
    dot(offset, offset).sqrt()
}

fn divided(numerator: [f64; 4], slope: [f64; 4], point: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| (slope[axis] - slope[3] * point[axis]) / numerator[3])
}

pub(super) struct SplineCurve {
    pub knots: Knots,
    poles: Vec<[f64; 4]>,
    pub is_closed: bool,
}

impl SplineCurve {
    fn read(fields: &mut Fields, is_rational: bool) -> Result<Self, AcisError> {
        let degree = fields.count()?;
        closed_word(fields)?;
        let distinct = fields.count()?;
        let knots = Knots::read(fields, degree, distinct)?;
        let poles = read_poles(fields, knots.poles(), is_rational)?;
        let is_closed = distance(euclidean(poles[0]), euclidean(poles[poles.len() - 1]))
            <= SAME_POINT_PER_SPLINE_SIZE * size_of(&poles);
        Ok(Self {
            knots,
            poles,
            is_closed,
        })
    }

    pub fn point_and_slope(&self, parameter: f64) -> ([f64; 3], [f64; 3]) {
        let parameter = self.knots.wrapped(parameter, self.is_closed);
        let span = self.knots.span(parameter);
        let (weights, slopes) = self.knots.basis(span, parameter);
        let mut point = [0.0; 4];
        let mut slope = [0.0; 4];
        for number in 0..=self.knots.degree {
            let pole = self.poles[span - self.knots.degree + number];
            for axis in 0..4 {
                point[axis] += weights[number] * pole[axis];
                slope[axis] += slopes[number] * pole[axis];
            }
        }
        let at = euclidean(point);
        (at, divided(point, slope, at))
    }

    pub fn point(&self, parameter: f64) -> [f64; 3] {
        self.point_and_slope(parameter).0
    }

    fn reversed(mut self) -> Self {
        self.poles.reverse();
        self.knots.values = self.knots.values.iter().rev().map(|knot| -knot).collect();
        self
    }

    fn line(from: [f64; 3], to: [f64; 3]) -> Self {
        Self {
            knots: Knots {
                degree: 1,
                values: vec![0.0, 0.0, 1.0, 1.0],
            },
            poles: vec![weighted(from, 1.0), weighted(to, 1.0)],
            is_closed: false,
        }
    }

    fn arc(center: [f64; 3], axes: [[f64; 3]; 2], [start, end]: [f64; 2]) -> Self {
        let sweep = (end - start).clamp(-TAU, TAU);
        let pieces = (sweep.abs() / FRAC_PI_2 - 1e-9).ceil().max(1.0) as usize;
        let half = sweep / pieces as f64 / 2.0;
        let mut poles = Vec::new();
        for number in 0..=2 * pieces {
            let (sin, cos) = (start + half * number as f64).sin_cos();
            let is_between = number % 2 == 1;
            let reach = if is_between { 1.0 / half.cos() } else { 1.0 };
            let at = std::array::from_fn(|axis| {
                center[axis] + reach * (axes[0][axis] * cos + axes[1][axis] * sin)
            });
            poles.push(weighted(at, 1.0 / reach));
        }
        let mut values = vec![0.0];
        for piece in 0..=pieces {
            values.extend([piece as f64; 2]);
        }
        values.push(pieces as f64);
        let is_closed = sweep.abs() > TAU - 1e-9;
        Self {
            knots: Knots { degree: 2, values },
            poles,
            is_closed,
        }
    }

    pub fn nearest_parameter(&self, target: [f64; 3]) -> f64 {
        let [low, high] = self.knots.domain();
        let steps = SCAN_STEPS * self.knots.distinct().count();
        let parameter_at = |step: usize| low + (high - low) * step as f64 / steps as f64;
        let start = (0..=steps)
            .map(|step| (distance(self.point(parameter_at(step)), target), step))
            .min_by(|first, second| first.0.total_cmp(&second.0))
            .map_or(low, |(_, step)| parameter_at(step));
        let mut best = (distance(self.point(start), target), start);
        let mut parameter = start;
        for _ in 0..NEWTON_STEPS {
            let (point, slope) = self.point_and_slope(parameter);
            let squared = dot(slope, slope);
            if squared == 0.0 {
                break;
            }
            let step = dot(sub(target, point), slope) / squared;
            parameter = (parameter + step).clamp(low, high);
            let reached = distance(self.point(parameter), target);
            if reached < best.0 {
                best = (reached, parameter);
            }
            if step.abs() <= 1e-14 * (high - low) {
                break;
            }
        }
        best.1
    }
}

pub(super) struct SplineSurface {
    pub knots: [Knots; 2],
    // acis stores a row of constant v after the other
    poles: Vec<[f64; 4]>,
    pub is_closed: [bool; 2],
    pub is_point_at_v_end: [bool; 2],
    pub is_transposed: bool,
    pub mean_speeds: [f64; 2],
    pub scan: Vec<([f64; 2], [f64; 3])>,
}

pub(super) struct SurfacePoint {
    pub point: [f64; 3],
    pub slopes: [[f64; 3]; 2],
}

impl SplineSurface {
    fn read(fields: &mut Fields, is_rational: bool) -> Result<Self, AcisError> {
        let degrees = [fields.count()?, fields.count()?];
        // rational surfaces name their rational directions before the four closure and singularity words
        if let Some(Token::Word("both" | "u" | "v")) = fields.peek() {
            fields.position += 1;
        }
        for _ in 0..4 {
            closed_word(fields)?;
        }
        let distinct = [fields.count()?, fields.count()?];
        let knots = [
            Knots::read(fields, degrees[0], distinct[0])?,
            Knots::read(fields, degrees[1], distinct[1])?,
        ];
        let count = knots[0].poles().saturating_mul(knots[1].poles());
        let poles = read_poles(fields, count, is_rational)?;
        Ok(Self::with_pole_ends_in_v(knots, poles))
    }

    fn with_pole_ends_in_v(knots: [Knots; 2], poles: Vec<[f64; 4]>) -> Self {
        let same = SAME_POINT_PER_SPLINE_SIZE * size_of(&poles);
        let [u_count, v_count] = [knots[0].poles(), knots[1].poles()];
        let pole = |u: usize, v: usize| euclidean(poles[v * u_count + u]);
        let is_closed = [
            (0..v_count).all(|v| distance(pole(0, v), pole(u_count - 1, v)) <= same),
            (0..u_count).all(|u| distance(pole(u, 0), pole(u, v_count - 1)) <= same),
        ];
        let point_at_u = [0, u_count - 1]
            .map(|u| (1..v_count).all(|v| distance(pole(u, 0), pole(u, v)) <= same));
        let point_at_v = [0, v_count - 1]
            .map(|v| (1..u_count).all(|u| distance(pole(0, v), pole(u, v)) <= same));
        let is_transposed = !point_at_v.contains(&true)
            && (point_at_u.contains(&true) || (is_closed[1] && !is_closed[0]));
        let mut surface = Self {
            knots,
            poles,
            is_closed,
            is_point_at_v_end: point_at_v,
            is_transposed,
            mean_speeds: [1.0; 2],
            scan: Vec::new(),
        };
        if is_transposed {
            surface.poles = (0..u_count)
                .flat_map(|u| (0..v_count).map(move |v| v * u_count + u))
                .map(|index| surface.poles[index])
                .collect();
            surface.knots.swap(0, 1);
            surface.is_closed.swap(0, 1);
            surface.is_point_at_v_end = point_at_u;
        }
        surface.scan();
        surface
    }

    fn scan(&mut self) {
        let mut lengths = [0.0_f64; 2];
        let domains = [self.knots[0].domain(), self.knots[1].domain()];
        for v_step in 0..=SURFACE_SCAN_STEPS {
            for u_step in 0..=SURFACE_SCAN_STEPS {
                let uv = [(0, u_step), (1, v_step)].map(|(axis, step): (usize, usize)| {
                    let share = step as f64 / SURFACE_SCAN_STEPS as f64;
                    domains[axis][0] + (domains[axis][1] - domains[axis][0]) * share
                });
                let at = self.at(uv);
                for (length, slope) in lengths.iter_mut().zip(at.slopes) {
                    *length += dot(slope, slope).sqrt();
                }
                self.scan.push((uv, at.point));
            }
        }
        for (speed, length) in self.mean_speeds.iter_mut().zip(lengths) {
            if length > 0.0 {
                *speed = length / self.scan.len() as f64;
            }
        }
    }

    pub fn at(&self, uv: [f64; 2]) -> SurfacePoint {
        let u = self.knots[0].wrapped(uv[0], self.is_closed[0]);
        let v = self.knots[1].wrapped(uv[1], self.is_closed[1]);
        let spans = [self.knots[0].span(u), self.knots[1].span(v)];
        let (u_weights, u_slopes) = self.knots[0].basis(spans[0], u);
        let (v_weights, v_slopes) = self.knots[1].basis(spans[1], v);
        let u_count = self.knots[0].poles();
        let [u_degree, v_degree] = [self.knots[0].degree, self.knots[1].degree];
        let mut point = [0.0; 4];
        let mut slopes = [[0.0; 4]; 2];
        for row in 0..=v_degree {
            let mut row_point = [0.0; 4];
            let mut row_slope = [0.0; 4];
            let first = (spans[1] - v_degree + row) * u_count + spans[0] - u_degree;
            for column in 0..=u_degree {
                let pole = self.poles[first + column];
                for axis in 0..4 {
                    row_point[axis] += u_weights[column] * pole[axis];
                    row_slope[axis] += u_slopes[column] * pole[axis];
                }
            }
            for axis in 0..4 {
                point[axis] += v_weights[row] * row_point[axis];
                slopes[0][axis] += v_weights[row] * row_slope[axis];
                slopes[1][axis] += v_slopes[row] * row_point[axis];
            }
        }
        let at = euclidean(point);
        SurfacePoint {
            point: at,
            slopes: slopes.map(|slope| divided(point, slope, at)),
        }
    }
}

pub(super) struct SubtypeScopes(Vec<(usize, usize)>);

impl SubtypeScopes {
    pub fn read(records: &Records) -> Result<Self, AcisError> {
        // acis numbers named subtype scopes in the order they open, nested ones included
        let mut scopes = Vec::new();
        for index in 0..records.len() {
            let tokens = records.tokens(index)?;
            for (position, pair) in tokens.windows(2).enumerate() {
                if pair[0] == Token::Open && matches!(pair[1], Token::Word(name) if name != "ref") {
                    scopes.push((index, position));
                }
            }
        }
        Ok(Self(scopes))
    }

    fn enter<'a>(
        &self,
        records: &Records<'a>,
        fields: Fields<'a>,
    ) -> Result<Fields<'a>, AcisError> {
        let mut fields = fields;
        fields.open()?;
        let number = match fields.peek() {
            Some(Token::Word("ref")) => {
                fields.position += 1;
                fields.number()?
            }
            Some(Token::Number(number)) => number,
            _ => return Ok(fields),
        };
        let &(record, position) = self
            .0
            .get(number as usize)
            .filter(|scope| scope.0 <= fields.record)
            .ok_or_else(|| {
                AcisError::Malformed(format!(
                    "record {} names subtype {number}, which is not defined",
                    fields.record
                ))
            })?;
        Ok(Fields {
            tokens: records.tokens(record)?,
            position: position + 1,
            record,
            name: records.name(record)?,
        })
    }

    pub fn curve(&self, records: &Records, fields: Fields) -> Result<SplineCurve, AcisError> {
        let mut fields = self.enter(records, fields)?;
        let kind = scope_name(&fields);
        fields.position += 1;
        // shapemanager writes a release number and a form here, and `full` is a stored spline
        fields.skip_numbers();
        if fields.peek() == Some(Token::Word("full")) {
            fields.position += 1;
        }
        let Some(is_rational) = is_spline_word(fields.peek()) else {
            return Err(AcisError::Unsupported(format!(
                "a {kind} curve stored without a spline"
            )));
        };
        fields.position += 1;
        SplineCurve::read(&mut fields, is_rational)
    }

    pub fn surface(&self, records: &Records, fields: Fields) -> Result<SplineSurface, AcisError> {
        let mut fields = self.enter(records, fields)?;
        let kind = scope_name(&fields);
        let after_name = fields.position + 1;
        // acis writes the splines a surface was built from before the surface's own
        let mut depth = 0_usize;
        let mut starts = Vec::new();
        for (position, &token) in fields.tokens.iter().enumerate().skip(fields.position) {
            match token {
                Token::Open => depth += 1,
                Token::Close if depth == 0 => break,
                Token::Close => depth -= 1,
                token if depth == 0 => {
                    starts.extend(is_spline_word(Some(token)).map(|rational| (position, rational)));
                }
                _ => {}
            }
        }
        for (position, is_rational) in starts.into_iter().rev() {
            fields.position = position + 1;
            if let Ok(surface) = SplineSurface::read(&mut fields, is_rational) {
                return Ok(surface);
            }
        }
        fields.position = after_name;
        fields.skip_numbers();
        match kind {
            "sumsur" | "sum_spl_sur" => self.sum(records, &mut fields),
            "rotsur" | "rot_spl_sur" => self.rotation(records, &mut fields),
            _ => Err(AcisError::Unsupported(format!(
                "a {kind} surface stored without a spline"
            ))),
        }
    }
}

impl SubtypeScopes {
    fn sum(&self, records: &Records, fields: &mut Fields) -> Result<SplineSurface, AcisError> {
        let curves = [
            self.inner_curve(records, fields)?,
            self.inner_curve(records, fields)?,
        ];
        let common = fields.vector()?;
        let [u_range, v_range] = construction_ranges(fields)?;
        let [u_curve, v_curve] = curves;
        let u_curve = u_curve.over(u_range);
        let v_curve = v_curve.over(v_range);
        let poles = v_curve
            .poles
            .iter()
            .flat_map(|&across| {
                u_curve.poles.iter().map(move |&along| {
                    let [first, second] = [euclidean(along), euclidean(across)];
                    weighted(
                        std::array::from_fn(|axis| first[axis] + second[axis] - common[axis]),
                        along[3] * across[3],
                    )
                })
            })
            .collect();
        Ok(SplineSurface::with_pole_ends_in_v(
            [u_curve.knots, v_curve.knots],
            poles,
        ))
    }

    fn rotation(&self, records: &Records, fields: &mut Fields) -> Result<SplineSurface, AcisError> {
        let profile = self.inner_curve(records, fields)?;
        let origin = fields.vector()?;
        let axis = unit(fields.vector()?).ok_or_else(|| {
            AcisError::Malformed(format!("record {} turns round a zero axis", fields.record))
        })?;
        let [profile_range, angles] = construction_ranges(fields)?;
        let angles = angles.unwrap_or([0.0, TAU]);
        let profile = profile.over(profile_range);
        let turned: Vec<(SplineCurve, f64)> = profile
            .poles
            .iter()
            .map(|&pole| {
                let offset = sub(euclidean(pole), origin);
                let height = dot(offset, axis);
                let radial = sub(offset, scale(axis, height));
                let center = std::array::from_fn(|number| origin[number] + axis[number] * height);
                let arc = SplineCurve::arc(center, [radial, cross(axis, radial)], angles);
                (arc, pole[3])
            })
            .collect();
        let rows = turned.first().map_or(0, |(arc, _)| arc.poles.len());
        let poles = (0..rows)
            .flat_map(|row| {
                turned
                    .iter()
                    .map(move |(arc, weight)| arc.poles[row].map(|component| component * weight))
            })
            .collect();
        let knots = SplineCurve::arc(origin, [axis, axis], angles).knots;
        Ok(SplineSurface::with_pole_ends_in_v(
            [profile.knots, knots],
            poles,
        ))
    }

    fn inner_curve(&self, records: &Records, fields: &mut Fields) -> Result<InnerCurve, AcisError> {
        let kind = fields.word()?;
        let shape = match kind {
            "straight" => InnerShape::Line {
                origin: fields.vector()?,
                direction: fields.vector()?,
            },
            "ellipse" => {
                let center = fields.vector()?;
                let normal = fields.vector()?;
                let major = fields.vector()?;
                let ratio = fields.number()?;
                let normal = unit(normal).ok_or_else(|| {
                    AcisError::Malformed(format!("record {} has a flat ellipse", fields.record))
                })?;
                InnerShape::Ellipse {
                    center,
                    axes: [major, scale(cross(normal, major), ratio)],
                }
            }
            "intcurve" => {
                let is_reversed = fields.sense("reversed", "forward")?;
                let inside = Fields {
                    tokens: fields.tokens.clone(),
                    ..*fields
                };
                let spline = self.curve(records, inside)?;
                fields.open()?;
                fields.leave_scope()?;
                InnerShape::Spline(if is_reversed {
                    spline.reversed()
                } else {
                    spline
                })
            }
            other => {
                return Err(AcisError::Unsupported(format!(
                    "a surface built from a {other} curve"
                )));
            }
        };
        let range = both(fields.bound()?, fields.bound()?);
        Ok(InnerCurve { shape, range })
    }
}

fn both(low: Option<f64>, high: Option<f64>) -> Option<[f64; 2]> {
    low.zip(high).map(|(low, high)| [low, high])
}

fn construction_ranges(fields: &mut Fields) -> Result<[Option<[f64; 2]>; 2], AcisError> {
    if let Some(Token::Word(_)) = fields.peek() {
        fields.position += 1;
    } else {
        fields.number()?;
    }
    Ok([
        both(fields.bound()?, fields.bound()?),
        both(fields.bound()?, fields.bound()?),
    ])
}

enum InnerShape {
    Line {
        origin: [f64; 3],
        direction: [f64; 3],
    },
    Ellipse {
        center: [f64; 3],
        axes: [[f64; 3]; 2],
    },
    Spline(SplineCurve),
}

struct InnerCurve {
    shape: InnerShape,
    range: Option<[f64; 2]>,
}

impl InnerCurve {
    fn over(self, range: Option<[f64; 2]>) -> SplineCurve {
        let range = range.or(self.range);
        match self.shape {
            InnerShape::Line { origin, direction } => {
                let at = |parameter: f64| {
                    std::array::from_fn(|axis| origin[axis] + direction[axis] * parameter)
                };
                let [start, end] = range.unwrap_or([0.0, 1.0]);
                SplineCurve::line(at(start), at(end))
            }
            InnerShape::Ellipse { center, axes } => {
                SplineCurve::arc(center, axes, range.unwrap_or([0.0, TAU]))
            }
            InnerShape::Spline(spline) => spline,
        }
    }
}

fn scope_name<'a>(fields: &Fields<'a>) -> &'a str {
    match fields.peek() {
        Some(Token::Word(name)) => name,
        _ => "spline",
    }
}
