//! IFC geometry reader.

use crate::crs_detect::{WGS84_GEOGRAPHIC_3D_EPSG, parse_epsg_code};
use crate::dxf_reader::cross;
use crate::ifc_elements::{IfcScan, RelationRecord, ScannedRelation, ScannedSpan};
use crate::ifc_openings::cut_openings;
use crate::{BYTES_HELD_PER_MESH, BYTES_HELD_PER_VERTEX, IngestError, MeshData};
use ifc_lite_core::{
    AttributeValue, DecodedEntity, EXPORTER_STRATUM_ALIASES, EntityDecoder, EntityIndex,
    EntityScanner, GeoRefExtractor, GeoRefSource, GeoReference, GeoReferenceDetails, IfcType,
    RtcVerdict, build_entity_index, ifc_type_from_keyword, is_geometry_job, keyword_eq, slot,
};
use ifc_lite_geometry::representation::{
    Flow, NestedMaps, RepresentationWalk, Select, WalkCtx, WalkRefusal, WalkVisitor,
};
use ifc_lite_geometry::{
    BoolFailureReason, GeometryRouter, Mesh, SubMeshCollection, calculate_normals,
    format_unsupported_breakdown, orient_mesh_outward_verdict, resolve_void_index,
};
use ifc_lite_processing::prepass::{PrepassSpans, ResolveOptions, resolve_prepass};
use ifc_lite_processing::style::{
    Rgba, build_material_style_index, default_color_for_type, element_material_fallback_color,
    resolve_element_color, resolve_submesh_color,
};
use memmap2::Mmap;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_core::crs::{Coord3D, CrsDef, Route, SourcePoint, Transformer};
use tiletopia_core::spatial::{enu_to_ecef_matrix, geodetic_to_ecef};
use tiletopia_core::tiling_progress::{TilingProgress, TilingStopped};

/// 0-based attribute positions every IfcRoot subtype shares.
const GLOBAL_ID_INDEX: usize = 0;
const NAME_INDEX: usize = 2;

const MOST_DROPPED_ELEMENT_REASONS: usize = 5;

#[derive(Debug, Default)]
pub struct DroppedElements {
    pub count: usize,
    pub first_reasons: Vec<String>,
}

impl DroppedElements {
    fn record(&mut self, reason: String) {
        self.count += 1;
        if self.first_reasons.len() < MOST_DROPPED_ELEMENT_REASONS {
            self.first_reasons.push(reason);
        }
    }

    pub fn summary(&self) -> Option<String> {
        (self.count > 0).then(|| {
            format!(
                "{} IFC elements lost geometry, first reasons: {}",
                self.count,
                self.first_reasons.join(" | ")
            )
        })
    }
}

pub struct IfcElements {
    pub meshes: Vec<MeshData>,
    pub dropped: DroppedElements,
    pub scan: IfcScan,
}

pub fn mapped_ifc(path: &Path) -> Result<Mmap, IngestError> {
    let file = std::fs::File::open(path)?;
    // job inputs are never rewritten after the upload that queues their job
    unsafe { Mmap::map(&file) }.map_err(IngestError::Io)
}

pub fn read(path: &Path, max_bytes_held: u64) -> Result<Vec<MeshData>, IngestError> {
    let elements = read_elements(&mapped_ifc(path)?, max_bytes_held)?;
    if let Some(summary) = elements.dropped.summary() {
        tracing::warn!("{}: {summary}", path.display());
    }
    Ok(elements.meshes)
}

pub struct IfcMeshBatch {
    pub meshes: Vec<MeshData>,
    pub completes_the_model: bool,
}

pub struct IfcMeshRead {
    pub dropped: DroppedElements,
    pub scan: IfcScan,
    pub cubic_metres_by_express_id: HashMap<u32, f64>,
}

pub fn for_each_mesh_batch(
    source: &[u8],
    max_bytes_held: u64,
    progress: &TilingProgress<'_>,
    mut on_batch: impl FnMut(&IfcScan, IfcMeshBatch) -> Result<(), IngestError>,
) -> Result<IfcMeshRead, IngestError> {
    stream_ifc_meshes(
        source,
        max_bytes_held,
        Rooms::LeftOut,
        true,
        |fraction_meshed| progress.reach(fraction_meshed),
        |scan, batch| on_batch(scan, batch).map(ControlFlow::Continue),
    )
}

pub fn first_mesh_batch(source: &[u8], max_bytes_held: u64) -> Result<IfcMeshBatch, IngestError> {
    let mut first = None;
    stream_ifc_meshes(
        source,
        max_bytes_held,
        Rooms::LeftOut,
        true,
        |_fraction_meshed| Ok(()),
        |_scan, batch| {
            first = Some(batch);
            Ok(ControlFlow::Break(()))
        },
    )?;
    Ok(first.expect("a model with no meshes is one empty batch"))
}

// UTM's central scale of 0.9996 is below this, and it moves a vertex 40 cm per km
const MOST_IGNORED_AXIS_FACTOR_DEVIATION: f64 = 0.001;

pub(crate) fn axis_factors_of_scan(
    source: &[u8],
    scan: &IfcScan,
) -> Result<Option<[f64; 3]>, IngestError> {
    axis_factors_of(&declared_of_scan(source, scan)?)
}

fn axis_factors_of(declared: &DeclaredGeoreference) -> Result<Option<[f64; 3]>, IngestError> {
    let Some((georef, _)) = &declared.map_conversion else {
        return Ok(None);
    };
    let is_not_one = |value: f64| (value - 1.0).abs() > MOST_IGNORED_AXIS_FACTOR_DEVIATION;
    let axis_factors = [georef.factor_x, georef.factor_y, georef.factor_z];
    if !axis_factors.into_iter().any(is_not_one) {
        return Ok(None);
    }
    if axis_factors.iter().any(|factor| *factor < 0.0) {
        return Err(IngestError::ParseError(format!(
            "the IFC's IfcMapConversionScaled factors {axis_factors:?} mirror the model, \
             which the tiler does not apply"
        )));
    }
    // ifc-lite meshes in metres, so the factors alone are the resize only where Scale converts the project unit to the map unit
    let map_unit_metres = georef.map_unit_scale.unwrap_or(declared.length_unit_metres);
    if is_not_one(georef.scale * map_unit_metres / declared.length_unit_metres) {
        return Err(IngestError::ParseError(format!(
            "the IFC's IfcMapConversionScaled factors {axis_factors:?} come with a Scale of {}, \
             which does not convert its project unit to its map unit, so the model's size is unknown",
            georef.scale
        )));
    }
    Ok(Some(axis_factors))
}

fn resize_mesh(mesh: &mut MeshData, axis_factors: [f64; 3]) {
    for position in &mut mesh.positions {
        *position = std::array::from_fn(|axis| position[axis] * axis_factors[axis]);
    }
    for normal in &mut mesh.normals {
        let resized: [f64; 3] =
            std::array::from_fn(|axis| f64::from(normal[axis]) / axis_factors[axis]);
        let length = resized
            .iter()
            .map(|component| component * component)
            .sum::<f64>()
            .sqrt();
        // ifc-lite's calculate_normals starts every vertex at zero and degenerate triangles add nothing
        if length > 0.0 {
            *normal = resized.map(|component| (component / length) as f32);
        }
    }
}

pub fn bytes_held_by_mesh(mesh: &MeshData) -> u64 {
    let drawing_bytes = mesh.drawing.as_ref().map_or(0, |drawing| {
        std::mem::size_of_val(drawing.as_ref())
            + drawing.layer.len()
            + drawing.handle.as_ref().map_or(0, String::len)
            + drawing.entity_type.len()
            + drawing.block.as_ref().map_or(0, String::len)
    });
    let text_bytes =
        mesh.name.len() + mesh.asset_id.as_ref().map_or(0, String::len) + drawing_bytes;
    let texture_bytes = mesh
        .material
        .as_ref()
        .and_then(|material| material.texture.as_ref())
        .map_or(0, |texture| texture.image_data.len());
    (mesh.positions.len() as u64)
        .saturating_mul(BYTES_HELD_PER_VERTEX)
        .saturating_add((mesh.indices.len() as u64).saturating_mul(4))
        .saturating_add(text_bytes as u64)
        .saturating_add(texture_bytes as u64)
        .saturating_add(BYTES_HELD_PER_MESH)
}

fn stored_element_color(color: [f32; 4]) -> [u8; 4] {
    let rgba = Rgba::from_array(color);
    let mut bytes = rgba.to_rgba8();
    // ifc-lite draws alpha from 0.95 up as opaque
    if !rgba.is_transparent() {
        bytes[3] = u8::MAX;
    }
    bytes
}

fn append_part(mesh: &mut MeshData, part: &Mesh) {
    let start = u32::try_from(mesh.positions.len()).expect("a part starts past u32::MAX");
    mesh.positions.extend(
        part.positions.as_chunks::<3>().0.iter().map(|position| {
            std::array::from_fn(|axis| f64::from(position[axis]) + part.origin[axis])
        }),
    );
    mesh.normals
        .extend(part.normals.as_chunks::<3>().0.iter().copied());
    mesh.indices
        .extend(part.indices.iter().map(|index| index + start));
}

#[derive(Clone, Copy, PartialEq)]
enum FaceSides {
    Outward,
    Both,
}

fn orient_outward(part: &mut Mesh) -> FaceSides {
    // the faces of IfcFaceBasedSurfaceModel and IfcShellBasedSurfaceModel can point either way
    let verdict = orient_mesh_outward_verdict(part);
    if verdict.flipped {
        calculate_normals(part);
    }
    if verdict.all_closed && verdict.all_orientable {
        FaceSides::Outward
    } else {
        FaceSides::Both
    }
}

fn meshes_of_styled_parts(
    parts: &SubMeshCollection,
    face_sides: &[FaceSides],
    mut direct_color: impl FnMut(u32) -> Option<[f32; 4]>,
    material_colors: Option<&[[f32; 4]]>,
    element_color: [f32; 4],
    name: String,
    asset_id: Option<String>,
) -> Vec<MeshData> {
    let mut cursor = 0usize;
    let mut meshes: Vec<MeshData> = Vec::new();
    let sided_parts = parts.sub_meshes.iter().zip(face_sides);
    for (part, sides) in sided_parts.filter(|(part, _)| !part.mesh.is_empty()) {
        let double_sided = *sides == FaceSides::Both;
        let color = stored_element_color(resolve_submesh_color(
            direct_color(part.geometry_id),
            material_colors,
            &mut cursor,
            element_color,
        ));
        if let Some(mesh) = meshes
            .iter_mut()
            .find(|mesh| mesh.element_color == Some(color))
        {
            append_part(mesh, &part.mesh);
            mesh.double_sided |= double_sided;
            continue;
        }
        let mut mesh = MeshData {
            positions: Vec::new(),
            normals: Vec::new(),
            texcoords: Vec::new(),
            indices: Vec::new(),
            name: name.clone(),
            material: None,
            asset_id: asset_id.clone(),
            class: None,
            storey: None,
            element_color: Some(color),
            drawing: None,
            double_sided,
        };
        append_part(&mut mesh, &part.mesh);
        meshes.push(mesh);
    }
    meshes
}

struct GeometryJob {
    id: u32,
    ifc_type: IfcType,
}

struct MeshOutcome {
    id: u32,
    meshes: Vec<MeshData>,
    cubic_metres: Option<f64>,
    dropped: Option<String>,
}

pub(crate) struct ScannedIfc {
    pub scan: IfcScan,
    style_spans: PrepassSpans,
    geometry_jobs: Vec<GeometryJob>,
    room_jobs: Vec<GeometryJob>,
    void_spans: Vec<(u32, usize, usize)>,
    aggregate_spans: Vec<(u32, usize, usize)>,
}

const RELATION_KEYWORDS: [&str; 7] = [
    "IFCRELCONTAINEDINSPATIALSTRUCTURE",
    "IFCRELAGGREGATES",
    "IFCRELNESTS",
    "IFCRELVOIDSELEMENT",
    "IFCRELDEFINESBYPROPERTIES",
    "IFCRELDEFINESBYTYPE",
    "IFCRELASSOCIATESMATERIAL",
];

pub(crate) fn scan_ifc(source: &[u8]) -> ScannedIfc {
    let mut index = EntityIndex::default();
    let mut style_spans = PrepassSpans::default();
    let mut products = Vec::new();
    let mut relations = Vec::new();
    let mut geometry_jobs = Vec::new();
    let mut room_jobs = Vec::new();
    let mut void_spans = Vec::new();
    let mut aggregate_spans = Vec::new();
    let mut georef_types = Vec::new();
    let mut representation_contexts = Vec::new();
    let mut scanner = EntityScanner::new(source);
    while let Some((id, type_name, start, end)) = scanner.next_entity() {
        index.insert(id, (start, end));
        style_spans.stash(type_name, id, start, end);
        if GEOREFERENCE_KEYWORDS
            .iter()
            .any(|keyword| keyword_eq(type_name, keyword))
        {
            georef_types.push((id, IfcType::from_str(type_name)));
        } else if keyword_eq(type_name, "IFCGEOMETRICREPRESENTATIONCONTEXT") {
            representation_contexts.push(id);
        }
        let ifc_type = ifc_type_from_keyword(type_name);
        if ifc_type == IfcType::IfcProject
            || ifc_type.is_subtype_of(IfcType::IfcProduct)
            || EXPORTER_STRATUM_ALIASES
                .iter()
                .any(|alias| keyword_eq(type_name, alias))
        {
            products.push(ScannedSpan {
                express_id: id,
                start,
                end,
            });
        }
        let record = if keyword_eq(type_name, "IFCBUILDINGSTOREY") {
            Some(RelationRecord::Storey)
        } else if RELATION_KEYWORDS
            .iter()
            .any(|keyword| keyword_eq(type_name, keyword))
        {
            Some(RelationRecord::Link)
        } else {
            None
        };
        if let Some(record) = record {
            relations.push(ScannedRelation {
                express_id: id,
                start,
                end,
                record,
            });
        }
        if keyword_eq(type_name, "IFCRELVOIDSELEMENT") {
            void_spans.push((id, start, end));
        } else if keyword_eq(type_name, "IFCRELAGGREGATES") {
            aggregate_spans.push((id, start, end));
        }
        // is_geometry_job follows the EXPRESS inheritance graph, so an IfcProduct
        // subtype no hardcoded list names still reaches the router
        if !is_geometry_job(type_name, &source[start..end]) {
            continue;
        }
        // ifc-lite meshes these volumes as solids that fill the rooms and holes they describe
        if ifc_type.is_subtype_of(IfcType::IfcSpace) {
            room_jobs.push(GeometryJob { id, ifc_type });
            continue;
        }
        if ifc_type.is_subtype_of(IfcType::IfcOpeningElement)
            || ifc_type.is_subtype_of(IfcType::IfcSpatialZone)
        {
            continue;
        }
        geometry_jobs.push(GeometryJob { id, ifc_type });
    }
    ScannedIfc {
        scan: IfcScan {
            index: Arc::new(index),
            products,
            relations,
            georef_types,
            representation_contexts,
        },
        style_spans,
        geometry_jobs,
        room_jobs,
        void_spans,
        aggregate_spans,
    }
}

