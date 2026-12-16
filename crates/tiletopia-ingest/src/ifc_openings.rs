use ifc_lite_core::EntityDecoder;
use ifc_lite_geometry::{
    ClippingProcessor, GeometryRouter, GroupCut, Mesh, SubMeshCollection, Vector3,
    orient_mesh_outward,
};
use std::collections::HashMap;

// the two faces of one wall plane differ by up to 0.02 mm after ifc-lite rounds each mesh to f32
const LEVEL_WITHIN_METRES: f64 = 1e-4;
const PUSH_METRES: f64 = 1e-3;
const SAME_DIRECTION_COSINE: f64 = 0.999_999;
const LEAST_SINE_BETWEEN_PLANES: f64 = 0.01;

struct Facet {
    normal: Vector3<f64>,
    corner: Vector3<f64>,
    low: Vector3<f64>,
    high: Vector3<f64>,
}

impl Facet {
    fn touches(&self, low: &Vector3<f64>, high: &Vector3<f64>) -> bool {
        (0..3).all(|axis| {
            self.low[axis] <= high[axis] + LEVEL_WITHIN_METRES
                && low[axis] <= self.high[axis] + LEVEL_WITHIN_METRES
        })
    }

    fn is_level_with(&self, other: &Facet) -> bool {
        self.normal.dot(&other.normal) > SAME_DIRECTION_COSINE
            && (self.corner - other.corner).dot(&self.normal).abs() < LEVEL_WITHIN_METRES
            && self.touches(&other.low, &other.high)
    }
}

fn corner_of(mesh: &Mesh, index: u32) -> Vector3<f64> {
    let first = index as usize * 3;
    Vector3::from_fn(|axis, _| mesh.origin[axis] + f64::from(mesh.positions[first + axis]))
}

fn facets_of(mesh: &Mesh) -> impl Iterator<Item = ([u32; 3], Facet)> {
    mesh.indices
        .as_chunks::<3>()
        .0
        .iter()
        .filter_map(|&triangle| {
            let [first, second, third] = triangle.map(|index| corner_of(mesh, index));
            let normal = (second - first)
                .cross(&(third - first))
                .try_normalize(f64::EPSILON)?;
            Some((
                triangle,
                Facet {
                    normal,
                    corner: first,
                    low: first.inf(&second).inf(&third),
                    high: first.sup(&second).sup(&third),
                },
            ))
        })
}

fn bounds_of(mesh: &Mesh) -> (Vector3<f64>, Vector3<f64>) {
    let corners = (0..mesh.positions.len() as u32 / 3).map(|index| corner_of(mesh, index));
    corners.fold(
        (
            Vector3::repeat(f64::INFINITY),
            Vector3::repeat(f64::NEG_INFINITY),
        ),
        |(low, high), corner| (low.inf(&corner), high.sup(&corner)),
    )
}

fn movement_onto(planes: &[(Vector3<f64>, f64)]) -> Vector3<f64> {
    let mut movement = Vector3::zeros();
    let mut settled: Vec<Vector3<f64>> = Vec::new();
    for (normal, distance) in planes {
        let remainder = settled.iter().fold(*normal, |left, direction| {
            left - direction * left.dot(direction)
        });
        let Some(direction) = remainder.try_normalize(LEAST_SINE_BETWEEN_PLANES) else {
            continue;
        };
        movement += direction * ((distance - normal.dot(&movement)) / normal.dot(&direction));
        settled.push(direction);
    }
    movement
}

fn with_level_faces_pushed_out(opening: &Mesh, wall: &Mesh) -> Mesh {
    // subtract_mesh leaves a sheet with no thickness where the two meshes have level faces
    let (low, high) = bounds_of(opening);
    let wall_facets: Vec<Facet> = facets_of(wall)
        .map(|(_, facet)| facet)
        .filter(|facet| facet.touches(&low, &high))
        .collect();
    let opening_facets: Vec<([u32; 3], Facet)> = facets_of(opening).collect();
    let level: Vec<&Facet> = opening_facets
        .iter()
        .map(|(_, facet)| facet)
        .filter(|facet| wall_facets.iter().any(|wall| wall.is_level_with(facet)))
        .collect();
    let mut pushed = opening.clone();
    if level.is_empty() {
        return pushed;
    }

    let bits_of = |index: u32| {
        let first = index as usize * 3;
        [0, 1, 2].map(|axis| opening.positions[first + axis].to_bits())
    };
    let mut corners: HashMap<[u32; 3], Vec<(Vector3<f64>, f64)>> = HashMap::new();
    for (triangle, facet) in &opening_facets {
        let on_level_plane = level.iter().any(|level| {
            level.normal.dot(&facet.normal) > SAME_DIRECTION_COSINE
                && (level.corner - facet.corner).dot(&facet.normal).abs() < LEVEL_WITHIN_METRES
        });
        let distance = if on_level_plane { PUSH_METRES } else { 0.0 };
        for index in triangle {
            corners
                .entry(bits_of(*index))
                .or_default()
                .push((facet.normal, distance));
        }
    }
    for index in 0..opening.positions.len() as u32 / 3 {
        let Some(planes) = corners.get(&bits_of(index)) else {
            continue;
        };
        let movement = movement_onto(planes);
        for axis in 0..3 {
            pushed.positions[index as usize * 3 + axis] += movement[axis] as f32;
        }
    }
    pushed
}

fn moved_to_origin(mesh: &Mesh, origin: [f64; 3]) -> Mesh {
    let mut moved = mesh.clone();
    for index in 0..mesh.positions.len() as u32 / 3 {
        let corner = corner_of(mesh, index);
        for axis in 0..3 {
            moved.positions[index as usize * 3 + axis] = (corner[axis] - origin[axis]) as f32;
        }
    }
    moved.origin = origin;
    moved
}

pub(crate) struct OpeningCuts {
    pub failures: Vec<String>,
    pub removed_everything: bool,
}

pub(crate) fn cut_openings(
    parts: &mut SubMeshCollection,
    opening_ids: &[u32],
    router: &GeometryRouter,
    decoder: &mut EntityDecoder<'_>,
) -> OpeningCuts {
    let is_empty =
        |parts: &SubMeshCollection| parts.sub_meshes.iter().all(|part| part.mesh.is_empty());
    let was_empty = is_empty(parts);
    let mut failures = Vec::new();
    let clipper = ClippingProcessor::new();
    for opening_id in opening_ids {
        let solids = decoder
            .decode_by_id(*opening_id)
            .map_err(|error| error.to_string())
            .and_then(|opening| {
                router
                    .process_element_with_submeshes(&opening, decoder)
                    .map_err(|error| error.to_string())
            });
        let solids = match solids {
            Ok(solids) => solids.sub_meshes,
            Err(error) => {
                failures.push(format!("opening #{opening_id}: {error}"));
                continue;
            }
        };
        for mut solid in solids {
            orient_mesh_outward(&mut solid.mesh);
            for part in &mut parts.sub_meshes {
                // subtract_mesh ignores the origin of both meshes and returns a mesh with its origin at zero
                let origin = part.mesh.origin;
                let opening = moved_to_origin(&solid.mesh, origin);
                let opening = with_level_faces_pushed_out(&opening, &part.mesh);
                match clipper.subtract_mesh(&part.mesh, &opening) {
                    GroupCut::Cut(cut) => part.mesh = Mesh { origin, ..cut },
                    missed if missed.found_no_overlap() => {}
                    failed => failures.push(format!("opening #{opening_id}: {failed:?}")),
                }
            }
        }
    }
    OpeningCuts {
        failures,
        removed_everything: !was_empty && is_empty(parts),
    }
}
