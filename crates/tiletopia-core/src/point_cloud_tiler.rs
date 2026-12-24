use crate::bounding_volume::{Aabb, geometric_error_for};
use crate::crs::{PointCloudRoute, ReprojError};
use crate::tiling_progress::{TilingProgress, TilingSteps, TilingStopped};
use crate::{BoundingVolume, Refine, Tile, TileContent, Tileset, TilesetAsset};
use rayon::prelude::*;
use std::collections::TryReserveError;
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
            "" => "root.pnts".to_string(),
            path => format!("{path}.pnts"),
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
    ) -> Result<PlacedTile, E> {
        let points = self.points_of(tile);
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
            content: self.content(points, &positions, origin_of(&bounds)),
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

    fn content(&self, points: &[CloudPoint], positions: &[[f64; 3]], origin: [f64; 3]) -> Vec<u8> {
        let mut feature_table = serde_json::json!({
            "POINTS_LENGTH": points.len(),
            "RTC_CENTER": origin,
            "POSITION": { "byteOffset": 0 },
        });
        let mut features: Vec<u8> = positions
            .iter()
            .flat_map(|position| {
                std::array::from_fn::<f32, 3, _>(|axis| (position[axis] - origin[axis]) as f32)
            })
            .flat_map(f32::to_le_bytes)
            .collect();
        if self.has_color {
            feature_table["RGB"] = serde_json::json!({ "byteOffset": features.len() });
            features.extend(points.iter().flat_map(|point| point.color));
        }

        let mut attributes: Vec<u8> = points
            .iter()
            .flat_map(|point| point.intensity.to_le_bytes())
            .collect();
        let batch_table = serde_json::json!({
            "Intensity": { "byteOffset": 0, "componentType": "UNSIGNED_SHORT", "type": "SCALAR" },
            "Classification": {
                "byteOffset": attributes.len(),
                "componentType": "UNSIGNED_BYTE",
                "type": "SCALAR",
            },
        });
        attributes.extend(points.iter().map(|point| point.classification));

        pnts([
            padded_to_8(
                feature_table.to_string().into_bytes(),
                b' ',
                PNTS_HEADER_BYTES,
            ),
            padded_to_8(features, 0, 0),
            padded_to_8(batch_table.to_string().into_bytes(), b' ', 0),
            padded_to_8(attributes, 0, 0),
        ])
    }
}

pub struct PlacedTile {
    pub bounds: Aabb,
    pub content: Vec<u8>,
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
            true => 0.0,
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

const PNTS_HEADER_BYTES: usize = 28;

fn padded_to_8(mut section: Vec<u8>, padding: u8, bytes_before: usize) -> Vec<u8> {
    let end = (bytes_before + section.len()).next_multiple_of(8);
    section.resize(end - bytes_before, padding);
    section
}

fn pnts(sections: [Vec<u8>; 4]) -> Vec<u8> {
    const VERSION: u32 = 1;
    let length = PNTS_HEADER_BYTES + sections.iter().map(Vec::len).sum::<usize>();
    let mut tile = Vec::with_capacity(length);
    tile.extend(b"pnts");
    tile.extend(VERSION.to_le_bytes());
    tile.extend((length as u32).to_le_bytes());
    for section in &sections {
        tile.extend((section.len() as u32).to_le_bytes());
    }
    for section in &sections {
        tile.extend(section);
    }
    tile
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
    progress: &TilingProgress<'_>,
) -> io::Result<usize> {
    let LocatedPointCloud { cloud, to_earth } = located;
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
                .placed(tile, |position| to_earth.apply(position), Aabb::center)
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
