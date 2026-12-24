use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use crate::glb_writer::{COMPONENT_FLOAT, align4, write_container};
use crate::spatial::{WGS84_A, geodetic_to_ecef};
use crate::tiling_progress::{TilingProgress, TilingSteps};

const VECTOR_CONTENT_EXTENSION: &str = "3DTILES_content_gltf_vector";
const POLYGON_EXTENSION: &str = "EXT_mesh_polygon";
const PRIMITIVE_RESTART_EXTENSION: &str = "KHR_mesh_primitive_restart";
const COMPONENT_UNSIGNED_INT: u32 = 5125;
const POINTS_MODE: u32 = 0;
const LINE_STRIP_MODE: u32 = 3;
const TRIANGLES_MODE: u32 = 4;
// KHR_mesh_primitive_restart ends a line at the largest value of the index type
const RESTART_INDEX: u32 = u32::MAX;

const MOST_VERTICES_PER_TILE: usize = 30_000;
const MOST_FEATURES_PER_TILE: usize = 5_000;
// serde_json refuses to read documents nested past 128 levels, and each tile level nests two
const DEEPEST_LEVEL: usize = 32;

const LONGEST_LINE_STEP_DEGREES: f64 = 0.1;
// cesium draws a tile whose error covers more than 16 pixels one level deeper
const TILE_WIDTHS_PER_ERROR: f64 = 32.0;
// cesium hides a tileset once its error covers fewer than 16 pixels, and one point has no width
const SMALLEST_TILESET_ERROR_METRES: f64 = 10_000.0;
const REGION_MARGIN_DEGREES: f64 = 1e-5;
const REGION_MARGIN_METRES: f64 = 1.0;

pub type LonLat = [f64; 2];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VectorGeometry {
    pub points: Vec<LonLat>,
    pub lines: Vec<Vec<LonLat>>,
    pub polygons: Vec<Vec<Vec<LonLat>>>,
}

impl VectorGeometry {
    fn positions(&self) -> impl Iterator<Item = &LonLat> {
        self.points
            .iter()
            .chain(self.lines.iter().flatten())
            .chain(self.polygons.iter().flatten().flatten())
    }

    // lines around the globe many times get longer steps, so a feature adds at most one tile of vertices
    fn line_step_degrees(&self) -> f64 {
        let length: f64 = self
            .lines
            .iter()
            .flat_map(|line| line.windows(2))
            .map(|pair| segment_degrees(pair[0], pair[1]))
            .sum();
        LONGEST_LINE_STEP_DEGREES.max(length / MOST_VERTICES_PER_TILE as f64)
    }

    fn drawn_vertices(&self) -> usize {
        let step_degrees = self.line_step_degrees();
        let added_by_steps: usize = self
            .lines
            .iter()
            .flat_map(|line| line.windows(2))
            .map(|pair| segment_steps(pair[0], pair[1], step_degrees) - 1)
            .sum();
        self.positions().count() + added_by_steps
    }
}

pub struct VectorFeature {
    pub geometry: VectorGeometry,
    pub properties: Vec<Value>,
}

pub struct VectorLayer {
    pub name: String,
    pub property_names: Vec<String>,
    pub features: Vec<VectorFeature>,
}

#[derive(Clone, Copy)]
struct Bounds {
    west: f64,
    south: f64,
    east: f64,
    north: f64,
}

impl Bounds {
    const EMPTY: Bounds = Bounds {
        west: f64::INFINITY,
        south: f64::INFINITY,
        east: f64::NEG_INFINITY,
        north: f64::NEG_INFINITY,
    };

    fn of<'a>(positions: impl Iterator<Item = &'a LonLat>) -> Bounds {
        positions.fold(Bounds::EMPTY, |bounds, &[longitude, latitude]| {
            bounds.union(&Bounds {
                west: longitude,
                south: latitude,
                east: longitude,
                north: latitude,
            })
        })
    }

    fn union(&self, other: &Bounds) -> Bounds {
        Bounds {
            west: self.west.min(other.west),
            south: self.south.min(other.south),
            east: self.east.max(other.east),
            north: self.north.max(other.north),
        }
    }

    fn center(&self) -> LonLat {
        [
            (self.west + self.east) / 2.0,
            (self.south + self.north) / 2.0,
        ]
    }

    fn diagonal_degrees(&self) -> f64 {
        (self.east - self.west).hypot(self.north - self.south)
    }

    fn diagonal_metres(&self) -> f64 {
        let widest_latitude = self.south.max(0.0) + self.north.min(0.0);
        let east = (self.east - self.west) * widest_latitude.to_radians().cos();
        east.hypot(self.north - self.south).to_radians() * WGS84_A
    }

    fn region(&self, lowest: f64) -> [f64; 6] {
        [
            (self.west - REGION_MARGIN_DEGREES).max(-180.0).to_radians(),
            (self.south - REGION_MARGIN_DEGREES).max(-90.0).to_radians(),
            (self.east + REGION_MARGIN_DEGREES).min(180.0).to_radians(),
            (self.north + REGION_MARGIN_DEGREES).min(90.0).to_radians(),
            lowest - REGION_MARGIN_METRES,
            REGION_MARGIN_METRES,
        ]
    }
}

