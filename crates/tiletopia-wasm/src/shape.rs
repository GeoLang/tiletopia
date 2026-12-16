use serde::Serialize;
use std::collections::HashMap;
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_ingest::MeshData;

#[derive(Debug, Clone, Serialize)]
pub struct Shape {
    minimum: [f64; 3],
    maximum: [f64; 3],
    area: f64,
    volume: f64,
}

fn cross(left: [f64; 3], right: [f64; 3]) -> [f64; 3] {
    [
        left[1] * right[2] - left[2] * right[1],
        left[2] * right[0] - left[0] * right[2],
        left[0] * right[1] - left[1] * right[0],
    ]
}

fn dot(left: [f64; 3], right: [f64; 3]) -> f64 {
    (0..3).map(|axis| left[axis] * right[axis]).sum()
}

pub fn shape_by_element_id(meshes: &[MeshData]) -> HashMap<String, Shape> {
    let mut meshes_by_id: HashMap<&str, Vec<&MeshData>> = HashMap::new();
    for mesh in meshes {
        if let Some(id) = &mesh.asset_id {
            meshes_by_id.entry(id).or_default().push(mesh);
        }
    }
    meshes_by_id
        .into_iter()
        .map(|(id, parts)| (id.to_string(), shape_of(&parts)))
        .collect()
}

fn shape_of(parts: &[&MeshData]) -> Shape {
    let mut bounds = Aabb::empty();
    for position in parts.iter().flat_map(|mesh| &mesh.positions) {
        bounds.expand_point(*position);
    }
    let mut area = 0.0;
    let mut volume = 0.0;
    for mesh in parts {
        for triangle in mesh.indices.as_chunks::<3>().0 {
            // map coordinates of hundreds of kilometres lose the volume of a wall to rounding
            let [first, second, third] = triangle.map(|index| {
                let point = mesh.positions[index as usize];
                std::array::from_fn(|axis| point[axis] - bounds.min[axis])
            });
            let along = |end: [f64; 3]| std::array::from_fn(|axis| end[axis] - first[axis]);
            let normal = cross(along(second), along(third));
            area += dot(normal, normal).sqrt() / 2.0;
            volume += dot(first, cross(second, third)) / 6.0;
        }
    }
    Shape {
        minimum: bounds.min,
        maximum: bounds.max,
        area,
        volume: volume.abs(),
    }
}
