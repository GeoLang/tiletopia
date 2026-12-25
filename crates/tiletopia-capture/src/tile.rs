use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use image::RgbImage;
use rustc_hash::{FxHashMap, FxHashSet};
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_core::compression::reorder_vertices_for_meshopt;
use tiletopia_core::glb_writer::{self, GlbMesh, GlbStyle, MeshCompression, TextureData};
use tiletopia_core::mesh_tiler::{EncoderThreads, TextureCompression, ktx2_from_image};
use tiletopia_core::{BoundingVolume, Refine, Tile, TileContent};

use crate::atlas::{self, ChartLayout, PlacedChart};
use crate::jpeg;
use crate::nearest::{Point, TriangleTree, cross, subtract, weighted};
use crate::simplify::simplified;
use crate::textures::{Material, TextureRegion, TextureStore, fill_rect};
use crate::triangles::{GridPoint, Triangle, TriangleSet, cross_product, grid_area};
use crate::{CaptureError, Ktx2AtlasSide};

pub struct AtlasLimits {
    pub most_leaf_side: u32,
    pub most_parent_side: u32,
    pub most_leaf_texels: f64,
    pub most_leaf_triangles: u64,
    pub most_parent_triangles: usize,
}

impl AtlasLimits {
    pub fn of(texture_compression: TextureCompression, ktx2_atlas_side: Ktx2AtlasSide) -> Self {
        match (texture_compression, ktx2_atlas_side) {
            (TextureCompression::None, _) => Self {
                most_leaf_side: 4096,
                most_parent_side: 2048,
                most_leaf_texels: 2_500_000.0,
                most_leaf_triangles: if cfg!(test) { 2_000 } else { 50_000 },
                most_parent_triangles: 60_000,
            },
            (TextureCompression::Ktx2, Ktx2AtlasSide::Texels2048) => Self {
                most_leaf_side: 2048,
                most_parent_side: 2048,
                most_leaf_texels: 2_000_000.0,
                most_leaf_triangles: if cfg!(test) { 2_000 } else { 50_000 },
                most_parent_triangles: 60_000,
            },
            (TextureCompression::Ktx2, Ktx2AtlasSide::Texels1024) => Self {
                most_leaf_side: 1024,
                most_parent_side: 1024,
                most_leaf_texels: 500_000.0,
                // a loose triangle takes 5 by 5 texels with its gutter, and 41,616 of those fit
                most_leaf_triangles: 25_000,
                most_parent_triangles: 30_000,
            },
        }
    }
}

const ATLAS_JPEG_QUALITY: i32 = 85;
const SOLID_COLOR_SIDE: u32 = 4;
const SAMPLES_PER_LEAF: usize = 8192;
const MOST_SAMPLES: usize = 32_768;
// one six metre lamp post among 32,768 samples makes a 150 metre block of a city load four times too early
const SURFACE_SHARE_WITHIN_ERROR: f64 = 0.999;
// CesiumJS's default maximumScreenSpaceError: at this ratio a tile is replaced once its texels are wider than a pixel
const TEXELS_PER_GEOMETRIC_ERROR: f32 = 16.0;

pub struct TileWriter {
    pub tiles_dir: PathBuf,
    pub materials: Vec<Material>,
    // set when no tile needs an atlas
    pub only_color: Option<[f32; 3]>,
    pub textures: TextureStore,
    pub grid_origin: [f64; 3],
    pub grid_step: f64,
    pub mesh_compression: MeshCompression,
    pub texture_compression: TextureCompression,
    pub atlas_limits: AtlasLimits,
    pub workers: usize,
    pub tiles_in_work: AtomicUsize,
}

pub struct Border<'a> {
    pub vertices: FxHashSet<GridPoint>,
    pub outer: Option<&'a Border<'a>>,
}

impl Border<'_> {
    fn has(&self, vertex: &GridPoint) -> bool {
        self.vertices.contains(vertex) || self.outer.is_some_and(|outer| outer.has(vertex))
    }
}

struct TileInWork<'a>(&'a AtomicUsize);

impl<'a> TileInWork<'a> {
    fn new(tiles_in_work: &'a AtomicUsize) -> Self {
        tiles_in_work.fetch_add(1, Ordering::Relaxed);
        Self(tiles_in_work)
    }
}

