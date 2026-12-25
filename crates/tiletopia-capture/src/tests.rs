use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{
    CaptureJob, CaptureStats, CaptureWorkers, Ktx2AtlasSide, Placement, UpAxis, tile_capture,
};
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_core::tiling_progress::{TilingProgress, TilingStopped};
use tiletopia_core::{BoundingVolume, Tile, Tileset};

const TWO_WORKERS: CaptureWorkers = CaptureWorkers {
    count: 2,
    ktx2_atlas_side: Ktx2AtlasSide::Texels2048,
};

const IDENTITY: [f64; 16] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
];
const SIDE: usize = 60;
const RED: [u8; 3] = [200, 40, 30];
const BLUE: [u8; 3] = [30, 60, 190];

fn height(x: f64, y: f64) -> f64 {
    (x * 0.35).sin() * 0.8 + (y * 0.27).cos() * 0.6 + (x * y * 0.01).sin() * 0.2
}

// one square sheet of hills that starts at an x offset, with its own texture and its own vertices along the seam
fn write_sheet(directory: &Path, name: &str, first_x: usize, color: [u8; 3]) -> PathBuf {
    std::fs::create_dir_all(directory).unwrap();
    image::RgbImage::from_pixel(256, 256, image::Rgb(color))
        .save(directory.join(format!("{name}.png")))
        .unwrap();
    std::fs::write(
        directory.join(format!("{name}.mtl")),
        format!("newmtl sheet\nKd 0.1 0.1 0.1\nmap_Kd {name}.png\n"),
    )
    .unwrap();
    let mut obj = format!("mtllib {name}.mtl\nusemtl sheet\n");
    for row in 0..=SIDE {
        for column in 0..=SIDE {
            let (x, y) = ((first_x + column) as f64 * 0.5, row as f64 * 0.5);
            writeln!(obj, "v {x} {y} {}", height(x, y)).unwrap();
            let (u, v) = (column as f64 / SIDE as f64, row as f64 / SIDE as f64);
            writeln!(obj, "vt {u} {v}").unwrap();
        }
    }
    let stride = SIDE + 1;
    for row in 0..SIDE {
        for column in 0..SIDE {
            let near = row * stride + column + 1;
            let far = near + stride;
            writeln!(
                obj,
                "f {near}/{near} {0}/{0} {1}/{1} {far}/{far}",
                near + 1,
                far + 1
            )
            .unwrap();
        }
    }
    let path = directory.join(format!("{name}.obj"));
    std::fs::write(&path, obj).unwrap();
    path
}

fn tile(
    directory: &Path,
    model_files: &[PathBuf],
    mesh_compression: MeshCompression,
) -> (Tileset, CaptureStats) {
    tile_with_textures(
        directory,
        model_files,
        mesh_compression,
        TextureCompression::None,
    )
}

fn tile_with_textures(
    directory: &Path,
    model_files: &[PathBuf],
    mesh_compression: MeshCompression,
    texture_compression: TextureCompression,
) -> (Tileset, CaptureStats) {
    let scratch_dir = directory.join("scratch");
    let _ = std::fs::remove_dir_all(&scratch_dir);
    std::fs::create_dir_all(&scratch_dir).unwrap();
    let job = CaptureJob {
        model_files,
        obj_up_axis: UpAxis::Z,
        output_dir: directory,
        scratch_dir: &scratch_dir,
        mesh_compression,
        texture_compression,
        refuses_untextured: false,
        workers: TWO_WORKERS,
        place: &|_| {
            Ok(Placement {
                root_transform: IDENTITY,
                place_vertices: None,
            })
        },
    };
    let stats = tile_capture(&job, &TilingProgress::unreported()).unwrap();
    assert_eq!(
        std::fs::read_dir(&scratch_dir).unwrap().count(),
        0,
        "the scratch files are gone"
    );
    let tileset =
        serde_json::from_slice(&std::fs::read(directory.join("tileset.json")).unwrap()).unwrap();
    (tileset, stats)
}

struct ReadTile {
    positions: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
    texcoords: Vec<[f32; 2]>,
    image: image::RgbImage,
}

