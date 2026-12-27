use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::IngestError;
use tiletopia_ingest::dem_wgs84::{
    DemHeights, DemSample, Egm96Geoid, PlacedDem, StoredDem, Voids, sample_count,
};
use tiletopia_terrain::global_dem::TerrainTileCoord;
use tiletopia_terrain::vertex_normals::{terrain_tile_from_ring, vertices_and_ring};

use crate::asset_failure::AssetFailure;
use crate::base_terrain::{BYTES_HELD_BY_A_BASE_TERRAIN, TerrainAccess, TerrainSurface};
use crate::global_terrain::{DEEPEST_LEVEL, GlobalGround};
use crate::job_schedule::MEMORY_LIMIT_VAR;
use crate::quantized_mesh_extensions::{
    LAND, WATER, WATER_MASK_SIDE, WaterMask, water_mask_spacing,
};
use crate::raster_files;
use crate::source_options::{HeightReference, SourceOptions};
use crate::terrain_api::{AvailableRange, TERRAIN_GRID_SIZE};
use crate::terrain_bundle::{
    BundleLayer, DEM_PEAK_BYTES_PER_SAMPLE, MAX_BUNDLE_LEVEL, UNCOVERED_GROUND_ELEVATION_METRES,
    WORLD_BOUNDS, bundle_write_failed, dem_upload_epsg, global_water_mask, level_of_spacing,
    sample_spacing_degrees, write_bundle_layer, write_bundle_tile,
};
use crate::upload::lowercase_extension;
use crate::vertical_crs_warning::VerticalCrs;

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

    fn share_of_the_ground(&self) -> f64 {
        match self.ground {
            Ground::Uncovered => 0.0,
            Ground::BetweenFiles => f64::from(self.weight.min(1.0)),
            Ground::FilledVoid | Ground::Measured => 1.0,
        }
    }
}

pub(crate) enum WaterFrom<'a> {
    Nothing,
    GlobalTerrain(&'a GlobalGround),
    SamplesAtSeaLevel,
}

pub(crate) struct DemMeaning<'a> {
    heights: DemHeights<'a>,
    mean_sea_level: Option<&'a GlobalGround>,
    base: Option<TerrainSurface>,
    water_from: WaterFrom<'a>,
}

impl<'a> DemMeaning<'a> {
    pub(crate) fn of(
        options: &SourceOptions,
        terrain: &'a TerrainAccess,
    ) -> Result<Self, AssetFailure> {
        let global_ground = terrain.global_ground.as_ref();
        let mean_sea_level = match options.height_reference {
            Some(HeightReference::MeanSeaLevel) => Some(global_ground.ok_or_else(|| {
                AssetFailure::Server(
                    "heights above mean sea level need the geoid of global terrain, which is not configured"
                        .to_string(),
                )
            })?),
            Some(HeightReference::Wgs84) | None => None,
        };
        let base = options
            .base_terrain
            .as_ref()
            .map(|base| TerrainSurface::open(base, terrain))
            .transpose()?;
        let water_from = match (options.water_at_sea_level, global_ground) {
            (Some(true), _) => WaterFrom::SamplesAtSeaLevel,
            (Some(false), _) | (None, None) => WaterFrom::Nothing,
            (None, Some(ground)) => WaterFrom::GlobalTerrain(ground),
        };
        Ok(Self {
            heights: DemHeights {
                metres_per_unit: options.metres_per_height_unit,
                ignores_the_files_datum: options.height_reference.is_some(),
                egm96_geoid: global_ground.map(|ground| ground as &dyn Egm96Geoid),
            },
            mean_sea_level,
            base,
            water_from,
        })
    }

    fn voids(&self) -> Voids {
        match self.base {
            Some(_) => Voids::Kept,
            None => Voids::Filled,
        }
    }