impl Drop for TileInWork<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct TileMesh {
    positions: Vec<GridPoint>,
    texcoords: Vec<[f32; 2]>,
    triangles: Vec<[u32; 3]>,
    atlas_jpeg: Option<Vec<u8>>,
    texel_size: f32,
    finest_source_texel_size: f32,
}

pub struct WrittenTile {
    pub tile: Tile,
    pub geometric_error: f64,
    pub low: GridPoint,
    pub high: GridPoint,
    pub triangle_count: u64,
    mesh: TileMesh,
    surface_samples: Vec<GridPoint>,
}

struct Island {
    material: u32,
    triangles: Vec<u32>,
    texel_low: [f64; 2],
    texel_high: [f64; 2],
}

struct IslandSource {
    left: i64,
    top: i64,
    width: u32,
    height: u32,
}

fn region_side(low: i64, high: i64) -> u32 {
    // texture coordinates past a billion texels come from damaged files
    const MOST_REGION_SIDE: i64 = 1 << 30;
    high.saturating_sub(low).clamp(1, MOST_REGION_SIDE) as u32
}

fn grid_bounds(positions: &[GridPoint]) -> [GridPoint; 2] {
    let mut low = [i32::MAX; 3];
    let mut high = [i32::MIN; 3];
    for position in positions {
        for axis in 0..3 {
            low[axis] = low[axis].min(position[axis]);
            high[axis] = high[axis].max(position[axis]);
        }
    }
    [low, high]
}

fn sample_surface(triangles: &[Triangle]) -> Vec<GridPoint> {
    let mut area_before = Vec::with_capacity(triangles.len());
    let mut total = 0.0;
    for triangle in triangles {
        area_before.push(total);
        total += grid_area(triangle.positions);
    }
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    (0..SAMPLES_PER_LEAF)
        .map(|sample| {
            let at = total * (sample as f64 + random()) / SAMPLES_PER_LEAF as f64;
            let index = area_before.partition_point(|&before| before <= at) - 1;
            let [a, b, c] = triangles[index]
                .positions
                .map(|corner| corner.map(f64::from));
            let (mut second, mut third) = (random(), random());
            if second + third > 1.0 {
                (second, third) = (1.0 - second, 1.0 - third);
            }
            std::array::from_fn(|axis| {
                let along = second * (b[axis] - a[axis]) + third * (c[axis] - a[axis]);
                (a[axis] + along).round() as i32
            })
        })
        .collect()
}

fn smooth_normals(positions: &[GridPoint], triangles: &[[u32; 3]]) -> Vec<[f32; 3]> {
    let mut sums: FxHashMap<GridPoint, [f64; 3]> = FxHashMap::default();
    for triangle in triangles {
        let corners = triangle.map(|corner| positions[corner as usize]);
        let normal = cross_product(corners);
        for corner in corners {
            let sum = sums.entry(corner).or_default();
            for axis in 0..3 {
                sum[axis] += normal[axis] as f64;
            }
        }
    }
    positions
        .iter()
        .map(|position| {
            let normal = sums.get(position).copied().unwrap_or_default();
            let length = normal.iter().map(|value| value * value).sum::<f64>().sqrt();
            if length > 0.0 {
                normal.map(|value| (value / length) as f32)
            } else {
                [0.0, 0.0, 1.0]
            }
        })
        .collect()
}

// glTF is y up, and the tileset's frame is z up
fn y_up<T: Copy + std::ops::Neg<Output = T>>([x, y, z]: [T; 3]) -> [T; 3] {
    [x, z, -y]
}

impl TileWriter {
    fn threads_for_a_tile(&self) -> usize {
        self.workers / self.tiles_in_work.load(Ordering::Relaxed).max(1)
    }

    pub fn texels(&self, triangle: &Triangle) -> f64 {
        let Some(texture) = self.materials[triangle.material as usize].texture else {
            return 0.0;
        };
        let [width, height] = self.textures.dimensions(texture).map(f64::from);
        let [a, b, c] = triangle
            .texcoords
            .map(|[u, v]| [f64::from(u) * width, f64::from(v) * height]);
        ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() / 2.0
    }

