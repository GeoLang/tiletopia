use super::groups::{EntityAttributes, GroupReader};
use super::{Geometry, POLYLINE_CLOSED_IN_M};
use crate::IngestError;
use crate::fbx_reader::Affine;
use std::f64::consts::TAU;
use std::io::BufRead;

// a circle drawn in steps this long is 0.02 percent short of its true circumference
const ARC_STEP_RADIANS: f64 = TAU / 90.0;

#[derive(Clone, Copy)]
pub(super) struct BulgeVertex {
    pub at: [f64; 2],
    pub bulge: f64,
}

struct Outline {
    points: Vec<[f64; 2]>,
    elevation: f64,
    // autocad's HIDE reference: extruded circles, solids and traces have top and bottom faces, and lines, arcs and polylines have none
    has_caps: bool,
}

fn arc_steps(sweep: f64) -> u32 {
    (sweep.abs() / ARC_STEP_RADIANS).ceil().max(1.0) as u32
}

fn bulge_sweep(bulge: f64) -> f64 {
    // dxf bulges are the tangent of a quarter of the arc's counterclockwise sweep
    4.0 * bulge.atan()
}

fn arc_points(center: [f64; 2], start: [f64; 2], sweep: f64) -> Vec<[f64; 2]> {
    let steps = arc_steps(sweep);
    let radius = [start[0] - center[0], start[1] - center[1]];
    (0..=steps)
        .map(|step| {
            let (sine, cosine) = (sweep * f64::from(step) / f64::from(steps)).sin_cos();
            [
                center[0] + radius[0] * cosine - radius[1] * sine,
                center[1] + radius[0] * sine + radius[1] * cosine,
            ]
        })
        .collect()
}

pub(super) fn polyline_points(vertices: &[BulgeVertex], is_closed: bool) -> Vec<[f64; 2]> {
    let first = vertices.first().copied();
    let closing = first.filter(|_| is_closed);
    let mut points: Vec<[f64; 2]> = first.iter().map(|vertex| vertex.at).collect();
    let ends = vertices.iter().skip(1).copied().chain(closing);
    for (start, end) in vertices.iter().zip(ends) {
        let sweep = bulge_sweep(start.bulge);
        if sweep.abs() > ARC_STEP_RADIANS {
            let chord = [end.at[0] - start.at[0], end.at[1] - start.at[1]];
            let center_from_chord = (1.0 - start.bulge * start.bulge) / (4.0 * start.bulge);
            let center = [
                start.at[0] + chord[0] / 2.0 - chord[1] * center_from_chord,
                start.at[1] + chord[1] / 2.0 + chord[0] * center_from_chord,
            ];
            let arc = arc_points(center, start.at, sweep);
            points.extend(&arc[1..arc.len() - 1]);
        }
        points.push(end.at);
    }
    points
}

fn doubled_area(points: &[[f64; 2]]) -> f64 {
    let Some(&origin) = points.first() else {
        return 0.0;
    };
    points
        .windows(2)
        .map(|pair| {
            let [a, b] = [pair[0], pair[1]].map(|at| [at[0] - origin[0], at[1] - origin[1]]);
            a[0] * b[1] - a[1] * b[0]
        })
        .sum()
}

fn walls(line: &[[f64; 3]], offset: [f64; 3]) -> Geometry {
    let mut geometry = Geometry::default();
    for &[x, y, z] in line {
        geometry.positions.push([x, y, z]);
        geometry
            .positions
            .push([x + offset[0], y + offset[1], z + offset[2]]);
    }
    for start in (0..line.len().saturating_sub(1) as u32).map(|segment| segment * 2) {
        geometry.add_fan(&[start, start + 2, start + 3, start + 1]);
    }
    geometry
}

impl Outline {
    fn extruded(mut self, thickness: f64, axes: Affine) -> Geometry {
        self.points.dedup();
        // counterclockwise outlines have their walls and caps facing out when the thickness is positive
        if doubled_area(&self.points) * thickness < 0.0 {
            self.points.reverse();
        }
        let line: Vec<[f64; 3]> = self
            .points
            .iter()
            .map(|&[x, y]| [x, y, self.elevation])
            .collect();
        let mut geometry = walls(&line, [0.0, 0.0, thickness]);
        if self.has_caps && line.len() > 3 {
            let ring = &line[..line.len() - 1];
            geometry.add_polygon(ring.iter().map(|&[x, y, z]| [x, y, z + thickness]));
            geometry.add_polygon(ring.iter().rev().copied());
        }
        for position in &mut geometry.positions {
            *position = axes.apply(*position);
        }
        geometry
    }
}

