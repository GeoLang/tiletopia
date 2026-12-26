use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_core::mesh_tiler;
use tiletopia_ingest::MeshData;
use tiletopia_ingest::mesh_section::{Axis, Section, section_of, section_on_plane, unit};
use wasm_bindgen::prelude::*;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SolidSize {
    element_id: String,
    ifc_class: Option<String>,
    vertex_count: usize,
    index_count: usize,
}

#[derive(Debug, Default)]
pub struct PackedSolids {
    sizes: Vec<SolidSize>,
    positions: Vec<f32>,
    indices: Vec<u32>,
}

impl PackedSolids {
    pub fn pack(
        meshes: &[mesh_tiler::MeshData],
        class_by_element_id: &HashMap<&str, &str>,
    ) -> Self {
        let mut packed = Self::default();
        for mesh in meshes {
            let Some(element_id) = &mesh.asset_id else {
                continue;
            };
            packed.sizes.push(SolidSize {
                element_id: element_id.clone(),
                ifc_class: class_by_element_id
                    .get(element_id.as_str())
                    .map(|class| class.to_string()),
                vertex_count: mesh.positions.len(),
                index_count: mesh.indices.len(),
            });
            packed.positions.extend(
                mesh.positions
                    .iter()
                    .flatten()
                    .map(|coordinate| *coordinate as f32),
            );
            packed.indices.extend(&mesh.indices);
        }
        packed
    }

    pub fn sizes_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&self.sizes)
    }

    pub fn take_positions(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.positions)
    }

    pub fn take_indices(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.indices)
    }
}

struct Solid {
    size: SolidSize,
    first_coordinate: usize,
    first_index: usize,
    bounds: Aabb,
}

#[wasm_bindgen]
pub struct ModelSolids {
    solids: Vec<Solid>,
    positions: Vec<f32>,
    indices: Vec<u32>,
}

#[wasm_bindgen]
impl ModelSolids {
    #[wasm_bindgen(constructor)]
    pub fn new(
        sizes: &str,
        positions: Vec<f32>,
        indices: Vec<u32>,
    ) -> Result<ModelSolids, JsError> {
        let sizes: Vec<SolidSize> = serde_json::from_str(sizes)?;
        Ok(Self::from_parts(sizes, positions, indices))
    }

    #[wasm_bindgen(js_name = cutAcrossAxis)]
    pub fn cut_across_axis(&self, axis: &str, position: f64) -> Result<String, JsError> {
        let axis = match axis {
            "x" => Axis::X,
            "y" => Axis::Y,
            "z" => Axis::Z,
            other => return Err(JsError::new(&format!("{other} is not x, y or z"))),
        };
        Ok(serde_json::to_string(&self.section_at(axis, position))?)
    }

    #[wasm_bindgen(js_name = cutOnPlane)]
    pub fn cut_on_plane(&self, normal: &[f64], offset: f64) -> Result<String, JsError> {
        let normal = <[f64; 3]>::try_from(normal)
            .ok()
            .and_then(unit)
            .ok_or_else(|| JsError::new("the plane normal has no direction"))?;
        let crosses = |bounds: &Aabb| {
            let farthest: [f64; 3] = std::array::from_fn(|axis| {
                if normal[axis] > 0.0 {
                    bounds.max[axis]
                } else {
                    bounds.min[axis]
                }
            });
            let nearest: [f64; 3] = std::array::from_fn(|axis| {
                if normal[axis] > 0.0 {
                    bounds.min[axis]
                } else {
                    bounds.max[axis]
                }
            });
            let along = |point: [f64; 3]| -> f64 {
                (0..3).map(|axis| normal[axis] * point[axis]).sum::<f64>() - offset
            };
            along(nearest) <= TOUCHING_METRES && along(farthest) >= -TOUCHING_METRES
        };
        let section = section_on_plane(self.meshes_where(crosses), normal, offset);
        Ok(serde_json::to_string(&section)?)
    }
}

const TOUCHING_METRES: f64 = 0.001;

impl ModelSolids {
    fn from_parts(sizes: Vec<SolidSize>, positions: Vec<f32>, indices: Vec<u32>) -> Self {
        let mut first_coordinate = 0;
        let mut first_index = 0;
        let solids = sizes
            .into_iter()
            .map(|size| {
                let end = first_coordinate + 3 * size.vertex_count;
                let mut bounds = Aabb::empty();
                for point in positions[first_coordinate..end].as_chunks::<3>().0 {
                    bounds.expand_point(point.map(f64::from));
                }
                let solid = Solid {
                    first_coordinate,
                    first_index,
                    bounds,
                    size,
                };
                first_coordinate = end;
                first_index += solid.size.index_count;
                solid
            })
            .collect();
        Self {
            solids,
            positions,
            indices,
        }
    }

    fn section_at(&self, axis: Axis, position: f64) -> Section {
        let index = axis.index();
        let crosses = |bounds: &Aabb| {
            bounds.min[index] <= position + TOUCHING_METRES
                && bounds.max[index] >= position - TOUCHING_METRES
        };
        section_of(self.meshes_where(crosses), axis, position)
    }

    fn meshes_where<'a>(
        &'a self,
        wanted: impl Fn(&Aabb) -> bool + 'a,
    ) -> impl Iterator<Item = MeshData> + 'a {
        self.solids
            .iter()
            .filter(move |solid| wanted(&solid.bounds))
            .map(|solid| self.mesh_of(solid))
    }

    fn mesh_of(&self, solid: &Solid) -> MeshData {
        let coordinates = &self.positions[solid.first_coordinate..][..3 * solid.size.vertex_count];
        MeshData {
            positions: coordinates
                .as_chunks::<3>()
                .0
                .iter()
                .map(|point| point.map(f64::from))
                .collect(),
            normals: Vec::new(),
            texcoords: Vec::new(),
            indices: self.indices[solid.first_index..][..solid.size.index_count].to_vec(),
            name: String::new(),
            material: None,
            asset_id: Some(solid.size.element_id.clone()),
            class: solid.size.ifc_class.clone(),
            storey: None,
            element_color: None,
            drawing: None,
            double_sided: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ModelSolids;
    use tiletopia_ingest::mesh_section::Axis;

    #[test]
    fn a_packed_model_is_cut_where_the_plane_crosses_it() {
        let mut model = crate::tests::opened_wall();
        let sizes = serde_json::from_str(&model.solids.sizes_json().unwrap()).unwrap();
        let solids = ModelSolids::from_parts(
            sizes,
            model.solids.take_positions(),
            model.solids.take_indices(),
        );

        let section = solids.section_at(Axis::Z, 11.0);

        let [wall] = &section.polygons[..] else {
            panic!("{section:?}")
        };
        assert_eq!(wall.element_id, "0Wall00000000000000000");
        assert_eq!(wall.ifc_class.as_deref(), Some("IfcWall"));
        let width = |axis: usize| {
            let along = wall.rings[0].iter().map(|point| point[axis]);
            along.clone().fold(f64::MIN, f64::max) - along.fold(f64::MAX, f64::min)
        };
        assert!((width(0) - 4.0).abs() < 1e-4 && (width(1) - 0.3).abs() < 1e-4);
        assert!(solids.section_at(Axis::Z, 20.0).polygons.is_empty());
    }
}