// flat triangles between vertices on the ellipsoid pass below it
fn depth_below_ellipsoid(bounds: &Bounds) -> f64 {
    let half_angle = (bounds.diagonal_degrees() / 2.0).min(90.0).to_radians();
    WGS84_A * (1.0 - half_angle.cos())
}

struct PlacedFeature {
    layer: usize,
    index: usize,
    bounds: Bounds,
    vertices: usize,
    shuffled: u64,
}

fn shuffled(number: u64) -> u64 {
    // the splitmix64 finalizer
    let mixed = number.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

struct TileNode {
    bounds: Bounds,
    lowest: f64,
    features: Vec<PlacedFeature>,
    children: Vec<TileNode>,
}

impl TileNode {
    fn count(&self) -> usize {
        1 + self.children.iter().map(TileNode::count).sum::<usize>()
    }
}

fn tile_node(mut features: Vec<PlacedFeature>, level: usize) -> TileNode {
    let bounds = features.iter().fold(Bounds::EMPTY, |bounds, feature| {
        bounds.union(&feature.bounds)
    });
    // the features kept in a tile stay drawn beside its children, so the largest go first
    features.sort_by(|first, second| {
        let extent = |feature: &PlacedFeature| feature.bounds.diagonal_degrees();
        extent(second)
            .total_cmp(&extent(first))
            .then(first.shuffled.cmp(&second.shuffled))
    });
    let lowest = -features
        .first()
        .map_or(0.0, |largest| depth_below_ellipsoid(&largest.bounds));

    let mut vertices = 0;
    let fitting = features
        .iter()
        .take(MOST_FEATURES_PER_TILE)
        .take_while(|feature| {
            vertices += feature.vertices;
            vertices <= MOST_VERTICES_PER_TILE
        })
        .count();
    let rest = match level {
        DEEPEST_LEVEL => Vec::new(),
        _ => features.split_off(fitting.max(1).min(features.len())),
    };

    let [center_longitude, center_latitude] = bounds.center();
    let mut quadrants: [Vec<PlacedFeature>; 4] = Default::default();
    for feature in rest {
        let [longitude, latitude] = feature.bounds.center();
        let quadrant =
            usize::from(longitude > center_longitude) + 2 * usize::from(latitude > center_latitude);
        quadrants[quadrant].push(feature);
    }
    TileNode {
        bounds,
        lowest,
        features,
        children: quadrants
            .into_iter()
            .filter(|quadrant| !quadrant.is_empty())
            .map(|quadrant| tile_node(quadrant, level + 1))
            .collect(),
    }
}

#[derive(Clone, Copy)]
enum PropertyKind {
    Number { has_null: bool },
    Boolean,
    Text,
}

struct Property {
    id: String,
    name: String,
    kind: PropertyKind,
}

// javascript numbers are f64, and Number.MAX_SAFE_INTEGER is the last whole number before some are skipped
const MOST_EXACT_WHOLE_NUMBER: u64 = (1 << 53) - 1;

fn has_every_digit_in_f64(value: &Value) -> bool {
    let whole = value
        .as_u64()
        .or_else(|| value.as_i64().map(i64::unsigned_abs));
    whole.is_none_or(|whole| whole <= MOST_EXACT_WHOLE_NUMBER)
}

fn property_kind(layer: &VectorLayer, column: usize) -> PropertyKind {
    let values = || {
        layer
            .features
            .iter()
            .map(|feature| &feature.properties[column])
    };
    let has_null = values().any(Value::is_null);
    let has_value = !values().all(Value::is_null);
    // cesiumjs reads INT64 as BigInt, which its styles neither compare nor add, but they do compare text
    if has_value
        && values().all(|value| value.is_number() || value.is_null())
        && values().all(has_every_digit_in_f64)
    {
        return PropertyKind::Number { has_null };
    }
    if has_value && values().all(Value::is_boolean) {
        return PropertyKind::Boolean;
    }
    PropertyKind::Text
}

fn layer_properties(layer: &VectorLayer) -> Vec<Property> {
    let mut taken = HashSet::new();
    layer
        .property_names
        .iter()
        .enumerate()
        .map(|(column, name)| {
            // 3D metadata ids match ^[a-zA-Z_][a-zA-Z0-9_]*$
            let mut stem: String = name
                .chars()
                .map(|character| match character.is_ascii_alphanumeric() {
                    true => character,
                    false => '_',
                })
                .collect();
            if !stem.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_') {
                stem.insert(0, '_');
            }
            let mut id = stem.clone();
            let mut counter = 2;
            while !taken.insert(id.clone()) {
                id = format!("{stem}_{counter}");
                counter += 1;
            }
            Property {
                id,
                name: name.clone(),
                kind: property_kind(layer, column),
            }
        })
        .collect()
}