const WORKER_DECODED_ENTITIES: usize = 1 << 14;

fn left_the_right_shape(reason: &BoolFailureReason) -> bool {
    match reason {
        BoolFailureReason::NoBoundsOverlap => true,
        // ifc-lite has no reason of its own for a cut it kept with an open edge
        BoolFailureReason::KernelError(message) => message.starts_with("open topology"),
        _ => false,
    }
}

fn is_point_line_or_text(item: &DecodedEntity, decoder: &mut EntityDecoder) -> bool {
    const TYPES_WITHOUT_SURFACE: [IfcType; 4] = [
        IfcType::IfcPoint,
        IfcType::IfcCurve,
        IfcType::IfcGeometricCurveSet,
        IfcType::IfcTextLiteral,
    ];
    let has_no_surface = |item: &DecodedEntity| {
        TYPES_WITHOUT_SURFACE
            .iter()
            .any(|parent| item.ifc_type.is_subtype_of(parent.clone()))
    };
    if item.ifc_type != IfcType::IfcGeometricSet {
        return has_no_surface(item);
    }
    item.get(slot::IfcGeometricSet::ELEMENTS.index())
        .and_then(|elements| decoder.resolve_ref_list(elements).ok())
        .is_some_and(|elements| elements.iter().all(has_no_surface))
}

#[derive(Default)]
struct SurfaceSearch {
    found: bool,
}

impl WalkVisitor for SurfaceSearch {
    fn item(
        &mut self,
        item: &DecodedEntity,
        _at: &WalkCtx<'_>,
        decoder: &mut EntityDecoder,
    ) -> Flow {
        self.found = !is_point_line_or_text(item, decoder);
        match self.found {
            true => Flow::Stop,
            false => Flow::Continue,
        }
    }

    fn refused(&mut self, _item: &DecodedEntity, _why: WalkRefusal, _ctx: &WalkCtx<'_>) {
        self.found = true;
    }
}

fn has_surface_to_mesh(element: &DecodedEntity, decoder: &mut EntityDecoder) -> bool {
    const MOST_NESTED_MAPS: u32 = 16;
    const MOST_ITEMS_READ: u32 = 1 << 12;
    let walk = RepresentationWalk {
        select: Select::Meshed,
        nested: NestedMaps::Expand {
            max_depth: MOST_NESTED_MAPS,
            max_levels: MOST_ITEMS_READ,
        },
    };
    let mut search = SurfaceSearch::default();
    let walked = walk.product(element, decoder, &mut search);
    search.found || walked.is_err()
}

fn enclosed_cubic_metres(part: &Mesh) -> f64 {
    let corners = part.positions.as_chunks::<3>().0;
    let reference = corners[0].map(f64::from);
    let from_reference = |index: u32| -> [f64; 3] {
        let corner = corners[index as usize];
        std::array::from_fn(|axis| f64::from(corner[axis]) - reference[axis])
    };
    part.indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|triangle| {
            let [first, second, third] = triangle.map(from_reference);
            let normal = cross(second, third);
            (0..3).map(|axis| first[axis] * normal[axis]).sum::<f64>() / 6.0
        })
        .sum()
}

// ifc-lite's orient_mesh_outward_verdict joins vertices on the same grid
const JOINED_VERTICES_PER_METRE: f64 = 1e5;
const ON_EDGE_WITHIN_METRES: f64 = 2e-5;

fn with_edges_split_at_vertices(part: &Mesh) -> Mesh {
    // ifc-lite drops the flat triangle of a face with three corners on one line
    let mut index_of_corner: FxHashMap<[i64; 3], u32> = FxHashMap::default();
    let mut corners: Vec<[f64; 3]> = Vec::new();
    let joined: Vec<u32> = part
        .positions
        .as_chunks::<3>()
        .0
        .iter()
        .map(|position| {
            let position = position.map(f64::from);
            let key = position.map(|value| (value * JOINED_VERTICES_PER_METRE).round() as i64);
            *index_of_corner.entry(key).or_insert_with(|| {
                corners.push(position);
                corners.len() as u32 - 1
            })
        })
        .collect();
    let triangles: Vec<[u32; 3]> = part
        .indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|triangle| triangle.map(|index| joined[index as usize]))
        .filter(|[first, second, third]| first != second && second != third && third != first)
        .collect();

    let edge_key = |from: u32, to: u32| (from.min(to), from.max(to));
    let mut triangles_at_edge: FxHashMap<(u32, u32), u32> = FxHashMap::default();
    for [first, second, third] in &triangles {
        for (from, to) in [(*first, *second), (*second, *third), (*third, *first)] {
            *triangles_at_edge.entry(edge_key(from, to)).or_default() += 1;
        }
    }
    triangles_at_edge.retain(|_, count| *count % 2 == 1);
    let mut open_corners: Vec<u32> = triangles_at_edge
        .keys()
        .flat_map(|(from, to)| [*from, *to])
        .collect();
    open_corners.sort_unstable();
    open_corners.dedup();
    open_corners.sort_by(|a, b| corners[*a as usize][0].total_cmp(&corners[*b as usize][0]));

    let corners_along = |from: u32, to: u32| -> Vec<u32> {
        let [start, end] = [from, to].map(|index| corners[index as usize]);
        let along: [f64; 3] = std::array::from_fn(|axis| end[axis] - start[axis]);
        let length = along.iter().map(|value| value * value).sum::<f64>().sqrt();
        let lowest_x = start[0].min(end[0]) - ON_EDGE_WITHIN_METRES;
        let highest_x = start[0].max(end[0]) + ON_EDGE_WITHIN_METRES;
        let first = open_corners.partition_point(|index| corners[*index as usize][0] < lowest_x);
        let mut found: Vec<(f64, u32)> = open_corners[first..]
            .iter()
            .take_while(|index| corners[**index as usize][0] <= highest_x)
            .filter(|index| **index != from && **index != to)
            .filter_map(|index| {
                let corner = corners[*index as usize];
                let offset: [f64; 3] = std::array::from_fn(|axis| corner[axis] - start[axis]);
                let distance = (0..3).map(|axis| offset[axis] * along[axis]).sum::<f64>() / length;
                let beside = cross(offset, along)
                    .iter()
                    .map(|value| value * value)
                    .sum::<f64>()
                    .sqrt()
                    / length;
                (distance > 0.0 && distance < length && beside < ON_EDGE_WITHIN_METRES)
                    .then_some((distance, *index))
            })
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        found.into_iter().map(|(_, index)| index).collect()
    };

    let mut split = Mesh {
        origin: part.origin,
        positions: corners
            .iter()
            .flatten()
            .map(|value| *value as f32)
            .collect(),
        ..Mesh::default()
    };
    let mut undivided: Vec<([u32; 3], [bool; 3])> = triangles
        .into_iter()
        .map(|triangle| (triangle, [true; 3]))
        .collect();
    while let Some((triangle, may_divide)) = undivided.pop() {
        let divided = (0..3).find_map(|edge| {
            let [from, to, opposite] = [0, 1, 2].map(|step| triangle[(edge + step) % 3]);
            if !may_divide[edge] || !triangles_at_edge.contains_key(&edge_key(from, to)) {
                return None;
            }
            let between = corners_along(from, to);
            (!between.is_empty()).then_some((edge, from, between, to, opposite))
        });
        let Some((edge, from, between, to, opposite)) = divided else {
            split.indices.extend(triangle);
            continue;
        };
        let last = between.len();
        let mut start = from;
        for (piece, end) in between.into_iter().chain([to]).enumerate() {
            // corners closer than ON_EDGE_WITHIN_METRES lie on each other's edges, and dividing an edge twice never ends
            let piece_may_divide = [
                false,
                piece == last && may_divide[(edge + 1) % 3],
                piece == 0 && may_divide[(edge + 2) % 3],
            ];
            undivided.push(([start, end, opposite], piece_may_divide));
            start = end;
        }
    }
    split
}

fn has_no_open_edge(joined: &Mesh) -> bool {
    // orient_mesh_outward_verdict finds an edge that two touching solids share open
    let mut surplus: FxHashMap<(u32, u32), i32> = FxHashMap::default();
    for [first, second, third] in joined.indices.as_chunks::<3>().0 {
        for (from, to) in [(*first, *second), (*second, *third), (*third, *first)] {
            *surplus.entry((from.min(to), from.max(to))).or_default() +=
                if from < to { 1 } else { -1 };
        }
    }
    surplus.values().all(|surplus| *surplus == 0)
}

fn cubic_metres_of_closed_parts(
    parts: &SubMeshCollection,
    face_sides: &[FaceSides],
) -> Option<f64> {
    let mut cubic_metres = 0.0;
    let sided_parts = parts.sub_meshes.iter().zip(face_sides);
    for (part, sides) in sided_parts.filter(|(part, _)| !part.mesh.is_empty()) {
        cubic_metres += match sides {
            FaceSides::Outward => enclosed_cubic_metres(&part.mesh),
            FaceSides::Both => {
                let mut split = with_edges_split_at_vertices(&part.mesh);
                if orient_outward(&mut split) == FaceSides::Both && !has_no_open_edge(&split) {
                    return None;
                }
                enclosed_cubic_metres(&split)
            }
        };
    }
    (cubic_metres > 0.0).then_some(cubic_metres)
}

