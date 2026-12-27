use crate::bounding_volume::{Aabb, geometric_error_for};
use crate::crs::{PointCloudRoute, ReprojError, SourcePoint};
use crate::glb_writer::{
    self, AppendedView, COMPONENT_FLOAT, COMPONENT_UNSIGNED_SHORT, KHR_MATERIALS_UNLIT,
    MeshCompression, TARGET_ARRAY_BUFFER, append_accessor, vec3_accessor,
};
use crate::srgb::srgb_to_linear;
use crate::tiling_progress::{TilingProgress, TilingSteps, TilingStopped};
use crate::{BoundingVolume, Refine, Tile, TileContent, Tileset, TilesetAsset};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{HashMap, TryReserveError};
use std::io;
use std::ops::Range;
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct CloudPoint {
    offset: [f32; 3],
    pub intensity: u16,
    pub color: [u8; 3],
    pub classification: u8,
}

#[derive(Debug, Default)]
pub struct PointCloud {
    origin: [f64; 3],
    points: Vec<CloudPoint>,
}

impl PointCloud {
    pub fn try_reserve_exact(&mut self, additional: usize) -> Result<(), TryReserveError> {
        self.points.try_reserve_exact(additional)
    }

    pub fn push(&mut self, position: [f64; 3], color: [u8; 3], classification: u8, intensity: u16) {
        if self.points.is_empty() {
            self.origin = position;
        }
        self.points.push(CloudPoint {
            offset: std::array::from_fn(|axis| (position[axis] - self.origin[axis]) as f32),
            intensity,
            color,
            classification,
        });
    }

    pub fn points(&self) -> &[CloudPoint] {
        &self.points
    }

    pub fn retain(&mut self, mut keeps: impl FnMut([f64; 3]) -> bool) {
        let origin = self.origin;
        self.points.retain(|point| {
            keeps(std::array::from_fn(|axis| {
                origin[axis] + f64::from(point.offset[axis])
            }))
        });
    }

    pub fn position(&self, point: &CloudPoint) -> [f64; 3] {
        std::array::from_fn(|axis| self.origin[axis] + f64::from(point.offset[axis]))
    }
}

pub struct LocatedPointCloud {
    pub cloud: PointCloud,
    pub to_earth: PointCloudRoute,
    pub source_points: Vec<SourcePoint>,
}

impl LocatedPointCloud {
    pub fn earth_position(&self, point: &CloudPoint) -> Result<[f64; 3], ReprojError> {
        self.to_earth.apply(self.cloud.position(point))
    }
}

#[derive(Debug, Clone, Copy)]
struct OffsetBox {
    low: [f32; 3],
    high: [f32; 3],
}

impl OffsetBox {
    fn around(points: &[CloudPoint]) -> OffsetBox {
        let empty = OffsetBox {
            low: [f32::INFINITY; 3],
            high: [f32::NEG_INFINITY; 3],
        };
        points.iter().fold(empty, |bounds, point| OffsetBox {
            low: std::array::from_fn(|axis| bounds.low[axis].min(point.offset[axis])),
            high: std::array::from_fn(|axis| bounds.high[axis].max(point.offset[axis])),
        })
    }

    fn middle(&self) -> [f32; 3] {
        std::array::from_fn(|axis| self.low[axis].midpoint(self.high[axis]))
    }

    fn octant(&self, octant: usize) -> OffsetBox {
        let middle = self.middle();
        let is_upper = |axis: usize| octant >> axis & 1 == 1;
        OffsetBox {
            low: std::array::from_fn(|axis| match is_upper(axis) {
                true => middle[axis],
                false => self.low[axis],
            }),
            high: std::array::from_fn(|axis| match is_upper(axis) {
                true => self.high[axis],
                false => middle[axis],
            }),
        }
    }
}

#[derive(Debug)]
pub struct PointTile {
    octant_path: String,
    points: Range<usize>,
    children: Vec<PointTile>,
}