fn metadata_schema(layers: &[VectorLayer], properties: &[Vec<Property>]) -> Value {
    let classes: serde_json::Map<String, Value> = layers
        .iter()
        .zip(properties)
        .enumerate()
        .map(|(index, (layer, properties))| {
            let schema: serde_json::Map<String, Value> = properties
                .iter()
                .map(|property| {
                    let mut entry = match property.kind {
                        PropertyKind::Number { .. } => {
                            json!({ "type": "SCALAR", "componentType": "FLOAT64" })
                        }
                        PropertyKind::Boolean => json!({ "type": "BOOLEAN" }),
                        PropertyKind::Text => json!({ "type": "STRING" }),
                    };
                    entry["name"] = json!(property.name);
                    if let PropertyKind::Number { has_null: true } = property.kind {
                        entry["noData"] = json!(f64::MIN);
                    }
                    (property.id.clone(), entry)
                })
                .collect();
            let class = json!({ "name": layer.name, "properties": schema });
            (class_id(index), class)
        })
        .collect();
    json!({ "id": "tiletopia_vector", "classes": classes })
}

fn class_id(layer: usize) -> String {
    format!("layer_{layer}")
}

#[derive(Default)]
struct GltfBuffer {
    bin: Vec<u8>,
    views: Vec<Value>,
    accessors: Vec<Value>,
}

impl GltfBuffer {
    // EXT_structural_metadata aligns every property view to 8 bytes
    fn view(&mut self, bytes: &[u8]) -> usize {
        self.bin.resize(self.bin.len().next_multiple_of(8), 0);
        let offset = self.bin.len();
        self.bin.extend_from_slice(bytes);
        if bytes.is_empty() {
            // gltf refuses a buffer view of zero bytes
            self.bin.push(0);
        }
        self.views.push(json!({
            "buffer": 0,
            "byteOffset": offset,
            "byteLength": self.bin.len() - offset,
        }));
        self.views.len() - 1
    }

    fn accessor(&mut self, bytes: &[u8], count: usize, component_type: u32, kind: &str) -> usize {
        let view = self.view(bytes);
        self.accessors.push(json!({
            "bufferView": view,
            "componentType": component_type,
            "count": count,
            "type": kind,
        }));
        self.accessors.len() - 1
    }

    fn indices(&mut self, indices: &[u32]) -> usize {
        let bytes = bytemuck::cast_slice(indices);
        self.accessor(bytes, indices.len(), COMPONENT_UNSIGNED_INT, "SCALAR")
    }

    fn property_table(
        &mut self,
        layer: usize,
        rows: &[&VectorFeature],
        properties: &[Property],
    ) -> Value {
        let mut columns = serde_json::Map::new();
        for (column, property) in properties.iter().enumerate() {
            let values = rows.iter().map(|feature| &feature.properties[column]);
            let entry = match property.kind {
                PropertyKind::Number { .. } => {
                    let numbers: Vec<f64> = values
                        .map(|value| value.as_f64().unwrap_or(f64::MIN))
                        .collect();
                    json!({ "values": self.view(bytemuck::cast_slice(&numbers)) })
                }
                PropertyKind::Boolean => {
                    let mut bits = vec![0u8; rows.len().div_ceil(8)];
                    for (row, value) in values.enumerate() {
                        if value == &Value::Bool(true) {
                            bits[row / 8] |= 1 << (row % 8);
                        }
                    }
                    json!({ "values": self.view(&bits) })
                }
                PropertyKind::Text => {
                    let mut text = String::new();
                    let mut offsets = vec![0u32];
                    for value in values {
                        match value {
                            Value::Null => {}
                            Value::String(value) => text.push_str(value),
                            other => text.push_str(&other.to_string()),
                        }
                        offsets.push(text.len() as u32);
                    }
                    let values = self.view(text.as_bytes());
                    json!({
                        "values": values,
                        "stringOffsets": self.view(bytemuck::cast_slice(&offsets)),
                    })
                }
            };
            columns.insert(property.id.clone(), entry);
        }
        json!({ "class": class_id(layer), "count": rows.len(), "properties": columns })
    }
}

fn y_up([x, y, z]: [f64; 3]) -> [f64; 3] {
    [x, z, -y]
}

fn ellipsoid_position([longitude, latitude]: LonLat) -> [f64; 3] {
    y_up(geodetic_to_ecef(
        latitude.to_radians(),
        longitude.to_radians(),
        0.0,
    ))
}

struct PrimitiveVertices {
    origin: [f64; 3],
    positions: Vec<[f32; 3]>,
    feature_ids: Vec<f32>,
}

impl PrimitiveVertices {
    fn new(origin: [f64; 3]) -> Self {
        Self {
            origin,
            positions: Vec::new(),
            feature_ids: Vec::new(),
        }
    }

    fn push(&mut self, position: LonLat, feature_id: usize) -> u32 {
        let placed = ellipsoid_position(position);
        self.positions.push(std::array::from_fn(|axis| {
            (placed[axis] - self.origin[axis]) as f32
        }));
        // gltf forbids UNSIGNED_INT vertex attributes, and EXT_mesh_features takes FLOAT ids up to 2^24
        self.feature_ids.push(feature_id as f32);
        self.positions.len() as u32 - 1
    }

