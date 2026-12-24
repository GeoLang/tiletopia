use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::dem_wgs84::{DemSample, PlacedDem, sample_count};
use tiletopia_terrain::global_dem::TerrainTileCoord;
use tiletopia_terrain::vertex_normals::{terrain_tile_from_ring, vertices_and_ring};

use crate::asset_failure::AssetFailure;
use crate::global_terrain::WaterMasks;
use crate::job_schedule::MEMORY_LIMIT_VAR;
use crate::raster_files;
use crate::terrain_api::{AvailableRange, TERRAIN_GRID_SIZE};
use crate::terrain_bundle::{
    DEM_PEAK_BYTES_PER_SAMPLE, UNCOVERED_GROUND_ELEVATION_METRES, WORLD_BOUNDS,
    bundle_write_failed, dem_upload_epsg, level_of_spacing, replace_bundle, sample_spacing_degrees,
    write_bundle_layer, write_bundle_tile,
};
use crate::upload::lowercase_extension;

// samples this close to weight 1 are on the outer samples, moved off them by rounding
const INSIDE_WEIGHT: f64 = 1.0 - 1e-6;
// two files whose outer samples are one spacing apart share the ground between them half and half
const LEAST_EDGE_WEIGHT: f32 = 0.5;
const TILES_SAMPLED_AT_ONCE: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ground {
    Uncovered,
    FilledVoid,
    BetweenFiles,
    Measured,
}

#[derive(Debug, Clone, Copy)]
struct MergedSample {
    ground: Ground,
    elevation: f32,
    weight: f32,
    spacing: f32,
}

impl MergedSample {
    const UNCOVERED: Self = Self {
        ground: Ground::Uncovered,
        elevation: 0.0,
        weight: 0.0,
        spacing: f32::INFINITY,
    };

    fn covers_its_ground(&self) -> bool {
        match self.ground {
            Ground::Uncovered => false,
            Ground::BetweenFiles => self.weight >= LEAST_EDGE_WEIGHT,
            Ground::FilledVoid | Ground::Measured => true,
        }
    }

    fn add(&mut self, sample: &DemSample, spacing: f32) {
        let is_inside = sample.weight >= INSIDE_WEIGHT;
        let ground = match (is_inside, sample.is_measured) {
            (true, true) => Ground::Measured,
            (true, false) => Ground::FilledVoid,
            (false, true) => Ground::BetweenFiles,
            (false, false) => return,
        };
        let replaces = match (self.ground, ground) {
            (Ground::Uncovered, _) => true,
            (Ground::Measured, Ground::Measured) | (Ground::FilledVoid, Ground::FilledVoid) => {
                spacing < self.spacing
            }
            (Ground::Measured, _) => false,
            (_, Ground::Measured) => true,
            (Ground::BetweenFiles, Ground::BetweenFiles) => {
                let weight = sample.weight as f32;
                let total = self.weight + weight;
                self.elevation =
                    (self.elevation * self.weight + sample.elevation as f32 * weight) / total;
                self.weight = total;
                false
            }
            (Ground::BetweenFiles, _) => !self.covers_its_ground(),
            (Ground::FilledVoid, _) => sample.weight as f32 >= LEAST_EDGE_WEIGHT,
        };
        if replaces {
            *self = Self {
                ground,
                elevation: sample.elevation as f32,
                weight: sample.weight as f32,
                spacing,
            };
        }
    }

    fn elevation_metres(&self) -> f64 {
        if self.covers_its_ground() {
            f64::from(self.elevation)
        } else {
            UNCOVERED_GROUND_ELEVATION_METRES
        }
    }
}

const SAMPLES_OF_A_TILE: usize = (TERRAIN_GRID_SIZE as usize + 2).pow(2);

type TileKey = (u32, u32, u32);

fn tile_key(coord: &TerrainTileCoord) -> TileKey {
    (coord.zoom, coord.x, coord.y)
}

struct DemOutline {
    path: PathBuf,
    bounds: [f64; 4],
    spacing: f64,
}

impl DemOutline {
    fn tiles_at(&self, level: u32) -> Vec<TerrainTileCoord> {
        TerrainTileCoord::tiles_in_bounds(level, self.bounds)
    }

    fn reached_bounds(&self) -> [f64; 4] {
        let [west, south, east, north] = self.bounds;
        [
            west - self.spacing,
            south - self.spacing,
            east + self.spacing,
            north + self.spacing,
        ]
    }