fn read_tile(directory: &Path, tile: &Tile) -> ReadTile {
    let path = directory.join(&tile.content.as_ref().unwrap().uri);
    let (document, buffers, _) = gltf::import(path).unwrap();
    let node = document.nodes().next().unwrap();
    let json = std::fs::read(directory.join(&tile.content.as_ref().unwrap().uri)).unwrap();
    let glb = gltf::binary::Glb::from_slice(&json).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&glb.json).unwrap();
    // gltf reads the translation as f32
    let translation: Vec<f64> = json["nodes"][0]["translation"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_f64().unwrap())
        .collect();
    let primitive = node.mesh().unwrap().primitives().next().unwrap();
    let reader = primitive.reader(|buffer| Some(&buffers[buffer.index()]));
    let positions = reader
        .read_positions()
        .unwrap()
        .map(|position| {
            let [x, y, z]: [f64; 3] =
                std::array::from_fn(|axis| translation[axis] + f64::from(position[axis]));
            [x, -z, y]
        })
        .collect();
    let indices: Vec<u32> = reader.read_indices().unwrap().into_u32().collect();
    let texture = primitive
        .material()
        .pbr_metallic_roughness()
        .base_color_texture()
        .unwrap()
        .texture();
    let gltf::image::Source::View { view, .. } = texture.source().source() else {
        panic!("the atlas is inside the tile");
    };
    let encoded = &buffers[0][view.offset()..view.offset() + view.length()];
    ReadTile {
        positions,
        triangles: indices.as_chunks::<3>().0.to_vec(),
        texcoords: reader.read_tex_coords(0).unwrap().into_f32().collect(),
        image: image::load_from_memory(encoded).unwrap().into_rgb8(),
    }
}

fn exact(position: [f64; 3]) -> [u64; 3] {
    position.map(|value| (value + 0.0).to_bits())
}

fn source_vertices(directory: &Path, tile: &Tile) -> HashSet<[u64; 3]> {
    if tile.children.is_empty() {
        let positions = read_tile(directory, tile).positions;
        return positions.into_iter().map(exact).collect();
    }
    tile.children
        .iter()
        .flat_map(|child| source_vertices(directory, child))
        .collect()
}