    fn metres(&self, position: GridPoint, origin: GridPoint) -> Point {
        std::array::from_fn(|axis| {
            (f64::from(position[axis] - origin[axis]) * self.grid_step) as f32
        })
    }

    pub fn world_bounds(&self, low: GridPoint, high: GridPoint) -> Aabb {
        let world = |position: GridPoint| {
            std::array::from_fn(|axis| {
                self.grid_origin[axis] + f64::from(position[axis]) * self.grid_step
            })
        };
        Aabb::new(world(low), world(high))
    }

    pub fn write_leaf(&self, set: TriangleSet, path: &str) -> Result<WrittenTile, CaptureError> {
        let _in_work = TileInWork::new(&self.tiles_in_work);
        let mut triangles = Vec::with_capacity(set.count as usize);
        set.for_each(|triangle| {
            triangles.push(*triangle);
            Ok(())
        })?;
        drop(set);
        let surface_samples = sample_surface(&triangles);
        let mesh = if self.only_color.is_none() {
            self.leaf_with_atlas(&triangles)
        } else {
            let mut vertex_of = FxHashMap::default();
            let mut positions = Vec::new();
            let welded = triangles
                .iter()
                .map(|triangle| {
                    triangle.positions.map(|position| {
                        *vertex_of.entry(position).or_insert_with(|| {
                            positions.push(position);
                            positions.len() as u32 - 1
                        })
                    })
                })
                .collect();
            TileMesh {
                positions,
                texcoords: Vec::new(),
                triangles: welded,
                atlas_jpeg: None,
                texel_size: 0.0,
                finest_source_texel_size: 0.0,
            }
        };
        drop(triangles);
        self.write(mesh, 0.0, Vec::new(), surface_samples, path)
    }

    fn islands(&self, triangles: &[Triangle]) -> Vec<Island> {
        let mut node_of: FxHashMap<(u32, [u32; 2]), u32> = FxHashMap::default();
        let corners: Vec<[u32; 3]> = triangles
            .iter()
            .map(|triangle| {
                let is_textured = self.materials[triangle.material as usize].texture.is_some();
                triangle.texcoords.map(|texcoord| {
                    let bits = if is_textured {
                        texcoord.map(|value| (value + 0.0).to_bits())
                    } else {
                        [0; 2]
                    };
                    let next = node_of.len() as u32;
                    *node_of.entry((triangle.material, bits)).or_insert(next)
                })
            })
            .collect();
        atlas::groups_by_shared_corner(&corners, node_of.len())
            .into_iter()
            .map(|members| {
                let material = triangles[members[0] as usize].material;
                let mut texel_low = [f64::INFINITY; 2];
                let mut texel_high = [f64::NEG_INFINITY; 2];
                if let Some(texture) = self.materials[material as usize].texture {
                    let size = self.textures.dimensions(texture);
                    for &member in &members {
                        for texcoord in triangles[member as usize].texcoords {
                            for axis in 0..2 {
                                let texel = f64::from(texcoord[axis]) * f64::from(size[axis]);
                                texel_low[axis] = texel_low[axis].min(texel);
                                texel_high[axis] = texel_high[axis].max(texel);
                            }
                        }
                    }
                }
                Island {
                    material,
                    triangles: members,
                    texel_low,
                    texel_high,
                }
            })
            .collect()
    }

