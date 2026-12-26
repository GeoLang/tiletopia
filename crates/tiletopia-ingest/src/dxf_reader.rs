mod appearance;
mod dwg;
mod extrusion;
mod groups;
mod solids;

use self::appearance::{Appearance, Layers, ResolvedAppearance, table_key};
use self::extrusion::{BulgeVertex, FlatPolyline};
use self::groups::{EntityAttributes, Group, GroupReader, is_dwg, is_end_of_section, open_groups};
use self::solids::{Losses, Solid};
use crate::fbx_reader::Affine;
use crate::ifc_reader::bytes_held_by_mesh;
use crate::{BYTES_HELD_PER_VERTEX, IngestError, MeshData};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::Path;
use tiletopia_core::mesh_tiler::DrawingProperties;

const FACE: &str = "3DFACE";

const MAX_INSERT_DEPTH: usize = 64;
const MAX_BLOCK_PLACEMENTS: usize = 1_000_000;

// a closed 2D POLYLINE or LWPOLYLINE sets the same bit
const POLYLINE_CLOSED_IN_M: i64 = 1;
const POLYLINE_3D: i64 = 8;
const POLYLINE_POLYGON_MESH: i64 = 16;
const POLYLINE_CLOSED_IN_N: i64 = 32;
const POLYLINE_POLYFACE_MESH: i64 = 64;
// polyface and polygon mesh vertices set bit 64, polyface face records leave it clear
const VERTEX_HAS_POSITION: i64 = 64;
// a spline-fit POLYLINE has its control points beside the vertices of its curve
const VERTEX_IS_SPLINE_CONTROL_POINT: i64 = 16;

#[derive(Clone, Copy, Debug)]
pub struct DrawingUnit {
    code: i64,
    pub name: &'static str,
    metres: f64,
}

// codes from the autocad INSUNITS system variable reference
#[rustfmt::skip]
const DRAWING_UNITS: [DrawingUnit; 21] = [
    DrawingUnit { code: 1, name: "inches", metres: 0.0254 },
    DrawingUnit { code: 2, name: "feet", metres: 0.3048 },
    DrawingUnit { code: 3, name: "miles", metres: 1609.344 },
    DrawingUnit { code: 4, name: "millimetres", metres: 0.001 },
    DrawingUnit { code: 5, name: "centimetres", metres: 0.01 },
    DrawingUnit { code: 6, name: "metres", metres: 1.0 },
    DrawingUnit { code: 7, name: "kilometres", metres: 1000.0 },
    DrawingUnit { code: 8, name: "microinches", metres: 0.0254e-6 },
    DrawingUnit { code: 9, name: "mils", metres: 0.0254e-3 },
    DrawingUnit { code: 10, name: "yards", metres: 0.9144 },
    DrawingUnit { code: 11, name: "angstroms", metres: 1e-10 },
    DrawingUnit { code: 12, name: "nanometres", metres: 1e-9 },
    DrawingUnit { code: 13, name: "micrometres", metres: 1e-6 },
    DrawingUnit { code: 14, name: "decimetres", metres: 0.1 },
    DrawingUnit { code: 15, name: "decametres", metres: 10.0 },
    DrawingUnit { code: 16, name: "hectometres", metres: 100.0 },
    DrawingUnit { code: 17, name: "gigametres", metres: 1e9 },
    DrawingUnit { code: 18, name: "astronomical-units", metres: 149_597_870_700.0 },
    DrawingUnit { code: 19, name: "light-years", metres: 9_460_730_472_580_800.0 },
    DrawingUnit { code: 20, name: "parsecs", metres: 3.085_677_581_491_367e16 },
    DrawingUnit { code: 21, name: "us-survey-feet", metres: 1200.0 / 3937.0 },
];

impl DrawingUnit {
    pub fn named(name: &str) -> Result<Self, IngestError> {
        DRAWING_UNITS
            .iter()
            .find(|unit| unit.name == name)
            .copied()
            .ok_or_else(|| {
                let names: Vec<&str> = DRAWING_UNITS.iter().map(|unit| unit.name).collect();
                IngestError::ParseError(format!(
                    "units {name}: accepted values are {}",
                    names.join(", ")
                ))
            })
    }

    fn coded(code: i64) -> Result<Option<Self>, IngestError> {
        if code == 0 {
            return Ok(None);
        }
        let unit = DRAWING_UNITS
            .iter()
            .find(|unit| unit.code == code)
            .copied()
            .ok_or_else(|| {
                IngestError::ParseError(format!("$INSUNITS {code} is not a unit code"))
            })?;
        Ok(Some(unit))
    }
}

fn declared_unit(path: &Path, max_bytes_held: u64) -> Result<Option<DrawingUnit>, IngestError> {
    if is_dwg(path) {
        return DrawingUnit::coded(dwg::insertion_units(path, max_bytes_held)?);
    }
    let mut reader = open_groups(path, max_bytes_held)?;
    while let Some(group) = reader.next_group()? {
        // group 999 is a comment, allowed between sections
        if group.code == 999 {
            continue;
        }
        if group.code != 0 || group.value.trim() != "SECTION" {
            return Err(reader.error(format!(
                "expected SECTION, found group {} {:?}",
                group.code, group.value
            )));
        }
        let name = reader.required()?;
        // a DXF that has a HEADER writes it as its first section
        if name.code != 2 || name.value.trim() != "HEADER" {
            return Ok(None);
        }
        return match reader.read_header()?.insertion_units {
            Some(code) => DrawingUnit::coded(code),
            None => Ok(None),
        };
    }
    Ok(None)
}

pub fn is_drawing(extension: &str) -> bool {
    matches!(extension, "dxf" | "dwg")
}

pub fn drawing_unit(
    path: &Path,
    max_bytes_held: u64,
    upload_unit: Option<DrawingUnit>,
) -> Result<DrawingUnit, IngestError> {
    match (declared_unit(path, max_bytes_held)?, upload_unit) {
        (Some(declared), None) => Ok(declared),
        (None, Some(upload)) => Ok(upload),
        (Some(declared), Some(upload)) if declared.code == upload.code => Ok(declared),
        (Some(declared), Some(upload)) => Err(IngestError::ParseError(format!(
            "the drawing's $INSUNITS is {}, and the units field says {}: send no units field, \
             or the drawing's own unit",
            declared.name, upload.name
        ))),
        (None, None) => Err(IngestError::ParseError(
            "the drawing's $INSUNITS names no unit: upload it with a units field, such as \
             units=millimetres"
                .to_string(),
        )),
    }
}

pub struct DrawingElements {
    pub meshes: Vec<MeshData>,
    pub lost_geometry: Option<String>,
}

pub fn read(
    path: &Path,
    max_bytes_held: u64,
    upload_unit: Option<DrawingUnit>,
) -> Result<Vec<MeshData>, IngestError> {
    let elements = read_elements(path, max_bytes_held, upload_unit)?;
    if let Some(summary) = elements.lost_geometry {
        tracing::warn!("{}: {summary}", path.display());
    }
    Ok(elements.meshes)
}