#[test]
fn the_number_of_workers_does_not_change_a_tile() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let sheets = [
        write_sheet(&directory.join("west"), "west", 0, RED),
        write_sheet(&directory.join("east"), "east", SIDE, BLUE),
    ];
    let pattern = image::RgbImage::from_fn(768, 768, |x, y| {
        image::Rgb([x as u8, y as u8, (x * y / 64) as u8])
    });
    for name in ["west", "east"] {
        let texture = directory.join(name).join(format!("{name}.png"));
        pattern.save(texture).unwrap();
    }
    let files_with = |count: usize,
                      texture_compression: TextureCompression,
                      ktx2_atlas_side: Ktx2AtlasSide|
     -> BTreeMap<String, Vec<u8>> {
        let output_dir = directory.join(format!(
            "{texture_compression:?}-{ktx2_atlas_side:?}-{count}"
        ));
        let scratch_dir = output_dir.join("scratch");
        std::fs::create_dir_all(&scratch_dir).unwrap();
        let job = CaptureJob {
            model_files: &sheets,
            obj_up_axis: UpAxis::Z,
            output_dir: &output_dir,
            scratch_dir: &scratch_dir,
            mesh_compression: MeshCompression::None,
            texture_compression,
            refuses_untextured: false,
            workers: CaptureWorkers {
                count,
                ktx2_atlas_side,
            },
            place: &|_| {
                Ok(Placement {
                    root_transform: IDENTITY,
                    place_vertices: None,
                })
            },
        };
        tile_capture(&job, &TilingProgress::unreported()).unwrap();
        std::fs::read_dir(output_dir.join("tiles"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain([output_dir.join("tileset.json")])
            .map(|path| {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                (name, std::fs::read(path).unwrap())
            })
            .collect()
    };
    for (compression, side) in [
        (TextureCompression::None, Ktx2AtlasSide::Texels2048),
        (TextureCompression::Ktx2, Ktx2AtlasSide::Texels1024),
        (TextureCompression::Ktx2, Ktx2AtlasSide::Texels2048),
    ] {
        let with_one = files_with(1, compression, side);
        assert!(with_one.len() > 4, "{:?}", with_one.keys());
        assert!(with_one == files_with(8, compression, side));
    }
}

#[test]
fn workers_fit_the_memory_they_are_counted_for() {
    for compression in [TextureCompression::None, TextureCompression::Ktx2] {
        let large = |count| CaptureWorkers {
            count,
            ktx2_atlas_side: Ktx2AtlasSide::Texels2048,
        };
        for count in [1, 2, 48] {
            let bytes = large(count).bytes_held(compression);
            assert_eq!(CaptureWorkers::that_fit(bytes, compression), large(count));
            let bytes = large(count + 1).bytes_held(compression) - 1;
            assert_eq!(CaptureWorkers::that_fit(bytes, compression), large(count));
        }
        assert_eq!(CaptureWorkers::that_fit(0, compression).count, 1);
    }
}

#[test]
fn ktx2_atlases_are_1024_wide_where_no_worker_fits_a_2048_one() {
    let one_large = CaptureWorkers {
        count: 1,
        ktx2_atlas_side: Ktx2AtlasSide::Texels2048,
    };
    let bytes = one_large.bytes_held(TextureCompression::Ktx2) - 1;
    let fitting = CaptureWorkers::that_fit(bytes, TextureCompression::Ktx2);
    assert_eq!(fitting.ktx2_atlas_side, Ktx2AtlasSide::Texels1024);
    assert!(fitting.bytes_held(TextureCompression::Ktx2) <= bytes);
}

#[test]
fn coarse_tiles_have_every_vertex_of_the_borders_between_them() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let sheets = [
        write_sheet(&directory.join("west"), "west", 0, RED),
        write_sheet(&directory.join("east"), "east", SIDE, BLUE),
    ];
    let (tileset, stats) = tile(directory, &sheets, MeshCompression::None);
    assert_eq!(stats.source_triangles, (2 * 2 * SIDE * SIDE) as u64);
    assert_eq!(stats.leaf_triangles, stats.source_triangles);
    assert_eq!(stats.texture_count, 2);
    assert!(tileset.root.children.len() >= 2);

    for child in &tileset.root.children {
        assert!(child.geometric_error < tileset.root.geometric_error);
    }
    let children = &tileset.root.children;
    assert!(children.iter().any(|child| !child.children.is_empty()));
    let all_vertices: Vec<HashSet<[u64; 3]>> = children
        .iter()
        .map(|child| source_vertices(directory, child))
        .collect();
    let mut border_count = 0;
    for (index, child) in children.iter().enumerate() {
        let drawn: HashSet<[u64; 3]> = read_tile(directory, child)
            .positions
            .into_iter()
            .map(exact)
            .collect();
        for (other_index, other) in all_vertices.iter().enumerate() {
            if other_index == index {
                continue;
            }
            for vertex in all_vertices[index].intersection(other) {
                border_count += 1;
                assert!(drawn.contains(vertex));
            }
        }
    }
    assert!(border_count >= 2 * SIDE, "{border_count}");
}

