use std::collections::HashMap;
use std::path::Path;

use tiletopia_core::crs::{CrsDef, SourcePoint};
use tiletopia_core::spatial::geodetic_to_ecef;
use tiletopia_ingest::MeshData;
use tiletopia_ingest::citygml_reader::{
    CityModel, GroundContact, IgnoredAppearance, VertexOfCityObject, read_city_model,
};
use tiletopia_ingest::crs_detect::{crs_of_srs_name, parse_crs_definition};
use tiletopia_ingest::ifc_elements::ecef_to_geodetic;
use tiletopia_ingest::ifc_reader::bytes_held_by_mesh;

use crate::asset_failure::AssetFailure;
use crate::base_terrain::{TerrainAccess, TerrainSurface};
use crate::db::{JobRecord, ModelPlacement};
use crate::job_queue::main_files;
use crate::photogrammetry::placement::{Georeference, place_in_east_north_up};
use crate::source_options::SourceOptions;
use crate::upload::lowercase_extension;

const NO_CITY_PLACEMENT: &str =
    "nothing places this CityGML: its srsName is missing, so send a position";

pub(crate) struct PlacedCityModel {
    pub(crate) meshes: Vec<MeshData>,
    pub(crate) east_north_up_to_ecef: [f64; 16],
    pub(crate) note: Option<String>,
    pub(crate) source_point: Option<SourcePoint>,
}

pub(crate) fn takes(input_path: &Path) -> Result<bool, AssetFailure> {
    Ok(main_files(input_path)?
        .iter()
        .all(|path| lowercase_extension(path) == "gml"))
}

fn read_models(job: &JobRecord, max_bytes_held: u64) -> Result<CityModel, AssetFailure> {
    let options = &job.placement.source_options;
    let ignored = IgnoredAppearance {
        colors: options.ignores_colors,
        textures: options.ignores_textures,
    };
    let mut merged: Option<CityModel> = None;
    let mut bytes_held = 0;
    for path in main_files(Path::new(&job.input_path))? {
        let name = path.file_name().unwrap_or_default().display().to_string();
        let mut model = read_city_model(&path, max_bytes_held - bytes_held, ignored)
            .map_err(|error| AssetFailure::from(error).prefixed(&name))?;
        bytes_held += model.meshes.iter().map(bytes_held_by_mesh).sum::<u64>();
        if bytes_held > max_bytes_held {
            return Err(AssetFailure::UploadedData(format!(
                "{name}: the CityGML holds {bytes_held} bytes, past the {max_bytes_held} byte limit"
            )));
        }
        let Some(whole) = &mut merged else {
            merged = Some(model);
            continue;
        };
        if whole.srs_name != model.srs_name {
            return Err(AssetFailure::UploadedData(format!(
                "{name} has the srsName {} and another file has {}: the files of one asset share one",
                model.srs_name.as_deref().unwrap_or("none"),
                whole.srs_name.as_deref().unwrap_or("none")
            )));
        }
        let first = whole.city_objects.len() as u32;
        for vertex in model.vertices_of_meshes.iter_mut().flatten() {
            vertex.city_object += first;
        }
        whole.city_objects.append(&mut model.city_objects);
        whole.meshes.append(&mut model.meshes);
        whole
            .vertices_of_meshes
            .append(&mut model.vertices_of_meshes);
    }
    merged
        .filter(|model| !model.meshes.is_empty())
        .ok_or_else(|| AssetFailure::UploadedData("the gml holds no geometry".to_string()))
}

pub(crate) fn placed_city_model(
    job: &JobRecord,
    terrain: &TerrainAccess,
    max_bytes_held: u64,
) -> Result<PlacedCityModel, AssetFailure> {
    let mut model = read_models(job, max_bytes_held)?;
    let (east_north_up_to_ecef, source_point) = place(&mut model, &job.placement)?;
    let options = &job.placement.source_options;
    let note = if options.clamps_to_terrain {
        clamp(&mut model, &east_north_up_to_ecef, options, terrain)?
    } else {
        None
    };
    let keeps_source_heights = !options.clamps_to_terrain || note.is_some();
    Ok(PlacedCityModel {
        meshes: model.meshes,
        east_north_up_to_ecef,
        source_point: source_point.filter(|_| keeps_source_heights),
        note,
    })
}