    fn leaf_with_atlas(&self, triangles: &[Triangle]) -> TileMesh {
        let islands = self.islands(triangles);
        let mut scale = 1.0f64;
        let (sources, sizes, packing) = loop {
            let margin = (f64::from(atlas::GUTTER_TEXELS) / scale).ceil();
            let sources: Vec<Option<IslandSource>> = islands
                .iter()
                .map(|island| {
                    self.materials[island.material as usize].texture?;
                    let [left, top] = island.texel_low.map(|low| (low.floor() - margin) as i64);
                    let [right, bottom] =
                        island.texel_high.map(|high| (high.ceil() + margin) as i64);
                    Some(IslandSource {
                        left,
                        top,
                        width: region_side(left, right),
                        height: region_side(top, bottom),
                    })
                })
                .collect();
            let sizes: Vec<[u32; 2]> = sources
                .iter()
                .map(|source| match source {
                    Some(source) => [source.width, source.height]
                        .map(|side| ((f64::from(side) * scale).ceil() as u32).clamp(1, side)),
                    None => [SOLID_COLOR_SIDE; 2],
                })
                .collect();
            if let Some(packing) = atlas::pack(&sizes, self.atlas_limits.most_leaf_side) {
                break (sources, sizes, packing);
            }
            scale *= 0.9;
        };

        let mut image = RgbImage::new(packing.width, packing.height);
        let mut is_filled = vec![false; (packing.width * packing.height) as usize];
        let mut positions = Vec::new();
        let mut texcoords = Vec::new();
        let mut placed_triangles = Vec::with_capacity(triangles.len());
        let mut world_area = 0.0;
        let mut texel_area = 0.0;
        for (((island, source), &[width, height]), &[left, top]) in islands
            .iter()
            .zip(&sources)
            .zip(&sizes)
            .zip(&packing.corners)
        {
            let rect = [left, top, width, height];
            let material = &self.materials[island.material as usize];
            let texture = material.texture.zip(source.as_ref());
            match texture {
                Some((texture, source)) => {
                    let size = self.textures.dimensions(texture);
                    let repeats = (0..2).any(|axis| {
                        island.texel_low[axis] < -0.5
                            || island.texel_high[axis] > f64::from(size[axis]) + 0.5
                    });
                    self.textures.paint(
                        TextureRegion {
                            texture,
                            left: source.left,
                            top: source.top,
                            width: source.width,
                            height: source.height,
                            repeats,
                        },
                        material.tint.as_deref(),
                        &mut image,
                        rect,
                    );
                }
                None => fill_rect(&mut image, rect, material.color),
            }

            let to_atlas = |texcoord: [f32; 2]| -> [f64; 2] {
                let Some((texture, source)) = texture else {
                    return [left, top].map(|corner| f64::from(corner + SOLID_COLOR_SIDE / 2));
                };
                let size = self.textures.dimensions(texture);
                let along = |axis: usize, low: i64, span: u32, corner: u32, side: u32| {
                    let texel = f64::from(texcoord[axis]) * f64::from(size[axis]) - low as f64;
                    f64::from(corner) + texel * f64::from(side) / f64::from(span)
                };
                [
                    along(0, source.left, source.width, left, width),
                    along(1, source.top, source.height, top, height),
                ]
            };
            let mut vertex_of = FxHashMap::default();
            let mut has_texel = false;
            for &index in &island.triangles {
                let triangle = &triangles[index as usize];
                let mut corners = [0; 3];
                let mut flat = [[0.0; 2]; 3];
                for corner in 0..3 {
                    let position = triangle.positions[corner];
                    let texcoord = triangle.texcoords[corner];
                    flat[corner] = to_atlas(texcoord);
                    let key = match texture {
                        Some(_) => (position, texcoord.map(|value| (value + 0.0).to_bits())),
                        None => (position, [0; 2]),
                    };
                    corners[corner] = *vertex_of.entry(key).or_insert_with(|| {
                        positions.push(position);
                        texcoords.push([
                            (flat[corner][0] / f64::from(packing.width)) as f32,
                            (flat[corner][1] / f64::from(packing.height)) as f32,
                        ]);
                        positions.len() as u32 - 1
                    });
                }
                placed_triangles.push(corners);
                atlas::for_each_texel(
                    flat.map(|corner| corner.map(|value| value as f32)),
                    [packing.width, packing.height],
                    |x, y, _| {
                        is_filled[(y * packing.width + x) as usize] = true;
                        has_texel = true;
                    },
                );
                let [a, b, c] = flat;
                let texels =
                    ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() / 2.0;
                if texels > 0.0 {
                    texel_area += texels;
                    world_area += grid_area(triangle.positions) * self.grid_step * self.grid_step;
                }
            }
            if !has_texel {
                for y in top..top + height {
                    let row = (y * packing.width) as usize;
                    is_filled[row + left as usize..row + (left + width) as usize].fill(true);
                }
            }
        }
        // the source has black between its charts, which mipmaps mix into the edges
        let is_filled = atlas::grown(&is_filled, packing.width, atlas::GUTTER_TEXELS);
        atlas::fill_empty_texels(&mut image, &is_filled);
        let texel_size = if texel_area > 1.0 {
            (world_area / texel_area).sqrt() as f32
        } else {
            let [low, high] = grid_bounds(&positions);
            const TEXELS_ACROSS_A_PLAIN_TILE: f64 = 256.0;
            (self.world_bounds(low, high).max_extent() / TEXELS_ACROSS_A_PLAIN_TILE) as f32
        };
        TileMesh {
            positions,
            texcoords,
            triangles: placed_triangles,
            atlas_jpeg: Some(jpeg::encode(
                &image,
                ATLAS_JPEG_QUALITY,
                turbojpeg::Subsamp::Sub2x2,
            )),
            texel_size,
            finest_source_texel_size: texel_size,
        }
    }

