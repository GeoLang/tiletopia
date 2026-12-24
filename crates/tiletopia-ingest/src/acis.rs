mod curve;
mod face;
mod records;
mod spline;
mod surface;

use self::curve::{Curve, EdgeSpan, Fineness, points_between};
use self::face::{FaceError, FaceLimits, triangulate};
pub(crate) use self::records::decipher;
use self::records::{Fields, Records, Token, is_binary};
use self::spline::SubtypeScopes;
use self::surface::{Chart, Surface};
use crate::fbx_reader::Affine;
use crate::mesh_section::sub;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use thiserror::Error;

const DEVIATION_PER_DIAGONAL: f64 = 1.0 / 2000.0;
const MOST_HALVINGS: u32 = 6;
const MOST_VERTICES_PER_FACE: usize = 100_000;

#[derive(Debug, Clone, Error)]
pub enum AcisError {
    #[error("{0}")]
    Unsupported(String),
    #[error("damaged ACIS data: {0}")]
    Malformed(String),
    #[error("its faces need more than the {0} vertices that fit in memory")]
    TooLarge(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FaceColor {
    Rgb([u8; 3]),
    AutocadIndex(u8),
}

#[derive(Debug, Default)]
pub struct AcisFace {
    pub color: Option<FaceColor>,
    pub positions: Vec<[f64; 3]>,
    pub normals: Vec<[f64; 3]>,
    pub triangles: Vec<[u32; 3]>,
}

impl AcisFace {
    pub(crate) fn append(&mut self, other: Self) {
        let first = self.positions.len() as u32;
        self.positions.extend(other.positions);
        self.normals.extend(other.normals);
        self.triangles.extend(
            other
                .triangles
                .into_iter()
                .map(|triangle| triangle.map(|corner| first + corner)),
        );
    }

    fn place(&mut self, transform: &Affine) {
        for position in &mut self.positions {
            *position = transform.apply(*position);
        }
        for normal in &mut self.normals {
            *normal = transform.apply_normal(*normal);
        }
        if transform.is_mirroring() {
            for triangle in &mut self.triangles {
                triangle.swap(1, 2);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct AcisMesh {
    pub faces: Vec<AcisFace>,
    pub missing_faces: Vec<String>,
}

pub struct VertexBudget {
    most: usize,
    used: AtomicUsize,
}

impl VertexBudget {
    pub fn new(most: usize) -> Self {
        Self {
            most,
            used: AtomicUsize::new(0),
        }
    }

    fn left(&self) -> usize {
        self.most.saturating_sub(self.used.load(Ordering::Relaxed))
    }

    fn spend(&self, vertices: usize) {
        self.used.fetch_add(vertices, Ordering::Relaxed);
    }
}

pub fn tessellate(data: &[u8], budget: &VertexBudget) -> Result<AcisMesh, AcisError> {
    let deciphered;
    let first = data.iter().find(|byte| !byte.is_ascii_whitespace());
    let data = if is_binary(data) || first.is_some_and(u8::is_ascii_digit) {
        data
    } else {
        deciphered = decipher(data);
        &deciphered
    };
    let records = Records::read(data, budget.left())?;
    let scopes = SubtypeScopes::read(&records)?;
    let bodies: Vec<usize> = records.indexes_of("body").collect();
    if bodies.is_empty() {
        return Err(AcisError::Malformed("it has no body".to_string()));
    }
    let mut mesh = AcisMesh::default();
    let mut chain = Chain::new();
    for body in bodies {
        let body = Body::read(&records, body, &mut chain)?;
        body.tessellate(&records, &scopes, budget, &mut mesh)?;
    }
    if mesh.faces.is_empty() && mesh.missing_faces.is_empty() {
        return Err(AcisError::Unsupported("a body without faces".to_string()));
    }
    Ok(mesh)
}

struct EdgeUse {
    edge: usize,
    is_reversed: bool,
}

struct Face {
    record: usize,
    surface: Option<usize>,
    is_reversed: bool,
    color: Option<FaceColor>,
    loops: Result<Vec<Vec<EdgeUse>>, AcisError>,
}

struct Edge {
    curve: Curve,
    span: EdgeSpan,
}

struct Body {
    faces: Vec<Face>,
    transform: Option<Affine>,
}

struct Chain {
    seen: HashSet<usize>,
}

impl Chain {
    fn new() -> Self {
        Self {
            seen: HashSet::new(),
        }
    }

    fn enter(&mut self, record: usize) -> Result<(), AcisError> {
        if self.seen.insert(record) {
            Ok(())
        } else {
            Err(AcisError::Malformed(format!(
                "record {record} is used twice"
            )))
        }
    }
}

fn is_later_acis(records: &Records, first_format: i64) -> bool {
    records.format >= first_format && !records.is_shapemanager()
}

impl Body {
    fn read(records: &Records, body: usize, chain: &mut Chain) -> Result<Self, AcisError> {
        let mut fields = records.fields(body, "body")?;
        if is_later_acis(records, 2700) {
            fields.number()?;
        }
        let mut lump = fields.reference()?;
        fields.reference()?;
        let transform = fields
            .reference()?
            .map(|index| read_transform(records, index))
            .transpose()?;
        let mut faces = Vec::new();
        while let Some(index) = lump {
            chain.enter(index)?;
            let mut fields = records.fields(index, "lump")?;
            lump = fields.reference()?;
            let mut shell = fields.reference()?;
            while let Some(index) = shell {
                chain.enter(index)?;
                let mut fields = records.fields(index, "shell")?;
                shell = fields.reference()?;
                let subshell = fields.reference()?;
                let face = fields.reference()?;
                read_faces(records, face, chain, &mut faces)?;
                read_subshells(records, subshell, chain, &mut faces)?;
            }
        }
        Ok(Self { faces, transform })
    }

    fn size(
        &self,
        edges: &HashMap<usize, Result<Edge, AcisError>>,
        surfaces: &[Result<Surface, AcisError>],
    ) -> f64 {
        let edges = || edges.values().flatten();
        let rough_size = diagonal(
            edges()
                .flat_map(|edge| edge.span.ends.into_iter().chain(edge.curve.extremes()))
                .chain(surfaces.iter().flatten().flat_map(Surface::extremes)),
        );
        let points_on_edges = edges().flat_map(|edge| {
            points_between(&edge.curve, &edge.span, rough_size, Fineness::BY_TURN)
                .unwrap_or_default()
                .into_iter()
                .chain(edge.span.ends)
        });
        // whole spheres and tori have no edges, and the circle of a short arc can be far larger than the solid
        let whole_surfaces = self
            .faces
            .iter()
            .zip(surfaces)
            .filter(|(face, _)| face.loops.iter().flatten().flatten().next().is_none())
            .flat_map(|(_, surface)| surface.iter().flat_map(Surface::extremes));
        diagonal(points_on_edges.chain(whole_surfaces))
    }

    fn tessellate(
        &self,
        records: &Records,
        scopes: &SubtypeScopes,
        budget: &VertexBudget,
        mesh: &mut AcisMesh,
    ) -> Result<(), AcisError> {
        let mut edges: HashMap<usize, Result<Edge, AcisError>> = HashMap::new();
        for face in &self.faces {
            for edge_use in face.loops.iter().flatten().flatten() {
                edges
                    .entry(edge_use.edge)
                    .or_insert_with(|| read_edge(records, scopes, edge_use.edge));
            }
        }
        let surfaces: Vec<Result<Surface, AcisError>> = self
            .faces
            .iter()
            .map(|face| Surface::read(records, scopes, face.surface))
            .collect();
        let model_size = self.size(&edges, &surfaces);
        let fineness = Fineness {
            deviation: model_size * DEVIATION_PER_DIAGONAL,
            ..Fineness::BY_TURN
        };

        let mut waiting: Vec<(&Face, Result<Chart, AcisError>)> = self
            .faces
            .iter()
            .zip(surfaces)
            .map(|(face, surface)| {
                (
                    face,
                    surface.map(|surface| Chart::new(surface, face.is_reversed)),
                )
            })
            .collect();
        let mut halvings: HashMap<usize, u32> = HashMap::new();
        let mut finished: HashMap<usize, Result<AcisFace, AcisError>> = HashMap::new();
        for attempt in 0..=MOST_HALVINGS {
            let edge_points = AtomicUsize::new(0);
            let points: HashMap<usize, Result<Vec<[f64; 3]>, AcisError>> = edges
                .par_iter()
                .map(|(&index, edge)| {
                    let fineness = fineness.halved(halvings.get(&index).copied().unwrap_or(0));
                    let points = edge.as_ref().map_err(AcisError::clone).and_then(|edge| {
                        if edge_points.load(Ordering::Relaxed) > budget.left() {
                            return Err(AcisError::TooLarge(budget.most));
                        }
                        let points = points_between(&edge.curve, &edge.span, model_size, fineness)?;
                        edge_points.fetch_add(points.len(), Ordering::Relaxed);
                        Ok(points)
                    });
                    (index, points)
                })
                .collect();
            let results: Vec<Result<AcisFace, FaceError>> = waiting
                .par_iter_mut()
                .map(|(face, chart)| {
                    let limits = FaceLimits {
                        fineness,
                        model_size,
                        max_points: budget.left().min(MOST_VERTICES_PER_FACE),
                    };
                    let chart = chart.as_mut().map_err(|error| error.clone())?;
                    let loops = loop_points(face, &edges, &points, limits.max_points)?;
                    let mut done = triangulate(chart, &loops, &limits)?;
                    done.color = face.color;
                    budget.spend(done.positions.len());
                    Ok(done)
                })
                .collect();
            let mut crossing = HashSet::new();
            for ((face, _), result) in waiting.iter().zip(results) {
                let result = match result {
                    Ok(done) => Ok(done),
                    Err(FaceError::TooManyPoints) if budget.left() < MOST_VERTICES_PER_FACE => {
                        return Err(AcisError::TooLarge(budget.most));
                    }
                    Err(FaceError::TooManyPoints) => Err(AcisError::Unsupported(format!(
                        "it needs more than {MOST_VERTICES_PER_FACE} vertices"
                    ))),
                    Err(FaceError::Acis(AcisError::TooLarge(most))) => {
                        return Err(AcisError::TooLarge(most));
                    }
                    Err(FaceError::Acis(error)) => Err(error),
                    Err(FaceError::Unbounded) => Err(AcisError::Malformed(
                        "its edges do not bound its surface".to_string(),
                    )),
                    Err(FaceError::CrossingBoundaries) => {
                        crossing.extend(
                            face.loops
                                .iter()
                                .flatten()
                                .flatten()
                                .map(|edge_use| edge_use.edge),
                        );
                        Err(AcisError::Malformed("its boundaries cross".to_string()))
                    }
                };
                finished.insert(face.record, result);
            }
            if crossing.is_empty() || attempt == MOST_HALVINGS {
                break;
            }
            for &edge in &crossing {
                *halvings.entry(edge).or_default() += 1;
            }
            waiting.retain(|(face, _)| {
                face.loops
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|edge_use| crossing.contains(&edge_use.edge))
            });
        }

        for face in &self.faces {
            match finished.remove(&face.record) {
                Some(Ok(mut done)) => {
                    if let Some(transform) = &self.transform {
                        done.place(transform);
                    }
                    mesh.faces.push(done);
                }
                Some(Err(error)) => mesh
                    .missing_faces
                    .push(format!("face {}: {error}", face.record)),
                None => {}
            }
        }
        Ok(())
    }
}

fn diagonal(points: impl Iterator<Item = [f64; 3]>) -> f64 {
    let mut low = [f64::INFINITY; 3];
    let mut high = [f64::NEG_INFINITY; 3];
    for point in points {
        for axis in 0..3 {
            low[axis] = low[axis].min(point[axis]);
            high[axis] = high[axis].max(point[axis]);
        }
    }
    if low[0] > high[0] {
        return 0.0;
    }
    let size = sub(high, low);
    size[0].hypot(size[1]).hypot(size[2])
}

fn read_transform(records: &Records, index: usize) -> Result<Affine, AcisError> {
    let mut fields = records.fields(index, "transform")?;
    let mut numbers = [0.0; 13];
    // sab can have the whole transform as one string
    if let Some(Token::Word(text)) = fields.peek() {
        let mut words = text.split_ascii_whitespace();
        for number in &mut numbers {
            *number = words
                .next()
                .and_then(|word| word.parse().ok())
                .filter(|value: &f64| value.is_finite())
                .ok_or_else(|| {
                    AcisError::Malformed(format!("transform {index} is not 13 numbers"))
                })?;
        }
    } else {
        for number in &mut numbers {
            *number = fields.number()?;
        }
    }
    let scale = numbers[12];
    // acis multiplies a row vector by the matrix, so its rows are the columns here
    Ok(Affine {
        linear: [0, 1, 2].map(|row| [0, 1, 2].map(|column| numbers[column * 3 + row] * scale)),
        translation: [numbers[9], numbers[10], numbers[11]],
    })
}

fn read_subshells(
    records: &Records,
    first: Option<usize>,
    chain: &mut Chain,
    faces: &mut Vec<Face>,
) -> Result<(), AcisError> {
    let mut waiting = Vec::from_iter(first);
    while let Some(index) = waiting.pop() {
        chain.enter(index)?;
        let mut fields = records.fields(index, "subshell")?;
        fields.reference()?;
        waiting.extend(fields.reference()?);
        waiting.extend(fields.reference()?);
        let face = fields.reference()?;
        read_faces(records, face, chain, faces)?;
    }
    Ok(())
}

fn read_faces(
    records: &Records,
    first: Option<usize>,
    chain: &mut Chain,
    faces: &mut Vec<Face>,
) -> Result<(), AcisError> {
    let mut next = first;
    while let Some(record) = next {
        chain.enter(record)?;
        let mut fields = records.fields(record, "face")?;
        let color = face_color(records, &fields)?;
        next = fields.reference()?;
        let first_loop = fields.reference()?;
        fields.reference()?;
        fields.reference()?;
        let surface = fields.reference()?;
        let is_reversed = fields.sense("reversed", "forward")?;
        faces.push(Face {
            record,
            surface,
            is_reversed,
            color,
            loops: read_loops(records, first_loop, chain),
        });
    }
    Ok(())
}

fn face_color(records: &Records, face: &Fields) -> Result<Option<FaceColor>, AcisError> {
    let mut color = None;
    let mut next = match face.tokens.first() {
        Some(Token::Reference(index)) => usize::try_from(*index).ok(),
        _ => None,
    };
    let mut chain = Chain::new();
    while let Some(index) = next {
        chain.enter(index)?;
        let name = records.name(index)?;
        let tokens = records.tokens(index)?;
        let references: Vec<usize> = (0..tokens.len())
            .filter(|&position| matches!(tokens[position], Token::Reference(_)))
            .collect();
        // acis attributes refer to their own attribute, the next, the previous and the owner
        next = match references.get(1).map(|&position| tokens[position]) {
            Some(Token::Reference(next)) => usize::try_from(next).ok(),
            _ => None,
        };
        let values: Vec<f64> = tokens[references.last().map_or(0, |last| last + 1)..]
            .iter()
            .map_while(|token| match token {
                Token::Number(number) => Some(*number),
                _ => None,
            })
            .collect();
        match (name, values.as_slice()) {
            ("rgb_color", [red, green, blue, ..])
                if [red, green, blue]
                    .iter()
                    .all(|part| (0.0..=1.0).contains(*part)) =>
            {
                return Ok(Some(FaceColor::Rgb(
                    [red, green, blue].map(|part| (part * 255.0).round() as u8),
                )));
            }
            // autocad's color method is the top byte, and c2 is a true color
            ("truecolor", [value, ..]) if (*value as i64 >> 24) & 0xff == 0xc2 => {
                return Ok(Some(FaceColor::Rgb(
                    [16, 8, 0].map(|shift| (*value as i64 >> shift) as u8),
                )));
            }
            ("color", [index, ..]) if (1.0..=255.0).contains(index) => {
                color = Some(FaceColor::AutocadIndex(*index as u8));
            }
            _ => {}
        }
    }
    Ok(color)
}

fn read_loops(
    records: &Records,
    first: Option<usize>,
    chain: &mut Chain,
) -> Result<Vec<Vec<EdgeUse>>, AcisError> {
    let mut loops = Vec::new();
    let mut next = first;
    while let Some(record) = next {
        chain.enter(record)?;
        let mut fields = records.fields(record, "loop")?;
        next = fields.reference()?;
        let first = fields.reference()?;
        let mut coedge = first;
        let mut edges = Vec::new();
        while let Some(record) = coedge {
            chain.enter(record)?;
            let mut fields = records.fields(record, "coedge")?;
            coedge = fields.reference()?.filter(|&next| Some(next) != first);
            fields.reference()?;
            fields.reference()?;
            let edge = fields
                .reference()?
                .ok_or_else(|| AcisError::Malformed(format!("coedge {record} has no edge")))?;
            edges.push(EdgeUse {
                edge,
                is_reversed: fields.sense("reversed", "forward")?,
            });
        }
        loops.push(edges);
    }
    Ok(loops)
}

fn read_edge(records: &Records, scopes: &SubtypeScopes, index: usize) -> Result<Edge, AcisError> {
    let mut fields = records.fields(index, "edge")?;
    let mut vertices = [None; 2];
    let mut parameters = [0.0; 2];
    let has_parameters = records.format >= 500;
    for end in 0..2 {
        vertices[end] = fields.reference()?;
        if has_parameters {
            parameters[end] = fields.number()?;
        }
    }
    fields.reference()?;
    let curve = fields.reference()?;
    let is_reversed = fields.sense("reversed", "forward")?;
    Ok(Edge {
        curve: Curve::read(records, scopes, curve)?,
        span: EdgeSpan {
            ends: [
                vertex_point(records, vertices[0])?,
                vertex_point(records, vertices[1])?,
            ],
            is_ring: vertices[0] == vertices[1],
            is_reversed,
            parameters: has_parameters.then_some(parameters),
        },
    })
}

fn vertex_point(records: &Records, vertex: Option<usize>) -> Result<[f64; 3], AcisError> {
    let vertex = vertex.ok_or_else(|| AcisError::Malformed("an edge has no vertex".to_string()))?;
    let mut fields = records.fields(vertex, "vertex")?;
    fields.reference()?;
    // shapemanager from 21200 on has the vertex's place on its edge here
    if matches!(fields.peek(), Some(Token::Number(_))) {
        fields.number()?;
    }
    let point = fields
        .reference()?
        .ok_or_else(|| AcisError::Malformed(format!("vertex {vertex} has no point")))?;
    records.fields(point, "point")?.vector()
}

fn loop_points(
    face: &Face,
    edges: &HashMap<usize, Result<Edge, AcisError>>,
    points: &HashMap<usize, Result<Vec<[f64; 3]>, AcisError>>,
    most_points: usize,
) -> Result<Vec<Vec<[f64; 3]>>, FaceError> {
    let mut point_count = 0;
    let loops = face.loops.as_ref().map_err(AcisError::clone)?;
    loops
        .iter()
        .map(|edge_uses| {
            let mut line: Vec<[f64; 3]> = Vec::new();
            let mut ends = Vec::with_capacity(edge_uses.len());
            for edge_use in edge_uses {
                let edge = edges[&edge_use.edge].as_ref().map_err(AcisError::clone)?;
                let between = points[&edge_use.edge].as_ref().map_err(AcisError::clone)?;
                point_count += 1 + between.len();
                if point_count > most_points {
                    return Err(FaceError::TooManyPoints);
                }
                let [start, end] = edge.span.ends;
                if edge_use.is_reversed {
                    line.push(end);
                    line.extend(between.iter().rev());
                    ends.push([end, start]);
                } else {
                    line.push(start);
                    line.extend(between);
                    ends.push([start, end]);
                }
            }
            let next = ends.iter().cycle().skip(1);
            if ends.iter().zip(next).any(|(one, next)| one[1] != next[0]) {
                return Err(
                    AcisError::Malformed("a loop of edges is not closed".to_string()).into(),
                );
            }
            Ok(line)
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