pub fn read_elements(
    path: &Path,
    max_bytes_held: u64,
    upload_unit: Option<DrawingUnit>,
) -> Result<DrawingElements, IngestError> {
    let unit = drawing_unit(path, max_bytes_held, upload_unit)?;
    let mut reader = open_groups(path, max_bytes_held)?;
    let mut stored = StoredEntities {
        max_bytes_held,
        bytes: reader.source_bytes_held,
        ..StoredEntities::default()
    };
    let drawing = read_drawing(&mut reader, &mut stored)?;

    let mut placement = Placement {
        drawing: &drawing,
        name: path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default(),
        stored_bytes: stored.bytes,
        placed_bytes: 0,
        max_bytes_held,
        placed_blocks: 0,
        on_hidden_layers: 0,
        losses: Losses::default(),
        meshes: Vec::new(),
    };
    placement.place(
        &drawing.model_space,
        &Affine::scaling([unit.metres; 3]),
        None,
        0,
    )?;

    for (what, counts) in [
        ("skipped entities with no surface", &stored.flat),
        (
            "skipped entities whose thickness is not read",
            &stored.unread_thickness,
        ),
        (
            "extruded the centre line of wide polylines without their width",
            &stored.wide,
        ),
        (
            "left out invisible and paper space entities",
            &stored.left_out,
        ),
    ] {
        if !counts.is_empty() {
            tracing::warn!("{}: {what}: {}", path.display(), describe(counts));
        }
    }
    if placement.on_hidden_layers > 0 {
        tracing::info!(
            "{}: left out {} entities on layers that are off or frozen",
            path.display(),
            placement.on_hidden_layers
        );
    }

    let lost_geometry = placement.losses.summary();
    if placement.meshes.is_empty() {
        if let Some(lost_geometry) = lost_geometry {
            return Err(IngestError::ParseError(lost_geometry));
        }
        let mut skipped = stored.flat;
        for (kind, count) in stored.unread_thickness {
            *skipped.entry(kind).or_default() += count;
        }
        return Err(IngestError::ParseError(format!(
            "the drawing has no 3D geometry: no solid, 3DFACE, polyface or polygon mesh POLYLINE, MESH \
             or 2D entity with a thickness is drawn in model space. Skipped: {}. Invisible or in paper \
             space: {}. On layers that are off or frozen: {}",
            describe(&skipped),
            describe(&stored.left_out),
            placement.on_hidden_layers
        )));
    }

    let triangles: usize = placement
        .meshes
        .iter()
        .map(|mesh| mesh.indices.len() / 3)
        .sum();
    tracing::info!(
        "Read {triangles} triangles in {} features from {}",
        placement.meshes.len(),
        path.display()
    );
    Ok(DrawingElements {
        meshes: placement.meshes,
        lost_geometry,
    })
}

