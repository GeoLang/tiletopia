use std::collections::HashMap;
use std::io::{self, Write};

use serde_json::{Value, json};

use crate::glb_writer::{COMPONENT_FLOAT, COMPONENT_UNSIGNED_BYTE, align4, write_container};
use crate::mesh_tiler::MeshData;
use crate::point_cloud_tiler::CloudPoint;

const COMPONENT_UNSIGNED_INT: u32 = 5125;
const TARGET_ARRAY_BUFFER: u32 = 34962;
const TARGET_ELEMENT_ARRAY_BUFFER: u32 = 34963;
const MODE_POINTS: u32 = 0;

// glb chunk and file lengths are u32
const MOST_BINARY_BYTES: usize = u32::MAX as usize - 256 * 1024 * 1024;

#[derive(Default)]
struct GlbParts {
    binary: Vec<u8>,
    views: Vec<Value>,
    accessors: Vec<Value>,
    materials: Vec<Value>,
    images: Vec<Value>,
    textures: Vec<Value>,
    meshes: Vec<Value>,
    nodes: Vec<Value>,
    texture_by_image: HashMap<Vec<u8>, usize>,
    material_by_text: HashMap<String, usize>,
}

struct AccessorShape {
    component_type: u32,
    element_type: &'static str,
    count: usize,
    target: u32,
}

fn y_up<T: Copy + std::ops::Neg<Output = T>>([x, y, z]: [T; 3]) -> [T; 3] {
    [x, z, -y]
}

impl GlbParts {
    fn view(&mut self, bytes: &[u8], target: Option<u32>) -> io::Result<usize> {
        let offset = self.binary.len();
        if offset + bytes.len() > MOST_BINARY_BYTES {
            return Err(io::Error::other(format!(
                "the GLB is over {MOST_BINARY_BYTES} bytes"
            )));
        }
        self.binary.extend_from_slice(bytes);
        self.binary.resize(align4(self.binary.len()), 0);
        let mut view = json!({ "buffer": 0, "byteOffset": offset, "byteLength": bytes.len() });
        if let Some(target) = target {
            view["target"] = json!(target);
        }
        self.views.push(view);
        Ok(self.views.len() - 1)
    }

    fn accessor(&mut self, bytes: &[u8], shape: AccessorShape) -> io::Result<usize> {
        let view = self.view(bytes, Some(shape.target))?;
        self.accessors.push(json!({
            "bufferView": view,
            "componentType": shape.component_type,
            "count": shape.count,
            "type": shape.element_type,
        }));
        Ok(self.accessors.len() - 1)
    }

    fn float_accessor<const WIDTH: usize>(
        &mut self,
        values: impl ExactSizeIterator<Item = [f32; WIDTH]>,
        element_type: &'static str,
    ) -> io::Result<usize> {
        let count = values.len();
        let bytes: Vec<u8> = values.flatten().flat_map(f32::to_le_bytes).collect();
        self.accessor(
            &bytes,
            AccessorShape {
                component_type: COMPONENT_FLOAT,
                element_type,
                count,
                target: TARGET_ARRAY_BUFFER,
            },
        )
    }

    fn position_accessor(
        &mut self,
        positions: impl ExactSizeIterator<Item = [f64; 3]>,
    ) -> io::Result<usize> {
        let positions: Vec<[f32; 3]> = positions
            .map(|position| y_up(position).map(|value| value as f32))
            .collect();
        let mut low = [f32::INFINITY; 3];
        let mut high = [f32::NEG_INFINITY; 3];
        for position in &positions {
            for axis in 0..3 {
                low[axis] = low[axis].min(position[axis]);
                high[axis] = high[axis].max(position[axis]);
            }
        }
        let accessor = self.float_accessor(positions.into_iter(), "VEC3")?;
        self.accessors[accessor]["min"] = json!(low);
        self.accessors[accessor]["max"] = json!(high);
        Ok(accessor)
    }

    fn material(&mut self, mesh: &MeshData) -> io::Result<usize> {
        let element_color = mesh.element_color.unwrap_or([u8::MAX; 4]);
        let base_color = mesh.base_color_factor.unwrap_or([1.0; 4]);
        let color: [f32; 4] = std::array::from_fn(|channel| {
            base_color[channel] * f32::from(element_color[channel]) / 255.0
        });
        let mut material = json!({
            "pbrMetallicRoughness": {
                "baseColorFactor": color,
                "metallicFactor": 0.0,
                "roughnessFactor": 1.0,
            },
        });
        if color[3] < 1.0 {
            // gltf draws alpha only under BLEND or MASK, its default OPAQUE ignores it
            material["alphaMode"] = json!("BLEND");
        }
        if mesh.drawing.is_some() {
            // a drawing's faces are open surfaces seen from both sides
            material["doubleSided"] = json!(true);
        }
        let has_texcoords = mesh.texcoords.len() == mesh.positions.len();
        if let Some(texture) = mesh.texture.as_ref().filter(|_| has_texcoords) {
            let index = match self.texture_by_image.get(&texture.image_data) {
                Some(&index) => index,
                None => {
                    let view = self.view(&texture.image_data, None)?;
                    self.images
                        .push(json!({ "bufferView": view, "mimeType": texture.mime_type }));
                    self.textures
                        .push(json!({ "source": self.images.len() - 1 }));
                    let index = self.textures.len() - 1;
                    self.texture_by_image
                        .insert(texture.image_data.clone(), index);
                    index
                }
            };
            material["pbrMetallicRoughness"]["baseColorTexture"] = json!({ "index": index });
        }
        let next = self.materials.len();
        let index = *self
            .material_by_text
            .entry(material.to_string())
            .or_insert(next);
        if index == next {
            self.materials.push(material);
        }
        Ok(index)
    }