pub(super) fn read_line<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
) -> Result<Geometry, IngestError> {
    let mut ends = [[0.0; 3]; 2];
    while let Some(group) = reader.next_in_entity(attributes)? {
        if let 10 | 11 | 20 | 21 | 30 | 31 = group.code {
            reader.read_axis(&group, &mut ends[group.code as usize % 10])?;
        }
    }
    if ends[0] == ends[1] || attributes.thickness == 0.0 {
        return Ok(Geometry::default());
    }
    // a LINE has world coordinates, and only its thickness follows the extrusion direction
    let offset = reader
        .object_axes(attributes)?
        .apply([0.0, 0.0, attributes.thickness]);
    Ok(walls(&ends, offset))
}

pub(super) fn read_circle_or_arc<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
    is_arc: bool,
) -> Result<Geometry, IngestError> {
    let mut center = [0.0; 3];
    let mut radius = 0.0;
    let mut start_degrees = 0.0;
    let mut end_degrees: f64 = 360.0;
    while let Some(group) = reader.next_in_entity(attributes)? {
        match group.code {
            10 | 20 | 30 => reader.read_axis(&group, &mut center)?,
            40 => radius = reader.real(&group)?,
            50 if is_arc => start_degrees = reader.real(&group)?,
            51 if is_arc => end_degrees = reader.real(&group)?,
            _ => {}
        }
    }
    if radius == 0.0 || attributes.thickness == 0.0 {
        return Ok(Geometry::default());
    }
    let [x, y, elevation] = center;
    let turn = (end_degrees - start_degrees).rem_euclid(360.0);
    let sweep_degrees = if turn == 0.0 { 360.0 } else { turn };
    let (sine, cosine) = start_degrees.to_radians().sin_cos();
    let start = [x + radius * cosine, y + radius * sine];
    let mut points = arc_points([x, y], start, sweep_degrees.to_radians());
    if sweep_degrees == 360.0 {
        points.pop();
        points.push(start);
    }
    let outline = Outline {
        points,
        elevation,
        has_caps: !is_arc,
    };
    Ok(outline.extruded(attributes.thickness, reader.object_axes(attributes)?))
}

pub(super) fn read_solid<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
) -> Result<Geometry, IngestError> {
    let mut corners = [[0.0; 3]; 4];
    let mut fourth_corner_given = false;
    while let Some(group) = reader.next_in_entity(attributes)? {
        if let 10..=13 | 20..=23 | 30..=33 = group.code {
            let corner = group.code as usize % 10;
            reader.read_axis(&group, &mut corners[corner])?;
            fourth_corner_given |= corner == 3;
        }
    }
    if attributes.thickness == 0.0 {
        return Ok(Geometry::default());
    }
    let [first, second, third, fourth] = corners.map(|[x, y, _]| [x, y]);
    // a SOLID's third and fourth corners are swapped against the order around its outline
    let points = if fourth_corner_given && fourth != third {
        vec![first, second, fourth, third, first]
    } else {
        vec![first, second, third, first]
    };
    let outline = Outline {
        points,
        elevation: corners[0][2],
        has_caps: true,
    };
    Ok(outline.extruded(attributes.thickness, reader.object_axes(attributes)?))
}

#[derive(Default)]
pub(super) struct FlatPolyline {
    pub vertices: Vec<BulgeVertex>,
    pub elevation: f64,
    pub is_closed: bool,
    pub is_wide: bool,
}

impl FlatPolyline {
    pub(super) fn wall_vertices(&self) -> usize {
        self.vertices
            .iter()
            .map(|vertex| 2 * arc_steps(bulge_sweep(vertex.bulge)) as usize)
            .sum()
    }

    pub(super) fn extruded<R: BufRead>(
        &self,
        reader: &GroupReader<R>,
        attributes: &EntityAttributes,
    ) -> Result<Geometry, IngestError> {
        let outline = Outline {
            points: polyline_points(&self.vertices, self.is_closed),
            elevation: self.elevation,
            has_caps: false,
        };
        Ok(outline.extruded(attributes.thickness, reader.object_axes(attributes)?))
    }
}

pub(super) fn read_lightweight_polyline<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
) -> Result<FlatPolyline, IngestError> {
    let mut polyline = FlatPolyline::default();
    while let Some(group) = reader.next_in_entity(attributes)? {
        match (group.code, polyline.vertices.last_mut()) {
            (10, _) => {
                let x = reader.real(&group)?;
                polyline.vertices.push(BulgeVertex {
                    at: [x, 0.0],
                    bulge: 0.0,
                });
            }
            (20, Some(vertex)) => vertex.at[1] = reader.real(&group)?,
            (42, Some(vertex)) => vertex.bulge = reader.real(&group)?,
            (38, _) => polyline.elevation = reader.real(&group)?,
            (40 | 41 | 43, _) => polyline.is_wide |= reader.real(&group)? != 0.0,
            (70, _) => polyline.is_closed = reader.integer(&group)? & POLYLINE_CLOSED_IN_M != 0,
            _ => {}
        }
    }
    Ok(polyline)
}