impl PointTile {
    pub fn file_name(&self) -> String {
        match self.octant_path.as_str() {
            "" => "root.glb".to_string(),
            path => format!("{path}.glb"),
        }
    }

    fn with_descendants(&self) -> Vec<&PointTile> {
        let mut tiles = vec![self];
        for child in &self.children {
            tiles.extend(child.with_descendants());
        }
        tiles
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointCompression {
    None,
    Meshopt,
}

impl TryFrom<MeshCompression> for PointCompression {
    type Error = &'static str;

    fn try_from(compression: MeshCompression) -> Result<Self, Self::Error> {
        match compression {
            MeshCompression::None => Ok(PointCompression::None),
            MeshCompression::Meshopt => Ok(PointCompression::Meshopt),
            MeshCompression::Draco => {
                Err("glTF's Draco extension takes no points: compress a point cloud with meshopt")
            }
            MeshCompression::Quantization => {
                Err("quantization applies to meshes: compress a point cloud with meshopt")
            }
        }
    }
}

#[derive(Debug)]
pub struct TiledPointCloud {
    cloud: PointCloud,
    has_color: bool,
    root: PointTile,
}

fn point_tile_geometric_error(bounds: &Aabb) -> f64 {
    // CesiumJS at its default 16 pixels draws every point of a 10 million point scan from far away without the division
    geometric_error_for(bounds) / 4.0
}

impl TiledPointCloud {
    pub fn new(
        mut cloud: PointCloud,
        progress: &TilingProgress<'_>,
    ) -> Result<TiledPointCloud, TilingStopped> {
        let has_color = cloud.points.iter().any(|point| point.color != [0; 3]);
        let bounds = OffsetBox::around(&cloud.points);
        let sorted_points = progress.steps(cloud.points.len().max(1));
        let root = sort_into_tiles(&mut cloud.points, 0, bounds, String::new(), &sorted_points)?;
        Ok(TiledPointCloud {
            cloud,
            has_color,
            root,
        })
    }

    pub fn cloud(&self) -> &PointCloud {
        &self.cloud
    }

    pub fn has_color(&self) -> bool {
        self.has_color
    }

    pub fn tiles(&self) -> Vec<&PointTile> {
        self.root.with_descendants()
    }

    pub fn points_of(&self, tile: &PointTile) -> &[CloudPoint] {
        &self.cloud.points[tile.points.clone()]
    }

    pub fn placed<E>(
        &self,
        tile: &PointTile,
        place: impl Fn([f64; 3]) -> Result<[f64; 3], E>,
        origin_of: impl Fn(&Aabb) -> [f64; 3],
        compression: PointCompression,
    ) -> Result<PlacedTile, E> {
        let points = match compression {
            PointCompression::None => Cow::Borrowed(self.points_of(tile)),
            PointCompression::Meshopt => Cow::Owned(neighbours_together(self.points_of(tile))),
        };
        let positions = points
            .iter()
            .map(|point| place(self.cloud.position(point)))
            .collect::<Result<Vec<[f64; 3]>, E>>()?;
        let mut bounds = Aabb::empty();
        for position in &positions {
            bounds.expand_point(*position);
        }
        Ok(PlacedTile {
            bounds,
            content: self.content(&points, &positions, origin_of(&bounds), compression),
        })
    }

    pub fn tileset(
        &self,
        bounds_in_tiles_order: Vec<Aabb>,
        content_prefix: &str,
        root_transform: Option<[f64; 16]>,
    ) -> Tileset {
        let mut bounds = bounds_in_tiles_order.into_iter();
        let (mut root, root_bounds) = tileset_tile(&self.root, &mut bounds, content_prefix);
        root.transform = root_transform;
        Tileset {
            asset: TilesetAsset::default(),
            geometric_error: point_tile_geometric_error(&root_bounds),
            root,
        }
    }

    fn content(
        &self,
        points: &[CloudPoint],
        positions: &[[f64; 3]],
        origin: [f64; 3],
        compression: PointCompression,
    ) -> Vec<u8> {
        let mut offsets: Vec<[f32; 3]> = positions
            .iter()
            .map(|position| std::array::from_fn(|axis| (position[axis] - origin[axis]) as f32))
            .collect();
        let position_exponent = fixed_point_exponent(&offsets);
        if compression == PointCompression::Meshopt {
            let step = 2f32.powi(position_exponent);
            for offset in offsets.iter_mut().flatten() {
                *offset = (*offset / step).round() * step;
            }
        }
        let base_color = match self.has_color {
            true => [1.0; 4],
            false => {
                let gray = srgb_to_linear(UNCOLORED_POINT_SRGB);
                [gray, gray, gray, 1.0]
            }
        };
        let mut document = serde_json::json!({
            "asset": { "version": "2.0", "generator": "tiletopia" },
            "extensionsUsed": [KHR_MATERIALS_UNLIT, "EXT_structural_metadata"],
            "extensions": {
                "EXT_structural_metadata": {
                    "schema": {
                        "id": "tiletopia",
                        "classes": {
                            "point": {
                                "properties": {
                                    // cesiumjs 1.148 reads integer properties as uint, which style expressions cannot compare with their float numbers
                                    "Intensity": { "type": "SCALAR", "componentType": "FLOAT32" },
                                    "Classification": { "type": "SCALAR", "componentType": "FLOAT32" },
                                }
                            }
                        }
                    },
                    "propertyAttributes": [{
                        "class": "point",
                        "properties": {
                            "Intensity": { "attribute": INTENSITY_ATTRIBUTE },
                            "Classification": { "attribute": CLASSIFICATION_ATTRIBUTE },
                        }
                    }]
                }
            },
            "scene": 0,
            "scenes": [{ "nodes": [0] }],
            "nodes": [{ "mesh": 0, "matrix": glb_writer::z_up_content_matrix(origin) }],
            "materials": [{
                "pbrMetallicRoughness": { "baseColorFactor": base_color },
                "extensions": { KHR_MATERIALS_UNLIT: {} },
            }],
            "accessors": [],
            "bufferViews": [],
        });
        let mut bin = Vec::new();
        let mut attributes = serde_json::Map::new();
        let mut append = |name: &str, bytes: &[u8], accessor: serde_json::Value| {
            let view = AppendedView {
                target: Some(TARGET_ARRAY_BUFFER),
                byte_stride: Some(bytes.len() / points.len()),
            };
            let index = append_accessor(&mut document, &mut bin, bytes, view, accessor);
            attributes.insert(name.to_string(), index.into());
            document["accessors"][index]["bufferView"]
                .as_u64()
                .expect("an accessor names its view") as usize
        };

        let offset_bytes: Vec<u8> = offsets
            .iter()
            .flatten()
            .flat_map(|offset| offset.to_le_bytes())
            .collect();
        let position_view = append("POSITION", &offset_bytes, vec3_accessor(&offsets));
        if self.has_color {
            let colors: Vec<u8> = points
                .iter()
                .flat_map(|point| {
                    let [red, green, blue] = point.color.map(linear_16_bit);
                    // gltf vertex attributes start at multiples of 4 bytes
                    [red, green, blue, 0]
                })
                .flat_map(u16::to_le_bytes)
                .collect();
            let accessor = serde_json::json!({
                "componentType": COMPONENT_UNSIGNED_SHORT,
                "normalized": true,
                "count": points.len(),
                "type": "VEC3",
            });
            append("COLOR_0", &colors, accessor);
        }
        let float_accessor = serde_json::json!({
            "componentType": COMPONENT_FLOAT,
            "count": points.len(),
            "type": "SCALAR",
        });
        let intensities: Vec<u8> = points
            .iter()
            .flat_map(|point| f32::from(point.intensity).to_le_bytes())
            .collect();
        let intensity_view = append(INTENSITY_ATTRIBUTE, &intensities, float_accessor.clone());
        let classifications: Vec<u8> = points
            .iter()
            .flat_map(|point| f32::from(point.classification).to_le_bytes())
            .collect();
        let classification_view =
            append(CLASSIFICATION_ATTRIBUTE, &classifications, float_accessor);

        document["meshes"] = serde_json::json!([{
            "primitives": [{
                "mode": POINTS_MODE,
                "attributes": attributes,
                "material": 0,
                "extensions": { "EXT_structural_metadata": { "propertyAttributes": [0] } },
            }]
        }]);
        match compression {
            PointCompression::None => {
                document["buffers"] = serde_json::json!([{ "byteLength": bin.len() }]);
            }
            PointCompression::Meshopt => {
                let exponent_by_view = HashMap::from([
                    (position_view, position_exponent),
                    (intensity_view, 0),
                    (classification_view, 0),
                ]);
                bin = glb_writer::compress_point_views(&mut document, &bin, &exponent_by_view)
                    .expect("encoding to memory does not fail");
            }
        }
        let mut tile = Vec::new();
        glb_writer::write_container(&document, &bin, &mut tile)
            .expect("writing to memory does not fail");
        tile
    }
}

fn neighbours_together(points: &[CloudPoint]) -> Vec<CloudPoint> {
    let offsets: Vec<[f32; 3]> = points.iter().map(|point| point.offset).collect();
    let mut sorted = points.to_vec();
    for (point, place) in points
        .iter()
        .zip(meshopt::spatial_sort_remap_decoder(&offsets))
    {
        sorted[place as usize] = *point;
    }
    sorted
}

fn fixed_point_exponent(offsets: &[[f32; 3]]) -> i32 {
    // steps of 2^-12 metres are a quarter of a millimetre
    const FINEST: i32 = -12;
    const LARGEST_MANTISSA: f32 = 8_388_607.0;
    let farthest = offsets
        .iter()
        .flatten()
        .fold(0f32, |farthest, offset| farthest.max(offset.abs()));
    FINEST.max((farthest / LARGEST_MANTISSA).log2().ceil() as i32)
}

const POINTS_MODE: u32 = 0;
const INTENSITY_ATTRIBUTE: &str = "_INTENSITY";
const CLASSIFICATION_ATTRIBUTE: &str = "_CLASSIFICATION";
// 169 is DARKGRAY in cesiumjs and css
const UNCOLORED_POINT_SRGB: u8 = 169;

fn linear_16_bit(srgb: u8) -> u16 {
    // gltf's COLOR_0 is linear, and 8 linear bits merge the dark srgb values
    (srgb_to_linear(srgb) * f64::from(u16::MAX)).round() as u16
}

pub struct PlacedTile {
    pub bounds: Aabb,
    pub content: Vec<u8>,
}

fn point_spacing(bounds: &Aabb, points: usize) -> f64 {
    // cesiumjs sizes attenuated points by the tile's error, and its estimate for an error of 0 is negative for z up points in gltf
    let volume: f64 = bounds
        .half_extents()
        .iter()
        .map(|half| half * 2.0)
        .product();
    (volume / points as f64).cbrt()
}

fn tileset_tile(
    tile: &PointTile,
    bounds: &mut impl Iterator<Item = Aabb>,
    content_prefix: &str,
) -> (Tile, Aabb) {
    let mut bounds_with_children = bounds.next().expect("every tile has its bounds");
    let mut children = Vec::new();
    for child in &tile.children {
        let (child, child_bounds) = tileset_tile(child, bounds, content_prefix);
        bounds_with_children.expand_point(child_bounds.min);
        bounds_with_children.expand_point(child_bounds.max);
        children.push(child);
    }
    let tile = Tile {
        bounding_volume: BoundingVolume::Box {
            r#box: bounds_with_children.to_3dtiles_box(),
        },
        geometric_error: match children.is_empty() {
            true => point_spacing(&bounds_with_children, tile.points.len()),
            false => point_tile_geometric_error(&bounds_with_children),
        },
        content: Some(TileContent {
            uri: format!("{content_prefix}{}", tile.file_name()),
        }),
        children,
        refine: Some(Refine::Add),
        transform: None,
    };
    (tile, bounds_with_children)
}

fn sort_into_tiles(
    points: &mut [CloudPoint],
    start: usize,
    bounds: OffsetBox,
    octant_path: String,
    sorted_points: &TilingSteps<'_>,
) -> Result<PointTile, TilingStopped> {
    const POINTS_PER_TILE: usize = 20_000;
    const LEAST_STRIDE: usize = 8;
    const DEEPEST_LEVEL: usize = 20;

    let is_leaf = points.len() <= POINTS_PER_TILE || octant_path.len() == DEEPEST_LEVEL;
    if is_leaf {
        sorted_points.finish(points.len())?;
        return Ok(PointTile {
            octant_path,
            points: start..start + points.len(),
            children: Vec::new(),
        });
    }

    let stride = LEAST_STRIDE.max(points.len() / POINTS_PER_TILE);
    let shown_here = points.len().div_ceil(stride);
    sorted_points.finish(shown_here)?;
    for index in 0..shown_here {
        points.swap(index, index * stride);
    }

    let middle = bounds.middle();
    let mut parts = vec![&mut points[shown_here..]];
    for axis in [2, 1, 0] {
        parts = parts
            .into_iter()
            .flat_map(|part| {
                let below = move_below_to_front(part, axis, middle[axis]);
                let (below, above) = part.split_at_mut(below);
                [below, above]
            })
            .collect();
    }

    let mut child_start = start + shown_here;
    let octants: Vec<(usize, usize, &mut [CloudPoint])> = parts
        .into_iter()
        .enumerate()
        .map(|(octant, part)| {
            let part_start = child_start;
            child_start += part.len();
            (octant, part_start, part)
        })
        .filter(|(_, _, part)| !part.is_empty())
        .collect();
    let children = octants
        .into_par_iter()
        .map(|(octant, part_start, part)| {
            let child_path = format!("{octant_path}{octant}");
            sort_into_tiles(
                part,
                part_start,
                bounds.octant(octant),
                child_path,
                sorted_points,
            )
        })
        .collect::<Result<Vec<PointTile>, TilingStopped>>()?;

    Ok(PointTile {
        octant_path,
        points: start..start + shown_here,
        children,
    })
}

fn move_below_to_front(points: &mut [CloudPoint], axis: usize, middle: f32) -> usize {
    let mut below = 0;
    for index in 0..points.len() {
        if points[index].offset[axis] < middle {
            points.swap(below, index);
            below += 1;
        }
    }
    below
}

pub fn tile_point_cloud(
    located: LocatedPointCloud,
    output_dir: &Path,
    compression: PointCompression,
    progress: &TilingProgress<'_>,
) -> io::Result<usize> {
    let LocatedPointCloud {
        cloud, to_earth, ..
    } = located;
    if cloud.points.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the point cloud has no points",
        ));
    }
    let tiled = TiledPointCloud::new(cloud, &progress.part(0.0..0.3))?;
    let tiles_dir = output_dir.join("tiles");
    std::fs::create_dir_all(&tiles_dir)?;
    let tiles = tiled.tiles();
    let written_tiles = progress.part(0.3..1.0).steps(tiles.len());
    let bounds = tiles
        .par_iter()
        .map(|tile| {
            let PlacedTile { bounds, content } = tiled
                .placed(
                    tile,
                    |position| to_earth.apply(position),
                    Aabb::center,
                    compression,
                )
                .map_err(io::Error::other)?;
            std::fs::write(tiles_dir.join(tile.file_name()), content)?;
            written_tiles.finish(1)?;
            Ok(bounds)
        })
        .collect::<io::Result<Vec<Aabb>>>()?;
    let tileset = serde_json::to_string_pretty(&tiled.tileset(bounds, "tiles/", None))?;
    std::fs::write(output_dir.join("tileset.json"), tileset)?;
    Ok(tiles.len())
}