fn place(
    model: &mut CityModel,
    placement: &ModelPlacement,
) -> Result<([f64; 16], Option<SourcePoint>), AssetFailure> {
    let (crs, latitude_comes_first): (CrsDef, bool) =
        match (&placement.crs, placement.position(), &model.srs_name) {
            (Some(crs), _, _) => (
                parse_crs_definition(crs)
                    .map_err(|reason| AssetFailure::UploadedData(format!("crs {reason}")))?,
                false,
            ),
            (None, Some(position), _) => return Ok((position.east_north_up_to_ecef(), None)),
            (None, None, Some(srs_name)) => {
                let named = crs_of_srs_name(srs_name).map_err(|reason| {
                    AssetFailure::UploadedData(format!(
                        "srsName {srs_name}: {reason}, so send a position"
                    ))
                })?;
                (named.crs, named.latitude_comes_first)
            }
            (None, None, None) => {
                return Err(AssetFailure::UploadedData(NO_CITY_PLACEMENT.to_string()));
            }
        };
    if latitude_comes_first {
        for position in model.meshes.iter_mut().flat_map(|mesh| &mut mesh.positions) {
            position.swap(0, 1);
        }
    }
    let frame = place_in_east_north_up(
        &mut model.meshes,
        &Georeference {
            crs,
            east_offset: 0.0,
            north_offset: 0.0,
        },
    )
    .map_err(AssetFailure::UploadedData)?;
    Ok((frame.east_north_up_to_ecef, Some(frame.source_origin)))
}

#[derive(Debug, Clone, Copy)]
struct Rise {
    metres: f64,
    up: [f64; 3],
}

impl Rise {
    fn lift(&self, position: &mut [f64; 3]) {
        for (part, up) in position.iter_mut().zip(self.up) {
            *part += up * self.metres;
        }
    }
}

struct Ground<'a> {
    east_north_up_to_ecef: &'a [f64; 16],
    surface: Option<TerrainSurface>,
}

impl Ground<'_> {
    // from each point to the ground, with metres below zero for a point above it
    fn rises(&self, points: &[[f64; 3]]) -> Result<Vec<Rise>, AssetFailure> {
        let frame = self.east_north_up_to_ecef;
        let geodetic: Vec<[f64; 3]> = points
            .iter()
            .map(|[x, y, z]| {
                let (latitude, longitude, height) = ecef_to_geodetic(std::array::from_fn(|row| {
                    frame[row] * x + frame[row + 4] * y + frame[row + 8] * z + frame[row + 12]
                }));
                [longitude.to_degrees(), latitude.to_degrees(), height]
            })
            .collect();
        let ground_heights = self.heights(&geodetic)?;
        Ok(geodetic
            .iter()
            .zip(ground_heights)
            .map(|([longitude, latitude, height], ground)| {
                let above = |metres| {
                    geodetic_to_ecef(latitude.to_radians(), longitude.to_radians(), metres)
                };
                let (foot, tip) = (above(0.0), above(1.0));
                Rise {
                    metres: ground - height,
                    up: [0, 4, 8].map(|column| {
                        (0..3)
                            .map(|row| frame[column + row] * (tip[row] - foot[row]))
                            .sum()
                    }),
                }
            })
            .collect())
    }

    fn heights(&self, geodetic: &[[f64; 3]]) -> Result<Vec<f64>, AssetFailure> {
        // global terrain reads every sample between the outermost points of one call
        const REGION_DEGREES: f64 = 0.25;
        const MOST_REGIONS: usize = 1024;
        let Some(surface) = &self.surface else {
            return Ok(vec![0.0; geodetic.len()]);
        };
        let mut regions: HashMap<[i32; 2], Vec<usize>> = HashMap::new();
        for (index, [longitude, latitude, _]) in geodetic.iter().enumerate() {
            let region = [longitude, latitude].map(|value| (value / REGION_DEGREES).floor() as i32);
            regions.entry(region).or_default().push(index);
        }
        if regions.len() > MOST_REGIONS {
            return Err(AssetFailure::UploadedData(format!(
                "the city objects are in {} areas of a quarter degree, and at most {MOST_REGIONS} are clamped in one model",
                regions.len()
            )));
        }
        let mut ground_heights = vec![0.0; geodetic.len()];
        for indices in regions.values() {
            let places: Vec<[f64; 2]> = indices
                .iter()
                .map(|&index| [geodetic[index][0], geodetic[index][1]])
                .collect();
            let heights = surface.finest_heights(&places)?;
            for (&index, height) in indices.iter().zip(heights) {
                ground_heights[index] = height;
            }
        }
        Ok(ground_heights)
    }
}