    fn primitive(&self, buffer: &mut GltfBuffer, mode: u32, table: usize, rows: usize) -> Value {
        let count = self.positions.len();
        let extreme = |start: f32, pick: fn(f32, f32) -> f32| {
            self.positions.iter().fold([start; 3], |extreme, position| {
                std::array::from_fn(|axis| pick(extreme[axis], position[axis]))
            })
        };
        let bytes = bytemuck::cast_slice(&self.positions);
        let positions = buffer.accessor(bytes, count, COMPONENT_FLOAT, "VEC3");
        buffer.accessors[positions]["min"] = json!(extreme(f32::INFINITY, f32::min));
        buffer.accessors[positions]["max"] = json!(extreme(f32::NEG_INFINITY, f32::max));
        let feature_ids = buffer.accessor(
            bytemuck::cast_slice(&self.feature_ids),
            count,
            COMPONENT_FLOAT,
            "SCALAR",
        );
        json!({
            "mode": mode,
            "attributes": { "POSITION": positions, "_FEATURE_ID_0": feature_ids },
            "extensions": {
                "EXT_mesh_features": {
                    "featureIds": [{ "featureCount": rows, "attribute": 0, "propertyTable": table }],
                },
            },
        })
    }
}

fn segment_degrees(start: LonLat, end: LonLat) -> f64 {
    (end[0] - start[0]).hypot(end[1] - start[1])
}

fn segment_steps(start: LonLat, end: LonLat, step_degrees: f64) -> usize {
    (segment_degrees(start, end) / step_degrees).ceil().max(1.0) as usize
}

fn with_short_steps(line: &[LonLat], step_degrees: f64) -> Vec<LonLat> {
    let mut stepped = Vec::with_capacity(line.len());
    for pair in line.windows(2) {
        let [start, end] = [pair[0], pair[1]];
        let steps = segment_steps(start, end, step_degrees);
        for step in 0..steps {
            let along = step as f64 / steps as f64;
            stepped.push([
                start[0] + (end[0] - start[0]) * along,
                start[1] + (end[1] - start[1]) * along,
            ]);
        }
    }
    stepped.extend(line.last());
    stepped
}

fn open_ring(ring: &[LonLat]) -> Vec<LonLat> {
    let mut open = ring.to_vec();
    open.dedup();
    while open.len() > 1 && open.first() == open.last() {
        open.pop();
    }
    open
}

fn doubled_area(ring: &[LonLat]) -> f64 {
    (0..ring.len())
        .map(|index| {
            let ([x, y], [next_x, next_y]) = (ring[index], ring[(index + 1) % ring.len()]);
            // longitudes near 180 lose the area of small rings without this offset
            (x - ring[0][0]) * (next_y - ring[0][1]) - (next_x - ring[0][0]) * (y - ring[0][1])
        })
        .sum()
}

#[derive(Default)]
struct PolygonIndices {
    triangles: Vec<u32>,
    triangle_offsets: Vec<u32>,
    loops: Vec<u32>,
    loop_offsets: Vec<u32>,
}

impl PolygonIndices {
    fn push(&mut self, rings: &[Vec<LonLat>], feature_id: usize, vertices: &mut PrimitiveVertices) {
        let mut wound: Vec<Vec<LonLat>> = Vec::with_capacity(rings.len());
        for (index, ring) in rings.iter().enumerate() {
            let mut ring = open_ring(ring);
            let is_exterior = index == 0;
            if ring.len() < 3 {
                match is_exterior {
                    true => return,
                    false => continue,
                }
            }
            if (doubled_area(&ring) > 0.0) != is_exterior {
                ring.reverse();
            }
            wound.push(ring);
        }
        let Some(exterior) = wound.first() else {
            return;
        };

        let [west, south] = exterior[0];
        let corners: Vec<LonLat> = wound.iter().flatten().copied().collect();
        let flat: Vec<f64> = corners
            .iter()
            .flat_map(|[longitude, latitude]| [longitude - west, latitude - south])
            .collect();
        let ring_starts: Vec<usize> = wound
            .iter()
            .scan(0, |start, ring| {
                let this = *start;
                *start += ring.len();
                Some(this)
            })
            .collect();
        let mut triangles =
            earcutr::earcut(&flat, &ring_starts[1..], 2).expect("earcut takes finite flat rings");
        if triangles.is_empty() {
            return;
        }
        for triangle in triangles.as_chunks_mut::<3>().0 {
            if doubled_area(&triangle.map(|corner| corners[corner])) < 0.0 {
                triangle.swap(1, 2);
            }
        }

        let first_vertex = vertices.positions.len() as u32;
        for corner in &corners {
            vertices.push(*corner, feature_id);
        }
        // EXT_mesh_polygon refuses loop vertices no triangle has, and earcut drops collinear ones
        let used: HashSet<usize> = triangles.iter().copied().collect();
        self.triangle_offsets.push(self.triangles.len() as u32);
        self.triangles
            .extend(triangles.iter().map(|&corner| first_vertex + corner as u32));
        if !self.loops.is_empty() {
            self.loops.push(RESTART_INDEX);
        }
        self.loop_offsets.push(self.loops.len() as u32);
        let mut is_first_loop = true;
        for (ring, start) in wound.iter().zip(&ring_starts) {
            let corners: Vec<u32> = (*start..start + ring.len())
                .filter(|corner| used.contains(corner))
                .map(|corner| first_vertex + corner as u32)
                .collect();
            if corners.is_empty() {
                continue;
            }
            if !is_first_loop {
                self.loops.push(RESTART_INDEX);
            }
            is_first_loop = false;
            self.loops.extend(corners);
        }
    }
}

