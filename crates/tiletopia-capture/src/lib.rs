mod atlas;
mod gltf_source;
mod jpeg;
mod nearest;
mod obj;
mod records;
mod simplify;
mod source;
#[cfg(test)]
mod tests;
mod textures;
mod tile;
mod triangles;

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use rayon::prelude::*;
use rustc_hash::FxHashSet;
use tiletopia_core::bounding_volume::geometric_error_for;
use tiletopia_core::glb_writer::MeshCompression;
use tiletopia_core::mesh_tiler::TextureCompression;
use tiletopia_core::tiling_progress::{TilingProgress, TilingSteps, TilingStopped};
use tiletopia_core::{Tileset, TilesetAsset};
use tiletopia_ingest::IngestError;

pub use records::LEAST_FREE_DISK_BYTES;
use records::{RecordFile, RecordWriter};
use source::{Face, NO_TEXCOORD, SourceMaterial, SourceMesh, SourceWriter};
use textures::TextureStore;
use tile::{AtlasLimits, Border, TileWriter, WrittenTile};
use triangles::{GridPoint, Triangle, TriangleSet, TriangleSetFiles, TriangleSetWriter};

// a few large triangles keep one tile, whose atlas is then scaled down
const LEAST_TRIANGLES_TO_SPLIT: u64 = 128;
const BYTES_BESIDE_WORKERS: u64 = 148 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ktx2AtlasSide {
    Texels1024,
    Texels2048,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureWorkers {
    pub count: usize,
    pub ktx2_atlas_side: Ktx2AtlasSide,
}

impl CaptureWorkers {
    pub fn that_fit(memory_bytes: u64, texture_compression: TextureCompression) -> Self {
        let one_large = Self {
            count: 1,
            ktx2_atlas_side: Ktx2AtlasSide::Texels2048,
        };
        let ktx2_atlas_side = if memory_bytes >= one_large.bytes_held(texture_compression) {
            Ktx2AtlasSide::Texels2048
        } else {
            Ktx2AtlasSide::Texels1024
        };
        let bytes_per_worker = bytes_per_worker(texture_compression, ktx2_atlas_side);
        let count = memory_bytes.saturating_sub(BYTES_BESIDE_WORKERS) / bytes_per_worker;
        Self {
            count: count.max(1) as usize,
            ktx2_atlas_side,
        }
    }

    pub fn bytes_held(self, texture_compression: TextureCompression) -> u64 {
        BYTES_BESIDE_WORKERS
            + self.count as u64 * bytes_per_worker(texture_compression, self.ktx2_atlas_side)
    }
}

fn bytes_per_worker(
    texture_compression: TextureCompression,
    ktx2_atlas_side: Ktx2AtlasSide,
) -> u64 {
    match (texture_compression, ktx2_atlas_side) {
        (TextureCompression::None, _) => 96 * 1024 * 1024,
        (TextureCompression::Ktx2, Ktx2AtlasSide::Texels1024) => 150 * 1024 * 1024,
        (TextureCompression::Ktx2, Ktx2AtlasSide::Texels2048) => 400 * 1024 * 1024,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("{0}")]
    Input(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl From<TilingStopped> for CaptureError {
    fn from(stopped: TilingStopped) -> Self {
        Self::Io(stopped.into())
    }
}

impl From<IngestError> for CaptureError {
    fn from(error: IngestError) -> Self {
        match error {
            IngestError::Io(error) => Self::Io(error),
            error => Self::Input(error.to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpAxis {
    Y,
    Z,
}

pub type PlaceVertices = dyn Fn(&mut [[f64; 3]]) -> Result<(), String> + Send + Sync;

pub struct Placement {
    pub root_transform: [f64; 16],
    pub place_vertices: Option<Box<PlaceVertices>>,
}

pub type PlaceModel<'a> = dyn Fn([f64; 3]) -> Result<Placement, String> + Sync + 'a;

pub struct CaptureJob<'a> {
    pub model_files: &'a [PathBuf],
    pub obj_up_axis: UpAxis,
    pub output_dir: &'a Path,
    pub scratch_dir: &'a Path,
    pub mesh_compression: MeshCompression,
    pub texture_compression: TextureCompression,
    pub refuses_untextured: bool,
    pub workers: CaptureWorkers,
    // takes the centre of the model's z-up bounds
    pub place: &'a PlaceModel<'a>,
}

#[derive(Debug, Clone)]
pub struct CaptureStats {
    pub model_center: [f64; 3],
    pub source_triangles: u64,
    pub tile_count: u64,
    pub leaf_triangles: u64,
    pub texture_count: usize,
    pub depth: u32,
}

fn lowercase_extension(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase()
}

pub fn takes(path: &Path) -> bool {
    matches!(lowercase_extension(path).as_str(), "obj" | "gltf" | "glb")
}

pub fn bytes_read_into_memory(path: &Path) -> Result<u64, CaptureError> {
    // the text of an OBJ is about 70 bytes a triangle, and the in-memory reader and tiler hold about 200
    const BYTES_PER_OBJ_BYTE: u64 = 3;
    if lowercase_extension(path) == "obj" {
        return Ok(std::fs::metadata(path)?.len() * BYTES_PER_OBJ_BYTE);
    }
    gltf_source::bytes_read_into_memory(path)
}

fn read_sources(
    job: &CaptureJob<'_>,
    progress: &TilingProgress<'_>,
) -> Result<SourceMesh, CaptureError> {
    let file_count = job.model_files.len() as f64;
    let mut writer = SourceWriter::create(job.scratch_dir)?;
    for (index, path) in job.model_files.iter().enumerate() {
        let start = index as f64;
        let progress = progress.part(start / file_count..(start + 1.0) / file_count);
        if lowercase_extension(path) == "obj" {
            obj::read(path, job.obj_up_axis, &mut writer, &progress)?;
        } else {
            gltf_source::read(path, index, &mut writer, &progress)?;
        }
    }
    writer.finish()
}

const VERTICES_PLACED_AT_ONCE: usize = 512;

fn placed_positions(
    source: &SourceMesh,
    placement: &Placement,
    scratch_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<Option<RecordFile<[f64; 3]>>, CaptureError> {
    let Some(place_vertices) = &placement.place_vertices else {
        return Ok(None);
    };
    let mut placed = RecordWriter::create(scratch_dir.join("placed-positions"))?;
    let steps = progress.steps(source.positions.count() as usize);
    source.positions.for_each_chunk(|chunk| {
        chunk
            .par_chunks_mut(VERTICES_PLACED_AT_ONCE)
            .try_for_each(place_vertices)
            .map_err(CaptureError::Input)?;
        steps.finish(chunk.len())?;
        placed.extend(chunk)
    })?;
    Ok(Some(placed.finish()?))
}

struct Grid {
    origin: [f64; 3],
    step: f64,
}

impl Grid {
    // positions on one grid of a power of two are the same number in every tile, so shared vertices meet exactly
    fn new(positions: &[[f64; 3]], faces: &[Face]) -> Self {
        const COARSEST_STEP: f64 = 1.0 / 1024.0;
        const STEPS_PER_SHORT_EDGE: f64 = 16.0;
        // a float has 24 bits, and positions count from the middle of the model
        const MOST_STEPS_ACROSS: f64 = 16_777_216.0;
        const EDGES_SAMPLED: usize = 1 << 20;

        let mut low = [f64::INFINITY; 3];
        let mut high = [f64::NEG_INFINITY; 3];
        for position in positions {
            for axis in 0..3 {
                low[axis] = low[axis].min(position[axis]);
                high[axis] = high[axis].max(position[axis]);
            }
        }
        let extent = (0..3)
            .map(|axis| high[axis] - low[axis])
            .fold(0.0, f64::max);
        let mut edges: Vec<f32> = faces
            .iter()
            .step_by(faces.len().div_ceil(EDGES_SAMPLED).max(1))
            .map(|face| {
                let [a, b, _] = face.corners.map(|c| positions[c.position as usize]);
                (0..3)
                    .map(|axis| (b[axis] - a[axis]).powi(2))
                    .sum::<f64>()
                    .sqrt() as f32
            })
            .filter(|&length| length > 0.0)
            .collect();
        let power_of_two = |value: f64| value.log2().floor().exp2();
        let twentieth = edges.len() / 20;
        let short_edge_step = if edges.is_empty() {
            COARSEST_STEP
        } else {
            let (_, &mut short_edge, _) = edges.select_nth_unstable_by(twentieth, f32::total_cmp);
            power_of_two(f64::from(short_edge) / STEPS_PER_SHORT_EDGE)
        };
        let finest_step = 2.0 * power_of_two((extent / MOST_STEPS_ACROSS).max(f64::MIN_POSITIVE));
        let step = short_edge_step.min(COARSEST_STEP).max(finest_step);
        Self {
            origin: std::array::from_fn(|axis| {
                ((low[axis] + high[axis]) / 2.0 / step).round() * step
            }),
            step,
        }
    }

    fn snap(&self, position: [f64; 3]) -> GridPoint {
        std::array::from_fn(|axis| {
            ((position[axis] - self.origin[axis]) / self.step).round() as i32
        })
    }
}

fn has_area(positions: [GridPoint; 3]) -> bool {
    triangles::cross_product(positions) != [0; 3]
}

fn remove_extracted_images(
    materials: &[SourceMaterial],
    scratch_dir: &Path,
) -> Result<(), CaptureError> {
    let extracted: HashSet<&PathBuf> = materials
        .iter()
        .filter_map(|material| material.texture_path.as_ref())
        .filter(|path| path.starts_with(scratch_dir))
        .collect();
    for path in extracted {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn only_color(source: &SourceMesh, texture_count: usize) -> Option<[f32; 3]> {
    if texture_count > 0 {
        return None;
    }
    let mut colors = source
        .materials
        .iter()
        .zip(&source.is_used)
        .filter(|(_, is_used)| **is_used)
        .map(|(material, _)| material.linear_color);
    let first = colors.next()?;
    colors.all(|color| color == first).then_some(first)
}

struct TreeBuilder<'a> {
    tiles: TileWriter,
    files: &'a TriangleSetFiles,
    leaf_triangles: AtomicU64,
    steps: TilingSteps<'a>,
}

impl TreeBuilder<'_> {
    fn fits_a_leaf(&self, set: &TriangleSet) -> bool {
        set.count < LEAST_TRIANGLES_TO_SPLIT
            || (set.count <= self.tiles.atlas_limits.most_leaf_triangles
                && set.texels <= self.tiles.atlas_limits.most_leaf_texels)
    }

    fn write(
        &self,
        set: TriangleSet,
        outer: Option<&Border<'_>>,
        path: &str,
    ) -> Result<WrittenTile, CaptureError> {
        if self.fits_a_leaf(&set) {
            let leaf = self.tiles.write_leaf(set, path)?;
            self.leaf_triangles
                .fetch_add(leaf.triangle_count, Ordering::Relaxed);
            self.steps.finish(leaf.triangle_count as usize)?;
            return Ok(leaf);
        }
        let mut vertices = FxHashSet::default();
        let mut parts = Vec::new();
        let texels_of = |triangle: &Triangle| self.tiles.texels(triangle);
        for half in set.split(self.files, texels_of, &mut vertices, &self.steps)? {
            if self.fits_a_leaf(&half) {
                parts.push(half);
            } else {
                parts.extend(half.split(self.files, texels_of, &mut vertices, &self.steps)?);
            }
        }
        let border = Border { vertices, outer };
        let children = parts
            .into_par_iter()
            .enumerate()
            .map(|(index, part)| {
                let child_path = if path == "root" {
                    index.to_string()
                } else {
                    format!("{path}-{index}")
                };
                self.write(part, Some(&border), &child_path)
            })
            .collect::<Result<Vec<_>, _>>()?;
        drop(border);
        // the stop check of a cancelled job
        self.steps.finish(0)?;
        self.tiles.write_parent(children, outer, path)
    }
}

fn tile_in_pool(
    job: &CaptureJob<'_>,
    progress: &TilingProgress<'_>,
) -> Result<CaptureStats, CaptureError> {
    let source = read_sources(job, &progress.part(0.0..0.05))?;
    if source.faces.count() == 0 {
        return Err(CaptureError::Input(
            "the model holds no geometry".to_string(),
        ));
    }
    let model_center = source.bounds.center();
    let placement = (job.place)(model_center).map_err(CaptureError::Input)?;
    let placed = placed_positions(
        &source,
        &placement,
        job.scratch_dir,
        &progress.part(0.05..0.07),
    )?;
    let (textures, materials) = TextureStore::build(
        job.scratch_dir,
        &source.materials,
        rayon::current_num_threads(),
        &progress.part(0.07..0.12),
    )?;
    let texture_count = textures.texture_count();
    remove_extracted_images(&source.materials, job.scratch_dir)?;
    if job.refuses_untextured && texture_count == 0 {
        return Err(CaptureError::Input(
            "the model has no readable texture".to_string(),
        ));
    }
    let only_color = only_color(&source, texture_count);
    let source_triangles = source.faces.count();
    tracing::info!("read {source_triangles} triangles and {texture_count} textures");

    let positions = placed.as_ref().unwrap_or(&source.positions).map()?;
    let grid = {
        let faces = source.faces.map()?;
        Grid::new(&positions, &faces)
    };
    let tiles_dir = job.output_dir.join("tiles");
    std::fs::create_dir_all(&tiles_dir)?;
    let files = TriangleSetFiles::new(job.scratch_dir);
    let builder = TreeBuilder {
        tiles: TileWriter {
            tiles_dir,
            materials,
            only_color,
            textures,
            grid_origin: grid.origin,
            grid_step: grid.step,
            mesh_compression: job.mesh_compression,
            texture_compression: job.texture_compression,
            atlas_limits: AtlasLimits::of(job.texture_compression, job.workers.ktx2_atlas_side),
            workers: rayon::current_num_threads(),
            tiles_in_work: AtomicUsize::new(0),
        },
        files: &files,
        leaf_triangles: AtomicU64::new(0),
        steps: progress.part(0.14..1.0).steps(source_triangles as usize),
    };

    let all = {
        let texcoords = source.texcoords.map()?;
        let mut writer = TriangleSetWriter::new(&files);
        let steps = progress.part(0.12..0.14).steps(source_triangles as usize);
        source.faces.for_each_chunk(|faces| {
            steps.finish(faces.len())?;
            for face in faces.iter() {
                let snapped = face
                    .corners
                    .map(|corner| grid.snap(positions[corner.position as usize]));
                if !has_area(snapped) {
                    continue;
                }
                let has_texcoords = face
                    .corners
                    .iter()
                    .all(|corner| corner.texcoord != NO_TEXCOORD);
                let triangle = Triangle {
                    positions: snapped,
                    texcoords: if has_texcoords {
                        face.corners
                            .map(|corner| texcoords[corner.texcoord as usize])
                    } else {
                        [[0.0; 2]; 3]
                    },
                    material: if has_texcoords
                        || source.materials[face.material as usize]
                            .texture_path
                            .is_none()
                    {
                        face.material
                    } else {
                        source::DEFAULT_MATERIAL
                    },
                };
                writer.push(&triangle, builder.tiles.texels(&triangle))?;
            }
            Ok(())
        })?;
        writer.finish()?
    };
    drop(positions);
    drop(placed);
    drop(source);
    if all.count == 0 {
        return Err(CaptureError::Input(
            "every triangle of the model has no area".to_string(),
        ));
    }

    let root = builder.write(all, None, "root")?;
    let bounds = builder.tiles.world_bounds(root.low, root.high);
    let mut stats = CaptureStats {
        model_center,
        source_triangles,
        tile_count: 0,
        leaf_triangles: builder.leaf_triangles.into_inner(),
        texture_count,
        depth: 0,
    };
    let mut root_tile = root.tile;
    count_tiles(&root_tile, 0, &mut stats);
    root_tile.transform = Some(placement.root_transform);
    let tileset = Tileset {
        asset: TilesetAsset {
            version: "1.1".to_string(),
            tileset_version: Some("1.0.0".to_string()),
            generator: Some("tiletopia".to_string()),
        },
        // the error of drawing nothing at all
        geometric_error: geometric_error_for(&bounds).max(root.geometric_error),
        root: root_tile,
    };
    let mut tileset_file =
        std::io::BufWriter::new(std::fs::File::create(job.output_dir.join("tileset.json"))?);
    serde_json::to_writer(&mut tileset_file, &tileset).map_err(std::io::Error::other)?;
    tileset_file.flush()?;
    Ok(stats)
}

fn count_tiles(tile: &tiletopia_core::Tile, depth: u32, stats: &mut CaptureStats) {
    stats.tile_count += 1;
    stats.depth = stats.depth.max(depth);
    for child in &tile.children {
        count_tiles(child, depth + 1, stats);
    }
}

pub fn tile_capture(
    job: &CaptureJob<'_>,
    progress: &TilingProgress<'_>,
) -> Result<CaptureStats, CaptureError> {
    let workers = std::thread::available_parallelism()?
        .get()
        .min(job.workers.count);
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(std::io::Error::other)?
        .install(|| tile_in_pool(job, progress))
}
