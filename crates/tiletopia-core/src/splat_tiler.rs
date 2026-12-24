use crate::bounding_volume::{Aabb, geometric_error_for};
use crate::glb_writer::{self, COMPONENT_FLOAT, COMPONENT_UNSIGNED_BYTE};
use crate::splat_merge::merge_splats;
use crate::splat_record::{
    PackedSplat, SPZ_HEADER_BYTES, SPZ_MAGIC, SPZ_POSITION_BYTES, record_bytes, write_spz_columns,
};
use crate::splat_store::{MAXIMUM_DEPTH, SortedSplats, StoredSplats};
use crate::tiling_progress::{TilingProgress, TilingSteps};
use crate::{BoundingVolume, Refine, Tile, TileContent, Tileset, TilesetAsset};
use flate2::Compression;
use flate2::write::GzEncoder;
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::Path;

pub const MAXIMUM_SPLATS_PER_TILE: usize = 32_768;

const HIGHER_DEGREE_COEFFICIENTS_PER_DEGREE: [(u8, usize); 3] = [(1, 3), (2, 5), (3, 7)];

const KHR_GAUSSIAN_SPLATTING: &str = "KHR_gaussian_splatting";
const KHR_GAUSSIAN_SPLATTING_COMPRESSION_SPZ_2: &str = "KHR_gaussian_splatting_compression_spz_2";

// spz 2.0.0 writes version 3, which stores the smallest three quaternion components
const SPZ_VERSION: u32 = 3;
// spz 2.0.0 writes 12 fractional bits, about a quarter millimetre
const MAXIMUM_FRACTIONAL_BITS: u32 = 12;
// spz positions are 24 bit signed fixed point numbers
const LARGEST_FIXED_POINT: f64 = ((1 << 23) - 1) as f64;
// cesiumjs 1.148 drew a capture of 6 million splats with up to 27 times fewer at this error, and as near a supersampled image
const HALF_DIAGONALS_TO_GEOMETRIC_ERROR: f64 = 1.0 / 8.0;
// KHR_gaussian_splatting cuts the ellipse kernel off at a Mahalanobis distance of 3
const KERNEL_CUTOFF_SIGMAS: f64 = 3.0;

struct WrittenNode {
    tile: Tile,
    extents: Aabb,
    splats: StoredSplats,
}

fn extent_of(splats: &[PackedSplat]) -> Aabb {
    let mut extents = Aabb::empty();
    for splat in splats {
        let center = splat.position.map(f64::from);
        let largest_scale = splat.linear_scale().into_iter().fold(0.0, f64::max);
        let radius = KERNEL_CUTOFF_SIGMAS * largest_scale;
        extents.expand_point(center.map(|coordinate| coordinate - radius));
        extents.expand_point(center.map(|coordinate| coordinate + radius));
    }
    extents
}

pub fn tile_splats(
    capture: &SortedSplats,
    output_dir: &Path,
    root_transform: [f64; 16],
    progress: &TilingProgress<'_>,
) -> io::Result<usize> {
    let tiles_dir = output_dir.join("tiles");
    std::fs::create_dir_all(&tiles_dir)?;

    let bounds = capture.bounds();
    let cell = Cell {
        splats: 0..capture.count(),
        bounds,
        depth: 0,
    };
    let mut root = write_node(
        capture,
        cell,
        &mut String::new(),
        &tiles_dir,
        &progress.steps(capture.count() as usize),
    )?
    .tile;
    root.transform = Some(root_transform);
    let tile_count = count_tiles(&root);

    let tileset = Tileset {
        asset: TilesetAsset {
            version: "1.1".to_string(),
            tileset_version: Some("1.0.0".to_string()),
            generator: Some("tiletopia".to_string()),
        },
        geometric_error: geometric_error_for(&bounds),
        root,
    };
    let mut json = serde_json::to_value(&tileset).map_err(io::Error::other)?;
    let splat_extensions = [
        KHR_GAUSSIAN_SPLATTING,
        KHR_GAUSSIAN_SPLATTING_COMPRESSION_SPZ_2,
    ];
    // cesiumjs 1.147 draws glb content as splats only when the tileset requires both extensions here
    json["extensionsUsed"] = serde_json::json!(["3DTILES_content_gltf"]);
    json["extensions"] = serde_json::json!({
        "3DTILES_content_gltf": {
            "extensionsUsed": splat_extensions,
            "extensionsRequired": splat_extensions,
        }
    });
    let text = serde_json::to_string_pretty(&json).map_err(io::Error::other)?;
    std::fs::write(output_dir.join("tileset.json"), text)?;
    Ok(tile_count)
}