struct TileContent {
    buffer: GltfBuffer,
    nodes: Vec<Value>,
    meshes: Vec<Value>,
    property_tables: Vec<Value>,
    has_polygons: bool,
    has_restarted_lines: bool,
}

impl TileContent {
    fn push_layer(
        &mut self,
        layer_index: usize,
        layer: &VectorLayer,
        rows: &[&VectorFeature],
        properties: &[Property],
        origin: [f64; 3],
    ) {
        let mut points = PrimitiveVertices::new(origin);
        let mut lines = PrimitiveVertices::new(origin);
        let mut line_indices: Vec<u32> = Vec::new();
        let mut polygons = PrimitiveVertices::new(origin);
        let mut polygon_indices = PolygonIndices::default();
        for (row, feature) in rows.iter().enumerate() {
            for point in &feature.geometry.points {
                points.push(*point, row);
            }
            let step_degrees = feature.geometry.line_step_degrees();
            for line in feature.geometry.lines.iter().filter(|line| line.len() > 1) {
                if !line_indices.is_empty() {
                    line_indices.push(RESTART_INDEX);
                    self.has_restarted_lines = true;
                }
                for position in with_short_steps(line, step_degrees) {
                    line_indices.push(lines.push(position, row));
                }
            }
            for polygon in &feature.geometry.polygons {
                polygon_indices.push(polygon, row, &mut polygons);
            }
        }

        let table = self.property_tables.len();
        let buffer = &mut self.buffer;
        let mut primitives = Vec::new();
        if !points.positions.is_empty() {
            primitives.push(points.primitive(buffer, POINTS_MODE, table, rows.len()));
        }
        if !lines.positions.is_empty() {
            let mut primitive = lines.primitive(buffer, LINE_STRIP_MODE, table, rows.len());
            primitive["indices"] = json!(buffer.indices(&line_indices));
            primitives.push(primitive);
        }
        if !polygons.positions.is_empty() {
            let mut primitive = polygons.primitive(buffer, TRIANGLES_MODE, table, rows.len());
            primitive["indices"] = json!(buffer.indices(&polygon_indices.triangles));
            primitive["extensions"][POLYGON_EXTENSION] = json!({
                "count": polygon_indices.triangle_offsets.len(),
                "indicesOffsets": buffer.indices(&polygon_indices.triangle_offsets),
                "loopIndices": buffer.indices(&polygon_indices.loops),
                "loopIndicesOffsets": buffer.indices(&polygon_indices.loop_offsets),
            });
            primitives.push(primitive);
            self.has_polygons = true;
        }
        if primitives.is_empty() {
            return;
        }
        let property_table = buffer.property_table(layer_index, rows, properties);
        self.property_tables.push(property_table);
        self.nodes.push(json!({
            "name": layer.name,
            "mesh": self.meshes.len(),
            "translation": origin,
        }));
        self.meshes.push(json!({ "primitives": primitives }));
    }

    fn document(&self, schema: &Value) -> Value {
        let mut extensions_used = vec!["EXT_mesh_features", "EXT_structural_metadata"];
        if self.has_polygons {
            extensions_used.push(POLYGON_EXTENSION);
        }
        if self.has_polygons || self.has_restarted_lines {
            extensions_used.push(PRIMITIVE_RESTART_EXTENSION);
        }
        let mut document = json!({
            "asset": { "version": "2.0", "generator": "tiletopia" },
            "extensionsUsed": extensions_used,
            "scene": 0,
            "scenes": [{ "nodes": (0..self.nodes.len()).collect::<Vec<_>>() }],
            "nodes": self.nodes,
            "meshes": self.meshes,
            "accessors": self.buffer.accessors,
            "bufferViews": self.buffer.views,
            "buffers": [{ "byteLength": self.buffer.bin.len() }],
            "extensions": {
                "EXT_structural_metadata": {
                    "schema": schema,
                    "propertyTables": self.property_tables,
                },
            },
        });
        // triangles draw without the loops, and a line strip with restart indices does not
        if self.has_restarted_lines {
            document["extensionsRequired"] = json!([PRIMITIVE_RESTART_EXTENSION]);
        }
        document
    }
}

struct TileWriter<'a> {
    layers: &'a [VectorLayer],
    properties: Vec<Vec<Property>>,
    schema: Value,
    asset_dir: &'a Path,
    tiles_written: usize,
    progress: TilingSteps<'a>,
}