#[test]
fn the_coarsest_tile_has_fewer_triangles_an_honest_error_and_the_source_colors() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let sheets = [
        write_sheet(&directory.join("west"), "west", 0, RED),
        write_sheet(&directory.join("east"), "east", SIDE, BLUE),
    ];
    let (tileset, stats) = tile(directory, &sheets, MeshCompression::None);
    let root = read_tile(directory, &tileset.root);
    assert!((root.triangles.len() as u64) < stats.source_triangles / 3);

    // the surface is a height field, so the vertical gap at a source vertex bounds the distance from above
    let mut cells: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (index, triangle) in root.triangles.iter().enumerate() {
        let corners = triangle.map(|corner| root.positions[corner as usize]);
        let range = |axis: usize| {
            let values = corners.map(|corner| corner[axis]);
            let low = values.iter().copied().fold(f64::INFINITY, f64::min).floor() as i64;
            low..=values
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max)
                .floor() as i64
        };
        for x in range(0) {
            for y in range(1) {
                cells.entry((x, y)).or_default().push(index);
            }
        }
    }
    let mut largest_gap = 0.0f64;
    for row in (1..SIDE).step_by(3) {
        for column in (1..2 * SIDE).step_by(3) {
            let (x, y) = (column as f64 * 0.5, row as f64 * 0.5);
            let covering = cells[&(x.floor() as i64, y.floor() as i64)]
                .iter()
                .find_map(|&index| {
                    let corners = root.triangles[index].map(|c| root.positions[c as usize]);
                    let [a, b, c] = corners;
                    let area = |p: [f64; 3], q: [f64; 3], r: [f64; 2]| {
                        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
                    };
                    let whole = area(a, b, [c[0], c[1]]);
                    let weights = [area(b, c, [x, y]), area(c, a, [x, y]), area(a, b, [x, y])]
                        .map(|part| part / whole);
                    weights
                        .iter()
                        .all(|&weight| weight >= -1e-9)
                        .then_some((index, weights))
                });
            let (index, weights) = covering.expect("the coarse sheet has no hole");
            let triangle = root.triangles[index];
            let drawn: f64 = (0..3)
                .map(|corner| root.positions[triangle[corner] as usize][2] * weights[corner])
                .sum();
            largest_gap = largest_gap.max((drawn - height(x, y)).abs());

            let texcoord: [f64; 2] = std::array::from_fn(|axis| {
                (0..3)
                    .map(|corner| {
                        f64::from(root.texcoords[triangle[corner] as usize][axis]) * weights[corner]
                    })
                    .sum()
            });
            let texel = root.image.get_pixel(
                (texcoord[0] * f64::from(root.image.width())) as u32,
                (texcoord[1] * f64::from(root.image.height())) as u32,
            );
            let is_near_the_seam = column.abs_diff(SIDE) < 4;
            let expected = if column < SIDE { RED } else { BLUE };
            if !is_near_the_seam {
                for channel in 0..3 {
                    assert!(
                        texel[channel].abs_diff(expected[channel]) < 12,
                        "{texel:?} at {x}, {y} instead of {expected:?}"
                    );
                }
            }
        }
    }
    assert!(largest_gap > 0.0);
    assert!(
        largest_gap < tileset.root.geometric_error * 1.5,
        "the surface is off by {largest_gap}, and the tile states {}",
        tileset.root.geometric_error
    );
    let BoundingVolume::Box { r#box } = tileset.root.bounding_volume else {
        panic!("a box");
    };
    for position in &root.positions {
        for axis in 0..3 {
            assert!((position[axis] - r#box[axis]).abs() <= r#box[3 + 4 * axis] + 1e-9);
        }
    }
}

fn first_leaf(tile: &Tile) -> &Tile {
    tile.children.first().map_or(tile, first_leaf)
}

#[test]
fn a_glb_keeps_its_place_triangles_and_embedded_texture() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let sheet = write_sheet(directory, "sheet", 0, RED);
    let (from_obj, _) = tile(directory, &[sheet], MeshCompression::None);
    let source_tile = first_leaf(&from_obj.root);
    let source = read_tile(directory, source_tile);

    let glb_directory = directory.join("glb");
    std::fs::create_dir_all(&glb_directory).unwrap();
    let glb = glb_directory.join("leaf.glb");
    std::fs::copy(
        directory.join(&source_tile.content.as_ref().unwrap().uri),
        &glb,
    )
    .unwrap();
    let (from_glb, stats) = tile(&glb_directory, &[glb], MeshCompression::None);
    let tiled = read_tile(&glb_directory, &from_glb.root);

    assert_eq!(stats.leaf_triangles, source.triangles.len() as u64);
    assert_eq!(stats.texture_count, 1);
    let centres_in_centimetres = |tile: &ReadTile| -> HashSet<[i64; 3]> {
        tile.triangles
            .iter()
            .map(|triangle| {
                let corners = triangle.map(|corner| tile.positions[corner as usize]);
                std::array::from_fn(|axis| {
                    let sum: f64 = corners.iter().map(|corner| corner[axis]).sum();
                    (sum / 3.0 * 100.0).round() as i64
                })
            })
            .collect()
    };
    let (expected, found) = (
        centres_in_centimetres(&source),
        centres_in_centimetres(&tiled),
    );
    assert!(expected.intersection(&found).count() * 10 > expected.len() * 9);
    let texel = tiled
        .image
        .get_pixel(tiled.image.width() / 2, tiled.image.height() / 2);
    assert!((0..3).all(|channel| texel[channel].abs_diff(RED[channel]) < 12));
}