fn clamp(
    model: &mut CityModel,
    east_north_up_to_ecef: &[f64; 16],
    options: &SourceOptions,
    terrain: &TerrainAccess,
) -> Result<Option<String>, AssetFailure> {
    let ground = Ground {
        east_north_up_to_ecef,
        surface: options
            .base_terrain
            .as_ref()
            .map(|base| TerrainSurface::open(base, terrain))
            .transpose()?,
    };
    split_lying_triangles(model);

    let mut rise_of_object: Vec<Option<Rise>> = vec![None; model.city_objects.len()];
    for_each_batch_of_base_points(model, |base_points| {
        let points: Vec<[f64; 3]> = base_points.iter().map(|(_, point)| *point).collect();
        for ((city_object, _), rise) in base_points.iter().zip(ground.rises(&points)?) {
            let least = &mut rise_of_object[*city_object as usize];
            if least.is_none_or(|least| rise.metres < least.metres) {
                *least = Some(rise);
            }
        }
        Ok(())
    })?;

    let mut was_clamped = vec![false; model.city_objects.len()];
    for (mesh, vertices) in model.meshes.iter_mut().zip(&model.vertices_of_meshes) {
        let lies = |vertex: &VertexOfCityObject| {
            model.city_objects[vertex.city_object as usize] == GroundContact::Lies
        };
        let lying: Vec<usize> = (0..vertices.len())
            .filter(|&index| lies(&vertices[index]))
            .collect();
        let points: Vec<[f64; 3]> = lying.iter().map(|&index| mesh.positions[index]).collect();
        for (&index, rise) in lying.iter().zip(ground.rises(&points)?) {
            rise.lift(&mut mesh.positions[index]);
            was_clamped[vertices[index].city_object as usize] = true;
        }
        for (position, vertex) in mesh.positions.iter_mut().zip(vertices) {
            if let Some(rise) = rise_of_object[vertex.city_object as usize] {
                rise.lift(position);
                was_clamped[vertex.city_object as usize] = true;
            }
        }
    }
    let mut is_drawn = vec![false; model.city_objects.len()];
    for vertex in model.vertices_of_meshes.iter().flatten() {
        is_drawn[vertex.city_object as usize] = true;
    }
    let drawn = is_drawn.iter().filter(|drawn| **drawn).count();
    let left = is_drawn
        .iter()
        .zip(&was_clamped)
        .filter(|(drawn, clamped)| **drawn && !**clamped)
        .count();
    Ok((left > 0).then(|| {
        format!(
            "{left} of the {drawn} city objects keep their height: they have no GroundSurface and are of no type that is clamped"
        )
    }))
}

const MOST_BASE_STEP_METRES: f64 = 5.0;
const MOST_STEPS_OF_AN_EDGE: f64 = 64.0;

fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3)
        .map(|axis| (a[axis] - b[axis]).powi(2))
        .sum::<f64>()
        .sqrt()
}

// long edges of ground surfaces give up to 193 points a triangle
const BASE_POINTS_HELD: usize = 250_000;