    pub fn write_parent(
        &self,
        children: Vec<WrittenTile>,
        outer: Option<&Border<'_>>,
        path: &str,
    ) -> Result<WrittenTile, CaptureError> {
        let _in_work = TileInWork::new(&self.tiles_in_work);
        let low = std::array::from_fn(|axis| {
            children
                .iter()
                .map(|child| child.low[axis])
                .min()
                .expect("a parent has children")
        });
        let high: GridPoint = std::array::from_fn(|axis| {
            children
                .iter()
                .map(|child| child.high[axis])
                .max()
                .expect("a parent has children")
        });
        let origin: GridPoint =
            std::array::from_fn(|axis| low[axis] + (high[axis] - low[axis]) / 2);

        let mut vertex_of = FxHashMap::default();
        let mut positions = Vec::new();
        let mut merged: Vec<[u32; 3]> = Vec::new();
        let mut child_of_triangle: Vec<(u32, u32)> = Vec::new();
        for (child_index, child) in children.iter().enumerate() {
            for (index, triangle) in child.mesh.triangles.iter().enumerate() {
                merged.push(triangle.map(|corner| {
                    let position = child.mesh.positions[corner as usize];
                    *vertex_of.entry(position).or_insert_with(|| {
                        positions.push(position);
                        positions.len() as u32 - 1
                    })
                }));
                child_of_triangle.push((child_index as u32, index as u32));
            }
        }
        drop(vertex_of);
        let local: Vec<Point> = positions
            .iter()
            .map(|&position| self.metres(position, origin))
            .collect();
        let is_locked: Vec<bool> = positions
            .iter()
            .map(|position| outer.is_some_and(|outer| outer.has(position)))
            .collect();
        let simplified = simplified(
            &local,
            &merged,
            &is_locked,
            merged.len() / children.len(),
            self.atlas_limits.most_parent_triangles,
            self.world_bounds(low, high).max_extent() as f32,
        );

        let mut kept_vertex: FxHashMap<u32, u32> = FxHashMap::default();
        let mut kept_positions = Vec::new();
        let mut kept_local = Vec::new();
        let triangles: Vec<[u32; 3]> = simplified
            .iter()
            .map(|corners| {
                corners.map(|corner| {
                    *kept_vertex.entry(corner).or_insert_with(|| {
                        kept_positions.push(positions[corner as usize]);
                        kept_local.push(local[corner as usize]);
                        kept_positions.len() as u32 - 1
                    })
                })
            })
            .collect();
        if triangles.is_empty() {
            return Err(CaptureError::Input(
                "a coarser level has no triangle left".to_string(),
            ));
        }

        let mut surface_samples: Vec<GridPoint> = Vec::new();
        for child in &children {
            surface_samples.extend(&child.surface_samples);
        }
        let stride = surface_samples.len().div_ceil(MOST_SAMPLES);
        let surface_samples: Vec<GridPoint> = surface_samples.into_iter().step_by(stride).collect();
        let surface_error = {
            let corners_of = |corners: &[u32; 3]| corners.map(|c| kept_local[c as usize]);
            let tree = TriangleTree::new(triangles.iter().map(corners_of).collect());
            let mut squared_distances: Vec<f32> = surface_samples
                .iter()
                .map(|&sample| {
                    let sample = self.metres(sample, origin);
                    tree.nearest(sample, None, None).squared_distance
                })
                .collect();
            let within = (squared_distances.len() as f64 * SURFACE_SHARE_WITHIN_ERROR) as usize;
            let (_, &mut squared, _) =
                squared_distances.select_nth_unstable_by(within, f32::total_cmp);
            squared.sqrt()
        };

        let mesh = if self.only_color.is_none() {
            let source = MergedChildren {
                meshes: children.iter().map(|child| &child.mesh).collect(),
                child_of_triangle,
                corners: merged
                    .iter()
                    .map(|corners| corners.map(|corner| local[corner as usize]))
                    .collect(),
            };
            parent_with_atlas(
                &kept_positions,
                &kept_local,
                &triangles,
                source,
                surface_error,
                self.atlas_limits.most_parent_side,
                self.threads_for_a_tile(),
            )
        } else {
            TileMesh {
                positions: kept_positions,
                texcoords: Vec::new(),
                triangles,
                atlas_jpeg: None,
                texel_size: 0.0,
                finest_source_texel_size: 0.0,
            }
        };
        let child_error = children
            .iter()
            .map(|child| child.geometric_error)
            .fold(0.0, f64::max);
        let lost_texture_detail = mesh.texel_size > mesh.finest_source_texel_size;
        let texture_error = if lost_texture_detail {
            f64::from(mesh.texel_size * TEXELS_PER_GEOMETRIC_ERROR)
        } else {
            0.0
        };
        let geometric_error = f64::from(surface_error).max(texture_error).max(child_error);
        tracing::debug!(
            "tile {path}: {} triangles, surface error {surface_error}, texel {}",
            mesh.triangles.len(),
            mesh.texel_size
        );
        let child_tiles = children.into_iter().map(|child| child.tile).collect();
        let mut written = self.write(mesh, geometric_error, child_tiles, surface_samples, path)?;
        (written.low, written.high) = (low, high);
        written.tile.bounding_volume = BoundingVolume::Box {
            r#box: self.world_bounds(low, high).to_3dtiles_box(),
        };
        Ok(written)
    }