fn describe(counts: &BTreeMap<String, usize>) -> String {
    if counts.is_empty() {
        return "nothing".to_string();
    }
    counts
        .iter()
        .map(|(kind, count)| format!("{count} {kind}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Default)]
struct StoredEntities {
    max_bytes_held: u64,
    bytes: u64,
    shape_data_bytes: u64,
    flat: BTreeMap<String, usize>,
    unread_thickness: BTreeMap<String, usize>,
    wide: BTreeMap<String, usize>,
    left_out: BTreeMap<String, usize>,
}

fn count_one(counts: &mut BTreeMap<String, usize>, kind: &str) {
    *counts.entry(kind.to_string()).or_default() += 1;
}

impl StoredEntities {
    fn leaves_out(&mut self, kind: &str, attributes: &EntityAttributes) -> bool {
        let is_left_out = attributes.is_invisible || attributes.is_in_paper_space;
        if is_left_out {
            count_one(&mut self.left_out, kind);
        }
        is_left_out
    }

    fn bytes_with_surface(&self, vertices: usize) -> Result<u64, IngestError> {
        let bytes = (vertices as u64)
            .saturating_mul(BYTES_HELD_PER_VERTEX)
            .saturating_add(std::mem::size_of::<Surface>() as u64)
            .saturating_add(self.bytes);
        if bytes > self.max_bytes_held {
            return Err(IngestError::TooLarge(format!(
                "the drawing's surfaces take {bytes} bytes, past the {} byte limit",
                self.max_bytes_held
            )));
        }
        Ok(bytes)
    }

    fn extrude_polyline<R: BufRead>(
        &mut self,
        kind: &str,
        polyline: &FlatPolyline,
        reader: &GroupReader<R>,
        attributes: &EntityAttributes,
    ) -> Result<Geometry, IngestError> {
        if attributes.thickness == 0.0 {
            return Ok(Geometry::default());
        }
        if polyline.is_wide {
            count_one(&mut self.wide, kind);
        }
        self.bytes_with_surface(polyline.wall_vertices())?;
        polyline.extruded(reader, attributes)
    }

    fn store(
        &mut self,
        part: &mut Part,
        kind: &'static str,
        attributes: EntityAttributes,
        geometry: Geometry,
    ) -> Result<(), IngestError> {
        if self.leaves_out(kind, &attributes) {
            return Ok(());
        }
        if geometry.triangles.is_empty() {
            count_one(&mut self.flat, kind);
            return Ok(());
        }
        self.bytes = self.bytes_with_surface(geometry.positions.len())?;
        part.add(Surface {
            kind,
            handle: attributes.handle,
            appearance: attributes.appearance,
            geometry,
        });
        Ok(())
    }
}

#[derive(Default)]
struct Geometry {
    positions: Vec<[f64; 3]>,
    normals: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
}

impl Geometry {
    fn add_polygon(&mut self, corners: impl IntoIterator<Item = [f64; 3]>) {
        let first = self.positions.len() as u32;
        self.positions.extend(corners);
        let indexes: Vec<u32> = (first..self.positions.len() as u32).collect();
        self.add_fan(&indexes);
    }

    fn add_fan(&mut self, indexes: &[u32]) {
        for pair in indexes[1..].windows(2) {
            self.triangles.push([indexes[0], pair[0], pair[1]]);
        }
    }

    fn append(&mut self, other: &Geometry) {
        let first = self.positions.len() as u32;
        self.positions.extend(&other.positions);
        self.normals.extend(&other.normals);
        self.triangles.extend(
            other
                .triangles
                .iter()
                .map(|triangle| triangle.map(|index| first + index)),
        );
    }
}

struct Surface {
    kind: &'static str,
    handle: Option<String>,
    appearance: Appearance,
    geometry: Geometry,
}

#[derive(Default)]
struct Part {
    surfaces: Vec<Surface>,
    face_surfaces: HashMap<Appearance, usize>,
    inserts: Vec<Insert>,
    solids: Vec<Solid>,
}

impl Part {
    fn add(&mut self, surface: Surface) {
        if surface.kind != FACE {
            self.surfaces.push(surface);
            return;
        }
        // the tiler welds and simplifies one mesh, so a terrain of a million 3DFACEs has to be one
        match self.face_surfaces.entry(surface.appearance.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(self.surfaces.len());
                self.surfaces.push(surface);
            }
            Entry::Occupied(entry) => {
                let faces = &mut self.surfaces[*entry.get()];
                faces.handle = None;
                faces.geometry.append(&surface.geometry);
            }
        }
    }
}

struct Block {
    base_point: [f64; 3],
    part: Part,
}

struct Insert {
    block_name: String,
    appearance: Appearance,
    insertion_point: [f64; 3],
    scale: [f64; 3],
    rotation_degrees: f64,
    columns: u32,
    rows: u32,
    column_spacing: f64,
    row_spacing: f64,
    object_axes: Affine,
}

impl Insert {
    fn transform(&self, column: u32, row: u32, base_point: [f64; 3]) -> Affine {
        let cell_offset = [
            f64::from(column) * self.column_spacing,
            f64::from(row) * self.row_spacing,
            0.0,
        ];
        self.object_axes
            .times(Affine::translation(self.insertion_point))
            .times(Affine::rotation_about(2, self.rotation_degrees))
            .times(Affine::translation(cell_offset))
            .times(Affine::scaling(self.scale))
            .times(Affine::translation(base_point.map(|c| -c)))
    }
}

pub(crate) fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalized(v: [f64; 3]) -> [f64; 3] {
    let length = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    v.map(|c| c / length)
}

fn object_to_world(extrusion: [f64; 3]) -> Affine {
    let normal = normalized(extrusion);
    // the dxf reference's arbitrary axis algorithm, 1/64 is its cutoff
    let near_world_z = normal[0].abs() < 1.0 / 64.0 && normal[1].abs() < 1.0 / 64.0;
    let x_axis = normalized(if near_world_z {
        cross([0.0, 1.0, 0.0], normal)
    } else {
        cross([0.0, 0.0, 1.0], normal)
    });
    let y_axis = normalized(cross(normal, x_axis));
    Affine {
        linear: [0, 1, 2].map(|row| [x_axis[row], y_axis[row], normal[row]]),
        translation: [0.0; 3],
    }
}

#[derive(Default)]
struct Drawing {
    layers: Layers,
    blocks: HashMap<String, Block>,
    model_space: Part,
}

fn read_drawing<R: BufRead>(
    reader: &mut GroupReader<R>,
    stored: &mut StoredEntities,
) -> Result<Drawing, IngestError> {
    let mut drawing = Drawing::default();
    let mut binary_shapes = solids::BinaryShapes::new();
    while let Some(group) = reader.next_group()? {
        // group 999 is a comment, allowed between sections
        if group.code == 999 {
            continue;
        }
        if group.code != 0 {
            return Err(reader.error(format!(
                "expected SECTION, found group {} {:?}",
                group.code, group.value
            )));
        }
        match group.value.trim() {
            "EOF" => break,
            "SECTION" => {}
            other => return Err(reader.error(format!("expected SECTION, found {other}"))),
        }
        let name = reader.required()?;
        if name.code != 2 {
            return Err(reader.error("SECTION has no name".to_string()));
        }
        match name.value.trim() {
            "HEADER" => {
                let header = reader.read_header()?;
                reader.decode_text_as_in(&header);
            }
            "TABLES" => drawing.layers.read_from_tables(reader)?,
            "BLOCKS" => read_blocks(reader, &mut drawing.blocks, stored)?,
            "ENTITIES" => read_entity_list(reader, "ENDSEC", &mut drawing.model_space, stored)?,
            "ACDSDATA" => solids::read_binary_shapes(reader, &mut binary_shapes, stored)?,
            _ => skip_section(reader)?,
        }
    }
    let parts = drawing.blocks.values_mut().map(|block| &mut block.part);
    solids::shape_solids(
        parts.chain([&mut drawing.model_space]),
        &binary_shapes,
        stored,
    )?;
    Ok(drawing)
}

fn skip_section<R: BufRead>(reader: &mut GroupReader<R>) -> Result<(), IngestError> {
    while !is_end_of_section(&reader.required()?) {}
    Ok(())
}

fn read_blocks<R: BufRead>(
    reader: &mut GroupReader<R>,
    blocks: &mut HashMap<String, Block>,
    stored: &mut StoredEntities,
) -> Result<(), IngestError> {
    loop {
        let group = reader.required()?;
        if is_end_of_section(&group) {
            return Ok(());
        }
        if group.code != 0 || group.value.trim() != "BLOCK" {
            return Err(reader.error(format!(
                "expected BLOCK, found group {} {:?}",
                group.code, group.value
            )));
        }
        let mut name = None;
        let mut base_point = [0.0; 3];
        while let Some(group) = reader.next_in_record()? {
            match group.code {
                2 => name = Some(group.value.trim().to_string()),
                10 | 20 | 30 => reader.read_axis(&group, &mut base_point)?,
                _ => {}
            }
        }
        let name = name.ok_or_else(|| reader.error("BLOCK has no name".to_string()))?;
        let mut part = Part::default();
        read_entity_list(reader, "ENDBLK", &mut part, stored)?;
        blocks.insert(table_key(&name), Block { base_point, part });
    }
}

fn read_entity_list<R: BufRead>(
    reader: &mut GroupReader<R>,
    end: &str,
    part: &mut Part,
    stored: &mut StoredEntities,
) -> Result<(), IngestError> {
    loop {
        let group = reader.required()?;
        if group.code != 0 {
            return Err(reader.error(format!(
                "expected an entity, found group {} {:?}",
                group.code, group.value
            )));
        }
        let mut attributes = EntityAttributes::default();
        let (kind, geometry) = match group.value.trim() {
            FACE => (FACE, read_face(reader, &mut attributes)?),
            "POLYLINE" => ("POLYLINE", read_polyline(reader, &mut attributes, stored)?),
            "LWPOLYLINE" => {
                let polyline = extrusion::read_lightweight_polyline(reader, &mut attributes)?;
                (
                    "LWPOLYLINE",
                    stored.extrude_polyline("LWPOLYLINE", &polyline, reader, &attributes)?,
                )
            }
            "MESH" => ("MESH", read_subdivision_mesh(reader, &mut attributes)?),
            "LINE" => ("LINE", extrusion::read_line(reader, &mut attributes)?),
            "CIRCLE" => (
                "CIRCLE",
                extrusion::read_circle_or_arc(reader, &mut attributes, false)?,
            ),
            "ARC" => (
                "ARC",
                extrusion::read_circle_or_arc(reader, &mut attributes, true)?,
            ),
            "SOLID" => ("SOLID", extrusion::read_solid(reader, &mut attributes)?),
            "TRACE" => ("TRACE", extrusion::read_solid(reader, &mut attributes)?),
            "INSERT" => {
                let insert = read_insert(reader, &mut attributes)?;
                if !stored.leaves_out("INSERT", &attributes) {
                    part.inserts.push(insert);
                }
                continue;
            }
            kind if let Some(kind) = solids::entity_type(kind) => {
                part.solids
                    .extend(solids::read_solid(kind, reader, stored)?);
                continue;
            }
            kind => {
                reader.rest_of_entity(&mut attributes)?;
                if kind == end {
                    return Ok(());
                }
                if kind == "SEQEND" || stored.leaves_out(kind, &attributes) {
                    continue;
                }
                if attributes.thickness == 0.0 {
                    count_one(&mut stored.flat, kind);
                } else {
                    count_one(&mut stored.unread_thickness, kind);
                }
                continue;
            }
        };
        stored.store(part, kind, attributes, geometry)?;
    }
}

fn read_face<R: BufRead>(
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
    // a three-cornered 3DFACE repeats its third corner as the fourth
    let corner_count = if fourth_corner_given && corners[3] != corners[2] {
        4
    } else {
        3
    };
    let mut geometry = Geometry::default();
    geometry.add_polygon(corners.into_iter().take(corner_count));
    Ok(geometry)
}

struct Vertex {
    flags: i64,
    position: [f64; 3],
    face_indexes: [i64; 4],
    bulge: f64,
    is_wide: bool,
}

fn read_vertex<R: BufRead>(reader: &mut GroupReader<R>) -> Result<Vertex, IngestError> {
    let mut vertex = Vertex {
        flags: 0,
        position: [0.0; 3],
        face_indexes: [0; 4],
        bulge: 0.0,
        is_wide: false,
    };
    while let Some(group) = reader.next_in_record()? {
        match group.code {
            10 | 20 | 30 => reader.read_axis(&group, &mut vertex.position)?,
            40 | 41 => vertex.is_wide |= reader.real(&group)? != 0.0,
            42 => vertex.bulge = reader.real(&group)?,
            70 => vertex.flags = reader.integer(&group)?,
            71..=74 => vertex.face_indexes[group.code as usize - 71] = reader.integer(&group)?,
            _ => {}
        }
    }
    Ok(vertex)
}

fn read_polyline<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
    stored: &mut StoredEntities,
) -> Result<Geometry, IngestError> {
    let mut flags = 0;
    let mut mesh_m = 0;
    let mut mesh_n = 0;
    let mut outline = FlatPolyline::default();
    while let Some(group) = reader.next_in_entity(attributes)? {
        match group.code {
            30 => outline.elevation = reader.real(&group)?,
            40 | 41 => outline.is_wide |= reader.real(&group)? != 0.0,
            70 => flags = reader.integer(&group)?,
            71 => mesh_m = reader.count(&group)?,
            72 => mesh_n = reader.count(&group)?,
            _ => {}
        }
    }
    let is_polyface = flags & POLYLINE_POLYFACE_MESH != 0;
    let is_polygon_mesh = flags & POLYLINE_POLYGON_MESH != 0;

    let mut geometry = Geometry::default();
    loop {
        let group = reader.required()?;
        match group.value.trim() {
            "SEQEND" => {
                reader.rest_of_entity(&mut EntityAttributes::default())?;
                break;
            }
            "VERTEX" => {}
            other => {
                return Err(reader.error(format!("POLYLINE ends at {other} with no SEQEND")));
            }
        }
        let vertex = read_vertex(reader)?;
        if !is_polyface && !is_polygon_mesh {
            if vertex.flags & VERTEX_IS_SPLINE_CONTROL_POINT == 0 {
                let [x, y, _] = vertex.position;
                outline.is_wide |= vertex.is_wide;
                outline.vertices.push(BulgeVertex {
                    at: [x, y],
                    bulge: vertex.bulge,
                });
            }
            continue;
        }
        if vertex.flags & VERTEX_HAS_POSITION != 0 {
            geometry.positions.push(vertex.position);
            continue;
        }
        let vertices_so_far = geometry.positions.len();
        let mut corners = Vec::with_capacity(4);
        // a negative index hides the edge that starts at that vertex, zero ends the list
        for index in vertex
            .face_indexes
            .into_iter()
            .take_while(|&index| index != 0)
        {
            let number = index.unsigned_abs() as usize;
            if number > vertices_so_far {
                return Err(reader.error(format!(
                    "polyface face names vertex {number}, and only {vertices_so_far} come before it"
                )));
            }
            corners.push((number - 1) as u32);
        }
        if corners.len() >= 3 {
            geometry.add_fan(&corners);
        }
    }

    if is_polygon_mesh {
        add_polygon_mesh(&mut geometry, mesh_m, mesh_n, flags)?;
    }
    if is_polyface || is_polygon_mesh || flags & POLYLINE_3D != 0 {
        return Ok(geometry);
    }
    outline.is_closed = flags & POLYLINE_CLOSED_IN_M != 0;
    stored.extrude_polyline("POLYLINE", &outline, reader, attributes)
}

fn add_polygon_mesh(
    geometry: &mut Geometry,
    mesh_m: usize,
    mesh_n: usize,
    flags: i64,
) -> Result<(), IngestError> {
    let vertex_count = geometry.positions.len();
    if mesh_m < 2 || mesh_n < 2 || mesh_m.checked_mul(mesh_n) != Some(vertex_count) {
        return Err(IngestError::ParseError(format!(
            "polygon mesh POLYLINE of {mesh_m} by {mesh_n} has {vertex_count} vertices: \
             smoothed polygon meshes are not read"
        )));
    }
    let rows = if flags & POLYLINE_CLOSED_IN_M != 0 {
        mesh_m
    } else {
        mesh_m - 1
    };
    let columns = if flags & POLYLINE_CLOSED_IN_N != 0 {
        mesh_n
    } else {
        mesh_n - 1
    };
    let index = |row: usize, column: usize| ((row % mesh_m) * mesh_n + column % mesh_n) as u32;
    for row in 0..rows {
        for column in 0..columns {
            geometry.add_fan(&[
                index(row, column),
                index(row, column + 1),
                index(row + 1, column + 1),
                index(row + 1, column),
            ]);
        }
    }
    Ok(())
}

fn read_subdivision_mesh<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
) -> Result<Geometry, IngestError> {
    let mut geometry = Geometry::default();
    let mut subdivision_levels = 0;
    let mut vertices_left = 0;
    let mut position = [0.0; 3];
    let mut face_entries_left = 0;
    let mut face_corners_left = 0;
    let mut face = Vec::new();
    while let Some(group) = reader.next_in_entity(attributes)? {
        match group.code {
            91 => subdivision_levels = reader.integer(&group)?,
            92 => vertices_left = reader.count(&group)?,
            10 | 20 | 30 if vertices_left > 0 => {
                reader.read_axis(&group, &mut position)?;
                if group.code == 30 {
                    geometry.positions.push(position);
                    vertices_left -= 1;
                }
            }
            93 => face_entries_left = reader.count(&group)?,
            // the face list is each face's corner count followed by that many vertex indexes
            90 if face_entries_left > 0 => {
                face_entries_left -= 1;
                let value = reader.count(&group)?;
                if face_corners_left == 0 {
                    face_corners_left = value;
                    face.clear();
                    continue;
                }
                let vertex_count = geometry.positions.len();
                if value >= vertex_count {
                    return Err(
                        reader.error(format!("MESH face names vertex {value} of {vertex_count}"))
                    );
                }
                face.push(value as u32);
                face_corners_left -= 1;
                if face_corners_left == 0 && face.len() >= 3 {
                    geometry.add_fan(&face);
                }
            }
            _ => {}
        }
    }
    if vertices_left > 0 || face_entries_left > 0 || face_corners_left > 0 {
        return Err(reader.error("MESH ends inside its vertex or face list".to_string()));
    }
    if subdivision_levels > 0 {
        tracing::warn!(
            "MESH with {subdivision_levels} subdivision levels is tiled as its unsmoothed control mesh"
        );
    }
    Ok(geometry)
}