    fn ellipsoid_heights(
        &self,
        longitudes_and_latitudes: &[[f64; 2]],
        samples: &[MergedSample],
        level: u32,
    ) -> Result<Vec<f64>, AssetFailure> {
        let elevations: Vec<f64> = samples
            .iter()
            .map(|sample| {
                if self.base.is_some() || sample.covers_its_ground() {
                    f64::from(sample.elevation)
                } else {
                    UNCOVERED_GROUND_ELEVATION_METRES
                }
            })
            .collect();
        let mut heights = match self.mean_sea_level {
            None => elevations,
            Some(ground) => ground
                .undulations(longitudes_and_latitudes)
                .map_err(AssetFailure::Server)?
                .into_iter()
                .zip(elevations)
                .map(|(mean_sea_level, elevation)| mean_sea_level + elevation)
                .collect(),
        };
        let Some(base) = &self.base else {
            return Ok(heights);
        };
        let partly_base: Vec<usize> = (0..samples.len())
            .filter(|&index| samples[index].share_of_the_ground() < 1.0)
            .collect();
        if partly_base.is_empty() {
            return Ok(heights);
        }
        let points: Vec<[f64; 2]> = partly_base
            .iter()
            .map(|&index| longitudes_and_latitudes[index])
            .collect();
        for (&index, base_height) in partly_base
            .iter()
            .zip(base.heights_at_level(&points, level)?)
        {
            let share = samples[index].share_of_the_ground();
            heights[index] = heights[index] * share + base_height * (1.0 - share);
        }
        Ok(heights)
    }

    fn water_mask(
        &self,
        coord: &TerrainTileCoord,
        texels: Option<&[WaterTexel]>,
    ) -> Result<Option<WaterMask>, AssetFailure> {
        match self.water_from {
            WaterFrom::Nothing => Ok(None),
            WaterFrom::GlobalTerrain(ground) => global_water_mask(ground, coord),
            WaterFrom::SamplesAtSeaLevel => {
                let is_covered = |texel: &WaterTexel| *texel != WaterTexel::Uncovered;
                let base_mask = match &self.base {
                    Some(base) if !texels.is_some_and(|texels| texels.iter().all(is_covered)) => {
                        Some(base.water_mask(coord)?)
                    }
                    _ => None,
                };
                let uncovered = |index: usize| match &base_mask {
                    Some(Some(mask)) => {
                        mask.texel(index / WATER_MASK_SIDE, index % WATER_MASK_SIDE)
                    }
                    Some(None) => LAND,
                    None => WATER,
                };
                Ok(Some(WaterMask::from_texels(
                    (0..WATER_TEXELS_OF_A_TILE)
                        .map(|index| {
                            match texels.map_or(WaterTexel::Uncovered, |texels| texels[index]) {
                                WaterTexel::Uncovered => uncovered(index),
                                WaterTexel::Land => LAND,
                                WaterTexel::Water => WATER,
                            }
                        })
                        .collect(),
                )))
            }
        }
    }

    fn open_tile_bytes(&self) -> u64 {
        let samples = SAMPLES_OF_A_TILE * std::mem::size_of::<MergedSample>();
        let texels = match self.water_from {
            WaterFrom::SamplesAtSeaLevel => WATER_TEXELS_OF_A_TILE,
            WaterFrom::Nothing | WaterFrom::GlobalTerrain(_) => 0,
        };
        (samples + texels) as u64
    }
}

const WATER_TEXELS_OF_A_TILE: usize = WATER_MASK_SIDE * WATER_MASK_SIDE;

#[derive(Debug, Clone, Copy, PartialEq)]
enum WaterTexel {
    Uncovered,
    Land,
    Water,
}

struct OpenTile {
    samples: Vec<MergedSample>,
    water: Option<Vec<WaterTexel>>,
}