    // vertex normals take heights one vertex past the edge of a tile, over the antimeridian too
    fn reached_tiles(&self, level: u32) -> Vec<TerrainTileCoord> {
        let vertex_step = 180.0 / 2f64.powi(level as i32) / f64::from(TERRAIN_GRID_SIZE - 1);
        let [west, south, east, north] = self.reached_bounds();
        let mut tiles: Vec<TerrainTileCoord> = [-360.0, 0.0, 360.0]
            .into_iter()
            .flat_map(|turn| {
                TerrainTileCoord::tiles_in_bounds(
                    level,
                    [
                        west - vertex_step + turn,
                        south - vertex_step,
                        east + vertex_step + turn,
                        north + vertex_step,
                    ],
                )
            })
            .collect();
        tiles.sort_by_key(tile_key);
        tiles.dedup_by_key(|coord| tile_key(coord));
        tiles
    }
}

#[derive(Clone, Copy)]
struct FilesOfTile {
    first: usize,
    last: usize,
}

struct TilePlan {
    files_of_tile: HashMap<TileKey, Option<FilesOfTile>>,
    deepest_level: u32,
}

impl TilePlan {
    fn of(outlines: &[DemOutline]) -> Self {
        let mut files_of_tile: HashMap<TileKey, Option<FilesOfTile>> = HashMap::new();
        // cesium fails on a root tile that has no data
        for root in TerrainTileCoord::tiles_in_bounds(0, WORLD_BOUNDS) {
            files_of_tile.insert(tile_key(&root), None);
        }
        let mut deepest_level = 0;
        for outline in outlines {
            let level_of_file = level_of_spacing(outline.spacing);
            deepest_level = deepest_level.max(level_of_file);
            for level in 1..=level_of_file {
                for coord in outline.tiles_at(level) {
                    files_of_tile.insert(tile_key(&coord), None);
                }
            }
        }
        for (file, outline) in outlines.iter().enumerate() {
            for level in 0..=deepest_level {
                for coord in outline.reached_tiles(level) {
                    if let Some(files) = files_of_tile.get_mut(&tile_key(&coord)) {
                        *files = Some(FilesOfTile {
                            first: files.map_or(file, |files| files.first),
                            last: file,
                        });
                    }
                }
            }
        }
        Self {
            files_of_tile,
            deepest_level,
        }
    }

    fn most_bytes_open(&self, file_count: usize) -> u64 {
        let mut opened = vec![0u64; file_count];
        let mut closed = vec![0u64; file_count];
        let bytes = (SAMPLES_OF_A_TILE * std::mem::size_of::<MergedSample>()) as u64;
        for files in self.files_of_tile.values() {
            let Some(files) = files.filter(|files| files.first != files.last) else {
                continue;
            };
            opened[files.first] += bytes;
            closed[files.last] += bytes;
        }
        let mut open = 0;
        let mut most = 0;
        for (opened, closed) in opened.into_iter().zip(closed) {
            open += opened;
            most = most.max(open);
            open -= closed;
        }
        most
    }

    fn available(&self) -> Vec<Vec<AvailableRange>> {
        let mut levels: Vec<Vec<(u32, u32)>> = vec![Vec::new(); self.deepest_level as usize + 1];
        for &(level, x, y) in self.files_of_tile.keys() {
            levels[level as usize].push((y, x));
        }
        levels.into_iter().map(available_ranges).collect()
    }
}

fn available_ranges(mut rows_and_columns: Vec<(u32, u32)>) -> Vec<AvailableRange> {
    rows_and_columns.sort_unstable();
    let mut runs: Vec<AvailableRange> = Vec::new();
    for (y, x) in rows_and_columns {
        match runs.last_mut() {
            Some(run) if run.end_y == y && run.end_x + 1 == x => run.end_x = x,
            _ => runs.push(AvailableRange {
                start_x: x,
                start_y: y,
                end_x: x,
                end_y: y,
            }),
        }
    }
    let mut ranges: Vec<AvailableRange> = Vec::new();
    for run in runs {
        let above = ranges.iter_mut().rev().find(|range| {
            range.end_y + 1 == run.start_y
                && range.start_x == run.start_x
                && range.end_x == run.end_x
        });
        match above {
            Some(range) => range.end_y = run.end_y,
            None => ranges.push(run),
        }
    }
    ranges
}

// a border tile has 67 by 67 samples of 16 bytes for 64 along the border, doubled for the levels above, for tiles up to twice as dense as the DEM, and for the two borders of a row
const OPEN_TILE_BYTES_PER_SAMPLE_OF_A_SIDE: f64 = 8_978.0;