#[test]
fn an_untextured_model_gets_its_color_and_normals_and_is_lit() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let sheet = write_sheet(directory, "sheet", 0, RED);
    std::fs::write(
        directory.join("sheet.mtl"),
        "newmtl sheet\nKd 0.25 0.5 0.75\n",
    )
    .unwrap();
    let (tileset, stats) = tile(directory, &[sheet], MeshCompression::None);
    assert_eq!(stats.texture_count, 0);
    assert!(!tileset.root.children.is_empty());
    let path = directory.join(&tileset.root.content.as_ref().unwrap().uri);
    let (document, buffers, images) = gltf::import(path).unwrap();
    assert!(images.is_empty());
    let mesh = document.meshes().next().unwrap();
    let primitive = mesh.primitives().next().unwrap();
    let color = primitive
        .material()
        .pbr_metallic_roughness()
        .base_color_factor();
    assert_eq!(color, [0.25, 0.5, 0.75, 1.0]);
    let reader = primitive.reader(|buffer| Some(&buffers[buffer.index()]));
    let upward = reader
        .read_normals()
        .unwrap()
        .filter(|normal| normal[1] > 0.5);
    assert_eq!(upward.count(), reader.read_positions().unwrap().count());
    assert_eq!(document.extensions_used().count(), 0);
}

#[test]
fn a_face_that_names_a_missing_vertex_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("broken.obj");
    std::fs::write(&path, "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 4\n").unwrap();
    let job = CaptureJob {
        model_files: &[path],
        obj_up_axis: UpAxis::Z,
        output_dir: directory.path(),
        scratch_dir: directory.path(),
        mesh_compression: MeshCompression::None,
        texture_compression: TextureCompression::None,
        refuses_untextured: false,
        workers: TWO_WORKERS,
        place: &|_| unreachable!(),
    };
    let error = tile_capture(&job, &TilingProgress::unreported())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("broken.obj") && error.contains("vertex 4"),
        "{error}"
    );
}

#[test]
fn progress_climbs_to_the_end_and_a_stop_ends_the_tiling_at_once() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let sheet = write_sheet(directory, "sheet", 0, RED);
    let scratch_dir = directory.join("scratch");
    std::fs::create_dir_all(&scratch_dir).unwrap();
    let job = CaptureJob {
        model_files: &[sheet],
        obj_up_axis: UpAxis::Z,
        output_dir: directory,
        scratch_dir: &scratch_dir,
        mesh_compression: MeshCompression::None,
        texture_compression: TextureCompression::None,
        refuses_untextured: false,
        workers: TWO_WORKERS,
        place: &|_| {
            Ok(Placement {
                root_transform: IDENTITY,
                place_vertices: None,
            })
        },
    };
    let reported = Mutex::new(Vec::new());
    let report = |fraction: f64| {
        reported.lock().unwrap().push(fraction);
        Ok(())
    };
    tile_capture(&job, &TilingProgress::new(&report)).unwrap();
    let mut reported = reported.into_inner().unwrap();
    let last = reported.last().copied().unwrap();
    assert!((last - 1.0).abs() < 1e-9, "{last}");
    reported.dedup();
    assert!(reported.len() >= 5, "{reported:?}");

    let reports_after_stop = AtomicUsize::new(0);
    let stop_half_way = |fraction: f64| {
        if fraction < 0.3 {
            return Ok(());
        }
        reports_after_stop.fetch_add(1, Ordering::Relaxed);
        Err(TilingStopped)
    };
    assert!(tile_capture(&job, &TilingProgress::new(&stop_half_way)).is_err());
    // two workers can each finish the tile they are in
    assert!(reports_after_stop.into_inner() <= 4);
}

#[test]
fn a_texture_repeated_a_hundred_thousand_times_is_tiled_with_its_own_colour() {
    let directory = tempfile::tempdir().unwrap();
    image::RgbImage::from_pixel(256, 256, image::Rgb(RED))
        .save(directory.path().join("floor.png"))
        .unwrap();
    std::fs::write(
        directory.path().join("floor.mtl"),
        "newmtl floor\nmap_Kd floor.png\n",
    )
    .unwrap();
    let model = directory.path().join("floor.obj");
    std::fs::write(
        &model,
        "mtllib floor.mtl\nusemtl floor\nv 0 0 0\nv 10 0 0\nv 0 10 0\nvt 0 0\nvt 100000 0\nvt 0 100000\nf 1/1 2/2 3/3\n",
    )
    .unwrap();

    let (tileset, _) = tile(directory.path(), &[model], MeshCompression::None);

    let image = read_tile(directory.path(), &tileset.root).image;
    let painted = image.get_pixel(image.width() / 4, image.height() * 3 / 4);
    for channel in 0..3 {
        assert!(painted[channel].abs_diff(RED[channel]) < 12, "{painted:?}");
    }
}