    fn write(
        &self,
        mesh: TileMesh,
        geometric_error: f64,
        children: Vec<Tile>,
        surface_samples: Vec<GridPoint>,
        path: &str,
    ) -> Result<WrittenTile, CaptureError> {
        let [low, high] = grid_bounds(&mesh.positions);
        // the lowest corner in the y-up frame, so every stepped position counts up from zero
        let corner = [low[0], high[1], low[2]];
        let corner_world = self.world_bounds(corner, corner).min;
        let texture = match &mesh.atlas_jpeg {
            None => None,
            Some(encoded) => Some(self.tile_texture(encoded)?),
        };
        // photos already hold the light, so a textured capture is drawn unlit
        let is_unlit = self.textures.texture_count() > 0;
        let normals = (!is_unlit).then(|| {
            smooth_normals(&mesh.positions, &mesh.triangles)
                .into_iter()
                .map(y_up)
                .collect()
        });
        let mut glb_mesh = GlbMesh {
            positions: mesh
                .positions
                .iter()
                .map(|&position| y_up(self.metres(position, corner)))
                .collect(),
            normals,
            indices: Some(mesh.triangles.as_flattened().to_vec()),
            colors: None,
            texcoords: (!mesh.texcoords.is_empty()).then(|| mesh.texcoords.clone()),
            metadata: None,
            feature_ids: None,
            texture,
            base_color_factor: self
                .only_color
                .map(|[red, green, blue]| [red, green, blue, 1.0]),
            double_sided: false,
            node_translation: Some(y_up(corner_world)),
            instanced_meshes: Vec::new(),
            edge_visibility: None,
        };
        reorder_vertices_for_meshopt(&mut glb_mesh);
        let file_name = format!("{path}.glb");
        let mut file =
            std::io::BufWriter::new(std::fs::File::create(self.tiles_dir.join(&file_name))?);
        glb_writer::write_styled_glb(
            &glb_mesh,
            self.mesh_compression,
            GlbStyle {
                unlit: is_unlit,
                position_step: Some(self.grid_step),
            },
            &mut file,
        )?;
        file.flush()?;
        Ok(WrittenTile {
            tile: Tile {
                bounding_volume: BoundingVolume::Box {
                    r#box: self.world_bounds(low, high).to_3dtiles_box(),
                },
                geometric_error,
                content: Some(TileContent {
                    uri: format!("tiles/{file_name}"),
                }),
                children,
                refine: Some(Refine::Replace),
                transform: None,
            },
            geometric_error,
            low,
            high,
            triangle_count: mesh.triangles.len() as u64,
            mesh,
            surface_samples,
        })
    }