fn read_insert<R: BufRead>(
    reader: &mut GroupReader<R>,
    attributes: &mut EntityAttributes,
) -> Result<Insert, IngestError> {
    let mut insert = Insert {
        block_name: String::new(),
        appearance: Appearance::default(),
        insertion_point: [0.0; 3],
        scale: [1.0; 3],
        rotation_degrees: 0.0,
        columns: 1,
        rows: 1,
        column_spacing: 0.0,
        row_spacing: 0.0,
        object_axes: Affine::IDENTITY,
    };
    while let Some(group) = reader.next_in_entity(attributes)? {
        match group.code {
            2 => insert.block_name = group.value.trim().to_string(),
            10 | 20 | 30 => reader.read_axis(&group, &mut insert.insertion_point)?,
            41..=43 => insert.scale[group.code as usize - 41] = reader.real(&group)?,
            50 => insert.rotation_degrees = reader.real(&group)?,
            70 => insert.columns = array_count(reader, &group)?,
            71 => insert.rows = array_count(reader, &group)?,
            44 => insert.column_spacing = reader.real(&group)?,
            45 => insert.row_spacing = reader.real(&group)?,
            _ => {}
        }
    }
    if insert.block_name.is_empty() {
        return Err(reader.error("INSERT names no block".to_string()));
    }
    insert.object_axes = reader.object_axes(attributes)?;
    insert.appearance = attributes.appearance.clone();
    Ok(insert)
}

fn array_count<R: BufRead>(reader: &GroupReader<R>, group: &Group) -> Result<u32, IngestError> {
    match u32::try_from(reader.integer(group)?) {
        Ok(count) if count >= 1 => Ok(count),
        _ => Err(reader.error(format!(
            "INSERT {} {} is not a row or column count",
            if group.code == 70 { "columns" } else { "rows" },
            group.value.trim()
        ))),
    }
}

#[derive(Clone, Copy)]
struct PlacedInsert<'a> {
    block_name: &'a str,
    appearance: ResolvedAppearance<'a>,
}

struct Placement<'a> {
    drawing: &'a Drawing,
    name: String,
    stored_bytes: u64,
    placed_bytes: u64,
    max_bytes_held: u64,
    placed_blocks: usize,
    on_hidden_layers: usize,
    losses: Losses,
    meshes: Vec<MeshData>,
}

impl<'a> Placement<'a> {
    fn place(
        &mut self,
        part: &'a Part,
        transform: &Affine,
        within: Option<PlacedInsert<'a>>,
        depth: usize,
    ) -> Result<(), IngestError> {
        let drawing = self.drawing;
        let resolve = |appearance: &'a Appearance| {
            drawing
                .layers
                .resolve(appearance, within.map(|insert| insert.appearance))
        };

        for solid in &part.solids {
            if resolve(&solid.appearance).layer.is_hidden() {
                self.on_hidden_layers += 1;
                continue;
            }
            self.losses.record(solid);
            for surface in &solid.surfaces {
                self.place_surface(surface, transform, resolve(&surface.appearance), within)?;
            }
        }
        for surface in &part.surfaces {
            let appearance = resolve(&surface.appearance);
            if appearance.layer.is_hidden() {
                self.on_hidden_layers += 1;
                continue;
            }
            self.place_surface(surface, transform, appearance, within)?;
        }