fn count_tiles(tile: &Tile) -> usize {
    usize::from(tile.content.is_some()) + tile.children.iter().map(count_tiles).sum::<usize>()
}

struct Cell {
    splats: Range<u64>,
    bounds: Aabb,
    depth: u32,
}

fn write_node(
    capture: &SortedSplats,
    cell: Cell,
    path: &mut String,
    tiles_dir: &Path,
    tiled_splats: &TilingSteps<'_>,
) -> io::Result<WrittenNode> {
    let name = if path.is_empty() {
        "root".to_string()
    } else {
        path.clone()
    };
    let tile_path = tiles_dir.join(format!("{name}.glb"));
    let splat_count = cell.splats.end - cell.splats.start;
    let is_leaf = splat_count <= MAXIMUM_SPLATS_PER_TILE as u64;
    if !is_leaf && cell.depth == MAXIMUM_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{splat_count} splats sit in one cell {} m across, more than the {MAXIMUM_SPLATS_PER_TILE} a tile holds",
                cell.bounds.max_extent()
            ),
        ));
    }

    let mut children = Vec::new();
    let mut extents = Aabb::empty();
    let (splats, stored) = if is_leaf {
        let stored = StoredSplats::Source(cell.splats);
        (capture.read(&stored)?, stored)
    } else {
        let mut stored_children = Vec::new();
        let octant_bounds = cell.bounds.octants();
        let octant_ranges = capture.octant_ranges(cell.splats, cell.depth)?;
        for (octant, splats) in octant_ranges.into_iter().enumerate() {
            if splats.is_empty() {
                continue;
            }
            let octant_cell = Cell {
                splats,
                bounds: octant_bounds[octant],
                depth: cell.depth + 1,
            };
            path.push(char::from(b'0' + octant as u8));
            let child = write_node(capture, octant_cell, path, tiles_dir, tiled_splats)?;
            path.pop();
            children.push(child.tile);
            extents.expand_point(child.extents.min);
            extents.expand_point(child.extents.max);
            stored_children.push(child.splats);
        }
        let mut finer_splats = Vec::new();
        for stored_child in stored_children {
            finer_splats.extend(capture.take(stored_child)?);
        }
        let merged = merge_splats(&finer_splats, MAXIMUM_SPLATS_PER_TILE);
        let stored = capture.store_merged(&name, &merged)?;
        (merged, stored)
    };

    let content_extents = extent_of(&splats);
    extents.expand_point(content_extents.min);
    extents.expand_point(content_extents.max);
    write_tile(capture.degree(), &splats, &cell.bounds, &tile_path)?;
    tiled_splats.finish(if is_leaf { splats.len() } else { 0 })?;
    Ok(WrittenNode {
        tile: Tile {
            bounding_volume: BoundingVolume::Box {
                r#box: extents.to_3dtiles_box(),
            },
            geometric_error: if is_leaf {
                0.0
            } else {
                HALF_DIAGONALS_TO_GEOMETRIC_ERROR * geometric_error_for(&cell.bounds)
            },
            content: Some(TileContent {
                uri: format!("tiles/{name}.glb"),
            }),
            children,
            refine: Some(Refine::Replace),
            transform: None,
        },
        extents,
        splats: stored,
    })
}

fn fractional_bits_for(largest_offset: f64) -> io::Result<u32> {
    (0..=MAXIMUM_FRACTIONAL_BITS)
        .rev()
        .find(|bits| largest_offset * f64::from(1u32 << bits) <= LARGEST_FIXED_POINT)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "a tile reaches {largest_offset} m from its centre, past the \
                 {LARGEST_FIXED_POINT} m spz positions reach"
                ),
            )
        })
}