fn mesh_geometry(
    decoder: &mut EntityDecoder<'_>,
    router: &GeometryRouter,
    job: &GeometryJob,
    void_index: &FxHashMap<u32, Vec<u32>>,
    geometry_colors: &FxHashMap<u32, [f32; 4]>,
    material_styles: &FxHashMap<u32, Vec<[f32; 4]>>,
    element_material_colors: &FxHashMap<u32, Vec<[f32; 4]>>,
) -> MeshOutcome {
    let entity = match decoder.decode_by_id(job.id) {
        Ok(entity) => entity,
        Err(error) => {
            return MeshOutcome {
                id: job.id,
                meshes: Vec::new(),
                cubic_metres: None,
                dropped: Some(format!("{} #{}: {error}", job.ifc_type.name(), job.id)),
            };
        }
    };
    let openings = void_index
        .get(&job.id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let outcome = router
        .process_element_with_submeshes(&entity, decoder)
        .map(|mut parts| {
            let face_sides: Vec<FaceSides> = parts
                .sub_meshes
                .iter_mut()
                .map(|part| orient_outward(&mut part.mesh))
                .collect();
            // process_element_with_submeshes_and_voids cuts the bounding box of an opening with a step in it
            let opening_cuts = cut_openings(&mut parts, openings, router, decoder);
            (parts, face_sides, opening_cuts)
        });
    let unsupported_items = router.take_unsupported_items();
    let failed_clips: Vec<String> = router
        .take_csg_failures()
        .into_values()
        .flatten()
        .filter(|failure| !left_the_right_shape(&failure.reason))
        .map(|failure| failure.reason.to_string())
        .collect();
    let (parts, face_sides, opening_cuts) = match outcome {
        Ok(cut) => cut,
        Err(error) => {
            return MeshOutcome {
                id: job.id,
                meshes: Vec::new(),
                cubic_metres: None,
                dropped: Some(format!("{} #{}: {error}", job.ifc_type.name(), job.id)),
            };
        }
    };
    let failed_cuts = [opening_cuts.failures, failed_clips].concat();
    let meshed_nothing = parts.sub_meshes.iter().all(|part| part.mesh.is_empty())
        && !opening_cuts.removed_everything
        && has_surface_to_mesh(&entity, decoder);
    let dropped = if !unsupported_items.is_empty() {
        let breakdown = format_unsupported_breakdown(&unsupported_items);
        Some(format!(
            "{} #{}: items dropped: {breakdown}",
            job.ifc_type.name(),
            job.id
        ))
    } else if !failed_cuts.is_empty() {
        Some(format!(
            "{} #{}: cuts failed: {}",
            job.ifc_type.name(),
            job.id,
            failed_cuts.join(", ")
        ))
    } else if meshed_nothing {
        Some(format!("{} #{}: no triangles", job.ifc_type.name(), job.id))
    } else {
        None
    };
    let cubic_metres = match dropped {
        Some(_) => None,
        None => cubic_metres_of_closed_parts(&parts, &face_sides),
    };
    let element_color = resolve_element_color(&entity, geometry_colors, decoder)
        .or_else(|| {
            element_material_colors
                .get(&job.id)
                .and_then(|colors| element_material_fallback_color(colors))
        })
        .map_or_else(
            || default_color_for_type(job.ifc_type.clone()),
            Rgba::from_array,
        )
        .to_array();
    let name = entity
        .get_string(NAME_INDEX)
        .unwrap_or("ifc_element")
        .to_string();
    let asset_id = entity.get_string(GLOBAL_ID_INDEX).map(str::to_string);
    let ids_are_materials = parts.ids_are_materials;
    let mut meshes = meshes_of_styled_parts(
        &parts,
        &face_sides,
        |geometry_id| {
            if ids_are_materials {
                material_styles
                    .get(&geometry_id)
                    .and_then(|colors| colors.first().copied())
            } else {
                geometry_colors.get(&geometry_id).copied()
            }
        },
        element_material_colors.get(&job.id).map(Vec::as_slice),
        element_color,
        name,
        asset_id,
    );
    let (offset_x, offset_y, offset_z) = router.rtc_offset();
    for position in meshes.iter_mut().flat_map(|mesh| &mut mesh.positions) {
        position[0] += offset_x;
        position[1] += offset_y;
        position[2] += offset_z;
    }
    MeshOutcome {
        id: job.id,
        meshes,
        cubic_metres,
        dropped,
    }
}

pub fn read_elements(source: &[u8], max_bytes_held: u64) -> Result<IfcElements, IngestError> {
    read_elements_with_progress(
        source,
        max_bytes_held,
        Rooms::LeftOut,
        |_fraction_meshed| {},
    )
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rooms {
    LeftOut,
    Meshed,
}

pub fn read_elements_with_progress(
    source: &[u8],
    max_bytes_held: u64,
    rooms: Rooms,
    mut on_progress: impl FnMut(f64),
) -> Result<IfcElements, IngestError> {
    let mut meshes = Vec::new();
    let read = stream_ifc_meshes(
        source,
        max_bytes_held,
        rooms,
        false,
        |fraction_meshed| {
            on_progress(fraction_meshed);
            Ok(())
        },
        |_scan, batch| {
            meshes = batch.meshes;
            Ok(ControlFlow::Continue(()))
        },
    )?;
    Ok(IfcElements {
        meshes,
        dropped: read.dropped,
        scan: read.scan,
    })
}

fn mesh_byte_limit(bytes_held: u64, express_id: u32, max_bytes_held: u64) -> IngestError {
    IngestError::TooLarge(format!(
        "the IFC's meshes hold {bytes_held} bytes after #{express_id}, past the {max_bytes_held} byte limit"
    ))
}

// ifc-lite finds IFCPROJECT by a text search once per decoder, and each chunk starts new decoders
const MOST_JOBS_PER_CHUNK: u64 = 256;

fn stream_ifc_meshes(
    source: &[u8],
    max_bytes_held: u64,
    rooms: Rooms,
    hand_off_full_batches: bool,
    mut on_progress: impl FnMut(f64) -> Result<(), TilingStopped>,
    mut on_batch: impl FnMut(&IfcScan, IfcMeshBatch) -> Result<ControlFlow<()>, IngestError>,
) -> Result<IfcMeshRead, IngestError> {
    let scanned = scan_ifc(source);
    let index = Arc::clone(&scanned.scan.index);
    let mut decoder = EntityDecoder::with_arc_index(source, Arc::clone(&index)).with_strict_reals();
    let router = GeometryRouter::with_units(source, &mut decoder);
    if router.length_unit_refused() {
        return Err(IngestError::ParseError(
            "the IFC's length unit has no usable conversion factor".to_string(),
        ));
    }
    // ifc-lite stores positions as f32, which steps by 3 cm at 463 km, unless it is given an offset to subtract
    let offset = router
        .detect_rtc_offset_for_file(source, &mut decoder)
        .map_or((0.0, 0.0, 0.0), RtcVerdict::offset);
    let axis_factors = axis_factors_of_scan(source, &scanned.scan)?;
    let void_index =
        resolve_void_index(&scanned.void_spans, &scanned.aggregate_spans, &mut decoder);
    let styles = resolve_prepass(
        &scanned.style_spans,
        &mut decoder,
        ResolveOptions {
            collect_indexed_colour_full: false,
            defer_attached_styles: false,
        },
    );
    let geometry_colors: FxHashMap<u32, [f32; 4]> = styles
        .geometry_style_index
        .iter()
        .map(|(geometry_id, style)| (*geometry_id, style.color))
        .collect();
    let material_styles = build_material_style_index(
        &styles.material_def_reprs,
        &styles.orphan_styled_items,
        &mut decoder,
    );
    drop(router);
    drop(decoder);

    let dedup = GeometryRouter::new_dedup_cache();
    let mapped = GeometryRouter::new_mapped_item_cache();
    let mut jobs = scanned.geometry_jobs;
    if rooms == Rooms::Meshed {
        jobs.extend(scanned.room_jobs);
    }
    let scan = scanned.scan;
    let element_material_colors = &styles.element_material_colors;
    let mesh_chunk = |chunk: &[GeometryJob]| -> Vec<MeshOutcome> {
        chunk
            .par_iter()
            .map_init(
                || {
                    let mut worker_decoder =
                        EntityDecoder::with_arc_index(source, Arc::clone(&index))
                            .with_strict_reals();
                    let mut worker_router = GeometryRouter::with_units(source, &mut worker_decoder);
                    worker_router.set_rtc_offset(offset);
                    worker_router.enable_content_dedup_shared(Arc::clone(&dedup));
                    worker_router.enable_shared_mapped_item_cache(Arc::clone(&mapped));
                    (worker_decoder, worker_router)
                },
                |(worker_decoder, worker_router), job| {
                    let outcome = mesh_geometry(
                        worker_decoder,
                        worker_router,
                        job,
                        &void_index,
                        &geometry_colors,
                        &material_styles,
                        element_material_colors,
                    );
                    if worker_decoder.cache_size() > WORKER_DECODED_ENTITIES {
                        // EntityDecoder's cache includes every decoded entity
                        worker_decoder.clear_entity_cache();
                    }
                    outcome
                },
            )
            .collect::<Vec<_>>()
    };

    let mut jobs_per_chunk = 1usize;
    let mut largest_element_bytes = 1u64;
    let mut cursor = 0usize;
    let mut accumulator = Vec::new();
    let mut accumulator_bytes = 0u64;
    let mut handed_off = false;
    let mut dropped = DroppedElements::default();
    let mut cubic_metres_by_express_id = HashMap::new();
    let mut mesh_count = 0usize;
    let mut vertex_count = 0usize;

    while cursor < jobs.len() {
        let end = (cursor + jobs_per_chunk).min(jobs.len());
        let chunk = &jobs[cursor..end];
        let outcomes = if cfg!(target_family = "wasm") || rayon::current_thread_index().is_some() {
            mesh_chunk(chunk)
        } else {
            // process_element recurses on rayon's default 2 MiB worker stack
            ifc_lite_processing::run_on_geometry_pool(|| mesh_chunk(chunk)).map_err(|error| {
                IngestError::ParseError(format!("could not start the geometry threads: {error}"))
            })?
        };
        cursor = end;
        on_progress(cursor as f64 / jobs.len() as f64)?;

        for mut outcome in outcomes {
            if let Some(reason) = outcome.dropped.take() {
                dropped.record(reason);
            }
            if let Some(cubic_metres) = outcome.cubic_metres {
                let resized_by: f64 = axis_factors.unwrap_or([1.0; 3]).iter().product();
                cubic_metres_by_express_id.insert(outcome.id, cubic_metres * resized_by);
            }
            if let Some(axis_factors) = axis_factors {
                for mesh in &mut outcome.meshes {
                    resize_mesh(mesh, axis_factors);
                }
            }
            let element_bytes = outcome
                .meshes
                .iter()
                .map(bytes_held_by_mesh)
                .fold(0u64, u64::saturating_add);
            largest_element_bytes = largest_element_bytes.max(element_bytes.max(1));

            if hand_off_full_batches {
                let mut element_running = 0u64;
                for mesh in &outcome.meshes {
                    element_running = element_running.saturating_add(bytes_held_by_mesh(mesh));
                    if element_running > max_bytes_held {
                        return Err(mesh_byte_limit(element_running, outcome.id, max_bytes_held));
                    }
                }
                if accumulator_bytes.saturating_add(element_bytes) > max_bytes_held
                    && !accumulator.is_empty()
                {
                    let after_batch = on_batch(
                        &scan,
                        IfcMeshBatch {
                            meshes: std::mem::take(&mut accumulator),
                            completes_the_model: false,
                        },
                    )?;
                    if after_batch.is_break() {
                        return Ok(IfcMeshRead {
                            dropped,
                            scan,
                            cubic_metres_by_express_id,
                        });
                    }
                    accumulator_bytes = 0;
                    handed_off = true;
                }
                mesh_count += outcome.meshes.len();
                vertex_count += outcome
                    .meshes
                    .iter()
                    .map(|mesh| mesh.positions.len())
                    .sum::<usize>();
                accumulator_bytes = accumulator_bytes.saturating_add(element_bytes);
                accumulator.extend(outcome.meshes);
                continue;
            }

            for mesh in outcome.meshes {
                let next = accumulator_bytes.saturating_add(bytes_held_by_mesh(&mesh));
                if next > max_bytes_held {
                    return Err(mesh_byte_limit(next, outcome.id, max_bytes_held));
                }
                mesh_count += 1;
                vertex_count += mesh.positions.len();
                accumulator_bytes = next;
                accumulator.push(mesh);
            }
        }

        let room = max_bytes_held.saturating_sub(accumulator_bytes).max(1);
        let fit = (room / largest_element_bytes).clamp(1, MOST_JOBS_PER_CHUNK) as usize;
        jobs_per_chunk = jobs_per_chunk.saturating_mul(2).min(fit).max(1);
    }

    if !handed_off || !accumulator.is_empty() {
        let after_batch = on_batch(
            &scan,
            IfcMeshBatch {
                meshes: accumulator,
                completes_the_model: !handed_off,
            },
        )?;
        if after_batch.is_break() {
            return Ok(IfcMeshRead {
                dropped,
                scan,
                cubic_metres_by_express_id,
            });
        }
    }

    tracing::info!(
        "Read {mesh_count} IFC meshes ({vertex_count} total vertices), {} elements lost geometry",
        dropped.count,
    );

    Ok(IfcMeshRead {
        dropped,
        scan,
        cubic_metres_by_express_id,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SitePlacement {
    pub longitude: f64,
    pub latitude: f64,
    pub elevation: f64,
    pub x_axis_from_east_radians: f64,
}

// GeoRefExtractor reads these keywords, and IFCPROJECT only for its plane-angle unit
const GEOREFERENCE_KEYWORDS: [&str; 9] = [
    "IFCSITE",
    "IFCPROJECT",
    "IFCPROPERTYSET",
    "IFCPROJECTEDCRS",
    "IFCMAPCONVERSION",
    "IFCMAPCONVERSIONSCALED",
    "IFCGEOGRAPHICCRS",
    "IFCWELLKNOWNTEXT",
    "IFCRIGIDOPERATION",
];

struct DeclaredGeoreference {
    map_conversion: Option<(GeoReference, GeoReferenceDetails)>,
    site: Option<GeoReference>,
    length_unit_metres: f64,
    true_north_from_y_axis_radians: f64,
}

fn parse_error(error: impl std::fmt::Display) -> IngestError {
    IngestError::ParseError(error.to_string())
}

fn read_declared_georeference(source: &[u8]) -> Result<DeclaredGeoreference, IngestError> {
    let mut decoder = EntityDecoder::with_index(source, build_entity_index(source));
    let mut scanner = EntityScanner::new(source);
    let mut entity_types = Vec::new();
    let mut representation_contexts = Vec::new();
    while let Some((id, type_name, _start, _end)) = scanner.next_entity() {
        if GEOREFERENCE_KEYWORDS
            .iter()
            .any(|keyword| keyword_eq(type_name, keyword))
        {
            entity_types.push((id, IfcType::from_str(type_name)));
        } else if keyword_eq(type_name, "IFCGEOMETRICREPRESENTATIONCONTEXT") {
            representation_contexts.push(id);
        }
    }
    declared_from_lists(&mut decoder, entity_types, &representation_contexts)
}

fn declared_of_scan(source: &[u8], scan: &IfcScan) -> Result<DeclaredGeoreference, IngestError> {
    let mut decoder = EntityDecoder::with_arc_index(source, Arc::clone(&scan.index));
    declared_from_lists(
        &mut decoder,
        scan.georef_types.clone(),
        &scan.representation_contexts,
    )
}

fn declared_from_lists(
    decoder: &mut EntityDecoder<'_>,
    entity_types: Vec<(u32, IfcType)>,
    representation_contexts: &[u32],
) -> Result<DeclaredGeoreference, IngestError> {
    let mut true_north_direction = None;
    for id in representation_contexts {
        let context = decoder.decode_by_id(*id).map_err(parse_error)?;
        if let Some(direction) = context.ref_at(slot::IfcGeometricRepresentationContext::TRUE_NORTH)
        {
            true_north_direction = Some(direction);
            break;
        }
    }

    let true_north_from_y_axis_radians = match true_north_direction {
        Some(id) => {
            let direction = decoder.decode_by_id(id).map_err(parse_error)?;
            let ratios = direction
                .get_list(slot::IfcDirection::DIRECTION_RATIOS.index())
                .unwrap_or_default();
            let north_x = ratios.first().and_then(AttributeValue::as_float);
            let north_y = ratios.get(1).and_then(AttributeValue::as_float);
            let (Some(north_x), Some(north_y)) = (north_x, north_y) else {
                return Err(IngestError::ParseError(format!(
                    "TrueNorth #{id} is not a direction"
                )));
            };
            north_x.atan2(north_y)
        }
        None => 0.0,
    };

    let map_conversion = GeoRefExtractor::extract_with_details(decoder, &entity_types)
        .map_err(parse_error)?
        .filter(|(georef, _)| {
            matches!(
                georef.source,
                Some(GeoRefSource::MapConversion | GeoRefSource::EPSetMapConversion)
            )
        });
    // GeoRefExtractor reads a site only when the file declares no CRS
    let site_types: Vec<(u32, IfcType)> = entity_types
        .iter()
        .filter(|(_, ifc_type)| *ifc_type == IfcType::IfcSite)
        .cloned()
        .collect();
    let site = GeoRefExtractor::extract(decoder, &site_types).map_err(parse_error)?;

    Ok(DeclaredGeoreference {
        map_conversion,
        site,
        length_unit_metres: decoder.length_unit_scale(),
        true_north_from_y_axis_radians,
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MapUnit {
    Degree,
    Metres(f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MapCoordinates {
    pub crs: CrsDef,
    pub crs_name: Option<String>,
    pub eastings: f64,
    pub northings: f64,
    pub map_unit: MapUnit,
    pub orthogonal_height_metres: f64,
    pub x_axis_from_grid_east_radians: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeclaredPlace {
    Site(SitePlacement),
    Map(MapCoordinates),
}

struct MapPosition {
    longitude: f64,
    latitude: f64,
    elevation: f64,
    grid_north_from_true_north_radians: f64,
    crs_origin: [f64; 3],
    projected_crs_unit_metres: Option<f64>,
    crs_height_unit_metres: f64,
}

const GRID_NORTH_PROBE_CRS_UNITS: f64 = 1000.0;

fn map_coordinates(
    (georef, details): &(GeoReference, GeoReferenceDetails),
    length_unit_metres: f64,
    upload_crs: Option<&CrsDef>,
) -> Result<MapCoordinates, IngestError> {
    let crs_name = georef.crs_name.as_deref();
    let epsg_in_file = crs_name.and_then(parse_epsg_code);
    let crs = match (upload_crs, epsg_in_file, &details.well_known_text) {
        (Some(upload_crs), _, _) => upload_crs.clone(),
        (None, Some(epsg), _) => CrsDef::Epsg(epsg),
        (None, None, Some(well_known_text)) => CrsDef::Wkt(well_known_text.clone()),
        (None, None, None) => {
            return Err(IngestError::ParseError(format!(
                "the IFC's map coordinates are in the coordinate system {}, which has no EPSG code or WKT, so they cannot be converted",
                crs_name.unwrap_or("with no name")
            )));
        }
    };
    if georef.eastings == 0.0 && georef.northings == 0.0 {
        return Err(IngestError::ParseError(
            "the IFC's map coordinates are zero east and zero north, so its place on the map is unknown"
                .to_string(),
        ));
    }
    let map_unit_metres = georef.map_unit_scale.unwrap_or(length_unit_metres);
    Ok(MapCoordinates {
        crs,
        crs_name: georef.crs_name.clone(),
        eastings: georef.eastings,
        northings: georef.northings,
        map_unit: if georef.map_unit.as_deref() == Some("DEGREE") {
            MapUnit::Degree
        } else {
            MapUnit::Metres(map_unit_metres)
        },
        orthogonal_height_metres: georef.orthogonal_height * map_unit_metres,
        x_axis_from_grid_east_radians: georef.rotation(),
    })
}

fn map_position(coordinates: &MapCoordinates) -> Result<MapPosition, IngestError> {
    let crs = &coordinates.crs;
    let refusal = |reason: String| {
        IngestError::ParseError(format!(
            "the IFC's map CRS {} {reason}, so its map coordinates cannot be converted, \
             upload it with longitude and latitude",
            coordinates.crs_name.as_deref().unwrap_or("with no name")
        ))
    };
    let (projected_crs_unit_metres, crs_units_per_map_unit) = match coordinates.map_unit {
        MapUnit::Degree => (None, 1.0),
        MapUnit::Metres(map_unit_metres) => {
            let units = crs
                .axis_units()
                .map_err(|error| refusal(format!("cannot be read ({error})")))?;
            let crs_unit_metres = units
                .metres_per_projected_unit
                .ok_or_else(|| refusal("is not projected".to_string()))?;
            (Some(crs_unit_metres), map_unit_metres / crs_unit_metres)
        }
    };
    let x = coordinates.eastings * crs_units_per_map_unit;
    let y = coordinates.northings * crs_units_per_map_unit;
    let crs_height_unit_metres = crs.metres_per_height_unit()?;
    let z = coordinates.orthogonal_height_metres / crs_height_unit_metres;

    let transformer = Transformer::new(crs.clone(), CrsDef::Epsg(WGS84_GEOGRAPHIC_3D_EPSG));
    let origin = transformer.transform(Coord3D { x, y, z })?;
    let grid_north_from_true_north_radians = if coordinates.map_unit == MapUnit::Degree {
        0.0
    } else {
        let north_of_origin = transformer.transform(Coord3D {
            x,
            y: y + GRID_NORTH_PROBE_CRS_UNITS,
            z,
        })?;
        let east = (north_of_origin.x - origin.x).to_radians() * origin.y.to_radians().cos();
        let north = (north_of_origin.y - origin.y).to_radians();
        east.atan2(north)
    };

    Ok(MapPosition {
        longitude: origin.x,
        latitude: origin.y,
        elevation: origin.z,
        grid_north_from_true_north_radians,
        crs_origin: [x, y, z],
        projected_crs_unit_metres,
        crs_height_unit_metres,
    })
}

fn placement_at(coordinates: &MapCoordinates, position: &MapPosition) -> SitePlacement {
    SitePlacement {
        longitude: position.longitude,
        latitude: position.latitude,
        elevation: position.elevation,
        x_axis_from_east_radians: coordinates.x_axis_from_grid_east_radians
            - position.grid_north_from_true_north_radians,
    }
}

fn place_of_declared(
    declared: &DeclaredGeoreference,
    upload_crs: Option<&CrsDef>,
) -> Result<Option<DeclaredPlace>, IngestError> {
    let site_place = |x_axis_from_east_radians: f64| {
        declared.site.as_ref().map(|site| {
            DeclaredPlace::Site(SitePlacement {
                longitude: site.eastings,
                latitude: site.northings,
                elevation: site.orthogonal_height * declared.length_unit_metres,
                x_axis_from_east_radians,
            })
        })
    };

    let Some(map_conversion) = &declared.map_conversion else {
        return Ok(site_place(declared.true_north_from_y_axis_radians));
    };
    match map_coordinates(map_conversion, declared.length_unit_metres, upload_crs) {
        Ok(coordinates) => Ok(Some(DeclaredPlace::Map(coordinates))),
        Err(reason) => match site_place(map_conversion.0.rotation()) {
            Some(place) => {
                tracing::warn!("placing the IFC by its IfcSite: {reason}");
                Ok(Some(place))
            }
            None => Err(reason),
        },
    }
}

pub fn declared_place(source: &[u8], scan: &IfcScan) -> Result<Option<DeclaredPlace>, IngestError> {
    place_of_declared(&declared_of_scan(source, scan)?, None)
}

pub fn site_placement(
    source: &[u8],
    upload_crs: Option<&CrsDef>,
) -> Result<Option<SitePlacement>, IngestError> {
    let declared = read_declared_georeference(source)?;
    if upload_crs.is_some() && declared.map_conversion.is_none() {
        return Err(IngestError::ParseError(
            "the IFC has no IfcMapConversion, so it has no coordinates in a CRS and the upload's CRS cannot place it: upload it with longitude and latitude"
                .to_string(),
        ));
    }
    match place_of_declared(&declared, upload_crs)? {
        None => Ok(None),
        Some(DeclaredPlace::Site(placement)) => Ok(Some(placement)),
        Some(DeclaredPlace::Map(coordinates)) => {
            let position = map_position(&coordinates)?;
            Ok(Some(placement_at(&coordinates, &position)))
        }
    }
}

pub fn x_axis_from_east_radians(source: &[u8]) -> Result<f64, IngestError> {
    let declared = read_declared_georeference(source)?;
    let Some(map_conversion) = &declared.map_conversion else {
        return Ok(declared.true_north_from_y_axis_radians);
    };
    let position = map_coordinates(map_conversion, declared.length_unit_metres, None)
        .and_then(|coordinates| map_position(&coordinates));
    let x_axis_from_grid_east_radians = map_conversion.0.rotation();
    match position {
        Ok(position) => {
            Ok(x_axis_from_grid_east_radians - position.grid_north_from_true_north_radians)
        }
        Err(reason) => {
            tracing::warn!("leaving out the IFC's grid convergence: {reason}");
            Ok(x_axis_from_grid_east_radians)
        }
    }
}

// placements are checked to 0.1 m or 0.1 percent of their distance from the map origin, whichever is larger
const LEAST_PLACEMENT_TOLERANCE_METRES: f64 = 0.1;
const PLACEMENT_TOLERANCE_SHARE_OF_DISTANCE: f64 = 0.001;
// Earth's curvature alone uses half of the 0.1 percent at 6.4 km from the origin
const FLAT_FRAME_SHARE_OF_PLACEMENT_TOLERANCE: f64 = 0.5;

pub fn map_conversion_source_point(
    source: &[u8],
    upload_crs: Option<&CrsDef>,
) -> Result<Option<SourcePoint>, IngestError> {
    let declared = read_declared_georeference(source)?;
    let Some(map_conversion) = &declared.map_conversion else {
        return Ok(None);
    };
    // site_placement places a model by its IfcSite when its map CRS has no code or WKT
    let Ok(coordinates) = map_coordinates(map_conversion, declared.length_unit_metres, upload_crs)
    else {
        return Ok(None);
    };
    let position = map_position(&coordinates)?;
    let [x, y, z] = position.crs_origin;
    Ok(Some(SourcePoint {
        crs: coordinates.crs,
        position: Coord3D { x, y, z },
    }))
}

pub struct MapConversionPlacement {
    pub origin: SitePlacement,
    to_geodetic: Route,
    crs_origin: [f64; 3],
    crs_unit_metres: f64,
    crs_height_unit_metres: f64,
    x_axis: [f64; 2],
    east_north_up_to_ecef: [f64; 16],
}

pub fn map_conversion_placement(
    source: &[u8],
    upload_crs: Option<&CrsDef>,
) -> Result<Option<MapConversionPlacement>, IngestError> {
    let declared = read_declared_georeference(source)?;
    let Some(map_conversion) = &declared.map_conversion else {
        return Ok(None);
    };
    // site_placement places a model by its IfcSite when its map CRS has no code or WKT
    let Ok(coordinates) = map_coordinates(map_conversion, declared.length_unit_metres, upload_crs)
    else {
        return Ok(None);
    };
    let position = map_position(&coordinates)?;
    let Some(crs_unit_metres) = position.projected_crs_unit_metres else {
        return Ok(None);
    };
    let origin = placement_at(&coordinates, &position);
    Ok(Some(MapConversionPlacement {
        to_geodetic: Transformer::new(coordinates.crs, CrsDef::Epsg(WGS84_GEOGRAPHIC_3D_EPSG))
            .route()?,
        crs_origin: position.crs_origin,
        crs_unit_metres,
        crs_height_unit_metres: position.crs_height_unit_metres,
        x_axis: [
            map_conversion.0.x_axis_abscissa,
            map_conversion.0.x_axis_ordinate,
        ],
        east_north_up_to_ecef: enu_to_ecef_matrix(
            origin.latitude.to_radians(),
            origin.longitude.to_radians(),
            origin.elevation,
        ),
        origin,
    }))
}

fn bounds_of<'a>(positions: impl IntoIterator<Item = &'a [f64; 3]>) -> Option<Aabb> {
    let mut bounds = Aabb::empty();
    for position in positions {
        bounds.expand_point(*position);
    }
    (bounds.min[0] <= bounds.max[0]).then_some(bounds)
}

impl MapConversionPlacement {
    pub fn east_north_up_of(&self, local: [f64; 3]) -> Result<[f64; 3], IngestError> {
        let [x, y, up] = local;
        let [abscissa, ordinate] = self.x_axis;
        let geodetic = self.to_geodetic.apply(Coord3D {
            x: self.crs_origin[0] + (abscissa * x - ordinate * y) / self.crs_unit_metres,
            y: self.crs_origin[1] + (ordinate * x + abscissa * y) / self.crs_unit_metres,
            z: self.crs_origin[2] + up / self.crs_height_unit_metres,
        })?;
        let ecef = geodetic_to_ecef(geodetic.y.to_radians(), geodetic.x.to_radians(), geodetic.z);
        let frame = &self.east_north_up_to_ecef;
        let offset: [f64; 3] = std::array::from_fn(|axis| ecef[axis] - frame[12 + axis]);
        Ok(std::array::from_fn(|column| {
            (0..3)
                .map(|axis| frame[4 * column + axis] * offset[axis])
                .sum()
        }))
    }

    pub fn flat_frame_places(&self, first_batch: &IfcMeshBatch) -> Result<bool, IngestError> {
        if !first_batch.completes_the_model {
            return Ok(false);
        }
        let Some(bounds) = bounds_of(first_batch.meshes.iter().flat_map(|mesh| &mesh.positions))
        else {
            return Ok(true);
        };
        let (sine, cosine) = self.origin.x_axis_from_east_radians.sin_cos();
        for corner in 0..8 {
            let local: [f64; 3] = std::array::from_fn(|axis| {
                if (corner >> axis) & 1 == 0 {
                    bounds.min[axis]
                } else {
                    bounds.max[axis]
                }
            });
            let flat = [
                cosine * local[0] - sine * local[1],
                sine * local[0] + cosine * local[1],
                local[2],
            ];
            let exact = self.east_north_up_of(local)?;
            let error = (0..3)
                .map(|axis| (flat[axis] - exact[axis]).powi(2))
                .sum::<f64>()
                .sqrt();
            let distance = local
                .iter()
                .map(|ordinate| ordinate * ordinate)
                .sum::<f64>()
                .sqrt();
            let tolerance = LEAST_PLACEMENT_TOLERANCE_METRES
                .max(PLACEMENT_TOLERANCE_SHARE_OF_DISTANCE * distance);
            if error > FLAT_FRAME_SHARE_OF_PLACEMENT_TOLERANCE * tolerance {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn place_in_east_north_up(&self, meshes: &mut [MeshData]) -> Result<(), IngestError> {
        for mesh in meshes {
            let Some(bounds) = bounds_of(&mesh.positions) else {
                continue;
            };
            let center = bounds.center();
            let at_center = self.east_north_up_of(center)?;
            let mut images_of_the_axes = [[0.0; 3]; 3];
            for (axis, image) in images_of_the_axes.iter_mut().enumerate() {
                let mut one_metre_along = center;
                one_metre_along[axis] += 1.0;
                let moved = self.east_north_up_of(one_metre_along)?;
                *image = std::array::from_fn(|component| moved[component] - at_center[component]);
            }
            let [along_x, along_y, along_z] = images_of_the_axes;
            // normals map by the inverse transpose, which is this cofactor matrix scaled by the determinant
            let cofactors = [
                cross(along_y, along_z),
                cross(along_z, along_x),
                cross(along_x, along_y),
            ];
            for normal in &mut mesh.normals {
                let turned: [f64; 3] = std::array::from_fn(|component| {
                    (0..3)
                        .map(|axis| cofactors[axis][component] * f64::from(normal[axis]))
                        .sum()
                });
                let length = turned
                    .iter()
                    .map(|component| component * component)
                    .sum::<f64>()
                    .sqrt();
                // ifc-lite's calculate_normals starts every vertex at zero and degenerate triangles add nothing
                if length > 0.0 {
                    *normal = turned.map(|component| (component / length) as f32);
                }
            }
            for position in &mut mesh.positions {
                *position = self.east_north_up_of(*position)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANGLE_TOLERANCE_RADIANS: f64 = 1e-3;
    const DEGREE_TOLERANCE: f64 = 1e-3;
    const HEIGHT_TOLERANCE_METRES: f64 = 1e-6;

    fn ifc_file(data: &str) -> Vec<u8> {
        format!(
            "ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');\n\
             FILE_NAME('fixture.ifc','2024-01-01',(''),(''),'','','');\nFILE_SCHEMA(('IFC4'));\n\
             ENDSEC;\nDATA;\n{data}\nENDSEC;\nEND-ISO-10303-21;\n"
        )
        .into_bytes()
    }

    const PROJECT_IN_METRES: &str = "\
#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);
#7=IFCUNITASSIGNMENT((#8));
#8=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);
#10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,$);
#11=IFCAXIS2PLACEMENT3D(#12,$,$);
#12=IFCCARTESIANPOINT((0.,0.,0.));
#13=IFCGEOMETRICREPRESENTATIONSUBCONTEXT('Body','Model',*,*,*,*,#10,$,.MODEL_VIEW.,$);
";

    const PROJECT_IN_MILLIMETRES: &str = "\
#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);
#7=IFCUNITASSIGNMENT((#8));
#8=IFCSIUNIT(*,.LENGTHUNIT.,.MILLI.,.METRE.);
#10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,$);
#11=IFCAXIS2PLACEMENT3D(#12,$,$);
#12=IFCCARTESIANPOINT((0.,0.,0.));
";

    const WALL_GLOBAL_ID: &str = "0Wall00000000000000000";

    // 4 by 0.3 by 2.5 metres, 3 cubic metres
    const WALL: &str = "\
#20=IFCLOCALPLACEMENT($,#21);
#21=IFCAXIS2PLACEMENT3D(#22,#23,#24);
#22=IFCCARTESIANPOINT((0.,0.,0.));
#23=IFCDIRECTION((0.,0.,1.));
#24=IFCDIRECTION((1.,0.,0.));
#30=IFCRECTANGLEPROFILEDEF(.AREA.,'WallProfile',#31,4.0,0.3);
#31=IFCAXIS2PLACEMENT2D(#32,#33);
#32=IFCCARTESIANPOINT((0.,0.));
#33=IFCDIRECTION((1.,0.));
#40=IFCEXTRUDEDAREASOLID(#30,#41,#42,2.5);
#41=IFCAXIS2PLACEMENT3D(#43,$,$);
#42=IFCDIRECTION((0.,0.,1.));
#43=IFCCARTESIANPOINT((0.,0.,0.));
#50=IFCSHAPEREPRESENTATION(#13,'Body','SweptSolid',(#40));
#51=IFCPRODUCTDEFINITIONSHAPE($,$,(#50));
#100=IFCWALL('0Wall00000000000000000',$,'Wall',$,$,#20,#51,'Tag',$);
";

    // 1.2 by 1.5 metres through the wall's 0.3 metre thickness, 0.54 cubic metres removed
    const OPENING: &str = "\
#110=IFCLOCALPLACEMENT(#20,#111);
#111=IFCAXIS2PLACEMENT3D(#112,#113,#114);
#112=IFCCARTESIANPOINT((0.,-0.5,1.25));
#113=IFCDIRECTION((0.,1.,0.));
#114=IFCDIRECTION((1.,0.,0.));
#127=IFCRECTANGLEPROFILEDEF(.AREA.,'Window',#128,1.2,1.5);
#128=IFCAXIS2PLACEMENT2D(#129,#130);
#129=IFCCARTESIANPOINT((0.,0.));
#130=IFCDIRECTION((1.,0.));
#131=IFCEXTRUDEDAREASOLID(#127,#132,#133,1.0);
#132=IFCAXIS2PLACEMENT3D(#134,$,$);
#133=IFCDIRECTION((0.,0.,1.));
#134=IFCCARTESIANPOINT((0.,0.,0.));
#140=IFCSHAPEREPRESENTATION(#13,'Body','SweptSolid',(#131));
#141=IFCPRODUCTDEFINITIONSHAPE($,$,(#140));
#200=IFCOPENINGELEMENT('0Opening00000000000000',$,'Window',$,$,#110,#141,$,.OPENING.);
";

    const OPENING_VOIDS_WALL: &str =
        "#300=IFCRELVOIDSELEMENT('0Voids000000000000000',$,$,$,#100,#200);\n";

    const SITE_WITHOUT_COORDINATES_WITH_THE_WALLS_BODY: &str =
        "#400=IFCSITE('0Site00000000000000000',$,'Site',$,$,#20,#51,$,.ELEMENT.,$,$,$,$,$);\n";

    fn volume(mesh: &MeshData) -> f64 {
        let point = |index: u32| mesh.positions[index as usize];
        let six_times_signed: f64 = mesh
            .indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|triangle| {
                let (a, b, c) = (point(triangle[0]), point(triangle[1]), point(triangle[2]));
                a[0] * (b[1] * c[2] - b[2] * c[1])
                    + a[1] * (b[2] * c[0] - b[0] * c[2])
                    + a[2] * (b[0] * c[1] - b[1] * c[0])
            })
            .sum();
        (six_times_signed / 6.0).abs()
    }

    #[test]
    fn test_read_nonexistent_file() {
        let result = read(Path::new("/tmp/nonexistent_ifc_file.ifc"), u64::MAX);
        assert!(result.is_err());
    }

    #[test]
    fn test_read_minimal_ifc() {
        let dir = std::env::temp_dir().join("tiletopia_ifc_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("minimal.ifc");

        let ifc_content = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('minimal.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#2=IFCSITE('0002',$,'TestSite',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
ENDSEC;
END-ISO-10303-21;
";
        std::fs::write(&path, ifc_content).unwrap();

        let result = read(&path, u64::MAX);
        assert!(result.is_ok());
        // Minimal IFC with no geometry should produce empty mesh list
        let meshes = result.unwrap();
        assert!(meshes.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn read_mesh_triangulates_a_real_ifc4x3_file() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/bath_csg_solid.ifc");

        let meshes = crate::read_mesh(&path, u64::MAX).expect("the fixture should read");
        let triangles: usize = meshes.iter().map(|m| m.indices.len() / 3).sum();
        assert!(!meshes.is_empty(), "no meshes from the fixture");
        assert!(triangles > 0, "no triangles from the fixture");
    }

    #[test]
    fn site_placement_reads_reference_coordinates() {
        let ifc_content = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('site.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#2=IFCSITE('0002',$,'TestSite',$,$,$,$,$,.ELEMENT.,(51,30,0),(-0,-7,-40),12.5,$,$);
ENDSEC;
END-ISO-10303-21;
";

        let placement = site_placement(ifc_content.as_bytes(), None)
            .unwrap()
            .expect("a site placement");
        assert!((placement.latitude - 51.5).abs() < 1e-6, "{placement:?}");
        let expected_longitude = -(7.0 / 60.0 + 40.0 / 3600.0);
        assert!(
            (placement.longitude - expected_longitude).abs() < 1e-6,
            "{placement:?}"
        );
        assert!((placement.elevation - 12.5).abs() < 1e-6, "{placement:?}");
    }

    #[test]
    fn site_placement_is_none_when_the_site_leaves_them_unset() {
        let ifc_content = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('minimal.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#2=IFCSITE('0002',$,'TestSite',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);
ENDSEC;
END-ISO-10303-21;
";

        assert_eq!(site_placement(ifc_content.as_bytes(), None).unwrap(), None);
    }

    #[test]
    fn test_read_ifc_with_extrusion() {
        let dir = std::env::temp_dir().join("tiletopia_ifc_extrusion_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("extrusion.ifc");

        let ifc_content = "\
ISO-10303-21;
HEADER;
FILE_DESCRIPTION(('ViewDefinition [CoordinationView]'),'2;1');
FILE_NAME('extrusion.ifc','2024-01-01',(''),(''),'','','');
FILE_SCHEMA(('IFC2X3'));
ENDSEC;
DATA;
#1=IFCPROJECT('0001',$,'TestProject',$,$,$,$,$,$);
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCDIRECTION((0.,0.,1.));
#22=IFCEXTRUDEDAREASOLID(#20,#11,#21,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWALL('0002',$,'TestWall',$,$,#12,#31,$);
ENDSEC;
END-ISO-10303-21;
";
        std::fs::write(&path, ifc_content).unwrap();

        let meshes = read(&path, u64::MAX).expect("the extrusion should read");
        let first = meshes.first().expect("a mesh from the extruded wall");
        assert!(!first.positions.is_empty());
        assert!(!first.indices.is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn surface_styles_colour_elements_and_only_clear_ones_stay_translucent() {
        let source = ifc_file(
            "#1=IFCPROJECT('0001',$,'Project',$,$,$,$,$,$);
#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#13=IFCDIRECTION((0.,0.,1.));
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,2.0,1.0);
#21=IFCEXTRUDEDAREASOLID(#20,#11,#13,3.0);
#22=IFCEXTRUDEDAREASOLID(#20,#11,#13,3.0);
#23=IFCEXTRUDEDAREASOLID(#20,#11,#13,3.0);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#21));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#32=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#22));
#33=IFCPRODUCTDEFINITIONSHAPE($,$,(#32));
#34=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#23));
#35=IFCPRODUCTDEFINITIONSHAPE($,$,(#34));
#40=IFCPLATE('pane',$,'Pane',$,$,#12,#31,$,$);
#41=IFCSLAB('slab',$,'Slab',$,$,#12,#33,$,$);
#42=IFCWALL('wall',$,'Wall',$,$,#12,#35,$,$);
#50=IFCCOLOURRGB($,0.2,0.4,0.6);
#51=IFCSURFACESTYLERENDERING(#50,0.6,$,$,$,$,$,$,.NOTDEFINED.);
#52=IFCSURFACESTYLE('glass',.BOTH.,(#51));
#53=IFCSTYLEDITEM(#21,(#52),$);
#60=IFCCOLOURRGB($,0.4,0.4,0.4);
#61=IFCSURFACESTYLERENDERING(#60,0.02,$,$,$,$,$,$,.NOTDEFINED.);
#62=IFCSURFACESTYLE('concrete',.BOTH.,(#61));
#63=IFCSTYLEDITEM(#22,(#62),$);",
        );

        let elements = read_elements(&source, u64::MAX).expect("the styled model should read");
        let color_of = |global_id: &str| {
            elements
                .meshes
                .iter()
                .find(|mesh| mesh.asset_id.as_deref() == Some(global_id))
                .and_then(|mesh| mesh.element_color)
                .unwrap_or_else(|| panic!("{global_id} has a coloured mesh"))
        };
        assert_eq!(color_of("pane"), [51, 102, 153, 102]);
        assert_eq!(color_of("slab"), [102, 102, 102, 255]);
        assert_eq!(color_of("wall"), [217, 217, 217, 255]);
    }

    #[test]
    fn a_windows_glass_and_frame_are_separate_meshes() {
        let source = ifc_file(
            "#10=IFCCARTESIANPOINT((0.,0.,0.));
#11=IFCAXIS2PLACEMENT3D(#10,$,$);
#12=IFCLOCALPLACEMENT($,#11);
#13=IFCDIRECTION((0.,0.,1.));
#20=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,1.2,0.08);
#21=IFCEXTRUDEDAREASOLID(#20,#11,#13,1.4);
#22=IFCRECTANGLEPROFILEDEF(.AREA.,$,#11,1.0,0.02);
#23=IFCEXTRUDEDAREASOLID(#22,#11,#13,1.2);
#30=IFCSHAPEREPRESENTATION($,'Body','SweptSolid',(#21,#23));
#31=IFCPRODUCTDEFINITIONSHAPE($,$,(#30));
#40=IFCWINDOW('window',$,'Window',$,$,#12,#31,$,$,$,$,$,$);
#50=IFCCOLOURRGB($,0.55,0.35,0.2);
#51=IFCSURFACESTYLERENDERING(#50,0.0,$,$,$,$,$,$,.NOTDEFINED.);
#52=IFCSURFACESTYLE('frame',.BOTH.,(#51));
#53=IFCSTYLEDITEM(#21,(#52),$);
#60=IFCCOLOURRGB($,0.7,0.85,0.95);
#61=IFCSURFACESTYLERENDERING(#60,0.7,$,$,$,$,$,$,.NOTDEFINED.);
#62=IFCSURFACESTYLE('glass',.BOTH.,(#61));
#63=IFCSTYLEDITEM(#23,(#62),$);",
        );

        let meshes: Vec<_> = read_elements(&source, u64::MAX)
            .expect("the window should read")
            .meshes
            .into_iter()
            .filter(|mesh| mesh.asset_id.as_deref() == Some("window"))
            .collect();

        let mut colors: Vec<[u8; 4]> = meshes
            .iter()
            .filter_map(|mesh| mesh.element_color)
            .collect();
        colors.sort();
        assert_eq!(
            colors,
            vec![[140, 89, 51, 255], [179, 217, 242, 77]],
            "the frame stays opaque and the glass stays translucent"
        );
        assert!(meshes.iter().all(|mesh| !mesh.indices.is_empty()));
    }

    fn cubic_metres_of(source: &[u8], express_id: u32) -> Option<f64> {
        for_each_mesh_batch(source, u64::MAX, &TilingProgress::unreported(), |_, _| {
            Ok(())
        })
        .unwrap()
        .cubic_metres_by_express_id
        .get(&express_id)
        .copied()
    }

    fn ifc_of_surface_model(face_corners: &[[u32; 4]]) -> Vec<u8> {
        let faces: String = face_corners
            .iter()
            .enumerate()
            .map(|(index, [a, b, c, d])| {
                let id = 520 + 10 * index;
                format!(
                    "#{id}=IFCPOLYLOOP((#50{a},#50{b},#50{c},#50{d}));\n\
                     #{}=IFCFACEOUTERBOUND(#{id},.T.);\n#{}=IFCFACE((#{}));\n",
                    id + 1,
                    id + 2,
                    id + 1,
                )
            })
            .collect();
        let face_ids: Vec<String> = (0..face_corners.len())
            .map(|index| format!("#{}", 522 + 10 * index))
            .collect();
        ifc_file(&format!(
            "{PROJECT_IN_METRES}#20=IFCLOCALPLACEMENT($,#11);\n\
             #500=IFCCARTESIANPOINT((5.,5.,5.));\n#501=IFCCARTESIANPOINT((7.,5.,5.));\n\
             #502=IFCCARTESIANPOINT((7.,6.,5.));\n#503=IFCCARTESIANPOINT((5.,6.,5.));\n\
             #504=IFCCARTESIANPOINT((5.,5.,8.));\n#505=IFCCARTESIANPOINT((7.,5.,8.));\n\
             #506=IFCCARTESIANPOINT((7.,6.,8.));\n#507=IFCCARTESIANPOINT((5.,6.,8.));\n\
             {faces}\
             #600=IFCCONNECTEDFACESET(({}));\n#601=IFCFACEBASEDSURFACEMODEL((#600));\n\
             #602=IFCSHAPEREPRESENTATION(#13,'Body','SurfaceModel',(#601));\n\
             #603=IFCPRODUCTDEFINITIONSHAPE($,$,(#602));\n\
             #604=IFCFURNISHINGELEMENT('0Cabinet00000000000000',$,'Cabinet',$,$,#20,#603,$);\n",
            face_ids.join(","),
        ))
    }

    fn only_mesh_of(source: &[u8]) -> MeshData {
        let meshes = read_elements(source, u64::MAX).unwrap().meshes;
        let [mesh] = <[MeshData; 1]>::try_from(meshes).expect("the cabinet is one mesh");
        mesh
    }

    #[test]
    fn a_closed_surface_model_with_faces_pointing_inwards_is_turned_outwards() {
        let source = ifc_of_surface_model(&[
            [0, 3, 2, 1],
            // the top and the side at x 7 point into the box
            [4, 7, 6, 5],
            [1, 5, 6, 2],
            [0, 1, 5, 4],
            [2, 3, 7, 6],
            [3, 0, 4, 7],
        ]);
        let mesh = only_mesh_of(&source);

        let cubic_metres = cubic_metres_of(&source, 604).expect("a closed shape has a volume");
        assert!((cubic_metres - 6.0).abs() < 1e-6, "{cubic_metres}");
        assert!((volume(&mesh) - 6.0).abs() < 1e-6, "{}", volume(&mesh));
        assert!(!mesh.double_sided);
        for (position, normal) in mesh.positions.iter().zip(&mesh.normals) {
            let from_centre = [position[0] - 6.0, position[1] - 5.5, position[2] - 6.5];
            let outwards: f64 = (0..3)
                .map(|axis| from_centre[axis] * f64::from(normal[axis]))
                .sum();
            assert!(outwards > 0.0, "{normal:?} at {position:?}");
        }
    }

    #[test]
    fn an_open_surface_model_is_seen_from_both_sides_and_has_no_volume() {
        let source = ifc_of_surface_model(&[[0, 3, 2, 1], [0, 1, 5, 4], [2, 3, 7, 6]]);

        assert!(only_mesh_of(&source).double_sided);
        assert_eq!(cubic_metres_of(&source, 604), None);
    }

    #[test]
    fn a_box_with_a_corner_on_the_edge_of_one_face_has_a_volume() {
        let box_faces = [
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [1, 2, 6, 5],
            [0, 1, 5, 4],
            [2, 3, 7, 6],
            [3, 0, 4, 7],
        ];
        let source = String::from_utf8(ifc_of_surface_model(&box_faces)).unwrap();
        // the front is two faces that meet at #508, and the bottom still has the whole edge from #500 to #501
        let source = source
            .replace(
                "IFCPOLYLOOP((#500,#501,#505,#504));",
                "IFCPOLYLOOP((#508,#501,#505,#504));\n#508=IFCCARTESIANPOINT((6.,5.,5.));\n\
                 #610=IFCPOLYLOOP((#500,#508,#504));\n#611=IFCFACEOUTERBOUND(#610,.T.);\n\
                 #612=IFCFACE((#611));",
            )
            .replace("IFCCONNECTEDFACESET((", "IFCCONNECTEDFACESET((#612,");
        assert!(
            only_mesh_of(source.as_bytes()).double_sided,
            "ifc-lite finds the edge at the extra corner open"
        );
        let cubic_metres = cubic_metres_of(source.as_bytes(), 604).expect("a volume");
        assert!((cubic_metres - 6.0).abs() < 1e-6, "{cubic_metres}");
    }

    #[test]
    fn a_triangle_smaller_than_the_edge_tolerance_is_divided_once_per_edge() {
        let tiny = Mesh {
            positions: vec![0.0, 0.0, 0.0, 2e-5, 0.0, 0.0, 1e-5, 1.8e-5, 0.0],
            indices: vec![0, 1, 2],
            ..Mesh::default()
        };
        let triangles = with_edges_split_at_vertices(&tiny).indices.len() / 3;
        assert!((1..=4).contains(&triangles), "{triangles} triangles");
    }

    #[test]
    fn two_blocks_that_share_an_edge_have_the_volume_of_both() {
        let prism = |a: u32, b: u32, c: u32| {
            format!(
                "(#50{a},#50{c},#50{b})|(#51{a},#51{b},#51{c})|(#50{a},#50{b},#51{b},#51{a})|\
                 (#50{b},#50{c},#51{c},#51{b})|(#50{c},#50{a},#51{a},#51{c})"
            )
        };
        let mut data = format!("{PROJECT_IN_METRES}#20=IFCLOCALPLACEMENT($,#11);\n");
        // the blocks meet at the upright edge through corner 0
        for (corner, [x, y]) in [[0.0, 0.0], [2.0, 0.0], [0.0, 1.0], [-2.0, 0.0], [0.0, -1.0]]
            .iter()
            .enumerate()
        {
            data.push_str(&format!(
                "#50{corner}=IFCCARTESIANPOINT(({x:?},{y:?},0.));\n\
                 #51{corner}=IFCCARTESIANPOINT(({x:?},{y:?},3.));\n"
            ));
        }
        let mut faces = Vec::new();
        for (index, corners) in [prism(0, 1, 2), prism(0, 3, 4)]
            .join("|")
            .split('|')
            .enumerate()
        {
            let id = 520 + 3 * index;
            data.push_str(&format!(
                "#{id}=IFCPOLYLOOP({corners});\n#{}=IFCFACEOUTERBOUND(#{id},.T.);\n#{}=IFCFACE((#{}));\n",
                id + 1,
                id + 2,
                id + 1
            ));
            faces.push(format!("#{}", id + 2));
        }
        data.push_str(&format!(
            "#600=IFCCLOSEDSHELL(({}));\n#601=IFCFACETEDBREP(#600);\n\
             #602=IFCSHAPEREPRESENTATION(#13,'Body','Brep',(#601));\n\
             #603=IFCPRODUCTDEFINITIONSHAPE($,$,(#602));\n\
             #604=IFCSTAIR('0Stair0000000000000000',$,'Stair',$,$,#20,#603,$,$);\n",
            faces.join(",")
        ));
        let source = ifc_file(&data);

        assert!(
            only_mesh_of(&source).double_sided,
            "ifc-lite finds the shared edge open"
        );
        let cubic_metres = cubic_metres_of(&source, 604).expect("a volume");
        assert!((cubic_metres - 6.0).abs() < 1e-6, "{cubic_metres}");
    }

    #[test]
    fn a_walls_volume_leaves_out_its_opening() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}{OPENING}{OPENING_VOIDS_WALL}"
        ));

        let cubic_metres = cubic_metres_of(&source, 100).expect("the cut wall has a volume");
        assert!((cubic_metres - 2.46).abs() < 1e-3, "{cubic_metres}");
    }

    #[test]
    fn an_opening_cuts_its_wall_and_is_no_mesh_of_its_own() {
        let uncut = read_elements(
            &ifc_file(&format!("{PROJECT_IN_METRES}{WALL}{OPENING}")),
            u64::MAX,
        )
        .unwrap()
        .meshes;
        let cut = read_elements(
            &ifc_file(&format!(
                "{PROJECT_IN_METRES}{WALL}{OPENING}{OPENING_VOIDS_WALL}"
            )),
            u64::MAX,
        )
        .unwrap()
        .meshes;

        assert_eq!(uncut.len(), 1, "only the wall is a mesh without the void");
        assert_eq!(cut.len(), 1, "only the wall is a mesh with the void");
        assert_eq!(cut[0].asset_id.as_deref(), Some(WALL_GLOBAL_ID));
        assert_ne!(cut[0].indices.len(), uncut[0].indices.len());
        assert!((volume(&uncut[0]) - 3.0).abs() < 0.01);
        assert!((volume(&uncut[0]) - volume(&cut[0]) - 0.54).abs() < 0.04);
        assert!(!cut[0].double_sided);
    }

    fn surface_area(mesh: &MeshData) -> f64 {
        let triangles = mesh.indices.as_chunks::<3>().0.iter();
        triangles
            .map(|triangle| {
                let [first, second, third] = triangle.map(|index| mesh.positions[index as usize]);
                let along = |end: [f64; 3]| std::array::from_fn(|axis| end[axis] - first[axis]);
                let normal = cross(along(second), along(third));
                normal.iter().map(|part| part * part).sum::<f64>().sqrt() / 2.0
            })
            .sum()
    }

    struct Cuboid {
        low: [f64; 3],
        high: [f64; 3],
    }

    fn ifc_of_wall_with(opening: &[Cuboid]) -> Vec<u8> {
        let mut data = format!("{PROJECT_IN_METRES}{WALL}{OPENING_VOIDS_WALL}");
        let mut solid_ids = Vec::new();
        for (index, Cuboid { low, high }) in opening.iter().enumerate() {
            let id = 1000 + index * 10;
            let [width, depth, height] = std::array::from_fn(|axis| high[axis] - low[axis]);
            let [x, y] = [low[0] + width / 2.0, low[1] + depth / 2.0];
            data.push_str(&format!(
                "#{id}=IFCEXTRUDEDAREASOLID(#{},#{},#42,{height:?});\n\
                 #{}=IFCRECTANGLEPROFILEDEF(.AREA.,$,#31,{width:?},{depth:?});\n\
                 #{}=IFCAXIS2PLACEMENT3D(#{},$,$);\n\
                 #{}=IFCCARTESIANPOINT(({x:?},{y:?},{:?}));\n",
                id + 1,
                id + 2,
                id + 1,
                id + 2,
                id + 3,
                id + 3,
                low[2],
            ));
            solid_ids.push(format!("#{id}"));
        }
        data.push_str(&format!(
            "#900=IFCSHAPEREPRESENTATION(#13,'Body','SweptSolid',({}));\n\
             #901=IFCPRODUCTDEFINITIONSHAPE($,$,(#900));\n\
             #200=IFCOPENINGELEMENT('0Opening00000000000000',$,'Window',$,$,#20,#901,$,.OPENING.);\n",
            solid_ids.join(",")
        ));
        ifc_file(&data)
    }

    fn wall_cut_by(opening: &[Cuboid]) -> IfcElements {
        read_elements(&ifc_of_wall_with(opening), u64::MAX).unwrap()
    }

    const UNCUT_WALL_AREA: f64 = 2.0 * (4.0 * 2.5 + 4.0 * 0.3 + 2.5 * 0.3);

    #[track_caller]
    fn assert_one_wall_of(elements: &IfcElements, expected_volume: f64, expected_area: f64) {
        assert_eq!(elements.dropped.first_reasons, Vec::<String>::new());
        assert_eq!(elements.meshes.len(), 1);
        let wall = &elements.meshes[0];
        assert!(
            (volume(wall) - expected_volume).abs() < 0.005,
            "volume {}",
            volume(wall)
        );
        assert!(
            (surface_area(wall) - expected_area).abs() < 0.03,
            "area {}",
            surface_area(wall)
        );
    }

    #[test]
    fn a_stepped_opening_leaves_its_step_in_the_wall() {
        let narrow_front = Cuboid {
            low: [-0.5, -0.4, 0.5],
            high: [0.5, -0.05, 1.5],
        };
        let wide_back = Cuboid {
            low: [-0.8, -0.05, 0.5],
            high: [0.8, 0.4, 1.5],
        };

        let elements = wall_cut_by(&[narrow_front, wide_back]);

        let sides_of_the_hole = 2.0 * (1.0 + 1.0) * 0.1 + 2.0 * (1.6 + 1.0) * 0.2;
        let step = 1.6 - 1.0;
        let expected_area = UNCUT_WALL_AREA - 1.0 - 1.6 + sides_of_the_hole + step;
        assert_one_wall_of(&elements, 3.0 - 0.1 - 0.32, expected_area);
    }

    #[test]
    fn an_opening_through_part_of_the_wall_leaves_the_rest() {
        let recess = Cuboid {
            low: [-0.5, 0.0, 0.5],
            high: [0.5, 0.15, 1.5],
        };

        let elements = wall_cut_by(&[recess]);

        assert_one_wall_of(&elements, 3.0 - 0.15, UNCUT_WALL_AREA + 4.0 * 0.15);
    }

    #[test]
    fn an_opening_of_two_touching_solids_leaves_no_sheet_between_them() {
        let front = Cuboid {
            low: [-0.5, -0.4, 0.5],
            high: [0.5, 0.05, 1.5],
        };
        let back = Cuboid {
            low: [-0.5, 0.05, 0.5],
            high: [0.5, 0.4, 1.5],
        };

        let elements = wall_cut_by(&[front, back]);

        assert_one_wall_of(&elements, 3.0 - 0.3, UNCUT_WALL_AREA - 2.0 + 4.0 * 0.3);
    }

    #[test]
    fn an_opening_a_hair_short_of_the_walls_faces_leaves_no_sheet_over_it() {
        let opening = Cuboid {
            low: [-0.5, -0.149_99, 0.5],
            high: [0.5, 0.149_99, 1.5],
        };

        let elements = wall_cut_by(&[opening]);

        assert_one_wall_of(&elements, 3.0 - 0.3, UNCUT_WALL_AREA - 2.0 + 4.0 * 0.3);
    }

    #[test]
    fn an_opening_that_only_touches_the_wall_is_no_lost_geometry() {
        let beside = Cuboid {
            low: [-0.5, 0.15, 0.5],
            high: [0.5, 0.4, 1.5],
        };

        let elements = wall_cut_by(&[beside]);

        assert_one_wall_of(&elements, 3.0, UNCUT_WALL_AREA);
    }

    #[test]
    fn an_opening_larger_than_its_wall_leaves_no_wall_and_no_lost_geometry() {
        let everything = Cuboid {
            low: [-3.0, -1.0, -1.0],
            high: [3.0, 1.0, 4.0],
        };

        let elements = wall_cut_by(&[everything]);

        assert_eq!(elements.meshes.len(), 0);
        assert_eq!(elements.dropped.count, 0);
    }

    #[test]
    fn a_wall_stored_around_its_own_origin_is_cut_where_the_opening_is() {
        let off_centre = Cuboid {
            low: [0.6, -0.4, 1.0],
            high: [1.6, 0.4, 2.0],
        };
        let source = ifc_of_wall_with(&[off_centre]);
        let mut decoder = EntityDecoder::new(&source);
        // ifc-lite stores every mesh around its own origin in a browser, and native builds have it off
        let router = GeometryRouter::with_scale_and_local_frame(1.0, true);
        let wall = decoder.decode_by_id(100).unwrap();
        let mut parts = router
            .process_element_with_submeshes(&wall, &mut decoder)
            .unwrap();
        assert_ne!(parts.sub_meshes[0].mesh.origin, [0.0; 3]);

        let cuts = cut_openings(&mut parts, &[200], &router, &mut decoder);

        assert_eq!(cuts.failures, Vec::<String>::new());
        let cut = meshes_of_styled_parts(
            &parts,
            &[FaceSides::Outward],
            |_| None,
            None,
            [1.0; 4],
            String::new(),
            None,
        )
        .remove(0);
        assert!((volume(&cut) - (3.0 - 0.3)).abs() < 0.005);
        let on_the_hole = |position: &[f64; 3]| {
            let [x, _, z] = *position;
            (0.59..1.61).contains(&x) && (0.99..2.01).contains(&z)
        };
        assert!(cut.positions.iter().filter(|p| on_the_hole(p)).count() >= 8);
        let lowest = cut.positions.iter().map(|p| p[2]).fold(f64::MAX, f64::min);
        assert!(lowest.abs() < 1e-3, "{lowest}");
    }

    #[test]
    fn rooms_are_meshed_only_when_asked_for() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #401=IFCSPACE('0Space0000000000000000',$,'Room',$,$,#20,#51,$,.ELEMENT.,.SPACE.,$);\n"
        ));
        let ids_with = |rooms: Rooms| -> Vec<Option<String>> {
            let elements = read_elements_with_progress(&source, u64::MAX, rooms, |_| {}).unwrap();
            elements
                .meshes
                .into_iter()
                .map(|mesh| mesh.asset_id)
                .collect()
        };

        assert_eq!(ids_with(Rooms::LeftOut), [Some(WALL_GLOBAL_ID.to_string())]);
        assert_eq!(
            ids_with(Rooms::Meshed),
            [WALL_GLOBAL_ID, "0Space0000000000000000"].map(|id| Some(id.to_string()))
        );
    }

    #[test]
    fn spaces_and_spatial_zones_are_not_tiled() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #401=IFCSPACE('0Space0000000000000000',$,'Room',$,$,#20,#51,$,.ELEMENT.,.SPACE.,$);\n\
             #402=IFCSPATIALZONE('0Zone00000000000000000',$,'Zone',$,$,#20,#51,$,$);\n"
        ));

        let elements = read_elements(&source, u64::MAX).unwrap();

        assert_eq!(elements.meshes.len(), 1);
        assert_eq!(elements.meshes[0].asset_id.as_deref(), Some(WALL_GLOBAL_ID));
        assert_eq!(elements.dropped.count, 0);
    }

    #[test]
    fn a_site_with_a_body_is_tiled() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}{SITE_WITHOUT_COORDINATES_WITH_THE_WALLS_BODY}"
        ));

        let meshes = read_elements(&source, u64::MAX).unwrap().meshes;

        assert!(
            meshes
                .iter()
                .any(|mesh| mesh.asset_id.as_deref() == Some("0Site00000000000000000")),
            "the site's body is no mesh"
        );
    }

    #[test]
    fn an_element_that_fails_to_convert_is_counted_and_the_rest_still_read() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #101=IFCWALL('0Broken000000000000000',$,'Broken',$,$,#20,#999,'Tag',$);\n"
        ));

        let elements = read_elements(&source, u64::MAX).unwrap();

        assert_eq!(elements.meshes.len(), 1);
        assert_eq!(elements.dropped.count, 1);
        assert!(
            elements.dropped.first_reasons[0].contains("#101"),
            "{:?}",
            elements.dropped.first_reasons
        );
        let summary = elements.dropped.summary().expect("a summary of the drop");
        assert!(summary.starts_with("1 IFC elements"), "{summary}");
    }

    #[test]
    fn only_the_first_drop_reasons_are_kept_but_every_drop_counts() {
        let broken_walls: String = (500..510)
            .map(|id| format!("#{id}=IFCWALL('0Broken{id}',$,'Broken',$,$,#20,#999,'Tag',$);\n"))
            .collect();
        let source = ifc_file(&format!("{PROJECT_IN_METRES}{WALL}{broken_walls}"));

        let dropped = read_elements(&source, u64::MAX).unwrap().dropped;

        assert_eq!(dropped.count, 10);
        assert_eq!(dropped.first_reasons.len(), MOST_DROPPED_ELEMENT_REASONS);
    }

    #[test]
    fn a_product_with_no_representation_is_not_a_drop() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,$,$,$,$,$);\n"
        ));

        let elements = read_elements(&source, u64::MAX).unwrap();

        assert!(elements.meshes.is_empty());
        assert_eq!(elements.dropped.count, 0);
        assert_eq!(elements.dropped.summary(), None);
    }

    fn ifc_of_wall_and_proxy_mapped_from_a_set_of(set_elements: &str) -> Vec<u8> {
        ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #500=IFCCARTESIANPOINT((0.,0.,0.));\n\
             #501=IFCCARTESIANPOINT((1.,0.,0.));\n\
             #502=IFCPOLYLINE((#500,#501));\n\
             #503=IFCPLANE(#11);\n\
             #520=IFCGEOMETRICSET(({set_elements}));\n\
             #521=IFCSHAPEREPRESENTATION(#13,'Body','GeometricSet',(#520));\n\
             #522=IFCREPRESENTATIONMAP(#11,#521);\n\
             #523=IFCCARTESIANTRANSFORMATIONOPERATOR3D($,$,#12,$,$);\n\
             #524=IFCMAPPEDITEM(#522,#523);\n\
             #525=IFCSHAPEREPRESENTATION(#13,'Body','MappedRepresentation',(#524));\n\
             #526=IFCPRODUCTDEFINITIONSHAPE($,$,(#525));\n\
             #527=IFCPROXY('0Proxy0000000000000000',$,'Bedroom',$,$,#20,#526,.PRODUCT.,$);\n"
        ))
    }

    #[test]
    fn a_proxy_drawn_with_lines_is_no_lost_geometry() {
        let source = ifc_of_wall_and_proxy_mapped_from_a_set_of("#502,#500");

        let elements = read_elements(&source, u64::MAX).unwrap();

        assert_eq!(elements.meshes.len(), 1);
        assert_eq!(elements.dropped.count, 0, "{:?}", elements.dropped);
    }

    #[test]
    fn a_proxy_with_a_surface_that_is_not_meshed_is_lost_geometry() {
        let source = ifc_of_wall_and_proxy_mapped_from_a_set_of("#502,#503");

        let elements = read_elements(&source, u64::MAX).unwrap();

        assert_eq!(
            elements.dropped.first_reasons,
            ["IfcProxy #527: no triangles"]
        );
    }

    #[test]
    fn an_annotation_of_lines_and_text_is_no_lost_geometry() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #500=IFCCARTESIANPOINT((0.,0.));\n\
             #501=IFCCARTESIANPOINT((1.,0.));\n\
             #502=IFCPOLYLINE((#500,#501));\n\
             #510=IFCGEOMETRICCURVESET((#502));\n\
             #511=IFCTEXTLITERALWITHEXTENT('4.00',#31,.LEFT.,#512,'center');\n\
             #512=IFCPLANAREXTENT(1.,1.);\n\
             #513=IFCSHAPEREPRESENTATION(#13,'Annotation','Annotation2D',(#510,#511));\n\
             #514=IFCPRODUCTDEFINITIONSHAPE($,$,(#513));\n\
             #515=IFCANNOTATION('0Annotation00000000000',$,$,$,$,#20,#514);\n"
        ));

        let elements = read_elements(&source, u64::MAX).unwrap();

        assert_eq!(elements.meshes.len(), 1);
        assert_eq!(elements.dropped.count, 0, "{:?}", elements.dropped);
    }

    #[test]
    fn bytes_that_are_not_utf8_still_read() {
        let mut source = ifc_file(&format!("{PROJECT_IN_METRES}{WALL}"));
        let name_at = source
            .windows(b"'Wall'".len())
            .position(|window| window == b"'Wall'")
            .unwrap();
        source[name_at + 2] = 0xe9;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin1.ifc");
        std::fs::write(&path, &source).unwrap();

        let meshes = read(&path, u64::MAX).expect("a Latin-1 name is no reason to fail");

        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].asset_id.as_deref(), Some(WALL_GLOBAL_ID));
    }

    #[test]
    fn ref_elevation_is_in_the_project_length_unit() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_MILLIMETRES}\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),12500.,$,$);\n"
        ));

        let placement = site_placement(&source, None)
            .unwrap()
            .expect("a site placement");

        assert!(
            (placement.elevation - 12.5).abs() < HEIGHT_TOLERANCE_METRES,
            "{placement:?}"
        );
    }

    #[test]
    fn true_north_along_the_x_axis_turns_x_to_north() {
        let source = ifc_file(
            "#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);\n\
             #7=IFCUNITASSIGNMENT((#8));\n\
             #8=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);\n\
             #10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,#14);\n\
             #11=IFCAXIS2PLACEMENT3D(#12,$,$);\n\
             #12=IFCCARTESIANPOINT((0.,0.,0.));\n\
             #14=IFCDIRECTION((1.,0.));\n\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),$,$,$);\n",
        );

        let placement = site_placement(&source, None)
            .unwrap()
            .expect("a site placement");

        assert!(
            (placement.x_axis_from_east_radians - std::f64::consts::FRAC_PI_2).abs()
                < ANGLE_TOLERANCE_RADIANS,
            "{placement:?}"
        );
        assert!(
            (x_axis_from_east_radians(&source).unwrap() - std::f64::consts::FRAC_PI_2).abs()
                < ANGLE_TOLERANCE_RADIANS
        );
    }

    #[test]
    fn true_north_comes_from_a_later_context_when_the_first_has_none() {
        let source = ifc_file(
            "#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#9,#10),#7);\n\
             #7=IFCUNITASSIGNMENT((#8));\n\
             #8=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);\n\
             #9=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Plan',2,1.E-5,#11,$);\n\
             #10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,#14);\n\
             #11=IFCAXIS2PLACEMENT3D(#12,$,$);\n\
             #12=IFCCARTESIANPOINT((0.,0.,0.));\n\
             #14=IFCDIRECTION((0.5,0.8660254));\n\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),$,$,$);\n",
        );
        let thirty_degrees = std::f64::consts::FRAC_PI_6;

        let placement = site_placement(&source, None)
            .unwrap()
            .expect("a site placement");

        assert!(
            (placement.x_axis_from_east_radians - thirty_degrees).abs() < ANGLE_TOLERANCE_RADIANS,
            "{placement:?}"
        );
        assert!(
            (x_axis_from_east_radians(&source).unwrap() - thirty_degrees).abs()
                < ANGLE_TOLERANCE_RADIANS
        );
    }

    // UTM 32N (500000, 0) sits on 9 degrees east at the equator, where grid and true north agree
    const MAP_CONVERSION_TURNED_A_QUARTER: &str = "\
#60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);
#61=IFCMAPCONVERSION(#10,#60,500000.,0.,100.,0.,1.,1.);
";

    #[test]
    fn a_map_conversion_places_and_rotates_the_model() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{MAP_CONVERSION_TURNED_A_QUARTER}"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(placement.latitude.abs() < DEGREE_TOLERANCE, "{placement:?}");
        assert!(
            (placement.elevation - 100.0).abs() < HEIGHT_TOLERANCE_METRES,
            "{placement:?}"
        );
        assert!(
            (placement.x_axis_from_east_radians - std::f64::consts::FRAC_PI_2).abs()
                < ANGLE_TOLERANCE_RADIANS,
            "{placement:?}"
        );
    }

    #[test]
    fn a_map_conversion_outranks_the_site() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{MAP_CONVERSION_TURNED_A_QUARTER}\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),$,$,$);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(placement.latitude.abs() < DEGREE_TOLERANCE, "{placement:?}");
    }

    #[test]
    fn grid_north_east_of_the_central_meridian_bears_east_of_true_north() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,600000.,5000000.,0.,1.,0.,1.);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        // UTM convergence there is about 0.9 degrees, and it turns the model clockwise
        assert!(
            placement.x_axis_from_east_radians < -0.005
                && placement.x_axis_from_east_radians > -0.03,
            "{placement:?}"
        );
    }

    #[test]
    fn map_coordinates_with_no_map_unit_are_in_the_project_unit() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_MILLIMETRES}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,500000000.,0.,100000.,1.,0.,0.001);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(
            (placement.elevation - 100.0).abs() < HEIGHT_TOLERANCE_METRES,
            "{placement:?}"
        );
    }

    #[test]
    fn a_map_unit_outranks_the_project_unit() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_MILLIMETRES}\
             #62=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);\n\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,#62);\n\
             #61=IFCMAPCONVERSION(#10,#60,500000.,0.,100.,1.,0.,0.001);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(
            (placement.elevation - 100.0).abs() < HEIGHT_TOLERANCE_METRES,
            "{placement:?}"
        );
    }

    const FOOT_UNIT_AS_ENTITY_62: &str = "\
#62=IFCCONVERSIONBASEDUNIT(#63,.LENGTHUNIT.,'FOOT',#64);
#63=IFCDIMENSIONALEXPONENTS(1,0,0,0,0,0,0);
#64=IFCMEASUREWITHUNIT(IFCLENGTHMEASURE(0.3048),#65);
#65=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);
";

    #[test]
    fn a_foot_map_unit_converts_to_a_metre_crs() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{FOOT_UNIT_AS_ENTITY_62}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,#62);\n\
             #61=IFCMAPCONVERSION(#10,#60,1640419.9475,0.,328.0839895,1.,0.,1.);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(placement.latitude.abs() < DEGREE_TOLERANCE, "{placement:?}");
        assert!((placement.elevation - 100.0).abs() < 1e-3, "{placement:?}");
    }

    // echo 500000 5000000 | cs2cs -f %.9f EPSG:32632 EPSG:4326
    const UTM_32N_5000_KM_NORTH_LATITUDE: f64 = 45.153_477_183;
    const UTM_32N_IN_FEET_WKT: &str = r#"PROJCS["site grid",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",1640419.9475],PARAMETER["false_northing",0],UNIT["foot",0.3048]]"#;

    #[test]
    fn a_map_crs_given_only_as_well_known_text_places_the_model_in_its_unit() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}\
             #60=IFCPROJECTEDCRS('site grid',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,500000.,5000000.,0.,1.,0.,1.);\n\
             #63=IFCWELLKNOWNTEXT('{UTM_32N_IN_FEET_WKT}',#60);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(
            (placement.latitude - UTM_32N_5000_KM_NORTH_LATITUDE).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
    }

    #[test]
    fn a_foot_project_converts_to_a_us_survey_foot_crs() {
        // NGS mark JV7114 in EPSG:2248, projicio's own check of that CRS's unit
        let source = ifc_file(&format!(
            "#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);\n\
             #7=IFCUNITASSIGNMENT((#62));\n\
             #10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,$);\n\
             #11=IFCAXIS2PLACEMENT3D(#12,$,$);\n\
             #12=IFCCARTESIANPOINT((0.,0.,0.));\n\
             {FOOT_UNIT_AS_ENTITY_62}\
             #60=IFCPROJECTEDCRS('EPSG:2248',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,1268515.15,489532.10,100.,1.,0.,1.);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude + 77.154).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(
            (placement.latitude - 39.011).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!((placement.elevation - 30.48).abs() < 1e-3, "{placement:?}");
    }

    const COMPOUND_DEGREE_TOLERANCE: f64 = 1e-9;
    // cs2cs EPSG:7415 EPSG:4979 moves a point 0.015 mm north for each metre of height
    const ONE_METRE_UP_TOLERANCE_METRES: f64 = 1e-4;

    #[test]
    fn a_compound_map_crs_places_the_model_with_its_height_as_cs2cs_without_grids() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}\
             #60=IFCPROJECTEDCRS('EPSG:7415',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,155000.,463000.,10.,1.,0.,1.);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");
        let one_metre_up = map_conversion_placement(&source, None)
            .unwrap()
            .expect("a map conversion placement")
            .east_north_up_of([0.0, 0.0, 1.0])
            .unwrap();

        // echo 155000 463000 10 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 12 EPSG:7415 EPSG:4979
        assert!(
            (placement.longitude - 5.387_203_508_483).abs() < COMPOUND_DEGREE_TOLERANCE
                && (placement.latitude - 52.155_172_302_577).abs() < COMPOUND_DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(
            (placement.elevation - 10.0).abs() < HEIGHT_TOLERANCE_METRES,
            "{placement:?}"
        );
        assert!(
            one_metre_up
                .iter()
                .zip([0.0, 0.0, 1.0])
                .all(|(got, expected)| (got - expected).abs() < ONE_METRE_UP_TOLERANCE_METRES),
            "{one_metre_up:?}"
        );
    }

    #[test]
    fn a_compound_map_crs_takes_the_height_in_its_vertical_unit_as_cs2cs() {
        let source = ifc_file(&format!(
            "#1=IFCPROJECT('0Project00000000000000',$,'Test',$,$,$,$,(#10),#7);\n\
             #7=IFCUNITASSIGNMENT((#62));\n\
             #10=IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-5,#11,$);\n\
             #11=IFCAXIS2PLACEMENT3D(#12,$,$);\n\
             #12=IFCCARTESIANPOINT((0.,0.,0.));\n\
             {FOOT_UNIT_AS_ENTITY_62}\
             #60=IFCPROJECTEDCRS('EPSG:8747',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,1268515.15,489532.10,100.,1.,0.,1.);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        // one international foot is 0.999998 US survey feet
        // echo 1268512.6129697 489531.1209358 99.9998 | PROJ_DATA=<proj.db and proj.ini> PROJ_NETWORK=OFF cs2cs -d 12 EPSG:8747 EPSG:4979
        assert!(
            (placement.longitude + 77.154_216_730_085).abs() < COMPOUND_DEGREE_TOLERANCE
                && (placement.latitude - 39.010_736_789_275).abs() < COMPOUND_DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert!(
            (placement.elevation - 30.48).abs() < HEIGHT_TOLERANCE_METRES,
            "{placement:?}"
        );
    }

    const SITE_WITH_COORDINATES: &str = "#2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),$,$,$);\n";

    #[test]
    fn a_crs_of_unknown_unit_refuses_the_placement_by_name_and_keeps_the_rotation() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{SITE_WITH_COORDINATES}\
             #60=IFCPROJECTEDCRS('EPSG:99999',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,1000.,2000.,0.,0.,1.,1.);\n"
        ));

        let error = site_placement(&source, None).unwrap_err().to_string();

        assert!(error.contains("EPSG:99999"), "{error}");
        assert!(error.contains("longitude and latitude"), "{error}");
        let rotation = x_axis_from_east_radians(&source).unwrap();
        assert!((rotation - std::f64::consts::FRAC_PI_2).abs() < ANGLE_TOLERANCE_RADIANS);
    }

    fn extents(mesh: &MeshData) -> [f64; 3] {
        std::array::from_fn(|axis| {
            let values = mesh.positions.iter().map(|position| position[axis]);
            values.clone().fold(f64::NEG_INFINITY, f64::max) - values.fold(f64::INFINITY, f64::min)
        })
    }

    fn assert_extents(mesh: &MeshData, expected: [f64; 3]) {
        let measured = extents(mesh);
        for axis in 0..3 {
            assert!(
                (measured[axis] - expected[axis]).abs() < 1e-3,
                "{measured:?}, expected {expected:?}"
            );
        }
    }

    #[test]
    fn map_conversion_factors_resize_the_model_wherever_it_is_placed() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}{SITE_WITH_COORDINATES}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSIONSCALED(#10,#60,500000.,0.,0.,0.,1.,$,0.3048,0.3048,0.3048);\n"
        ));

        let meshes = read_elements(&source, u64::MAX).unwrap().meshes;

        assert_extents(&meshes[0], [1.2192, 0.09144, 0.762]);
        assert!((volume(&meshes[0]) - 3.0 * 0.3048f64.powi(3)).abs() < 1e-3);
        let placement = site_placement(&source, None).unwrap().expect("a placement");
        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        let rotation = x_axis_from_east_radians(&source).unwrap();
        assert!((rotation - std::f64::consts::FRAC_PI_2).abs() < ANGLE_TOLERANCE_RADIANS);
    }

    #[test]
    fn each_factor_resizes_its_own_axis_and_normals_stay_unit_length() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSIONSCALED(#10,#60,500000.,0.,0.,1.,0.,$,0.5,1.,2.);\n"
        ));

        let meshes = read_elements(&source, u64::MAX).unwrap().meshes;

        assert_extents(&meshes[0], [2.0, 0.3, 5.0]);
        for normal in &meshes[0].normals {
            let length = normal
                .map(|component| component * component)
                .iter()
                .sum::<f32>()
                .sqrt();
            assert!((length - 1.0).abs() < 1e-5, "{normal:?}");
        }
    }

    #[test]
    fn factors_with_a_scale_that_converts_the_units_are_the_whole_resize() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_MILLIMETRES}\
             #62=IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.);\n\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,#62);\n\
             #61=IFCMAPCONVERSIONSCALED(#10,#60,500000.,0.,0.,1.,0.,0.001,0.5,0.5,0.5);\n"
        ));

        let scanned = scan_ifc(&source);
        assert_eq!(
            axis_factors_of_scan(&source, &scanned.scan).unwrap(),
            Some([0.5, 0.5, 0.5])
        );
    }

    #[test]
    fn factors_with_a_scale_that_does_not_convert_the_units_refuse_the_model_by_name() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}{FOOT_UNIT_AS_ENTITY_62}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,#62);\n\
             #61=IFCMAPCONVERSIONSCALED(#10,#60,500000.,0.,0.,1.,0.,$,0.5,0.5,0.5);\n"
        ));

        let error = read_elements(&source, u64::MAX)
            .err()
            .expect("a refusal")
            .to_string();

        assert!(error.contains("IfcMapConversionScaled"), "{error}");
        assert!(error.contains("Scale"), "{error}");
    }

    #[test]
    fn a_negative_factor_refuses_the_model_by_name() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSIONSCALED(#10,#60,500000.,0.,0.,1.,0.,$,-1.,1.,1.);\n"
        ));

        let error = read_elements(&source, u64::MAX)
            .err()
            .expect("a refusal")
            .to_string();

        assert!(error.contains("IfcMapConversionScaled"), "{error}");
        assert!(error.contains("mirror"), "{error}");
    }

    #[test]
    fn a_grid_scale_factor_leaves_the_model_size_and_the_placement_alone() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSIONSCALED(#10,#60,500000.,0.,0.,1.,0.,$,0.9996,0.9996,1.);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!(
            (placement.longitude - 9.0).abs() < DEGREE_TOLERANCE,
            "{placement:?}"
        );
        assert_extents(
            &read_elements(&source, u64::MAX).unwrap().meshes[0],
            [4.0, 0.3, 2.5],
        );
    }

    #[test]
    fn walls_sharing_one_body_are_charged_per_wall_past_the_byte_limit() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #101=IFCWALL('0SharedWall00000000000',$,'Wall',$,$,#20,#51,'Tag',$);\n"
        ));
        let meshes = read_elements(&source, u64::MAX).unwrap().meshes;
        assert_eq!(meshes.len(), 2);
        let both_walls: u64 = meshes.iter().map(bytes_held_by_mesh).sum();

        assert!(read_elements(&source, both_walls).is_ok());
        let error = read_elements(&source, both_walls - 1)
            .err()
            .expect("a refusal")
            .to_string();
        assert!(error.contains("byte limit"), "{error}");
    }

    #[test]
    fn each_mesh_is_charged_more_than_its_vertices_indices_and_text() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{WALL}\
             #101=IFCWALL('0SharedWall00000000000',$,'Wall',$,$,#20,#51,'Tag',$);\n"
        ));
        let meshes = read_elements(&source, u64::MAX).unwrap().meshes;
        let vertices_indices_and_text: u64 = meshes
            .iter()
            .map(|mesh| {
                mesh.positions.len() as u64 * BYTES_HELD_PER_VERTEX
                    + mesh.indices.len() as u64 * 4
                    + (mesh.name.len() + mesh.asset_id.as_ref().map_or(0, String::len)) as u64
            })
            .sum();

        let error = read_elements(&source, vertices_indices_and_text)
            .err()
            .expect("a refusal")
            .to_string();

        assert!(error.contains("byte limit"), "{error}");
    }

    #[test]
    fn a_hostile_well_known_text_under_a_geographic_crs_is_refused_by_name() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}\
             #60=IFCGEOGRAPHICCRS('custom',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,10.,20.,0.,0.,1.,1.);\n\
             #63=IFCWELLKNOWNTEXT('{}',#60);\n",
            "A[".repeat(1000)
        ));

        let error = site_placement(&source, None).unwrap_err().to_string();

        assert!(error.contains("nesting"), "{error}");
        let rotation = x_axis_from_east_radians(&source).unwrap();
        assert!((rotation - std::f64::consts::FRAC_PI_2).abs() < ANGLE_TOLERANCE_RADIANS);
    }

    const CONVERSION_TO_A_CRS_WITH_NO_CODE: &str = "\
#60=IFCPROJECTEDCRS('LocalGrid',$,$,$,$,$,$);
#61=IFCMAPCONVERSION(#10,#60,1000.,2000.,0.,0.,1.,1.);
";

    #[test]
    fn a_crs_with_no_code_fails_naming_it_when_there_is_no_site() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{CONVERSION_TO_A_CRS_WITH_NO_CODE}"
        ));

        let error = site_placement(&source, None).unwrap_err().to_string();

        assert!(error.contains("LocalGrid"), "{error}");
    }

    #[test]
    fn a_crs_with_no_code_falls_back_to_the_site_and_keeps_the_conversion_rotation() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{CONVERSION_TO_A_CRS_WITH_NO_CODE}\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),$,$,$);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!((placement.latitude - 51.5).abs() < 1e-6, "{placement:?}");
        assert!(
            (placement.x_axis_from_east_radians - std::f64::consts::FRAC_PI_2).abs()
                < ANGLE_TOLERANCE_RADIANS,
            "{placement:?}"
        );
    }

    #[test]
    fn a_map_conversion_with_zero_offsets_places_nothing() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}\
             #60=IFCPROJECTEDCRS('EPSG:32632',$,$,$,$,$,$);\n\
             #61=IFCMAPCONVERSION(#10,#60,0.,0.,0.,1.,0.,1.);\n\
             #2=IFCSITE('0Site00000000000000000',$,'Site',$,$,$,$,$,.ELEMENT.,(51,30,0),(0,7,40),$,$,$);\n"
        ));

        let placement = site_placement(&source, None).unwrap().expect("a placement");

        assert!((placement.latitude - 51.5).abs() < 1e-6, "{placement:?}");
    }

    #[test]
    fn the_rotation_for_an_upload_placed_model_needs_no_readable_crs() {
        let source = ifc_file(&format!(
            "{PROJECT_IN_METRES}{CONVERSION_TO_A_CRS_WITH_NO_CODE}"
        ));

        let rotation = x_axis_from_east_radians(&source).unwrap();

        assert!((rotation - std::f64::consts::FRAC_PI_2).abs() < ANGLE_TOLERANCE_RADIANS);
    }
}