impl TileWriter<'_> {
    fn glb(&self, node: &TileNode) -> io::Result<Option<Vec<u8>>> {
        let mut rows_of_layer: HashMap<usize, Vec<&VectorFeature>> = HashMap::new();
        for feature in &node.features {
            rows_of_layer
                .entry(feature.layer)
                .or_default()
                .push(&self.layers[feature.layer].features[feature.index]);
        }
        let mut content = TileContent {
            buffer: GltfBuffer::default(),
            nodes: Vec::new(),
            meshes: Vec::new(),
            property_tables: Vec::new(),
            has_polygons: false,
            has_restarted_lines: false,
        };
        let origin = ellipsoid_position(node.bounds.center());
        for (index, layer) in self.layers.iter().enumerate() {
            if let Some(rows) = rows_of_layer.get(&index) {
                content.push_layer(index, layer, rows, &self.properties[index], origin);
            }
        }
        if content.meshes.is_empty() {
            return Ok(None);
        }
        let padded = align4(content.buffer.bin.len());
        content.buffer.bin.resize(padded, 0);
        let mut glb = Vec::new();
        write_container(
            &content.document(&self.schema),
            &content.buffer.bin,
            &mut glb,
        )?;
        Ok(Some(glb))
    }

    fn write(&mut self, node: &TileNode) -> io::Result<Value> {
        let mut tile = json!({
            "boundingVolume": { "region": node.bounds.region(node.lowest) },
            "geometricError": match node.children.is_empty() {
                true => 0.0,
                false => node.bounds.diagonal_metres() / TILE_WIDTHS_PER_ERROR,
            },
            "refine": "ADD",
        });
        if let Some(glb) = self.glb(node)? {
            let uri = format!("tiles/{}.glb", self.tiles_written);
            std::fs::write(self.asset_dir.join(&uri), glb)?;
            self.tiles_written += 1;
            self.progress.finish(1)?;
            tile["content"] = json!({
                "uri": uri,
                "extensions": { VECTOR_CONTENT_EXTENSION: { "vector": true } },
            });
        }
        if !node.children.is_empty() {
            tile["children"] = node
                .children
                .iter()
                .map(|child| self.write(child))
                .collect::<io::Result<_>>()?;
        }
        Ok(tile)
    }
}