fn write_tile(degree: u8, splats: &[PackedSplat], bounds: &Aabb, path: &Path) -> io::Result<()> {
    // positions read from spz sit on this grid, so offsets from a centre on it are exact
    let grid_steps = f64::from(1u32 << MAXIMUM_FRACTIONAL_BITS);
    let center = bounds
        .center()
        .map(|coordinate| (coordinate * grid_steps).round() / grid_steps);
    let offset_of =
        |splat: &PackedSplat| [0, 1, 2].map(|axis| f64::from(splat.position[axis]) - center[axis]);
    let largest_offset = splats
        .iter()
        .flat_map(offset_of)
        .fold(0.0, |largest: f64, offset| largest.max(offset.abs()));
    let fractional_bits = fractional_bits_for(largest_offset)?;
    let fixed_point_scale = f64::from(1u32 << fractional_bits);

    let splat_bytes = SPZ_POSITION_BYTES + record_bytes(degree);
    let mut spz = Vec::with_capacity(SPZ_HEADER_BYTES + splats.len() * splat_bytes);
    spz.extend_from_slice(&SPZ_MAGIC.to_le_bytes());
    spz.extend_from_slice(&SPZ_VERSION.to_le_bytes());
    spz.extend_from_slice(&(splats.len() as u32).to_le_bytes());
    spz.extend_from_slice(&[degree, fractional_bits as u8, 0, 0]);

    let mut stored_bounds = Aabb::empty();
    for splat in splats {
        let stored = offset_of(splat).map(|offset| {
            let fixed = (offset * fixed_point_scale).round() as i32;
            spz.extend_from_slice(&fixed.to_le_bytes()[..3]);
            f64::from(fixed) / fixed_point_scale
        });
        stored_bounds.expand_point(stored);
    }
    write_spz_columns(splats, degree, &mut spz);

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&spz)?;
    drop(spz);
    let mut bin = encoder.finish()?;
    let spz_length = bin.len();
    bin.resize(glb_writer::align4(spz_length), 0);

    let document = splat_document(degree, splats.len(), center, &stored_bounds, spz_length);
    let mut writer = BufWriter::new(std::fs::File::create(path)?);
    glb_writer::write_container(&document, &bin, &mut writer)?;
    writer.flush()
}

fn splat_document(
    spherical_harmonics_degree: u8,
    splat_count: usize,
    center: [f64; 3],
    stored_bounds: &Aabb,
    spz_length: usize,
) -> serde_json::Value {
    let float_accessor = |accessor_type: &str| {
        serde_json::json!({
            "componentType": COMPONENT_FLOAT,
            "count": splat_count,
            "type": accessor_type,
        })
    };
    let mut accessors = vec![
        serde_json::json!({
            "componentType": COMPONENT_FLOAT,
            "count": splat_count,
            "type": "VEC3",
            "min": stored_bounds.min,
            "max": stored_bounds.max,
        }),
        serde_json::json!({
            "componentType": COMPONENT_UNSIGNED_BYTE,
            "normalized": true,
            "count": splat_count,
            "type": "VEC4",
        }),
        float_accessor("VEC3"),
        float_accessor("VEC4"),
    ];
    let mut attributes = serde_json::json!({
        "POSITION": 0,
        "COLOR_0": 1,
        "KHR_gaussian_splatting:SCALE": 2,
        "KHR_gaussian_splatting:ROTATION": 3,
    });
    for (degree, coefficients) in HIGHER_DEGREE_COEFFICIENTS_PER_DEGREE {
        if degree > spherical_harmonics_degree {
            break;
        }
        for coefficient in 0..coefficients {
            attributes[format!("KHR_gaussian_splatting:SH_DEGREE_{degree}_COEF_{coefficient}")] =
                serde_json::json!(accessors.len());
            accessors.push(float_accessor("VEC3"));
        }
    }

    // 3d tiles turns y up gltf content to z up
    let matrix = [
        1.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, 0.0, 0.0, 1.0, 0.0, 0.0, center[0], center[2],
        -center[1], 1.0,
    ];
    let splat_extensions = [
        KHR_GAUSSIAN_SPLATTING,
        KHR_GAUSSIAN_SPLATTING_COMPRESSION_SPZ_2,
    ];
    serde_json::json!({
        "asset": { "version": "2.0", "generator": "tiletopia" },
        "extensionsUsed": splat_extensions,
        "extensionsRequired": splat_extensions,
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "mesh": 0, "matrix": matrix }],
        "meshes": [{
            "primitives": [{
                "mode": 0,
                "attributes": attributes,
                "extensions": {
                    KHR_GAUSSIAN_SPLATTING: {
                        "kernel": "ellipse",
                        "colorSpace": "srgb_rec709_display",
                        "extensions": {
                            KHR_GAUSSIAN_SPLATTING_COMPRESSION_SPZ_2: { "bufferView": 0 }
                        }
                    }
                }
            }]
        }],
        "accessors": accessors,
        "bufferViews": [{ "buffer": 0, "byteLength": spz_length }],
        "buffers": [{ "byteLength": glb_writer::align4(spz_length) }],
    })
}
