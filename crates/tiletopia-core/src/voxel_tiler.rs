use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use rayon::prelude::*;
use serde_json::{Value, json};

use crate::glb_writer::{COMPONENT_FLOAT, write_container};
use crate::implicit_tiling::OctreeAvailability;
use crate::spatial::{WGS84_A, WGS84_F};

pub const NO_DATA: f32 = 9.969_21e36;

const CLASS: &str = "voxel";
// CesiumJS before 1.148 picks the wrong cell in tiles with more than 65,280 samples
const MOST_SAMPLES_PER_TILE: usize = 65_280;
const MOST_LEVELS: u32 = 8;
// EXT_primitive_voxels sets this primitive mode
const VOXELS_MODE: u32 = 0x7FFF_FFFF;
const CONTENT_URI: &str = "tiles/{level}-{x}-{y}-{z}.glb";
const SUBTREE_URI: &str = "tiles/{level}-{x}-{y}-{z}.subtree";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoxelLayout {
    pub level_count: u32,
    pub tile_dimensions: [usize; 3],
}

impl VoxelLayout {
    pub fn at_least(wanted: [usize; 3]) -> Option<Self> {
        (1..=MOST_LEVELS).find_map(|level_count| {
            let tiles_across = 1usize << (level_count - 1);
            let tile_dimensions = wanted.map(|count| count.div_ceil(tiles_across));
            let samples = tile_dimensions
                .iter()
                .try_fold(1usize, |product, dimension| product.checked_mul(*dimension))?;
            (samples <= MOST_SAMPLES_PER_TILE).then_some(Self {
                level_count,
                tile_dimensions,
            })
        })
    }

    pub fn voxel_counts(&self, level: u32) -> [usize; 3] {
        self.tile_dimensions.map(|dimension| dimension << level)
    }