pub(crate) fn merged_dem_bytes(paths: &[PathBuf]) -> Result<u64, IngestError> {
    let mut most_samples = 0;
    for path in paths {
        let samples = match raster_files::is_raster_file(&lowercase_extension(path)) {
            true => raster_files::cell_count(path).map_err(IngestError::DemRefused)?,
            false => sample_count(path)?,
        };
        most_samples = most_samples.max(samples);
    }
    let open_tile_bytes = OPEN_TILE_BYTES_PER_SAMPLE_OF_A_SIDE
        * (most_samples as f64).sqrt()
        * (paths.len() as f64).sqrt();
    Ok(most_samples
        .saturating_mul(DEM_PEAK_BYTES_PER_SAMPLE)
        .saturating_add(open_tile_bytes as u64))
}

fn read_outlines(
    paths: &[PathBuf],
    fallback_source_epsg: Option<u32>,
    max_samples: u64,
    progress: &TilingProgress<'_>,
) -> Result<Vec<DemOutline>, AssetFailure> {
    let read_files = progress.steps(paths.len());
    let mut outlines = Vec::with_capacity(paths.len());
    for path in paths {
        let dem = PlacedDem::read(path, fallback_source_epsg, max_samples)?;
        outlines.push(DemOutline {
            path: path.clone(),
            bounds: dem.bounds_degrees,
            spacing: sample_spacing_degrees(dem.bounds_degrees, dem.width(), dem.height()),
        });
        read_files.finish(1)?;
    }
    // tiles on a border stay in memory until the last file that reaches them, so neighbours follow each other
    outlines.sort_by(|left, right| {
        (left.bounds[1].total_cmp(&right.bounds[1]))
            .then(left.bounds[0].total_cmp(&right.bounds[0]))
    });
    Ok(outlines)
}

pub(crate) struct MergedDems {
    outlines: Vec<DemOutline>,
    fallback_source_epsg: Option<u32>,
    max_samples: u64,
    finest_spacing_degrees: [f64; 2],
}

impl MergedDems {
    pub(crate) fn open(
        paths: &[PathBuf],
        upload_crs: Option<&str>,
        max_bytes_held: u64,
    ) -> Result<Self, AssetFailure> {
        let fallback_source_epsg = dem_upload_epsg(upload_crs)?;
        let max_samples = max_bytes_held / DEM_PEAK_BYTES_PER_SAMPLE;
        let mut finest_spacing_degrees = [f64::INFINITY; 2];
        let mut outlines = Vec::with_capacity(paths.len());
        for path in paths {
            let dem = PlacedDem::read(path, fallback_source_epsg, max_samples)?;
            let [west, south, east, north] = dem.bounds_degrees;
            let spacing = [
                (east - west) / (dem.width() - 1) as f64,
                (north - south) / (dem.height() - 1) as f64,
            ];
            for axis in 0..2 {
                finest_spacing_degrees[axis] = finest_spacing_degrees[axis].min(spacing[axis]);
            }
            outlines.push(DemOutline {
                path: path.clone(),
                bounds: dem.bounds_degrees,
                spacing: sample_spacing_degrees(dem.bounds_degrees, dem.width(), dem.height()),
            });
        }
        Ok(Self {
            outlines,
            fallback_source_epsg,
            max_samples,
            finest_spacing_degrees,
        })
    }

    pub(crate) fn finest_spacing_degrees(&self) -> [f64; 2] {
        self.finest_spacing_degrees
    }

    pub(crate) fn elevations(
        &self,
        longitudes_and_latitudes: &[[f64; 2]],
    ) -> Result<Vec<Option<f64>>, AssetFailure> {
        let mut samples = vec![MergedSample::UNCOVERED; longitudes_and_latitudes.len()];
        for outline in &self.outlines {
            let [west, south, east, north] = outline.reached_bounds();
            let is_reached = longitudes_and_latitudes
                .iter()
                .any(|[longitude, latitude]| {
                    (west..=east).contains(longitude) && (south..=north).contains(latitude)
                });
            if !is_reached {
                continue;
            }
            let dem = PlacedDem::read(&outline.path, self.fallback_source_epsg, self.max_samples)?;
            for (sample, [longitude, latitude]) in samples.iter_mut().zip(longitudes_and_latitudes)
            {
                if let Some(found) = dem.sample(*longitude, *latitude) {
                    sample.add(&found, outline.spacing as f32);
                }
            }
        }
        Ok(samples
            .iter()
            .map(|sample| {
                sample
                    .covers_its_ground()
                    .then_some(f64::from(sample.elevation))
            })
            .collect())
    }
}