        for insert in &part.inserts {
            let appearance = resolve(&insert.appearance);
            // freezing an insert's layer hides its whole block, and turning it off hides only the block's layer 0 entities
            if appearance.layer.is_frozen {
                self.on_hidden_layers += 1;
                continue;
            }
            let block = drawing
                .blocks
                .get(&table_key(&insert.block_name))
                .ok_or_else(|| {
                    IngestError::ParseError(format!(
                        "INSERT names block {}, which the drawing does not define",
                        insert.block_name
                    ))
                })?;
            if depth >= MAX_INSERT_DEPTH {
                return Err(IngestError::ParseError(format!(
                    "INSERT of {} nests blocks deeper than {MAX_INSERT_DEPTH} levels, \
                     or a block inserts itself",
                    insert.block_name
                )));
            }
            let placed_insert = PlacedInsert {
                block_name: &insert.block_name,
                appearance,
            };
            for row in 0..insert.rows {
                for column in 0..insert.columns {
                    self.placed_blocks += 1;
                    if self.placed_blocks > MAX_BLOCK_PLACEMENTS {
                        return Err(IngestError::ParseError(format!(
                            "INSERTs place more than {MAX_BLOCK_PLACEMENTS} blocks"
                        )));
                    }
                    let block_transform =
                        transform.times(insert.transform(column, row, block.base_point));
                    self.place(
                        &block.part,
                        &block_transform,
                        Some(placed_insert),
                        depth + 1,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn place_surface(
        &mut self,
        surface: &Surface,
        transform: &Affine,
        appearance: ResolvedAppearance,
        within: Option<PlacedInsert>,
    ) -> Result<(), IngestError> {
        let mirroring = transform.is_mirroring();
        let mesh = MeshData {
            positions: surface
                .geometry
                .positions
                .iter()
                .map(|&position| transform.apply(position))
                .collect(),
            normals: surface
                .geometry
                .normals
                .iter()
                .map(|&normal| {
                    transform
                        .apply_normal(normal)
                        .map(|component| component as f32)
                })
                .collect(),
            texcoords: Vec::new(),
            indices: surface
                .geometry
                .triangles
                .iter()
                // a mirroring transform turns counter-clockwise triangles clockwise
                .flat_map(|&[a, b, c]| if mirroring { [a, c, b] } else { [a, b, c] })
                .collect(),
            name: self.name.clone(),
            material: None,
            asset_id: None,
            class: None,
            storey: None,
            element_color: Some(appearance.vertex_color()),
            drawing: Some(Box::new(DrawingProperties {
                layer: appearance.layer_name.to_string(),
                handle: surface.handle.clone(),
                entity_type: surface.kind.to_string(),
                block: within.map(|insert| insert.block_name.to_string()),
            })),
            // a drawing's faces and extruded lines are open surfaces seen from both sides
            double_sided: true,
        };
        self.placed_bytes += bytes_held_by_mesh(&mesh);
        if self.stored_bytes + self.placed_bytes > self.max_bytes_held {
            return Err(IngestError::TooLarge(format!(
                "the drawing's surfaces take {} bytes and its {} drawn features at least {} more, past \
                 the {} byte limit",
                self.stored_bytes,
                self.meshes.len() + 1,
                self.placed_bytes,
                self.max_bytes_held
            )));
        }
        self.meshes.push(mesh);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acis::decipher;
    use crate::acis::tests::{PIPE, as_sab, sat};
    use tiletopia_core::mesh_tiler::{MeshTilingConfig, tile_meshes};

    const MILLIMETRES: &str = "4";
    const UNITLESS: &str = "0";

    type Groups = &'static [(i32, &'static str)];

    fn write_dxf(
        dir: &Path,
        insertion_units: &str,
        blocks: Groups,
        entities: &[Groups],
    ) -> std::path::PathBuf {
        let blocks_start: Groups = &[(0, "SECTION"), (2, "BLOCKS")];
        let entities_start: Groups = &[(0, "ENDSEC"), (0, "SECTION"), (2, "ENTITIES")];
        let end: Groups = &[(0, "ENDSEC"), (0, "EOF")];
        let sections: String = [blocks_start, blocks, entities_start]
            .into_iter()
            .chain(entities.iter().copied())
            .chain([end])
            .flatten()
            .map(|(code, value)| format!("{code}\n{value}\n"))
            .collect();
        let text = format!(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n{insertion_units}\n0\nENDSEC\n{sections}"
        );
        let path = dir.join("drawing.dxf");
        std::fs::write(&path, text).unwrap();
        path
    }

    #[rustfmt::skip]
    const INNER_QUAD_INSERTED_BY_OUTER_BLOCK: Groups = &[
        (0, "BLOCK"), (2, "inner"), (10, "0"), (20, "0"), (30, "0"),
        (0, "3DFACE"),
        (10, "0"), (20, "0"), (30, "0"),
        (11, "1000"), (21, "0"), (31, "0"),
        (12, "1000"), (22, "1000"), (32, "0"),
        (13, "0"), (23, "1000"), (33, "0"),
        (0, "ENDBLK"),
        (0, "BLOCK"), (2, "outer"), (10, "0"), (20, "0"), (30, "0"),
        (0, "INSERT"), (2, "inner"),
        (10, "1000"), (20, "0"), (30, "0"),
        (41, "2"), (42, "2"), (43, "2"),
        (0, "ENDBLK"),
    ];

    #[rustfmt::skip]
    const THREE_CORNERED_FACE: Groups = &[
        (0, "3DFACE"),
        (10, "0"), (20, "0"), (30, "0"),
        (11, "1000"), (21, "0"), (31, "0"),
        (12, "0"), (22, "1000"), (32, "0"),
        (13, "0"), (23, "1000"), (33, "0"),
    ];

    #[rustfmt::skip]
    const POLYFACE_QUAD_AND_TRIANGLE: Groups = &[
        (0, "POLYLINE"), (66, "1"), (10, "0"), (20, "0"), (30, "0"),
        (70, "64"), (71, "5"), (72, "2"),
        (0, "VERTEX"), (10, "10000"), (20, "0"), (30, "0"), (70, "192"),
        (0, "VERTEX"), (10, "11000"), (20, "0"), (30, "0"), (70, "192"),
        (0, "VERTEX"), (10, "11000"), (20, "1000"), (30, "0"), (70, "192"),
        (0, "VERTEX"), (10, "10000"), (20, "1000"), (30, "0"), (70, "192"),
        (0, "VERTEX"), (10, "10000"), (20, "0"), (30, "2000"), (70, "192"),
        (0, "VERTEX"), (10, "0"), (20, "0"), (30, "0"), (70, "128"),
        (71, "1"), (72, "2"), (73, "3"), (74, "4"),
        (0, "VERTEX"), (10, "0"), (20, "0"), (30, "0"), (70, "128"),
        (71, "1"), (72, "2"), (73, "-5"),
        (0, "SEQEND"),
    ];

    #[rustfmt::skip]
    const OUTER_BLOCK_TURNED_AND_LIFTED: Groups = &[
        (0, "INSERT"), (2, "outer"),
        (10, "20000"), (20, "0"), (30, "5000"), (50, "90"),
    ];

    #[test]
    fn a_polyline_whose_arcs_pass_the_byte_limit_is_refused() {
        let quarter_turns = "10\n0\n20\n0\n42\n0.4142\n10\n1\n20\n1\n42\n0.4142\n".repeat(1000);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawing.dxf");
        std::fs::write(
            &path,
            format!(
                "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n6\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n\
                 0\nLWPOLYLINE\n39\n3\n{quarter_turns}0\nENDSEC\n0\nEOF\n"
            ),
        )
        .unwrap();
        // 1999 quarter arcs of 23 steps each have two wall vertices a step
        let vertices = 1999 * 23 * 2;

        let held_at_least = u64::try_from(vertices).unwrap() * BYTES_HELD_PER_VERTEX;
        assert!(matches!(
            read(&path, held_at_least, None),
            Err(IngestError::TooLarge(_))
        ));
        let meshes = read(&path, 4 * held_at_least, None).unwrap();
        assert_eq!(meshes[0].positions.len(), vertices + 2);
    }

    #[test]
    fn a_polygon_mesh_whose_size_overflows_is_refused() {
        let mut geometry = Geometry {
            positions: vec![[0.0; 3]; 4],
            ..Geometry::default()
        };

        let refused = add_polygon_mesh(&mut geometry, (1 << 62) + 1, 4, 0);

        assert!(matches!(refused, Err(IngestError::ParseError(_))));
    }

    const LINE: Groups = &[(0, "LINE"), (10, "0"), (20, "0"), (11, "1"), (21, "1")];

    #[test]
    fn faces_a_polyface_and_a_nested_insert_tile_to_their_triangles_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dxf(
            dir.path(),
            MILLIMETRES,
            INNER_QUAD_INSERTED_BY_OUTER_BLOCK,
            &[
                THREE_CORNERED_FACE,
                POLYFACE_QUAD_AND_TRIANGLE,
                OUTER_BLOCK_TURNED_AND_LIFTED,
                LINE,
            ],
        );

        let meshes: Vec<tiletopia_core::mesh_tiler::MeshData> = read(&path, u64::MAX, None)
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();
        let config = MeshTilingConfig {
            content_y_up: true,
            ..Default::default()
        };
        let output = dir.path().join("tiles_out");
        let stats = tile_meshes(&meshes, &output, &config).unwrap();
        // one from the triangle face, three from the polyface, two from the nested quad
        assert_eq!(stats.total_triangles, 6);

        let tileset: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(output.join("tileset.json")).unwrap())
                .unwrap();
        let bounding_box: Vec<f64> = tileset["root"]["boundingVolume"]["box"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_f64().unwrap())
            .collect();
        // x runs 0 to 20 m, y 0 to 3 m and z 0 to 5 m: the nested quad lands at x 18 to 20, y 1 to 3, z 5
        #[rustfmt::skip]
        let expected = [
            10.0, 1.5, 2.5,
            10.0, 0.0, 0.0,
            0.0, 1.5, 0.0,
            0.0, 0.0, 2.5,
        ];
        for (actual, expected) in bounding_box.iter().zip(expected) {
            assert!(
                (actual - expected).abs() < 1e-4,
                "{bounding_box:?} is not {expected:?}"
            );
        }
    }

    #[test]
    fn a_drawing_of_only_2d_entities_fails_naming_that() {
        let dir = tempfile::tempdir().unwrap();
        #[rustfmt::skip]
        let flat_entities: Groups = &[
            (0, "LWPOLYLINE"), (90, "2"), (10, "0"), (20, "0"), (10, "1"), (20, "1"),
            (0, "TEXT"), (10, "0"), (20, "0"), (40, "1"), (1, "label"),
            (0, "HATCH"), (2, "SOLID"),
        ];
        let path = write_dxf(dir.path(), MILLIMETRES, &[], &[LINE, flat_entities]);

        let error = read(&path, u64::MAX, None).unwrap_err().to_string();
        assert!(error.contains("no 3D geometry"), "{error}");
        assert!(error.contains("1 LINE"), "{error}");
        assert!(error.contains("1 TEXT"), "{error}");
    }

    fn largest_x(meshes: &[MeshData]) -> f64 {
        meshes
            .iter()
            .flat_map(|mesh| mesh.positions.iter())
            .map(|position| position[0])
            .fold(f64::MIN, f64::max)
    }

    #[test]
    fn a_unitless_drawing_is_refused_until_the_units_field_names_its_unit() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dxf(dir.path(), UNITLESS, &[], &[THREE_CORNERED_FACE]);

        let error = read(&path, u64::MAX, None).unwrap_err().to_string();
        assert!(error.contains("$INSUNITS"), "{error}");
        assert!(error.contains("units field"), "{error}");

        let millimetres = DrawingUnit::named("millimetres").unwrap();
        let meshes = read(&path, u64::MAX, Some(millimetres)).unwrap();
        assert_eq!(largest_x(&meshes), 1.0);
    }