    pub fn finest_voxel_counts(&self) -> [usize; 3] {
        self.voxel_counts(self.level_count - 1)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VoxelShape {
    Region {
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        minimum_height: f64,
        maximum_height: f64,
    },
    Box {
        to_earth: [f64; 16],
        half_sizes: [f64; 3],
        center_height: f64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoxelProperty {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

pub struct VoxelVolume<'a> {
    pub layout: VoxelLayout,
    pub shape: VoxelShape,
    pub properties: &'a [VoxelProperty],
    pub time: Option<&'a str>,
    pub levels: Vec<Vec<&'a [f32]>>,
}

fn value_index([columns, rows, _]: [usize; 3], [x, y, z]: [usize; 3]) -> usize {
    (z * rows + y) * columns + x
}

pub fn average_level(finer: &[f32], finer_counts: [usize; 3], coarser: &mut [f32]) {
    let coarser_counts = finer_counts.map(|count| count / 2);
    let [columns, rows, _] = coarser_counts;
    coarser
        .par_chunks_mut(columns * rows)
        .enumerate()
        .for_each(|(z, slice)| {
            for (index, coarse) in slice.iter_mut().enumerate() {
                let (x, y) = (index % columns, index / columns);
                let (mut sum, mut count) = (0.0, 0u32);
                for octant in 0..8 {
                    let corner = [
                        2 * x + (octant & 1),
                        2 * y + ((octant >> 1) & 1),
                        2 * z + (octant >> 2),
                    ];
                    let value = finer[value_index(finer_counts, corner)];
                    if value != NO_DATA {
                        sum += f64::from(value);
                        count += 1;
                    }
                }
                *coarse = match count {
                    0 => NO_DATA,
                    _ => (sum / f64::from(count)) as f32,
                };
            }
        });
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ValueRange {
    minimum: f32,
    maximum: f32,
}

fn value_range(values: &[f32]) -> Option<ValueRange> {
    values
        .par_iter()
        .filter(|value| **value != NO_DATA)
        .map(|&value| ValueRange {
            minimum: value,
            maximum: value,
        })
        .reduce_with(|first, second| ValueRange {
            minimum: first.minimum.min(second.minimum),
            maximum: first.maximum.max(second.maximum),
        })
}

impl VoxelVolume<'_> {
    pub fn write(&self, output_dir: &Path) -> io::Result<usize> {
        fs::create_dir_all(output_dir.join("tiles"))?;
        let mut availability = OctreeAvailability::new(self.layout.level_count);
        for level in 0..self.layout.level_count {
            let tiles_across = 1u32 << level;
            let written: Vec<Option<[u32; 3]>> = (0..tiles_across.pow(3))
                .into_par_iter()
                .map(|index| {
                    let tile = [
                        index % tiles_across,
                        index / tiles_across % tiles_across,
                        index / tiles_across.pow(2),
                    ];
                    Ok(self.write_tile(output_dir, level, tile)?.then_some(tile))
                })
                .collect::<io::Result<_>>()?;
            for tile in written.into_iter().flatten() {
                availability.mark_available(level, tile);
            }
        }
        if availability.available_count() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "every value of the volume is missing",
            ));
        }

        fs::write(
            output_dir.join(tile_uri(SUBTREE_URI, 0, [0; 3])),
            availability.to_subtree(),
        )?;
        fs::write(
            output_dir.join("tileset.json"),
            serde_json::to_vec(&self.tileset(&availability))?,
        )?;
        Ok(availability.available_count())
    }

    fn tileset(&self, availability: &OctreeAvailability) -> Value {
        let finest = self.levels.last().expect("a layout has a level");
        let statistics: serde_json::Map<String, Value> = self
            .properties
            .iter()
            .zip(finest)
            .filter_map(|(property, values)| {
                let ValueRange { minimum, maximum } = value_range(values)?;
                Some((
                    property.id.clone(),
                    json!({ "min": minimum, "max": maximum }),
                ))
            })
            .collect();

        let mut schema = self.schema();
        schema["classes"]["tileset"] = json!({
            "properties": {
                "tileCount": {
                    "type": "SCALAR",
                    "componentType": "UINT32",
                    "semantic": "TILESET_TILE_COUNT",
                },
                "time": { "type": "STRING" },
            },
        });
        let mut metadata = json!({ "tileCount": availability.available_count() });
        if let Some(time) = self.time {
            metadata["time"] = json!(time);
        }

        let mut root = json!({
            "geometricError": self.root_voxel_metres(),
            "refine": "REPLACE",
            "content": {
                "uri": CONTENT_URI,
                "extensions": {
                    "3DTILES_content_voxels": {
                        "dimensions": self.layout.tile_dimensions,
                        "class": CLASS,
                    },
                },
            },
            "implicitTiling": availability.implicit_tiling(SUBTREE_URI),
        });
        match &self.shape {
            VoxelShape::Region {
                west,
                south,
                east,
                north,
                minimum_height,
                maximum_height,
            } => {
                root["boundingVolume"] = json!({
                    "region": [west, south, east, north, minimum_height, maximum_height],
                });
            }
            VoxelShape::Box {
                to_earth,
                half_sizes: [half_x, half_y, half_z],
                center_height,
            } => {
                root["boundingVolume"] = json!({
                    "box": [
                        0.0, 0.0, center_height,
                        half_x, 0.0, 0.0,
                        0.0, half_y, 0.0,
                        0.0, 0.0, half_z,
                    ],
                });
                root["transform"] = json!(to_earth);
            }
        }

        json!({
            "asset": { "version": "1.1", "generator": "tiletopia" },
            "extensionsUsed": ["3DTILES_content_voxels"],
            "extensionsRequired": ["3DTILES_content_voxels"],
            "schema": schema,
            "statistics": { "classes": { CLASS: { "properties": statistics } } },
            "metadata": { "class": "tileset", "properties": metadata },
            "geometricError": 2.0 * self.root_voxel_metres(),
            "root": root,
        })
    }

    fn root_voxel_metres(&self) -> f64 {
        let sizes = match self.shape {
            VoxelShape::Region {
                west,
                south,
                east,
                north,
                minimum_height,
                maximum_height,
            } => [
                longitude_width(west, east) * WGS84_A,
                (north - south) * WGS84_A,
                maximum_height - minimum_height,
            ],
            VoxelShape::Box { half_sizes, .. } => half_sizes.map(|half_size| 2.0 * half_size),
        };
        sizes
            .iter()
            .zip(self.layout.tile_dimensions)
            .map(|(size, dimension)| size / dimension as f64)
            .fold(0.0, f64::max)
    }

    fn schema(&self) -> Value {
        let properties: serde_json::Map<String, Value> = self
            .properties
            .iter()
            .map(|property| {
                let mut definition = json!({
                    "name": property.name,
                    "type": "SCALAR",
                    "componentType": "FLOAT32",
                    "required": false,
                    "noData": NO_DATA,
                });
                if let Some(description) = &property.description {
                    definition["description"] = json!(description);
                }
                (property.id.clone(), definition)
            })
            .collect();
        json!({ "id": "voxels", "classes": { CLASS: { "properties": properties } } })
    }

    fn write_tile(&self, output_dir: &Path, level: u32, tile: [u32; 3]) -> io::Result<bool> {
        let grids = &self.levels[level as usize];
        let samples: Vec<Vec<f32>> = grids
            .iter()
            .map(|values| self.tile_samples(values, level, tile))
            .collect();
        if samples.iter().flatten().all(|value| *value == NO_DATA) {
            return Ok(false);
        }

        let path = output_dir.join(tile_uri(CONTENT_URI, level, tile));
        let bin: Vec<u8> = samples
            .iter()
            .flatten()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        let mut file = BufWriter::new(fs::File::create(path)?);
        write_container(&self.tile_document(level, tile), &bin, &mut file)?;
        file.flush()?;
        Ok(true)
    }

    fn tile_samples(&self, values: &[f32], level: u32, tile: [u32; 3]) -> Vec<f32> {
        let counts = self.layout.voxel_counts(level);
        let voxel = |axis: usize, sample: usize| {
            tile[axis] as usize * self.layout.tile_dimensions[axis] + sample
        };
        let [columns, rows, slices] = self.layout.tile_dimensions;
        let mut samples = Vec::with_capacity(columns * rows * slices);
        match self.shape {
            VoxelShape::Region { .. } => {
                for z in 0..slices {
                    for y in 0..rows {
                        samples.extend((0..columns).map(|x| {
                            values[value_index(counts, [voxel(0, x), voxel(1, y), voxel(2, z)])]
                        }));
                    }
                }
            }
            // glTF is y up, so its y is the box's z and its z runs against the box's y
            VoxelShape::Box { .. } => {
                for y in (0..rows).rev() {
                    for z in 0..slices {
                        samples.extend((0..columns).map(|x| {
                            values[value_index(counts, [voxel(0, x), voxel(1, y), voxel(2, z)])]
                        }));
                    }
                }
            }
        }
        samples
    }

    fn gltf_dimensions(&self, [x, y, z]: [usize; 3]) -> [usize; 3] {
        match self.shape {
            VoxelShape::Region { .. } => [x, y, z],
            VoxelShape::Box { .. } => [x, z, y],
        }
    }

    fn tile_document(&self, level: u32, tile: [u32; 3]) -> Value {
        let sample_count: usize = self.layout.tile_dimensions.iter().product();
        let byte_length = 4 * sample_count;
        let property_count = self.properties.len();
        let attribute = |index: usize| format!("_VOXEL_PROPERTY_{index}");
        let attributes: serde_json::Map<String, Value> = (0..property_count)
            .map(|index| (attribute(index), json!(index)))
            .collect();
        let no_data: serde_json::Map<String, Value> = (0..property_count)
            .map(|index| (attribute(index), json!([NO_DATA])))
            .collect();
        let property_attributes: serde_json::Map<String, Value> = self
            .properties
            .iter()
            .enumerate()
            .map(|(index, property)| {
                (
                    property.id.clone(),
                    json!({ "attribute": attribute(index) }),
                )
            })
            .collect();

        let TileShape {
            shape,
            translation,
            shape_extension,
        } = self.tile_shape(level, tile);
        let mut extensions_used = vec![
            "EXT_primitive_voxels",
            "KHR_implicit_shapes",
            "EXT_structural_metadata",
        ];
        extensions_used.extend(shape_extension);
        let extensions_required: Vec<&str> = extensions_used
            .iter()
            .copied()
            .filter(|name| *name != "EXT_structural_metadata")
            .collect();

        json!({
            "asset": { "version": "2.0", "generator": "tiletopia" },
            "extensionsUsed": extensions_used,
            "extensionsRequired": extensions_required,
            "extensions": {
                "KHR_implicit_shapes": { "shapes": [shape] },
                "EXT_structural_metadata": {
                    "schema": self.schema(),
                    "propertyAttributes": [{ "class": CLASS, "properties": property_attributes }],
                },
            },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "mesh": 0, "translation": translation }],
            "meshes": [{
                "primitives": [{
                    "attributes": attributes,
                    "mode": VOXELS_MODE,
                    "extensions": {
                        "EXT_primitive_voxels": {
                            "shape": 0,
                            "dimensions": self.gltf_dimensions(self.layout.tile_dimensions),
                            "noData": no_data,
                        },
                        "EXT_structural_metadata": { "propertyAttributes": [0] },
                    },
                }],
            }],
            "accessors": (0..property_count).map(|index| json!({
                "bufferView": index,
                "componentType": COMPONENT_FLOAT,
                "count": sample_count,
                "type": "SCALAR",
            })).collect::<Vec<_>>(),
            "bufferViews": (0..property_count).map(|index| json!({
                "buffer": 0,
                "byteOffset": index * byte_length,
                "byteLength": byte_length,
            })).collect::<Vec<_>>(),
            "buffers": [{ "byteLength": property_count * byte_length }],
        })
    }

    fn tile_shape(&self, level: u32, tile: [u32; 3]) -> TileShape {
        let tiles_across = f64::from(1u32 << level);
        let fraction = |axis: usize, step: u32| f64::from(tile[axis] + step) / tiles_across;
        match self.shape {
            VoxelShape::Region {
                west,
                south,
                east,
                north,
                minimum_height,
                maximum_height,
            } => {
                let between =
                    |low: f64, high: f64, fraction: f64| low * (1.0 - fraction) + high * fraction;
                let unwrapped_east = west + longitude_width(west, east);
                let longitude = |step: u32| {
                    let longitude = between(west, unwrapped_east, fraction(0, step));
                    if longitude > std::f64::consts::PI {
                        longitude - std::f64::consts::TAU
                    } else {
                        longitude
                    }
                };
                TileShape {
                    shape: json!({
                        "type": "ellipsoid region",
                        "extensions": {
                            "EXT_implicit_ellipsoid_region": {
                                "semiMajorAxisRadius": WGS84_A,
                                "semiMinorAxisRadius": WGS84_A * (1.0 - WGS84_F),
                                "minHeight": between(minimum_height, maximum_height, fraction(2, 0)),
                                "maxHeight": between(minimum_height, maximum_height, fraction(2, 1)),
                                "minLatitude": between(south, north, fraction(1, 0)),
                                "maxLatitude": between(south, north, fraction(1, 1)),
                                "minLongitude": longitude(0),
                                "maxLongitude": longitude(1),
                            },
                        },
                    }),
                    translation: [0.0; 3],
                    shape_extension: Some("EXT_implicit_ellipsoid_region"),
                }
            }
            VoxelShape::Box {
                half_sizes,
                center_height,
                ..
            } => {
                let size = half_sizes.map(|half_size| 2.0 * half_size / tiles_across);
                let center =
                    |axis: usize| half_sizes[axis] * (fraction(axis, 0) + fraction(axis, 1) - 1.0);
                TileShape {
                    shape: json!({
                        "type": "box",
                        "box": { "size": [size[0], size[2], size[1]] },
                    }),
                    translation: [center(0), center_height + center(2), -center(1)],
                    shape_extension: None,
                }
            }
        }
    }
}