fn for_each_batch_of_base_points(
    model: &CityModel,
    mut on_batch: impl FnMut(&[(u32, [f64; 3])]) -> Result<(), AssetFailure>,
) -> Result<(), AssetFailure> {
    // corners of one flat base differ by rounding
    const BASE_THICKNESS_METRES: f64 = 0.05;
    let contact_of = |vertex: &VertexOfCityObject| model.city_objects[vertex.city_object as usize];
    let mut lowest = vec![f64::INFINITY; model.city_objects.len()];
    for (mesh, vertices) in model.meshes.iter().zip(&model.vertices_of_meshes) {
        for (position, vertex) in mesh.positions.iter().zip(vertices) {
            let lowest = &mut lowest[vertex.city_object as usize];
            *lowest = lowest.min(position[2]);
        }
    }
    let mut points = Vec::new();
    for (mesh, vertices) in model.meshes.iter().zip(&model.vertices_of_meshes) {
        for (position, vertex) in mesh.positions.iter().zip(vertices) {
            let is_base = contact_of(vertex) == GroundContact::StandsOnLowestCorners
                && position[2] <= lowest[vertex.city_object as usize] + BASE_THICKNESS_METRES;
            if is_base {
                points.push((vertex.city_object, *position));
            }
            if points.len() >= BASE_POINTS_HELD {
                on_batch(&points)?;
                points.clear();
            }
        }
        for triangle in mesh.indices.as_chunks::<3>().0 {
            let vertex = vertices[triangle[0] as usize];
            if !vertex.is_of_ground_surface
                || contact_of(&vertex) != GroundContact::StandsOnGroundSurface
            {
                continue;
            }
            let corners = triangle.map(|corner| mesh.positions[corner as usize]);
            let center = std::array::from_fn(|axis| {
                corners.iter().map(|corner| corner[axis]).sum::<f64>() / 3.0
            });
            points.push((vertex.city_object, center));
            for (start, end) in [(0, 1), (1, 2), (2, 0)] {
                let (start, end) = (corners[start], corners[end]);
                let steps = (distance(start, end) / MOST_BASE_STEP_METRES)
                    .ceil()
                    .clamp(1.0, MOST_STEPS_OF_AN_EDGE);
                for step in 0..steps as usize {
                    let share = step as f64 / steps;
                    points.push((
                        vertex.city_object,
                        std::array::from_fn(|axis| start[axis] * (1.0 - share) + end[axis] * share),
                    ));
                }
            }
            if points.len() >= BASE_POINTS_HELD {
                on_batch(&points)?;
                points.clear();
            }
        }
    }
    on_batch(&points)
}

const LYING_EDGE_METRES: f64 = 10.0;
const MOST_LYING_TRIANGLES: f64 = 1_000_000.0;