    fn add_mesh(&mut self, mesh: &MeshData) -> io::Result<()> {
        let vertex_count = mesh.positions.len();
        let mut attributes =
            json!({ "POSITION": self.position_accessor(mesh.positions.iter().copied())? });
        if mesh.normals.len() == vertex_count {
            let normals = mesh.normals.iter().copied().map(y_up);
            attributes["NORMAL"] = json!(self.float_accessor(normals, "VEC3")?);
        }
        if mesh.texcoords.len() == vertex_count {
            let texcoords = mesh.texcoords.iter().copied();
            attributes["TEXCOORD_0"] = json!(self.float_accessor(texcoords, "VEC2")?);
        }
        let index_bytes: Vec<u8> = mesh
            .indices
            .iter()
            .flat_map(|index| index.to_le_bytes())
            .collect();
        let indices = self.accessor(
            &index_bytes,
            AccessorShape {
                component_type: COMPONENT_UNSIGNED_INT,
                element_type: "SCALAR",
                count: mesh.indices.len(),
                target: TARGET_ELEMENT_ARRAY_BUFFER,
            },
        )?;
        let material = self.material(mesh)?;
        let name = mesh.asset_id.as_deref().unwrap_or(&mesh.name);
        self.meshes.push(json!({
            "name": name,
            "primitives": [{ "attributes": attributes, "indices": indices, "material": material }],
        }));
        self.nodes
            .push(json!({ "name": name, "mesh": self.meshes.len() - 1 }));
        Ok(())
    }

    fn finish(self, asset_extras: &Value, writer: &mut impl Write) -> io::Result<()> {
        let mut document = json!({
            "asset": { "version": "2.0", "generator": "tiletopia", "extras": asset_extras },
            "scene": 0,
            "scenes": [{ "nodes": (0..self.nodes.len()).collect::<Vec<_>>() }],
            "nodes": self.nodes,
            "meshes": self.meshes,
            "accessors": self.accessors,
            "bufferViews": self.views,
            "buffers": [{ "byteLength": self.binary.len() }],
        });
        // gltf 2.0 refuses empty top-level arrays
        for (name, values) in [
            ("materials", self.materials),
            ("textures", self.textures),
            ("images", self.images),
        ] {
            if !values.is_empty() {
                document[name] = Value::Array(values);
            }
        }
        write_container(&document, &self.binary, writer)
    }
}

pub fn write_model_glb(
    meshes: &[MeshData],
    asset_extras: &Value,
    writer: &mut impl Write,
) -> io::Result<()> {
    let mut parts = GlbParts::default();
    for mesh in meshes {
        parts.add_mesh(mesh)?;
    }
    parts.finish(asset_extras, writer)
}

pub fn write_points_glb(
    points: &[([f64; 3], CloudPoint)],
    asset_extras: &Value,
    writer: &mut impl Write,
) -> io::Result<()> {
    let mut parts = GlbParts::default();
    let positions = points.iter().map(|(position, _)| *position);
    let mut attributes = json!({ "POSITION": parts.position_accessor(positions)? });
    if points.iter().any(|(_, point)| point.color != [0; 3]) {
        let colors: Vec<u8> = points
            .iter()
            .flat_map(|(_, point)| {
                let [red, green, blue] = point.color;
                [red, green, blue, u8::MAX]
            })
            .collect();
        let accessor = parts.accessor(
            &colors,
            AccessorShape {
                component_type: COMPONENT_UNSIGNED_BYTE,
                element_type: "VEC4",
                count: points.len(),
                target: TARGET_ARRAY_BUFFER,
            },
        )?;
        parts.accessors[accessor]["normalized"] = json!(true);
        attributes["COLOR_0"] = json!(accessor);
    }
    parts.meshes.push(json!({
        "primitives": [{ "attributes": attributes, "mode": MODE_POINTS }],
    }));
    parts.nodes.push(json!({ "mesh": 0 }));
    parts.finish(asset_extras, writer)
}