impl OpenTile {
    fn new(meaning: &DemMeaning<'_>) -> Self {
        Self {
            samples: vec![MergedSample::UNCOVERED; SAMPLES_OF_A_TILE],
            water: matches!(meaning.water_from, WaterFrom::SamplesAtSeaLevel)
                .then(|| vec![WaterTexel::Uncovered; WATER_TEXELS_OF_A_TILE]),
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
    fn reached_ranges(&self, level: u32) -> Vec<AvailableRange> {
        let vertex_step = 180.0 / 2f64.powi(level as i32) / f64::from(TERRAIN_GRID_SIZE - 1);
        self.ranges_within(level, self.reached_bounds(), vertex_step)
    }

    fn tiles_within(&self, level: u32, margin: f64) -> Vec<TerrainTileCoord> {
        self.ranges_within(level, self.bounds, margin)
            .into_iter()
            .flat_map(|range| {
                (range.start_y..=range.end_y)
                    .flat_map(move |y| (range.start_x..=range.end_x).map(move |x| (x, y)))
            })
            .map(|(x, y)| TerrainTileCoord { zoom: level, x, y })
            .collect()
    }

    fn ranges_within(&self, level: u32, bounds: [f64; 4], margin: f64) -> Vec<AvailableRange> {
        let span = 180.0 / 2f64.powi(level as i32);
        let (x_tiles, y_tiles) = TerrainTileCoord::grid_at_zoom(level);
        let [west, south, east, north] = bounds;
        let range = |low: f64, high: f64, tiles: u32| {
            let first = (low / span).floor().max(0.0);
            let last = ((high / span).ceil() - 1.0).min(f64::from(tiles - 1));
            (first <= last).then_some((first as u32, last as u32))
        };
        let Some((start_y, end_y)) = range(south - margin + 90.0, north + margin + 90.0, y_tiles)
        else {
            return Vec::new();
        };
        [-360.0, 0.0, 360.0]
            .into_iter()
            .filter_map(|turn| {
                let (start_x, end_x) = range(
                    west - margin + turn + 180.0,
                    east + margin + turn + 180.0,
                    x_tiles,
                )?;
                Some(AvailableRange {
                    start_x,
                    start_y,
                    end_x,
                    end_y,
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct FilesOfTile {
    first: usize,
    last: usize,
}

// 682 tiles, whose vertices are 20 km apart at the equator
const DEEPEST_LEVEL_OF_THE_WHOLE_EARTH: u32 = 4;
const TILES_OF_BASE_AROUND_A_DEM: f64 = 2.0;

fn global_tiles_around(outlines: &[DemOutline]) -> Vec<TerrainTileCoord> {
    let mut tiles: Vec<TerrainTileCoord> = (0..=DEEPEST_LEVEL_OF_THE_WHOLE_EARTH)
        .flat_map(|level| TerrainTileCoord::tiles_in_bounds(level, WORLD_BOUNDS))
        .collect();
    for outline in outlines {
        let deepest = level_of_spacing(outline.spacing).min(DEEPEST_LEVEL);
        for level in DEEPEST_LEVEL_OF_THE_WHOLE_EARTH + 1..=deepest {
            let margin = TILES_OF_BASE_AROUND_A_DEM * 180.0 / 2f64.powi(level as i32);
            tiles.extend(outline.tiles_within(level, margin));
        }
    }
    tiles
}

struct TilePlan {
    files_of_tile: HashMap<TileKey, Option<FilesOfTile>>,
    deepest_level: u32,
}

impl TilePlan {
    fn of(outlines: &[DemOutline], base: Option<&TerrainSurface>) -> Result<Self, AssetFailure> {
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
        let base_tiles = match base {
            None => Vec::new(),
            Some(TerrainSurface::Global(_)) => global_tiles_around(outlines),
            Some(TerrainSurface::Bundle(bundle)) => bundle.tiles()?,
        };
        for coord in &base_tiles {
            deepest_level = deepest_level.max(coord.zoom);
            files_of_tile.insert(tile_key(coord), None);
        }
        let mut plan = Self {
            files_of_tile,
            deepest_level,
        };
        for (file, outline) in outlines.iter().enumerate() {
            for coord in plan.tiles_reached_by(outline) {
                let files = plan
                    .files_of_tile
                    .get_mut(&tile_key(&coord))
                    .expect("a reached tile is in the plan");
                *files = Some(FilesOfTile {
                    first: files.map_or(file, |files| files.first),
                    last: file,
                });
            }
        }
        Ok(plan)
    }

    fn tiles_reached_by(&self, outline: &DemOutline) -> Vec<TerrainTileCoord> {
        let ranges: Vec<Vec<AvailableRange>> = (0..=self.deepest_level)
            .map(|level| outline.reached_ranges(level))
            .collect();
        let mut tiles: Vec<TerrainTileCoord> = self
            .files_of_tile
            .keys()
            .filter(|(level, x, y)| {
                ranges[*level as usize].iter().any(|range| {
                    (range.start_x..=range.end_x).contains(x)
                        && (range.start_y..=range.end_y).contains(y)
                })
            })
            .map(|&(zoom, x, y)| TerrainTileCoord { zoom, x, y })
            .collect();
        tiles.sort_by_key(tile_key);
        tiles
    }

    fn most_bytes_open(&self, file_count: usize, bytes: u64) -> u64 {
        let mut opened = vec![0u64; file_count];
        let mut closed = vec![0u64; file_count];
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

pub(crate) fn merged_dem_bytes(
    paths: &[PathBuf],
    options: &SourceOptions,
) -> Result<u64, IngestError> {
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
    // water texels of an open tile take as much as its samples
    let open_tile_bytes = match options.water_at_sea_level {
        Some(true) => 2.0 * open_tile_bytes,
        _ => open_tile_bytes,
    };
    let base_terrain_bytes = match options.base_terrain {
        Some(_) => BYTES_HELD_BY_A_BASE_TERRAIN,
        None => 0,
    };
    Ok(most_samples
        .saturating_mul(DEM_PEAK_BYTES_PER_SAMPLE)
        .saturating_add(open_tile_bytes as u64)
        .saturating_add(base_terrain_bytes))
}

fn read_placement(
    path: &Path,
    fallback_source_epsg: Option<u32>,
    max_samples: u64,
) -> Result<PlacedDem, IngestError> {
    let heights = DemHeights {
        metres_per_unit: Some(1.0),
        ignores_the_files_datum: true,
        egm96_geoid: None,
    };
    PlacedDem::read(
        path,
        fallback_source_epsg,
        max_samples,
        Voids::Kept,
        heights,
    )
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
        let dem = read_placement(path, fallback_source_epsg, max_samples)?;
        outlines.push(DemOutline {
            path: path.clone(),
            bounds: dem.bounds_degrees(),
            spacing: sample_spacing_degrees(dem.bounds_degrees(), dem.width(), dem.height()),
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

pub(crate) fn bounds_around(all_bounds: impl Iterator<Item = [f64; 4]>) -> [f64; 4] {
    const NOWHERE: [f64; 4] = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    all_bounds.fold(NOWHERE, |[west, south, east, north], bounds| {
        [
            west.min(bounds[0]),
            south.min(bounds[1]),
            east.max(bounds[2]),
            north.max(bounds[3]),
        ]
    })
}

pub(crate) struct MergedDems<'a> {
    meaning: DemMeaning<'a>,
    outlines: Vec<DemOutline>,
    stored_dems: Vec<StoredDem>,
    fallback_source_epsg: Option<u32>,
    max_samples: u64,
    finest_spacing_degrees: [f64; 2],
}

impl<'a> MergedDems<'a> {
    pub(crate) fn open(
        paths: &[PathBuf],
        upload_crs: Option<&str>,
        meaning: DemMeaning<'a>,
        max_bytes_held: u64,
    ) -> Result<Self, AssetFailure> {
        let fallback_source_epsg = dem_upload_epsg(upload_crs)?;
        let max_samples = max_bytes_held / DEM_PEAK_BYTES_PER_SAMPLE;
        let mut finest_spacing_degrees = [f64::INFINITY; 2];
        let mut outlines = Vec::with_capacity(paths.len());
        let mut stored_dems = Vec::with_capacity(paths.len());
        for path in paths {
            let dem = StoredDem::open(path, fallback_source_epsg, max_samples)?;
            let [west, south, east, north] = dem.bounds_degrees();
            let spacing = [
                (east - west) / (dem.width() - 1) as f64,
                (north - south) / (dem.height() - 1) as f64,
            ];
            for axis in 0..2 {
                finest_spacing_degrees[axis] = finest_spacing_degrees[axis].min(spacing[axis]);
            }
            outlines.push(DemOutline {
                path: path.clone(),
                bounds: dem.bounds_degrees(),
                spacing: sample_spacing_degrees(dem.bounds_degrees(), dem.width(), dem.height()),
            });
            stored_dems.push(dem);
        }
        Ok(Self {
            meaning,
            outlines,
            stored_dems,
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
            let dem = PlacedDem::read(
                &outline.path,
                self.fallback_source_epsg,
                self.max_samples,
                self.meaning.voids(),
                self.meaning.heights,
            )?;
            for (sample, [longitude, latitude]) in samples.iter_mut().zip(longitudes_and_latitudes)
            {
                if let Some(found) = dem.sample(*longitude, *latitude) {
                    sample.add(&found, outline.spacing as f32);
                }
            }
        }
        self.ellipsoid_heights(longitudes_and_latitudes, &samples)
    }

    pub(crate) fn reached_bounds(&self) -> [f64; 4] {
        bounds_around(self.outlines.iter().map(DemOutline::reached_bounds))
    }

    pub(crate) fn vertical_crs(&self) -> Result<VerticalCrs, AssetFailure> {
        let is_named_in_each_file: Vec<bool> = (self.stored_dems.iter())
            .map(|dem| dem.names_vertical_crs(self.meaning.heights))
            .collect::<Result<_, _>>()?;
        Ok(VerticalCrs::of_terrain(&is_named_in_each_file))
    }

    pub(crate) fn measured_elevations(
        &self,
        longitudes_and_latitudes: &[[f64; 2]],
    ) -> Result<Vec<Option<f64>>, AssetFailure> {
        let mut samples = vec![MergedSample::UNCOVERED; longitudes_and_latitudes.len()];
        for (dem, outline) in self.stored_dems.iter().zip(&self.outlines) {
            let [west, south, east, north] = outline.reached_bounds();
            let (reached, places): (Vec<&mut MergedSample>, Vec<[f64; 2]>) = samples
                .iter_mut()
                .zip(longitudes_and_latitudes)
                .filter(|(_, [longitude, latitude])| {
                    (west..=east).contains(longitude) && (south..=north).contains(latitude)
                })
                .unzip();
            if places.is_empty() {
                continue;
            }
            let found = dem.measured_samples(&places, self.meaning.heights)?;
            for (sample, found) in reached.into_iter().zip(found) {
                if let Some(found) = found {
                    sample.add(&found, outline.spacing as f32);
                }
            }
        }
        self.ellipsoid_heights(longitudes_and_latitudes, &samples)
    }

    fn ellipsoid_heights(
        &self,
        longitudes_and_latitudes: &[[f64; 2]],
        samples: &[MergedSample],
    ) -> Result<Vec<Option<f64>>, AssetFailure> {
        let heights =
            self.meaning
                .ellipsoid_heights(longitudes_and_latitudes, samples, MAX_BUNDLE_LEVEL)?;
        Ok(samples
            .iter()
            .zip(heights)
            .map(|(sample, height)| {
                (self.meaning.base.is_some() || sample.covers_its_ground()).then_some(height)
            })
            .collect())
    }
}

fn add_file_to_tile(tile: &mut OpenTile, coord: &TerrainTileCoord, dem: &PlacedDem, spacing: f32) {
    if let Some(texels) = &mut tile.water {
        let [west, _, _, north] = coord.bounds();
        let step = water_mask_spacing(coord);
        for (index, texel) in texels.iter_mut().enumerate() {
            let longitude = west + ((index % WATER_MASK_SIDE) as f64 + 0.5) * step;
            let latitude = north - ((index / WATER_MASK_SIDE) as f64 + 0.5) * step;
            let Some(is_water) = dem.nearest_is_at_sea_level(longitude, latitude) else {
                continue;
            };
            if !is_water {
                *texel = WaterTexel::Land;
            } else if *texel == WaterTexel::Uncovered {
                *texel = WaterTexel::Water;
            }
        }
    }
    for (vertex, sample) in vertices_and_ring(coord, TERRAIN_GRID_SIZE)
        .into_iter()
        .zip(&mut tile.samples)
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
    tile: &OpenTile,
    meaning: &DemMeaning<'_>,
) -> Result<(), AssetFailure> {
    let ring = vertices_and_ring(coord, TERRAIN_GRID_SIZE);
    let (points, samples): (Vec<[f64; 2]>, Vec<MergedSample>) = ring
        .iter()
        .zip(&tile.samples)
        .filter_map(|(vertex, sample)| Some(((*vertex)?, *sample)))
        .unzip();
    let mut heights = meaning
        .ellipsoid_heights(&points, &samples, coord.zoom)?
        .into_iter();
    let elevations: Vec<f64> = ring
        .iter()
        .map(|vertex| match vertex {
            Some(_) => heights.next().expect("a height for every vertex"),
            None => 0.0,
        })
        .collect();
    let mesh = terrain_tile_from_ring(coord, TERRAIN_GRID_SIZE, &elevations);
    let water_mask = meaning.water_mask(coord, tile.water.as_deref())?;
    write_bundle_tile(dir, &mesh, coord, water_mask.as_ref())
}

pub(crate) fn write_merged_dem_bundle(
    paths: &[PathBuf],
    output_dir: &Path,
    upload_crs: Option<&str>,
    max_bytes_held: u64,
    meaning: &DemMeaning<'_>,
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
    let plan = TilePlan::of(&outlines, meaning.base.as_ref())?;
    let most_bytes_open = plan.most_bytes_open(outlines.len(), meaning.open_tile_bytes());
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

    std::fs::create_dir_all(output_dir).map_err(bundle_write_failed)?;
    let unreached: Vec<TerrainTileCoord> = plan
        .files_of_tile
        .iter()
        .filter(|(_, files)| files.is_none())
        .map(|(&(zoom, x, y), _)| TerrainTileCoord { zoom, x, y })
        .collect();
    let share_unreached = unreached.len() as f64 / plan.files_of_tile.len() as f64;
    let merging_starts = 0.2 + 0.8 * share_unreached;
    let written_unreached = progress
        .part(0.2..merging_starts)
        .steps(unreached.len().max(1));
    unreached
        .par_iter()
        .try_for_each(|coord| -> Result<(), AssetFailure> {
            match &meaning.base {
                Some(TerrainSurface::Bundle(bundle)) => bundle.link_tile(coord, output_dir)?,
                Some(TerrainSurface::Global(_)) | None => {
                    write_merged_tile(output_dir, coord, &OpenTile::new(meaning), meaning)?;
                }
            }
            Ok(written_unreached.finish(1)?)
        })?;

    let merging = progress.part(merging_starts..1.0);
    let mut open_tiles: HashMap<TileKey, OpenTile> = HashMap::new();
    for (file, outline) in outlines.iter().enumerate() {
        let file_progress = merging
            .part(file as f64 / outlines.len() as f64..(file + 1) as f64 / outlines.len() as f64);
        let dem = PlacedDem::read(
            &outline.path,
            fallback_source_epsg,
            max_samples,
            meaning.voids(),
            meaning.heights,
        )?;
        let reached: Vec<(TerrainTileCoord, FilesOfTile)> = plan
            .tiles_reached_by(outline)
            .into_iter()
            .map(|coord| {
                let files = plan.files_of_tile[&tile_key(&coord)];
                (
                    coord,
                    files.expect("the plan names the files of a reached tile"),
                )
            })
            .collect();
        let sampled_tiles = file_progress.steps(reached.len().max(1));
        for tiles in reached.chunks(TILES_SAMPLED_AT_ONCE) {
            let started: Vec<(&TerrainTileCoord, bool, Option<OpenTile>)> = tiles
                .iter()
                .map(|(coord, files)| {
                    let open_tile = open_tiles.remove(&tile_key(coord));
                    (coord, files.last == file, open_tile)
                })
                .collect();
            let still_open = started
                .into_par_iter()
                .map(|(coord, is_last_file, open_tile)| {
                    let mut tile = open_tile.unwrap_or_else(|| OpenTile::new(meaning));
                    add_file_to_tile(&mut tile, coord, &dem, outline.spacing as f32);
                    sampled_tiles.finish(1)?;
                    if !is_last_file {
                        return Ok(Some((tile_key(coord), tile)));
                    }
                    write_merged_tile(output_dir, coord, &tile, meaning)?;
                    Ok(None)
                })
                .collect::<Result<Vec<_>, AssetFailure>>()?;
            open_tiles.extend(still_open.into_iter().flatten());
        }
    }

    let covered_bounds = outlines.iter().fold(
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
    let has_vertex_normals = match &meaning.base {
        Some(TerrainSurface::Bundle(bundle)) => bundle.has_vertex_normals,
        Some(TerrainSurface::Global(_)) | None => true,
    };
    let base_credit = meaning.base.as_ref().map(TerrainSurface::credit);
    let water_credit = match meaning.water_from {
        WaterFrom::GlobalTerrain(ground) => Some(ground.credits().join(", ")),
        WaterFrom::Nothing | WaterFrom::SamplesAtSeaLevel => None,
    };
    let mut credits: Vec<String> = base_credit
        .into_iter()
        .chain(water_credit)
        .filter(|credit| !credit.is_empty())
        .collect();
    credits.dedup();
    let layer = BundleLayer {
        bounds: match meaning.base {
            Some(_) => WORLD_BOUNDS,
            None => covered_bounds,
        },
        available: plan.available(),
        has_vertex_normals,
        has_water_masks: !matches!(meaning.water_from, WaterFrom::Nothing),
        attribution: credits.join(", "),
    };
    write_bundle_layer(output_dir, layer).map_err(bundle_write_failed)?;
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
        let dems = paths.each_ref().map(|path| {
            PlacedDem::read(path, None, u64::MAX, Voids::Filled, DemHeights::default()).unwrap()
        });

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
            assert!(merged.covers_its_ground(), "{longitude}");
            assert!(
                (f64::from(merged.elevation) - expected).abs() < 0.01,
                "{longitude}: {} is not {expected}",
                merged.elevation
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
            assert_eq!(merged.elevation, 300.0);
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