fn split_lying_triangles(model: &mut CityModel) {
    let CityModel {
        meshes,
        vertices_of_meshes: vertices,
        city_objects,
        ..
    } = model;
    let lies = |vertex: &VertexOfCityObject| {
        city_objects[vertex.city_object as usize] == GroundContact::Lies
    };
    let longest_edges: Vec<f64> = meshes
        .iter()
        .zip(vertices.iter())
        .flat_map(|(mesh, vertices)| {
            mesh.indices
                .as_chunks::<3>()
                .0
                .iter()
                .filter(|triangle| lies(&vertices[triangle[0] as usize]))
                .map(|&[a, b, c]| {
                    let [a, b, c] = [a, b, c].map(|corner| mesh.positions[corner as usize]);
                    distance(a, b).max(distance(b, c)).max(distance(c, a))
                })
        })
        .collect();
    let mut most_edge = LYING_EDGE_METRES;
    let estimated_triangles = |most_edge: f64| {
        longest_edges
            .iter()
            .map(|edge| 4f64.powf((edge / most_edge).log2().ceil().max(0.0)))
            .sum::<f64>()
    };
    while estimated_triangles(most_edge) > MOST_LYING_TRIANGLES + longest_edges.len() as f64 {
        most_edge *= 2.0;
    }

    for (mesh, vertices) in meshes.iter_mut().zip(vertices) {
        let mut middles: HashMap<[u32; 2], u32> = HashMap::new();
        let mut finished = Vec::with_capacity(mesh.indices.len());
        let mut waiting: Vec<[u32; 3]> = mesh.indices.as_chunks::<3>().0.to_vec();
        waiting.reverse();
        while let Some(corners) = waiting.pop() {
            if !lies(&vertices[corners[0] as usize]) {
                finished.extend(corners);
                continue;
            }
            let middles: [Option<u32>; 3] = std::array::from_fn(|side| {
                let (start, end) = (corners[side], corners[(side + 1) % 3]);
                let [first, last] = [start, end].map(|corner| mesh.positions[corner as usize]);
                let middle: [f64; 3] = std::array::from_fn(|axis| (first[axis] + last[axis]) / 2.0);
                // f64 has no value between neighbours, which are metres apart in huge coordinates
                let is_rounded_to_ends =
                    (0..3).all(|axis| middle[axis] == first[axis] || middle[axis] == last[axis]);
                if distance(first, last) <= most_edge || is_rounded_to_ends {
                    return None;
                }
                let key = [start.min(end), start.max(end)];
                Some(*middles.entry(key).or_insert_with(|| {
                    mesh.positions.push(middle);
                    if !mesh.texcoords.is_empty() {
                        let [first, last] =
                            [start, end].map(|corner| mesh.texcoords[corner as usize]);
                        mesh.texcoords
                            .push([0, 1].map(|axis| (first[axis] + last[axis]) / 2.0));
                    }
                    vertices.push(vertices[start as usize]);
                    mesh.positions.len() as u32 - 1
                }))
            });
            let [a, b, c] = corners;
            match middles {
                [None, None, None] => finished.extend(corners),
                [Some(ab), None, None] => waiting.extend([[a, ab, c], [ab, b, c]]),
                [None, Some(bc), None] => waiting.extend([[a, b, bc], [a, bc, c]]),
                [None, None, Some(ca)] => waiting.extend([[a, b, ca], [ca, b, c]]),
                [Some(ab), Some(bc), None] => {
                    waiting.extend([[a, ab, c], [ab, bc, c], [ab, b, bc]]);
                }
                [None, Some(bc), Some(ca)] => {
                    waiting.extend([[a, b, bc], [a, bc, ca], [ca, bc, c]]);
                }
                [Some(ab), None, Some(ca)] => {
                    waiting.extend([[a, ab, ca], [ab, b, ca], [b, c, ca]]);
                }
                [Some(ab), Some(bc), Some(ca)] => {
                    waiting.extend([[a, ab, ca], [ab, b, bc], [ca, bc, c], [ab, bc, ca]]);
                }
            }
        }
        mesh.indices = finished;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_terrain::TerrainBundle;
    use tiletopia_core::spatial::GeodeticPosition;

    fn square(west: f64, south: f64, side: f64, height: f64) -> Vec<[f64; 3]> {
        vec![
            [west, south, height],
            [west + side, south, height],
            [west + side, south + side, height],
            [west, south + side, height],
        ]
    }

    fn town() -> CityModel {
        let parts = [
            (0, true, square(0.0, 0.0, 20.0, 50.0)),
            (0, false, square(0.0, 0.0, 20.0, 60.0)),
            (1, false, square(100.0, 0.0, 1.0, 70.0)),
            (1, false, square(100.0, 0.0, 1.0, 74.0)),
            (2, false, square(200.0, 0.0, 200.0, 45.0)),
            (3, false, square(500.0, 0.0, 20.0, 40.0)),
        ];
        let mut positions = Vec::new();
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        for (city_object, is_of_ground_surface, corners) in parts {
            let first = positions.len() as u32;
            indices.extend([0, 1, 2, 0, 2, 3].map(|corner| first + corner));
            vertices.extend(corners.iter().map(|_| VertexOfCityObject {
                city_object,
                is_of_ground_surface,
            }));
            positions.extend(corners);
        }
        CityModel {
            meshes: vec![MeshData {
                positions,
                normals: Vec::new(),
                texcoords: Vec::new(),
                indices,
                name: "town".to_string(),
                material: None,
                asset_id: None,
                class: None,
                storey: None,
                element_color: None,
                drawing: None,
                double_sided: false,
            }],
            vertices_of_meshes: vec![vertices],
            city_objects: vec![
                GroundContact::StandsOnGroundSurface,
                GroundContact::StandsOnLowestCorners,
                GroundContact::Lies,
                GroundContact::Unknown,
            ],
            srs_name: None,
        }
    }

    #[test]
    fn edges_between_neighbouring_numbers_are_not_split_for_ever() {
        // f64 steps by 16,384 there
        let far = 1e20;
        let mut model = town();
        model.meshes[0].positions = [[far, far], [far + 16_384.0, far], [far, far + 16_384.0]]
            .map(|[x, y]| [x, y, 0.0])
            .to_vec();
        model.meshes[0].indices = vec![0, 1, 2];
        model.vertices_of_meshes[0] = vec![
            VertexOfCityObject {
                city_object: 2,
                is_of_ground_surface: false,
            };
            3
        ];

        split_lying_triangles(&mut model);

        assert_eq!(model.meshes[0].indices, [0, 1, 2]);
    }

    #[test]
    fn a_model_all_over_the_earth_is_not_clamped_to_a_terrain() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("0")).unwrap();
        std::fs::write(dir.path().join("layer.json"), "{}").unwrap();
        let ground = Ground {
            east_north_up_to_ecef: &[0.0; 16],
            surface: Some(TerrainSurface::Bundle(
                TerrainBundle::open(&crate::tilings::seeded::tiling_in(dir.path())).unwrap(),
            )),
        };
        let places: Vec<[f64; 3]> = (0..1200)
            .map(|step| [f64::from(step) * 0.25 - 170.0, 40.0, 0.0])
            .collect();

        let refusal = ground.heights(&places).unwrap_err().to_string();

        assert!(refusal.contains("1200 areas"), "{refusal}");
    }

    #[test]
    fn a_town_clamped_to_the_ellipsoid_keeps_its_shapes_and_lands_on_height_zero() {
        let mut model = town();
        let frame = GeodeticPosition {
            longitude_degrees: 7.4,
            latitude_degrees: 43.7,
            ellipsoid_height: 12.0,
        }
        .east_north_up_to_ecef();
        let terrain = TerrainAccess {
            base_tiling: None,
            global_ground: None,
        };

        let note = clamp(&mut model, &frame, &SourceOptions::default(), &terrain).unwrap();

        assert!(note.unwrap().starts_with("1 of the 4 city objects"));
        let mesh = &model.meshes[0];
        let ground = Ground {
            east_north_up_to_ecef: &frame,
            surface: None,
        };
        let heights: Vec<f64> = ground
            .rises(&mesh.positions)
            .unwrap()
            .iter()
            .map(|rise| -rise.metres)
            .collect();
        for ((height, vertex), position) in heights
            .iter()
            .zip(&model.vertices_of_meshes[0])
            .zip(&mesh.positions)
        {
            let expected = match vertex.city_object {
                0 if vertex.is_of_ground_surface => 0.0,
                0 => 10.0,
                1 if position[2] < -10.0 => 0.0,
                1 => 4.0,
                2 => 0.0,
                _ => 52.0,
            };
            assert!(
                (height - expected).abs() < 0.03,
                "{height} is not {expected}"
            );
        }
        for triangle in mesh.indices.as_chunks::<3>().0 {
            let corners = triangle.map(|corner| mesh.positions[corner as usize]);
            if model.vertices_of_meshes[0][triangle[0] as usize].city_object == 2 {
                assert!(distance(corners[0], corners[1]) <= LYING_EDGE_METRES);
            }
        }
        let field_area: f64 = mesh
            .indices
            .as_chunks::<3>()
            .0
            .iter()
            .filter(|triangle| model.vertices_of_meshes[0][triangle[0] as usize].city_object == 2)
            .map(|triangle| {
                let [a, b, c] = triangle.map(|corner| mesh.positions[corner as usize]);
                ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])) / 2.0
            })
            .sum();
        // verticals converge, so 57 metres down the field is 0.7 square metres smaller
        assert!((field_area - 40_000.0).abs() < 1.0, "{field_area}");
    }
}