    fn tile_texture(&self, atlas_jpeg: &[u8]) -> Result<TextureData, CaptureError> {
        let image = jpeg::decode(atlas_jpeg);
        let (width, height) = image.dimensions();
        match self.texture_compression {
            TextureCompression::None => Ok(TextureData {
                image_data: atlas_jpeg.to_vec(),
                mime_type: "image/jpeg".to_string(),
                width,
                height,
            }),
            TextureCompression::Ktx2 => {
                let threads = if self.threads_for_a_tile() > 1 {
                    EncoderThreads::EveryCore
                } else {
                    EncoderThreads::One
                };
                Ok(ktx2_from_image(image.into(), threads)?)
            }
        }
    }
}

struct MergedChildren<'a> {
    meshes: Vec<&'a TileMesh>,
    child_of_triangle: Vec<(u32, u32)>,
    corners: Vec<[Point; 3]>,
}

const FILLED_TEXEL: u32 = 1 << 24;

fn filled_texel(color: [u8; 3]) -> u32 {
    let [red, green, blue] = color;
    FILLED_TEXEL | u32::from_be_bytes([0, red, green, blue])
}

// rayon runs other tiles on a thread that waits, and each of those takes memory for its atlases
fn for_each_index(count: usize, threads: usize, work: impl Fn(usize) + Sync) {
    let next = AtomicUsize::new(0);
    let take_all = || {
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                break;
            }
            work(index);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads.min(count) {
            scope.spawn(take_all);
        }
        take_all();
    });
}

const TRIANGLES_COLORED_AT_ONCE: usize = 256;