fn add_file_to_tile(
    samples: &mut [MergedSample],
    coord: &TerrainTileCoord,
    dem: &PlacedDem,
    spacing: f32,
) {
    for (vertex, sample) in vertices_and_ring(coord, TERRAIN_GRID_SIZE)
        .into_iter()
        .zip(samples)
    {
        let Some([longitude, latitude]) = vertex else {
            continue;
        };
        let found = dem
            .sample(longitude, latitude)
            .or_else(|| dem.sample(longitude - 360f64.copysign(longitude), latitude));
        if let Some(found) = found {
            sample.add(&found, spacing);
        }
    }
}

fn write_merged_tile(
    dir: &Path,
    coord: &TerrainTileCoord,
    samples: &[MergedSample],
    water_masks: Option<&WaterMasks>,
) -> Result<(), AssetFailure> {
    let elevations: Vec<f64> = samples.iter().map(MergedSample::elevation_metres).collect();
    let mesh = terrain_tile_from_ring(coord, TERRAIN_GRID_SIZE, &elevations);
    write_bundle_tile(dir, &mesh, coord, water_masks)
}

fn empty_tile() -> Vec<MergedSample> {
    vec![MergedSample::UNCOVERED; SAMPLES_OF_A_TILE]
}

pub(crate) fn write_merged_dem_bundle(
    paths: &[PathBuf],
    staging_dir: &Path,
    bundle_dir: &Path,
    upload_crs: Option<&str>,
    max_bytes_held: u64,
    water_masks: Option<&WaterMasks>,
    progress: &TilingProgress<'_>,
) -> Result<u64, AssetFailure> {
    let fallback_source_epsg = dem_upload_epsg(upload_crs)?;
    let max_samples = max_bytes_held / DEM_PEAK_BYTES_PER_SAMPLE;
    let outlines = read_outlines(
        paths,
        fallback_source_epsg,
        max_samples,
        &progress.part(0.0..0.2),
    )?;
    let plan = TilePlan::of(&outlines);
    let most_bytes_open = plan.most_bytes_open(outlines.len());
    let mut most_samples = 0;
    for path in paths {
        most_samples = most_samples.max(sample_count(path)?);
    }
    let needed = most_samples * DEM_PEAK_BYTES_PER_SAMPLE + most_bytes_open;
    if needed > max_bytes_held {
        return Err(AssetFailure::UploadedData(format!(
            "dem_too_large: merging these {} files holds {needed} bytes, {most_bytes_open} of them for tiles that several files share, and the limit is {max_bytes_held}: raise {MEMORY_LIMIT_VAR} or upload fewer files",
            paths.len()
        )));
    }

    std::fs::create_dir_all(staging_dir).map_err(bundle_write_failed)?;
    for (&(zoom, x, y), files) in &plan.files_of_tile {
        if files.is_none() {
            let coord = TerrainTileCoord { zoom, x, y };
            write_merged_tile(staging_dir, &coord, &empty_tile(), water_masks)?;
        }
    }

    let merging = progress.part(0.2..1.0);
    let mut open_tiles: HashMap<TileKey, Vec<MergedSample>> = HashMap::new();
    for (file, outline) in outlines.iter().enumerate() {
        let file_progress = merging
            .part(file as f64 / outlines.len() as f64..(file + 1) as f64 / outlines.len() as f64);
        let dem = PlacedDem::read(&outline.path, fallback_source_epsg, max_samples)?;
        let reached: Vec<(TerrainTileCoord, FilesOfTile)> = (0..=plan.deepest_level)
            .flat_map(|level| outline.reached_tiles(level))
            .filter_map(|coord| {
                let files = plan.files_of_tile.get(&tile_key(&coord)).copied()??;
                Some((coord, files))
            })
            .collect();
        let sampled_tiles = file_progress.steps(reached.len().max(1));
        for tiles in reached.chunks(TILES_SAMPLED_AT_ONCE) {
            let started: Vec<(&TerrainTileCoord, bool, Vec<MergedSample>)> = tiles
                .iter()
                .map(|(coord, files)| {
                    let samples = open_tiles.remove(&tile_key(coord)).unwrap_or_default();
                    (coord, files.last == file, samples)
                })
                .collect();
            let still_open = started
                .into_par_iter()
                .map(|(coord, is_last_file, mut samples)| {
                    if samples.is_empty() {
                        samples = empty_tile();
                    }
                    add_file_to_tile(&mut samples, coord, &dem, outline.spacing as f32);
                    sampled_tiles.finish(1)?;
                    if !is_last_file {
                        return Ok(Some((tile_key(coord), samples)));
                    }
                    write_merged_tile(staging_dir, coord, &samples, water_masks)?;
                    Ok(None)
                })
                .collect::<Result<Vec<_>, AssetFailure>>()?;
            open_tiles.extend(still_open.into_iter().flatten());
        }
    }

    let bounds = outlines.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |[west, south, east, north], outline| {
            [
                west.min(outline.bounds[0]),
                south.min(outline.bounds[1]),
                east.max(outline.bounds[2]),
                north.max(outline.bounds[3]),
            ]
        },
    );
    write_bundle_layer(staging_dir, bounds, plan.available(), water_masks)
        .map_err(bundle_write_failed)?;
    replace_bundle(staging_dir, bundle_dir)?;
    Ok(plan.files_of_tile.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES_PER_SIDE: usize = 21;
    const SAMPLE_SPACING_DEGREES: f64 = 0.01;

    fn slope_elevation(longitude: f64, latitude: f64) -> f64 {
        1000.0 + 2000.0 * (longitude - 10.0) + 500.0 * (latitude - 45.0)
    }

    // pixel-is-area files that abut have outer samples one spacing apart
    fn write_slope(path: &Path, west: f64) {
        let north = 45.0 + SAMPLES_PER_SIDE as f64 * SAMPLE_SPACING_DEGREES;
        let elevations: Vec<f32> = (0..SAMPLES_PER_SIDE * SAMPLES_PER_SIDE)
            .map(|index| {
                let column = (index % SAMPLES_PER_SIDE) as f64 + 0.5;
                let row = (index / SAMPLES_PER_SIDE) as f64 + 0.5;
                slope_elevation(
                    west + column * SAMPLE_SPACING_DEGREES,
                    north - row * SAMPLE_SPACING_DEGREES,
                ) as f32
            })
            .collect();
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(file).unwrap();
        let side = SAMPLES_PER_SIDE as u32;
        let mut image = encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(side, side)
            .unwrap();
        let tags = image.encoder();
        tags.write_tag(
            tiff::tags::Tag::ModelPixelScaleTag,
            &[SAMPLE_SPACING_DEGREES, SAMPLE_SPACING_DEGREES, 0.0][..],
        )
        .unwrap();
        tags.write_tag(
            tiff::tags::Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, west, north, 0.0][..],
        )
        .unwrap();
        // GTRasterTypeGeoKey area, GeographicTypeGeoKey 4326
        tags.write_tag(
            tiff::tags::Tag::GeoKeyDirectoryTag,
            &[1u16, 1, 0, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326][..],
        )
        .unwrap();
        image.write_data(&elevations).unwrap();
    }

    #[test]
    fn ground_between_two_abutting_files_continues_their_slope() {
        let dir = tempfile::tempdir().unwrap();
        let width = SAMPLES_PER_SIDE as f64 * SAMPLE_SPACING_DEGREES;
        let paths = [dir.path().join("west.tif"), dir.path().join("east.tif")];
        write_slope(&paths[0], 10.0);
        write_slope(&paths[1], 10.0 + width);
        let dems = paths
            .each_ref()
            .map(|path| PlacedDem::read(path, None, u64::MAX).unwrap());

        for step in 0..=20 {
            let longitude = 10.0 + width - 0.01 + f64::from(step) * 0.001;
            let latitude = 45.1;
            let mut merged = MergedSample::UNCOVERED;
            for dem in &dems {
                if let Some(sample) = dem.sample(longitude, latitude) {
                    merged.add(&sample, SAMPLE_SPACING_DEGREES as f32);
                }
            }
            let expected = slope_elevation(longitude, latitude);
            assert!(
                (merged.elevation_metres() - expected).abs() < 0.01,
                "{longitude}: {} is not {expected}",
                merged.elevation_metres()
            );
        }
    }

    #[test]
    fn a_filled_void_gives_way_to_a_measurement_of_another_file() {
        let measured = DemSample {
            elevation: 300.0,
            weight: 1.0,
            is_measured: true,
        };
        let filled = DemSample {
            elevation: 7.0,
            weight: 1.0,
            is_measured: false,
        };
        for order in [[&measured, &filled], [&filled, &measured]] {
            let mut merged = MergedSample::UNCOVERED;
            for sample in order {
                merged.add(sample, 1.0);
            }
            assert_eq!(merged.elevation_metres(), 300.0);
        }
    }

    #[test]
    fn an_l_shaped_set_of_tiles_is_two_ranges_and_not_its_bounding_box() {
        let ranges = available_ranges(vec![(0, 4), (0, 5), (1, 4), (2, 4)]);
        let corners: Vec<[u32; 4]> = ranges
            .iter()
            .map(|range| [range.start_x, range.start_y, range.end_x, range.end_y])
            .collect();
        assert_eq!(corners, [[4, 0, 5, 0], [4, 1, 4, 2]]);
    }
}