    #[test]
    fn a_units_field_that_disagrees_with_insunits_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_dxf(dir.path(), MILLIMETRES, &[], &[THREE_CORNERED_FACE]);

        let inches = DrawingUnit::named("inches").unwrap();
        let error = read(&path, u64::MAX, Some(inches)).unwrap_err().to_string();
        assert!(error.contains("millimetres"), "{error}");
        assert!(error.contains("inches"), "{error}");

        let millimetres = DrawingUnit::named("millimetres").unwrap();
        assert_eq!(
            largest_x(&read(&path, u64::MAX, Some(millimetres)).unwrap()),
            1.0
        );
    }

    #[test]
    fn a_unit_name_off_the_insunits_table_is_refused() {
        let error = DrawingUnit::named("furlongs").unwrap_err().to_string();
        assert!(error.contains("millimetres"), "{error}");
    }

    #[rustfmt::skip]
    const LAYER_TABLE: Groups = &[
        (0, "SECTION"), (2, "TABLES"), (0, "TABLE"), (2, "LAYER"),
        (0, "LAYER"), (2, "Walls"), (70, "0"), (62, "1"),
        (1001, "AcCmTransparency"), (1071, "33554559"),
        (0, "LAYER"), (2, "Pipes"), (70, "0"), (62, "5"), (420, "8388608"),
        (1001, "AcCmTransparency"), (1071, "0"),
        (0, "LAYER"), (2, "Off"), (70, "0"), (62, "-3"),
        (0, "LAYER"), (2, "Frozen"), (70, "1"), (62, "3"),
        (0, "ENDTAB"), (0, "ENDSEC"),
    ];

    const METRES_HEADER: Groups = &[
        (0, "SECTION"),
        (2, "HEADER"),
        (9, "$INSUNITS"),
        (70, "6"),
        (0, "ENDSEC"),
    ];

    fn drawing_groups(blocks: Groups, entities: Groups) -> Vec<(i32, &'static str)> {
        [
            METRES_HEADER,
            LAYER_TABLE,
            &[(0, "SECTION"), (2, "BLOCKS")],
            blocks,
            &[(0, "ENDSEC"), (0, "SECTION"), (2, "ENTITIES")],
            entities,
            &[(0, "ENDSEC"), (0, "EOF")],
        ]
        .concat()
    }

    fn text_dxf(groups: &[(i32, &str)]) -> Vec<u8> {
        groups
            .iter()
            .map(|(code, value)| format!("{code}\n{value}\n"))
            .collect::<String>()
            .into_bytes()
    }

    fn binary_dxf(groups: &[(i32, &str)], one_byte_codes: bool) -> Vec<u8> {
        let mut bytes = b"AutoCAD Binary DXF\r\n\x1a\0".to_vec();
        for &(code, value) in groups {
            if !one_byte_codes {
                bytes.extend((code as i16).to_le_bytes());
            } else if code < 255 {
                bytes.push(code as u8);
            } else {
                bytes.push(255);
                bytes.extend((code as i16).to_le_bytes());
            }
            match code {
                310 => {
                    bytes.push((value.len() / 2) as u8);
                    bytes.extend(
                        (0..value.len())
                            .step_by(2)
                            .map(|digit| u8::from_str_radix(&value[digit..digit + 2], 16).unwrap()),
                    );
                }
                10..=59 | 210..=239 => bytes.extend(value.parse::<f64>().unwrap().to_le_bytes()),
                60..=79 => bytes.extend(value.parse::<i16>().unwrap().to_le_bytes()),
                90..=99 | 420..=449 | 1071 => {
                    bytes.extend(value.parse::<i32>().unwrap().to_le_bytes());
                }
                _ => {
                    bytes.extend(value.as_bytes());
                    bytes.push(0);
                }
            }
        }
        bytes
    }

    fn read_bytes(bytes: &[u8]) -> Result<Vec<MeshData>, IngestError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawing.dxf");
        std::fs::write(&path, bytes).unwrap();
        read(&path, u64::MAX, None)
    }

    fn area(mesh: &MeshData) -> f64 {
        mesh.indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|corners| {
                let [a, b, c] = corners.map(|corner| mesh.positions[corner as usize]);
                let edge = |to: [f64; 3]| [to[0] - a[0], to[1] - a[1], to[2] - a[2]];
                let normal = cross(edge(b), edge(c));
                normal.iter().map(|part| part * part).sum::<f64>().sqrt() / 2.0
            })
            .sum()
    }

    fn enclosed_volume(mesh: &MeshData) -> f64 {
        mesh.indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|corners| {
                let [a, b, c] = corners.map(|corner| mesh.positions[corner as usize]);
                let normal = cross(b, c);
                (a[0] * normal[0] + a[1] * normal[1] + a[2] * normal[2]) / 6.0
            })
            .sum()
    }

    fn bounds(mesh: &MeshData) -> [[f64; 3]; 2] {
        let mut bounds = [[f64::MAX; 3], [f64::MIN; 3]];
        for position in &mesh.positions {
            for axis in 0..3 {
                bounds[0][axis] = bounds[0][axis].min(position[axis]);
                bounds[1][axis] = bounds[1][axis].max(position[axis]);
            }
        }
        bounds
    }

    fn assert_close(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() < tolerance,
            "{actual} is not {expected}"
        );
    }

    #[rustfmt::skip]
    const THICK_ENTITIES: Groups = &[
        (0, "LINE"), (5, "A1"), (8, "Walls"), (39, "3"),
        (10, "0"), (20, "0"), (30, "0"), (11, "4"), (21, "0"), (31, "0"),
        // two half circle bulges, drawn from below and extruded towards negative x
        (0, "LWPOLYLINE"), (5, "A2"), (8, "pipes"), (90, "2"), (70, "1"), (38, "10"), (39, "-2"),
        (10, "-1"), (20, "0"), (42, "1"), (10, "1"), (20, "0"), (42, "1"),
        (210, "1"), (220, "0"), (230, "0"),
        (0, "CIRCLE"), (5, "A3"), (8, "0"), (62, "3"), (39, "-5"),
        (10, "0"), (20, "0"), (30, "0"), (40, "2"),
        (0, "SOLID"), (5, "A4"), (420, "255"), (62, "1"), (440, "33554496"), (39, "1"),
        (10, "0"), (20, "0"), (30, "0"), (11, "2"), (21, "0"), (31, "0"),
        (12, "0"), (22, "1"), (32, "0"), (13, "2"), (23, "1"), (33, "0"),
        (0, "ARC"), (5, "A5"), (39, "1"),
        (10, "0"), (20, "0"), (30, "0"), (40, "2"), (50, "270"), (51, "90"),
        (0, "POLYLINE"), (5, "A6"), (39, "1"), (10, "0"), (20, "0"), (30, "7"),
        (0, "VERTEX"), (10, "0"), (20, "0"), (30, "7"),
        (0, "VERTEX"), (10, "3"), (20, "0"), (30, "7"),
        (0, "VERTEX"), (10, "3"), (20, "4"), (30, "7"),
        (0, "SEQEND"),
    ];

    #[test]
    fn two_dimensional_entities_extrude_by_their_thickness_along_their_extrusion_direction() {
        let meshes = read_bytes(&text_dxf(&drawing_groups(&[], THICK_ENTITIES))).unwrap();
        let [line, pipe, circle, solid, arc, polyline] = meshes.as_slice() else {
            panic!("{} meshes", meshes.len());
        };
        let half_turn = std::f64::consts::PI;

        assert_close(area(line), 12.0, 1e-9);
        assert_eq!(bounds(line), [[0.0; 3], [4.0, 0.0, 3.0]]);

        assert_close(area(pipe), 2.0 * half_turn * 2.0, 0.01);
        let [low, high] = bounds(pipe);
        for (actual, expected) in low
            .iter()
            .chain(&high)
            .zip([8.0, -1.0, -1.0, 10.0, 1.0, 1.0])
        {
            assert_close(*actual, expected, 1e-3);
        }

        let circle_area = 2.0 * half_turn * 2.0 * 5.0 + 2.0 * half_turn * 4.0;
        assert_close(area(circle), circle_area, 0.05);
        // a positive volume needs every wall and cap to face outward
        assert_close(enclosed_volume(circle), half_turn * 4.0 * 5.0, 0.1);
        assert_eq!(bounds(circle)[0][2], -5.0);

        assert_close(area(solid), 2.0 * 2.0 + 6.0, 1e-9);
        assert_close(enclosed_volume(solid), 2.0, 1e-9);

        assert_close(area(arc), half_turn * 2.0, 0.01);
        assert_close(bounds(arc)[1][0], 2.0, 0.01);
        assert_close(bounds(arc)[0][0], 0.0, 1e-9);

        assert_close(area(polyline), 7.0, 1e-9);
        assert_eq!(bounds(polyline), [[0.0, 0.0, 7.0], [3.0, 4.0, 8.0]]);
    }

    #[test]
    fn colors_come_from_the_entity_then_its_layer() {
        let meshes = read_bytes(&text_dxf(&drawing_groups(&[], THICK_ENTITIES))).unwrap();
        let colors: Vec<[u8; 4]> = meshes
            .iter()
            .map(|mesh| mesh.element_color.unwrap())
            .collect();
        // srgb 128 is 55 in linear light
        assert_eq!(
            colors,
            [
                [255, 0, 0, 127],
                [55, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 64],
                [255; 4],
                [255; 4],
            ]
        );
    }

    #[test]
    fn a_binary_dxf_reads_the_same_as_the_text_one() {
        let groups = drawing_groups(INNER_QUAD_INSERTED_BY_OUTER_BLOCK, THICK_ENTITIES);
        let text = read_bytes(&text_dxf(&groups)).unwrap();
        for one_byte_codes in [true, false] {
            let binary = read_bytes(&binary_dxf(&groups, one_byte_codes)).unwrap();
            assert_eq!(binary.len(), text.len());
            for (binary, text) in binary.iter().zip(&text) {
                assert_eq!(binary.positions, text.positions);
                assert_eq!(binary.indices, text.indices);
                assert_eq!(binary.element_color, text.element_color);
                assert_eq!(binary.drawing, text.drawing);
            }
        }
    }

    #[test]
    fn a_binary_dxf_cut_inside_a_group_fails_naming_the_byte() {
        let mut bytes = binary_dxf(&drawing_groups(&[], THICK_ENTITIES), false);
        bytes.truncate(bytes.len() - 100);
        let error = read_bytes(&bytes).unwrap_err().to_string();
        assert!(error.contains("DXF byte"), "{error}");
    }

    #[rustfmt::skip]
    const BLOCK_OF_THREE_LINES: Groups = &[
        (0, "BLOCK"), (2, "Column"), (10, "0"), (20, "0"), (30, "0"),
        (0, "LINE"), (5, "B1"), (8, "0"), (62, "0"), (440, "16777216"), (39, "1"),
        (10, "0"), (20, "0"), (30, "0"), (11, "1"), (21, "0"), (31, "0"),
        (0, "LINE"), (5, "B2"), (8, "0"), (39, "1"),
        (10, "0"), (20, "0"), (30, "0"), (11, "1"), (21, "0"), (31, "0"),
        (0, "LINE"), (5, "B3"), (8, "Walls"), (39, "1"),
        (10, "0"), (20, "0"), (30, "0"), (11, "1"), (21, "0"), (31, "0"),
        (0, "ENDBLK"),
    ];

    fn drawing_of(mesh: &MeshData) -> (&str, Option<&str>, &str, Option<&str>) {
        let drawing = mesh.drawing.as_ref().unwrap();
        (
            &drawing.layer,
            drawing.handle.as_deref(),
            &drawing.entity_type,
            drawing.block.as_deref(),
        )
    }

    #[test]
    fn block_entities_take_the_layer_and_the_by_block_color_of_their_insert() {
        #[rustfmt::skip]
        let insert: Groups = &[
            (0, "INSERT"), (2, "COLUMN"), (8, "Pipes"), (62, "2"), (440, "33554442"),
            (10, "0"), (20, "0"), (30, "0"),
        ];
        let meshes = read_bytes(&text_dxf(&drawing_groups(BLOCK_OF_THREE_LINES, insert))).unwrap();
        let drawn: Vec<_> = meshes
            .iter()
            .map(|mesh| (drawing_of(mesh), mesh.element_color.unwrap()))
            .collect();
        let block = Some("COLUMN");
        assert_eq!(
            drawn,
            [
                (("Pipes", Some("B1"), "LINE", block), [255, 255, 0, 10]),
                (("Pipes", Some("B2"), "LINE", block), [55, 0, 0, 255]),
                (("Walls", Some("B3"), "LINE", block), [255, 0, 0, 127]),
            ]
        );
    }

    #[test]
    fn entities_that_are_not_drawn_are_left_out() {
        #[rustfmt::skip]
        let entities: Groups = &[
            // the insert's layer hides its layer 0 lines when off and the whole block when frozen
            (0, "INSERT"), (2, "Column"), (8, "OFF"), (10, "0"), (20, "0"), (30, "0"),
            (0, "INSERT"), (2, "Column"), (8, "Frozen"), (10, "0"), (20, "0"), (30, "0"),
            (0, "INSERT"), (2, "Column"), (60, "1"), (10, "0"), (20, "0"), (30, "0"),
            (0, "CIRCLE"), (8, "Off"), (39, "1"), (10, "0"), (20, "0"), (40, "1"),
            (0, "CIRCLE"), (8, "Frozen"), (39, "1"), (10, "0"), (20, "0"), (40, "1"),
            (0, "CIRCLE"), (8, "Walls"), (60, "1"), (39, "1"), (10, "0"), (20, "0"), (40, "1"),
            (0, "CIRCLE"), (8, "Walls"), (67, "1"), (39, "1"), (10, "0"), (20, "0"), (40, "1"),
            (0, "3DSOLID"), (8, "Frozen"), (1, "sat data"),
        ];
        let meshes =
            read_bytes(&text_dxf(&drawing_groups(BLOCK_OF_THREE_LINES, entities))).unwrap();
        let drawn: Vec<_> = meshes.iter().map(drawing_of).collect();
        assert_eq!(drawn, [("Walls", Some("B3"), "LINE", Some("Column"))]);
    }

    fn drawing_with_a_pipe(shape_is_binary: bool) -> Vec<(i32, String)> {
        let shape = sat(PIPE);
        let cipher = String::from_utf8(decipher(&shape)).unwrap();
        #[rustfmt::skip]
        let entities: Groups = &[
            (0, "INSERT"), (2, "Column"), (8, "Pipes"), (10, "10"), (20, "0"), (30, "0"),
            // a negative scale turns the block inside out
            (41, "-1"), (42, "1"), (43, "1"),
        ];
        let mut groups: Vec<(i32, String)> = drawing_groups(&[], &[])
            .into_iter()
            .map(|(code, value)| (code, value.to_string()))
            .collect();
        let entities_at = groups
            .iter()
            .position(|group| group.1 == "ENTITIES")
            .unwrap()
            + 1;
        let blocks_at = groups.iter().position(|group| group.1 == "BLOCKS").unwrap() + 1;
        let end = groups.len() - 1;
        let owned = |groups: &[(i32, &str)]| -> Vec<(i32, String)> {
            groups
                .iter()
                .map(|(code, value)| (*code, value.to_string()))
                .collect()
        };
        if shape_is_binary {
            let mut section = owned(&[
                (0, "SECTION"),
                (2, "ACDSDATA"),
                (0, "ACDSRECORD"),
                (90, "1"),
                (2, "AcDbDs::ID"),
                (320, "0A1"),
                (2, "ASM_Data"),
            ]);
            for bytes in as_sab(&shape).chunks(100) {
                let digits = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
                section.push((310, digits));
            }
            section.push((0, "ENDSEC".to_string()));
            groups.splice(end..end, section);
        }
        groups.splice(entities_at..entities_at, owned(entities));
        let mut block = owned(&[
            (0, "BLOCK"),
            (2, "Column"),
            (0, "3DSOLID"),
            (5, "A1"),
            (8, "0"),
        ]);
        if !shape_is_binary {
            for line in cipher.lines() {
                // group 3 carries on a line too long for one group
                let (start, rest) = line.split_at(line.len().min(20));
                block.push((1, start.replace('^', "^ ")));
                block.push((3, rest.replace('^', "^ ")));
            }
        }
        block.push((0, "ENDBLK".to_string()));
        groups.splice(blocks_at..blocks_at, block);
        groups
    }

    #[test]
    fn a_solid_in_a_mirrored_block_keeps_its_volume_layer_handle_and_face_colors() {
        for shape_is_binary in [false, true] {
            let groups = drawing_with_a_pipe(shape_is_binary);
            let groups: Vec<(i32, &str)> = groups
                .iter()
                .map(|(code, value)| (*code, value.as_str()))
                .collect();
            for bytes in [text_dxf(&groups), binary_dxf(&groups, false)] {
                let meshes = read_bytes(&bytes).unwrap();
                let block = Some("Column");
                let drawn: Vec<_> = meshes
                    .iter()
                    .map(|mesh| (drawing_of(mesh), mesh.element_color.unwrap()))
                    .collect();
                assert_eq!(
                    drawn,
                    [
                        (("Pipes", Some("A1"), "3DSOLID", block), [55, 0, 0, 255]),
                        (("Pipes", Some("A1"), "3DSOLID", block), [255, 0, 8, 255]),
                    ]
                );
                let volume: f64 = meshes.iter().map(enclosed_volume).sum();
                assert_close(volume, 15.0 * std::f64::consts::PI, 0.5);
                assert_eq!(meshes[1].normals.len(), meshes[1].positions.len());
                for (position, normal) in meshes[1].positions.iter().zip(&meshes[1].normals) {
                    // the hole's outside faces its axis, at x = 10
                    assert_close(f64::from(normal[0]), 10.0 - position[0], 1e-6);
                }
            }
        }
    }

    #[test]
    fn a_solid_that_cannot_be_drawn_is_named_and_the_rest_is_drawn() {
        let read_solids = |solids: &[(i32, &str)], face: Groups| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("drawing.dxf");
            let groups = drawing_groups(&[], &[]);
            let at = groups
                .iter()
                .position(|group| group.1 == "ENTITIES")
                .unwrap()
                + 1;
            let groups = [&groups[..at], solids, face, &groups[at..]].concat();
            std::fs::write(&path, text_dxf(&groups)).unwrap();
            read_elements(&path, u64::MAX, None)
        };
        let solids = [
            (0, "3DSOLID"),
            (5, "2B"),
            (1, "no shape"),
            (0, "BODY"),
            (5, "2C"),
        ];
        let elements = read_solids(&solids, THREE_CORNERED_FACE).unwrap();
        assert_eq!(elements.meshes.len(), 1);
        let lost = elements.lost_geometry.unwrap();
        assert!(
            lost.starts_with("1 3DSOLID, 1 BODY lost geometry"),
            "{lost}"
        );
        assert!(
            lost.contains("BODY 2C: the drawing has no ACIS data for it"),
            "{lost}"
        );

        let error = read_solids(&solids, &[]).err().unwrap().to_string();
        assert!(error.contains("3DSOLID 2B: damaged ACIS data"), "{error}");
    }

    #[test]
    fn faces_of_one_layer_and_color_are_one_feature_without_a_handle() {
        #[rustfmt::skip]
        let faces: Groups = &[
            (0, "3DFACE"), (5, "C1"), (8, "Walls"),
            (10, "0"), (20, "0"), (30, "0"), (11, "1"), (21, "0"), (31, "0"),
            (12, "0"), (22, "1"), (32, "0"), (13, "0"), (23, "1"), (33, "0"),
            (0, "3DFACE"), (5, "C2"), (8, "Pipes"),
            (10, "0"), (20, "0"), (30, "0"), (11, "1"), (21, "0"), (31, "0"),
            (12, "0"), (22, "1"), (32, "0"), (13, "0"), (23, "1"), (33, "0"),
            (0, "3DFACE"), (5, "C3"), (8, "Walls"),
            (10, "1"), (20, "0"), (30, "0"), (11, "1"), (21, "1"), (31, "0"),
            (12, "0"), (22, "1"), (32, "0"), (13, "0"), (23, "1"), (33, "0"),
        ];
        let meshes = read_bytes(&text_dxf(&drawing_groups(&[], faces))).unwrap();
        let drawn: Vec<_> = meshes
            .iter()
            .map(|mesh| (drawing_of(mesh), mesh.indices.len() / 3))
            .collect();
        assert_eq!(
            drawn,
            [
                (("Walls", None, "3DFACE", None), 2),
                (("Pipes", Some("C2"), "3DFACE", None), 1),
            ]
        );
    }

    #[test]
    fn layer_names_decode_from_the_code_page_and_unicode_escapes() {
        let mut dxf = b"0\nSECTION\n2\nHEADER\n9\n$ACADVER\n1\nAC1015\n9\n$DWGCODEPAGE\n3\nANSI_1252\n9\n$INSUNITS\n70\n6\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n0\nLINE\n8\n".to_vec();
        dxf.extend(b"T\xfcr \\U+6728\n39\n1\n10\n0\n20\n0\n30\n0\n11\n1\n21\n0\n31\n0\n0\nENDSEC\n0\nEOF\n");
        let meshes = read_bytes(&dxf).unwrap();
        assert_eq!(drawing_of(&meshes[0]).0, "Tür 木");
    }

    #[test]
    fn many_small_circles_stop_at_the_byte_limit_while_the_file_is_read() {
        #[rustfmt::skip]
        let circle: Groups = &[(0, "CIRCLE"), (39, "1"), (10, "0"), (20, "0"), (30, "0"), (40, "1")];
        let circles: Groups = Box::leak(circle.repeat(100).into_boxed_slice());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("circles.dxf");
        std::fs::write(&path, text_dxf(&drawing_groups(&[], circles))).unwrap();
        assert!(matches!(
            read(&path, 1_000_000, None),
            Err(IngestError::TooLarge(_))
        ));
        assert_eq!(read(&path, u64::MAX, None).unwrap().len(), 100);
    }
}