fn parent_with_atlas(
    positions: &[GridPoint],
    local: &[Point],
    triangles: &[[u32; 3]],
    source: MergedChildren<'_>,
    surface_error: f32,
    most_atlas_side: u32,
    threads: usize,
) -> TileMesh {
    let finest = |texel_size: fn(&TileMesh) -> f32| {
        let texel_sizes = source.meshes.iter().map(|mesh| texel_size(mesh));
        texel_sizes.fold(f32::INFINITY, f32::min)
    };
    let finest_child_texel = finest(|mesh| mesh.texel_size);
    let finest_source_texel_size = finest(|mesh| mesh.finest_source_texel_size);
    let least_texel_size = finest_child_texel.max(surface_error / TEXELS_PER_GEOMETRIC_ERROR);
    let charts = atlas::charts(local, triangles);
    let first = atlas::lay_out(charts, local, triangles, least_texel_size, most_atlas_side);
    let charts = first
        .charts
        .into_iter()
        .map(|placed| placed.chart)
        .collect();
    let charts = atlas::without_overlaps(charts, local, triangles, first.texel_size);
    let layout = atlas::lay_out(charts, local, triangles, first.texel_size, most_atlas_side);

    let child_atlases: Vec<RgbImage> = source
        .meshes
        .iter()
        .map(|mesh| {
            let encoded = mesh.atlas_jpeg.as_ref().expect("every child has an atlas");
            let mut image = jpeg::decode(encoded);
            // one sample a texel skips source texels unless the child has about the same texel size
            let mut texel_size = mesh.texel_size;
            while texel_size * std::f32::consts::SQRT_2 < layout.texel_size {
                image = atlas::halved(&image);
                texel_size *= 2.0;
            }
            image
        })
        .collect();
    let tree = TriangleTree::new(source.corners);
    let color_at = |point: Point, facing: Point, hint: &mut Option<u32>| {
        let nearest = tree.nearest(point, Some(facing), *hint);
        *hint = Some(nearest.triangle);
        let (child, triangle) = source.child_of_triangle[nearest.triangle as usize];
        let mesh = source.meshes[child as usize];
        let corners = mesh.triangles[triangle as usize].map(|c| mesh.texcoords[c as usize]);
        let texcoord = std::array::from_fn(|axis| {
            (0..3)
                .map(|corner| corners[corner][axis] * nearest.weights[corner])
                .sum()
        });
        atlas::sample(&child_atlases[child as usize], texcoord)
    };

    let ChartLayout {
        charts,
        width,
        height,
        texel_size,
    } = layout;
    let texels: Vec<AtomicU32> = (0..width * height).map(|_| AtomicU32::new(0)).collect();
    let placed_corners: Vec<(&PlacedChart, [Point; 3])> = charts
        .iter()
        .flat_map(|placed| {
            placed
                .chart
                .triangles
                .iter()
                .map(move |&index| (placed, index))
        })
        .map(|(placed, index)| {
            let corners = triangles[index as usize];
            (placed, corners.map(|corner| local[corner as usize]))
        })
        .collect();
    let groups: Vec<&[(&PlacedChart, [Point; 3])]> =
        placed_corners.chunks(TRIANGLES_COLORED_AT_ONCE).collect();
    for_each_index(groups.len(), threads, |group| {
        let mut hint = None;
        for &(placed, points) in groups[group] {
            let facing = cross(
                subtract(points[1], points[0]),
                subtract(points[2], points[0]),
            );
            let flat = points.map(|point| placed.texel_of(point, texel_size));
            atlas::for_each_texel(flat, [width, height], |x, y, weights| {
                let color = color_at(weighted(points, weights), facing, &mut hint);
                // a texel two triangles reach gets the same one of their colours on every run
                texels[(y * width + x) as usize].fetch_max(filled_texel(color), Ordering::Relaxed);
            });
        }
    });
    let mut image = RgbImage::new(width, height);
    let mut is_filled = Vec::with_capacity(texels.len());
    for (pixel, texel) in image.pixels_mut().zip(texels) {
        let texel = texel.into_inner();
        let [_, red, green, blue] = texel.to_be_bytes();
        *pixel = image::Rgb([red, green, blue]);
        is_filled.push(texel != 0);
    }

    let mut placed_positions = Vec::new();
    let mut texcoords = Vec::new();
    let mut placed_triangles = Vec::with_capacity(triangles.len());
    for placed in &charts {
        let mut vertex_of = FxHashMap::default();
        for &triangle in &placed.chart.triangles {
            placed_triangles.push(triangles[triangle as usize].map(|corner| {
                *vertex_of.entry(corner).or_insert_with(|| {
                    let [x, y] = placed.texel_of(local[corner as usize], texel_size);
                    placed_positions.push(positions[corner as usize]);
                    texcoords.push([x / width as f32, y / height as f32]);
                    placed_positions.len() as u32 - 1
                })
            }));
        }
        let [left, top] = placed.corner;
        let [rect_width, rect_height] = placed.size;
        let mut rows = (top..top + rect_height).map(|y| (y * width + left) as usize);
        let has_texel = rows.any(|row| is_filled[row..row + rect_width as usize].contains(&true));
        if !has_texel {
            let corners = triangles[placed.chart.triangles[0] as usize];
            let points = corners.map(|corner| local[corner as usize]);
            let facing = cross(
                subtract(points[1], points[0]),
                subtract(points[2], points[0]),
            );
            let color = color_at(weighted(points, [1.0 / 3.0; 3]), facing, &mut None);
            fill_rect(&mut image, [left, top, rect_width, rect_height], color);
            for y in top..top + rect_height {
                let row = (y * width) as usize;
                is_filled[row + left as usize..row + (left + rect_width) as usize].fill(true);
            }
        }
    }
    atlas::fill_empty_texels(&mut image, &is_filled);
    TileMesh {
        positions: placed_positions,
        texcoords,
        triangles: placed_triangles,
        atlas_jpeg: Some(jpeg::encode(
            &image,
            ATLAS_JPEG_QUALITY,
            turbojpeg::Subsamp::Sub2x2,
        )),
        texel_size,
        finest_source_texel_size,
    }
}