struct TileShape {
    shape: Value,
    translation: [f64; 3],
    shape_extension: Option<&'static str>,
}

pub fn longitude_width(west: f64, east: f64) -> f64 {
    if east > west {
        east - west
    } else {
        east - west + std::f64::consts::TAU
    }
}

fn tile_uri(template: &str, level: u32, [x, y, z]: [u32; 3]) -> String {
    template
        .replace("{level}", &level.to_string())
        .replace("{x}", &x.to_string())
        .replace("{y}", &y.to_string())
        .replace("{z}", &z.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glb_parts(path: &Path) -> (Value, Vec<f32>) {
        let glb = fs::read(path).unwrap();
        let json_length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let document = serde_json::from_slice(&glb[20..20 + json_length]).unwrap();
        let values = glb[20 + json_length + 8..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        (document, values)
    }

    fn one_property() -> [VoxelProperty; 1] {
        [VoxelProperty {
            id: "temperature".to_string(),
            name: "temperature".to_string(),
            description: None,
        }]
    }

    #[test]
    fn a_layout_has_the_fewest_levels_that_keep_a_tile_under_the_sample_limit() {
        let small = VoxelLayout::at_least([30, 20, 10]).unwrap();
        assert_eq!(
            (small.level_count, small.tile_dimensions),
            (1, [30, 20, 10])
        );

        let global = VoxelLayout::at_least([1440, 721, 37]).unwrap();
        assert_eq!(global.level_count, 5);
        assert_eq!(global.tile_dimensions, [90, 46, 3]);
        assert_eq!(global.finest_voxel_counts(), [1440, 736, 48]);
    }

    #[test]
    fn a_coarser_level_averages_the_values_and_skips_the_missing_ones() {
        let mut finer = vec![NO_DATA; 16];
        // the first block has 1 and 4, the second block has none
        finer[0] = 1.0;
        finer[5] = 4.0;
        let mut coarser = vec![0.0; 2];
        average_level(&finer, [4, 2, 2], &mut coarser);
        assert_eq!(coarser, [2.5, NO_DATA]);
    }

    #[test]
    fn a_tile_without_values_is_not_written_and_not_available() {
        let directory = tempfile::tempdir().unwrap();
        let layout = VoxelLayout {
            level_count: 2,
            tile_dimensions: [1, 1, 1],
        };
        let mut finest = vec![NO_DATA; 8];
        finest[value_index([2, 2, 2], [1, 0, 1])] = 7.0;
        let mut root = vec![0.0; 1];
        average_level(&finest, [2, 2, 2], &mut root);
        let properties = one_property();
        let volume = VoxelVolume {
            layout,
            shape: VoxelShape::Region {
                west: 0.0,
                south: 0.0,
                east: 0.1,
                north: 0.1,
                minimum_height: 0.0,
                maximum_height: 100.0,
            },
            properties: &properties,
            time: None,
            levels: vec![vec![&root], vec![&finest]],
        };

        assert_eq!(volume.write(directory.path()).unwrap(), 2);

        assert!(directory.path().join("tiles/1-1-0-1.glb").exists());
        assert!(!directory.path().join("tiles/1-0-0-0.glb").exists());
        let (document, values) = glb_parts(&directory.path().join("tiles/1-1-0-1.glb"));
        let region = &document["extensions"]["KHR_implicit_shapes"]["shapes"][0]["extensions"]["EXT_implicit_ellipsoid_region"];
        assert_eq!(region["minLongitude"], 0.05);
        assert_eq!(region["maxLatitude"], 0.05);
        assert_eq!(region["minHeight"], 50.0);
        assert_eq!(values, [7.0]);
        let tileset: Value =
            serde_json::from_slice(&fs::read(directory.path().join("tileset.json")).unwrap())
                .unwrap();
        assert_eq!(
            tileset["statistics"]["classes"]["voxel"]["properties"]["temperature"],
            json!({ "min": 7.0, "max": 7.0 })
        );
    }

    #[test]
    fn a_box_tile_has_the_y_up_axes_of_gltf() {
        let directory = tempfile::tempdir().unwrap();
        let counts = [2, 3, 4];
        let mut values = vec![0.0; 24];
        for z in 0..4 {
            for y in 0..3 {
                for x in 0..2 {
                    values[value_index(counts, [x, y, z])] = (100 * x + 10 * y + z) as f32;
                }
            }
        }
        let properties = one_property();
        let volume = VoxelVolume {
            layout: VoxelLayout {
                level_count: 1,
                tile_dimensions: counts,
            },
            shape: VoxelShape::Box {
                to_earth: crate::spatial::enu_to_ecef_matrix(0.5, 0.5, 0.0),
                half_sizes: [10.0, 30.0, 40.0],
                center_height: 40.0,
            },
            properties: &properties,
            time: None,
            levels: vec![vec![&values]],
        };
        volume.write(directory.path()).unwrap();

        let (document, samples) = glb_parts(&directory.path().join("tiles/0-0-0-0.glb"));
        let voxels = &document["meshes"][0]["primitives"][0]["extensions"]["EXT_primitive_voxels"];
        assert_eq!(voxels["dimensions"], json!([2, 4, 3]));
        assert_eq!(
            document["extensions"]["KHR_implicit_shapes"]["shapes"][0]["box"]["size"],
            json!([20.0, 80.0, 60.0])
        );
        let at = |x: usize, y: usize, z: usize| samples[value_index([2, 4, 3], [x, y, z])];
        // 3DTILES_content_voxels puts box voxel x, y, z at x, z, (rows - 1) - y in the glTF
        assert_eq!(at(1, 3, 0), 123.0);
        assert_eq!(at(0, 2, 2), 2.0);
    }
}