pub fn tile_vector_layers(
    layers: &[VectorLayer],
    asset_dir: &Path,
    progress: &TilingProgress<'_>,
) -> io::Result<usize> {
    let placed: Vec<PlacedFeature> = layers
        .iter()
        .enumerate()
        .flat_map(|(layer, content)| {
            content
                .features
                .iter()
                .enumerate()
                .map(move |(index, feature)| PlacedFeature {
                    layer,
                    index,
                    bounds: Bounds::of(feature.geometry.positions()),
                    vertices: feature.geometry.drawn_vertices(),
                    shuffled: shuffled(index as u64),
                })
        })
        .filter(|feature| feature.vertices > 0)
        .collect();
    if placed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no feature has a geometry",
        ));
    }

    std::fs::create_dir_all(asset_dir.join("tiles"))?;
    let root = tile_node(placed, 0);
    let properties: Vec<Vec<Property>> = layers.iter().map(layer_properties).collect();
    let mut writer = TileWriter {
        layers,
        schema: metadata_schema(layers, &properties),
        properties,
        asset_dir,
        tiles_written: 0,
        progress: progress.steps(root.count()),
    };
    let tileset = json!({
        "asset": { "version": "1.1", "generator": "tiletopia" },
        "extensionsUsed": [VECTOR_CONTENT_EXTENSION],
        "geometricError": root.bounds.diagonal_metres().max(SMALLEST_TILESET_ERROR_METRES),
        "root": writer.write(&root)?,
    });
    if writer.tiles_written == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "every geometry is a polygon without an area or a line of one point",
        ));
    }
    std::fs::write(
        asset_dir.join("tileset.json"),
        serde_json::to_vec(&tileset)?,
    )?;
    Ok(writer.tiles_written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(geometry: VectorGeometry, properties: Vec<Value>) -> VectorFeature {
        VectorFeature {
            geometry,
            properties,
        }
    }

    fn point(position: LonLat) -> VectorGeometry {
        VectorGeometry {
            points: vec![position],
            ..Default::default()
        }
    }

    fn square(west: f64, south: f64, side: f64) -> Vec<LonLat> {
        vec![
            [west, south],
            [west, south + side],
            [west + side, south + side],
            [west + side, south],
            [west, south],
        ]
    }

    struct ReadTile {
        document: Value,
        bin: Vec<u8>,
    }

    impl ReadTile {
        fn open(path: &Path) -> ReadTile {
            let glb = std::fs::read(path).unwrap();
            let json_length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
            ReadTile {
                document: serde_json::from_slice(&glb[20..20 + json_length]).unwrap(),
                bin: glb[28 + json_length..].to_vec(),
            }
        }

        fn view(&self, index: &Value) -> &[u8] {
            let view = &self.document["bufferViews"][index.as_u64().unwrap() as usize];
            let offset = view["byteOffset"].as_u64().unwrap() as usize;
            &self.bin[offset..offset + view["byteLength"].as_u64().unwrap() as usize]
        }

        fn numbers<const N: usize, T>(&self, accessor: &Value, read: fn([u8; N]) -> T) -> Vec<T> {
            let accessor = &self.document["accessors"][accessor.as_u64().unwrap() as usize];
            self.view(&accessor["bufferView"])
                .as_chunks::<N>()
                .0
                .iter()
                .map(|bytes| read(*bytes))
                .collect()
        }

        fn primitive(&self, mode: u32) -> &Value {
            self.document["meshes"][0]["primitives"]
                .as_array()
                .unwrap()
                .iter()
                .find(|primitive| primitive["mode"] == mode)
                .unwrap()
        }
    }

    fn tileset(dir: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(dir.join("tileset.json")).unwrap()).unwrap()
    }

    #[test]
    fn points_lines_and_a_polygon_with_a_hole_keep_their_topology_and_properties() {
        let dir = tempfile::tempdir().unwrap();
        let layer = VectorLayer {
            name: "city".to_string(),
            property_names: ["name", "size m²", "size m³", "open"]
                .map(String::from)
                .to_vec(),
            features: vec![
                feature(
                    point([7.0, 47.0]),
                    vec![json!("stop"), json!(1.5), Value::Null, json!(true)],
                ),
                feature(
                    VectorGeometry {
                        lines: vec![
                            vec![[7.0, 47.0], [7.01, 47.0]],
                            vec![[7.0, 47.01], [7.01, 47.01], [7.02, 47.01]],
                        ],
                        ..Default::default()
                    },
                    vec![json!("road"), Value::Null, Value::Null, json!(false)],
                ),
                feature(
                    VectorGeometry {
                        polygons: vec![vec![square(7.0, 47.0, 0.03), square(7.01, 47.01, 0.01)]],
                        ..Default::default()
                    },
                    vec![json!("park"), json!(3), Value::Null, json!(true)],
                ),
            ],
        };

        let tiles =
            tile_vector_layers(&[layer], dir.path(), &TilingProgress::unreported()).unwrap();

        assert_eq!(tiles, 1);
        let tile = ReadTile::open(&dir.path().join("tiles/0.glb"));
        // features are stored largest first: the park, the road, the stop
        let table = &tile.document["extensions"]["EXT_structural_metadata"]["propertyTables"][0];
        assert_eq!(table["count"], 3);
        assert_eq!(
            tile.view(&table["properties"]["name"]["values"]),
            b"parkroadstop"
        );
        let sizes: Vec<f64> = tile
            .view(&table["properties"]["size_m_"]["values"])
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| f64::from_le_bytes(*bytes))
            .collect();
        assert_eq!(sizes, [3.0, f64::MIN, 1.5]);
        assert_eq!(
            tile.view(&table["properties"]["open"]["values"])[0] & 0b111,
            0b101
        );
        assert!(table["properties"]["size_m__2"].is_object());

        let stop = tile.primitive(POINTS_MODE);
        assert_eq!(
            tile.numbers(&stop["attributes"]["_FEATURE_ID_0"], f32::from_le_bytes),
            [2.0]
        );
        let road = tile.primitive(LINE_STRIP_MODE);
        assert_eq!(
            tile.numbers(&road["indices"], u32::from_le_bytes),
            [0, 1, RESTART_INDEX, 2, 3, 4]
        );
        let park = tile.primitive(TRIANGLES_MODE);
        // eight corners around one hole triangulate into eight triangles
        assert_eq!(
            tile.numbers(&park["indices"], u32::from_le_bytes).len(),
            3 * 8
        );
        let loops = tile.numbers(
            &park["extensions"][POLYGON_EXTENSION]["loopIndices"],
            u32::from_le_bytes,
        );
        assert_eq!(loops, [0, 1, 2, 3, RESTART_INDEX, 4, 5, 6, 7]);

        let translation: Vec<f64> =
            serde_json::from_value(tile.document["nodes"][0]["translation"].clone()).unwrap();
        let offsets = tile.numbers(&stop["attributes"]["POSITION"], f32::from_le_bytes);
        let expected = ellipsoid_position([7.0, 47.0]);
        for axis in 0..3 {
            let placed = translation[axis] + f64::from(offsets[axis]);
            assert!((placed - expected[axis]).abs() < 0.001);
        }
    }

    #[test]
    fn whole_numbers_past_what_f64_counts_are_text_with_every_digit() {
        let dir = tempfile::tempdir().unwrap();
        let row = |number: i64| {
            let parcel = json!(9_007_199_254_740_992i64 + number);
            let owner = json!(9_007_199_254_740_990i64 + number);
            let area = json!(1e300);
            feature(point([7.0, 47.0]), vec![parcel, owner, area])
        };
        let layer = VectorLayer {
            name: "parcels".to_string(),
            property_names: ["parcel", "owner", "area"].map(String::from).to_vec(),
            features: vec![row(0), row(1)],
        };

        tile_vector_layers(&[layer], dir.path(), &TilingProgress::unreported()).unwrap();

        let tile = ReadTile::open(&dir.path().join("tiles/0.glb"));
        let metadata = &tile.document["extensions"]["EXT_structural_metadata"];
        let schema = &metadata["schema"]["classes"]["layer_0"]["properties"];
        assert_eq!(schema["parcel"]["type"], "STRING", "{schema}");
        assert_eq!(schema["owner"]["componentType"], "FLOAT64");
        assert_eq!(schema["area"]["componentType"], "FLOAT64");
        let table = &metadata["propertyTables"][0]["properties"];
        let mut parcels = tile.view(&table["parcel"]["values"]).to_vec();
        parcels.sort_unstable();
        let mut expected = b"90071992547409929007199254740993".to_vec();
        expected.sort_unstable();
        assert_eq!(parcels, expected);
    }

    #[test]
    fn every_triangle_faces_up_whichever_way_the_rings_are_wound() {
        for reversed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut rings = vec![square(7.0, 47.0, 0.03), square(7.01, 47.01, 0.01)];
            if reversed {
                rings.iter_mut().for_each(|ring| ring.reverse());
            }
            let layer = VectorLayer {
                name: "parks".to_string(),
                property_names: Vec::new(),
                features: vec![feature(
                    VectorGeometry {
                        polygons: vec![rings],
                        ..Default::default()
                    },
                    Vec::new(),
                )],
            };
            tile_vector_layers(&[layer], dir.path(), &TilingProgress::unreported()).unwrap();

            let tile = ReadTile::open(&dir.path().join("tiles/0.glb"));
            let park = tile.primitive(TRIANGLES_MODE);
            let coordinates = tile.numbers(&park["attributes"]["POSITION"], f32::from_le_bytes);
            let positions = coordinates.as_chunks::<3>().0;
            let up = ellipsoid_position([7.015, 47.015]);
            for triangle in tile
                .numbers(&park["indices"], u32::from_le_bytes)
                .as_chunks::<3>()
                .0
            {
                let [first, second, third] = triangle.map(|index| positions[index as usize]);
                let edge = |end: [f32; 3]| -> [f64; 3] {
                    std::array::from_fn(|axis| f64::from(end[axis] - first[axis]))
                };
                let (a, b) = (edge(second), edge(third));
                let normal = [
                    a[1] * b[2] - a[2] * b[1],
                    a[2] * b[0] - a[0] * b[2],
                    a[0] * b[1] - a[1] * b[0],
                ];
                let upward: f64 = normal.iter().zip(up).map(|(normal, up)| normal * up).sum();
                assert!(upward > 0.0);
            }
        }
    }

    fn count_features(tile: &Value, dir: &Path) -> usize {
        let table = &ReadTile::open(&dir.join(tile["content"]["uri"].as_str().unwrap())).document["extensions"]
            ["EXT_structural_metadata"]["propertyTables"][0];
        let children = tile["children"].as_array().cloned().unwrap_or_default();
        for child in &children {
            let region = |tile: &Value| -> Vec<f64> {
                serde_json::from_value(tile["boundingVolume"]["region"].clone()).unwrap()
            };
            let (outer, inner) = (region(tile), region(child));
            assert!(outer[0] <= inner[0] && outer[1] <= inner[1]);
            assert!(outer[2] >= inner[2] && outer[3] >= inner[3]);
            assert!(outer[4] <= inner[4]);
            assert!(child["geometricError"].as_f64() < tile["geometricError"].as_f64());
        }
        table["count"].as_u64().unwrap() as usize
            + children
                .iter()
                .map(|child| count_features(child, dir))
                .sum::<usize>()
    }

    #[test]
    fn a_layer_past_one_tile_splits_and_every_feature_is_in_exactly_one_tile() {
        let dir = tempfile::tempdir().unwrap();
        let count = 3 * MOST_FEATURES_PER_TILE;
        let layer = VectorLayer {
            name: "trees".to_string(),
            property_names: vec!["id".to_string()],
            features: (0..count)
                .map(|index| {
                    let position = [
                        7.0 + (index % 150) as f64 * 1e-3,
                        47.0 + (index / 150) as f64 * 1e-3,
                    ];
                    feature(point(position), vec![json!(index)])
                })
                .collect(),
        };

        let tiles =
            tile_vector_layers(&[layer], dir.path(), &TilingProgress::unreported()).unwrap();

        assert!(tiles > 1);
        assert_eq!(
            count_features(&tileset(dir.path())["root"], dir.path()),
            count
        );
    }

    #[test]
    fn features_on_one_spot_stop_splitting_at_the_deepest_level() {
        let count = (DEEPEST_LEVEL + 3) * MOST_FEATURES_PER_TILE;
        let placed = (0..count)
            .map(|index| PlacedFeature {
                layer: 0,
                index,
                bounds: Bounds::of([[7.0, 47.0]].iter()),
                vertices: 1,
                shuffled: shuffled(index as u64),
            })
            .collect();

        let mut node = &tile_node(placed, 0);
        let mut kept = node.features.len();
        let mut levels = 0;
        while let [child] = node.children.as_slice() {
            node = child;
            kept += node.features.len();
            levels += 1;
        }

        assert_eq!(levels, DEEPEST_LEVEL);
        assert_eq!(kept, count);
    }

    #[test]
    fn lines_around_the_globe_count_the_vertices_their_steps_add() {
        let around = |times: usize| {
            let line: Vec<LonLat> = (0..=times)
                .map(|turn| [if turn % 2 == 0 { -180.0 } else { 180.0 }, 0.0])
                .collect();
            VectorGeometry {
                lines: vec![line],
                ..VectorGeometry::default()
            }
        };
        for (times, most_vertices) in [(1, 3_602), (10_000, MOST_VERTICES_PER_TILE + 20_002)] {
            let geometry = around(times);
            let drawn = with_short_steps(&geometry.lines[0], geometry.line_step_degrees()).len();
            assert_eq!(geometry.drawn_vertices(), drawn);
            assert!(drawn <= most_vertices, "{times}: {drawn}");
        }
    }
}
