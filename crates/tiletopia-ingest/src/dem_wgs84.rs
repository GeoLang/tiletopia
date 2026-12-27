use crate::crs_detect::{WGS84_GEODETIC_EPSG, detect_crs_from_geotiff, height_axis_of_geotiff};
use crate::tiff_reader::{self, ChunkedGrid, GridLayout};
use crate::{Heightmap, IngestError, dted_reader, read_heightmap};
use rayon::prelude::*;
use std::path::{Path, PathBuf};
use tiletopia_core::crs::{Coord3D, CrsDef, ReprojError, Route, Transformer};
use tiletopia_core::height_axis::{EllipsoidHeights, HeightAxis};

fn lowercase_extension(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_lowercase()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_geotiff(path: &Path) -> bool {
    matches!(lowercase_extension(path).as_str(), "tif" | "tiff")
}

pub fn sample_count(path: &Path) -> Result<u64, IngestError> {
    if is_geotiff(path) {
        let layout = tiff_reader::grid_layout(path)?;
        return Ok(layout.width as u64 * layout.height as u64);
    }
    match lowercase_extension(path).as_str() {
        "hgt" => Ok(std::fs::metadata(path)?.len() / 2),
        "dt0" | "dt1" | "dt2" => {
            let (width, height) = dted_reader::dimensions(path)?;
            Ok(width as u64 * height as u64)
        }
        other => Err(IngestError::UnsupportedFormat(other.to_string())),
    }
}

pub trait Egm96Geoid: Sync {
    fn undulations(&self, longitudes_and_latitudes: &[[f64; 2]]) -> Result<Vec<f64>, String>;
}

#[derive(Clone, Copy, Default)]
pub struct DemHeights<'a> {
    pub metres_per_unit: Option<f64>,
    pub ignores_the_files_datum: bool,
    pub egm96_geoid: Option<&'a dyn Egm96Geoid>,
}

struct SourceDem {
    // voids are NaN, the bounds run through the outer samples, and the heights are metres above the file's datum
    grid: Heightmap,
    epsg: u32,
    height_axis: Option<HeightAxis>,
}

enum ToEllipsoid<'a> {
    Egm96 {
        geoid: &'a dyn Egm96Geoid,
        to_wgs84: Route,
    },
    Projicio(Box<EllipsoidHeights>),
}

impl ToEllipsoid<'_> {
    fn convert(&self, path: &Path, points: &[Coord3D]) -> Result<Vec<f64>, IngestError> {
        let heights: Result<Vec<f64>, IngestError> = match self {
            Self::Egm96 { geoid, to_wgs84 } => {
                let places = points
                    .iter()
                    .map(|&point| to_wgs84.apply(point).map(|placed| [placed.x, placed.y]))
                    .collect::<Result<Vec<_>, _>>()?;
                let undulations = geoid
                    .undulations(&places)
                    .map_err(|reason| IngestError::Io(std::io::Error::other(reason)))?;
                Ok(points
                    .iter()
                    .zip(undulations)
                    .map(|(point, undulation)| point.z + undulation)
                    .collect())
            }
            Self::Projicio(heights) => points
                .iter()
                .map(|&point| heights.of(point).map_err(IngestError::from))
                .collect(),
        };
        heights.map_err(|error| match error {
            IngestError::Reprojection(error) => cannot_convert_heights(path, error),
            other => other,
        })
    }
}

fn cannot_convert_heights(path: &Path, error: ReprojError) -> IngestError {
    IngestError::DemRefused(format!(
        "dem_vertical_crs_unsupported: {}: {error}: height_reference, or heightReference on an Ion upload, replaces the vertical datum of the file",
        file_name(path)
    ))
}

impl<'a> DemHeights<'a> {
    fn metres_per_unit_of(&self, axis: Option<&HeightAxis>) -> f64 {
        self.metres_per_unit
            .or(axis.map(|axis| axis.metres_per_unit))
            .unwrap_or(1.0)
    }

    fn ellipsoid_conversion(
        &self,
        path: &Path,
        source_epsg: u32,
        axis: Option<&HeightAxis>,
    ) -> Result<Option<ToEllipsoid<'a>>, IngestError> {
        let Some(axis) = axis else {
            return Ok(None);
        };
        if self.ignores_the_files_datum || axis.is_above_ellipsoid() {
            return Ok(None);
        }
        let refuse = |error: ReprojError| cannot_convert_heights(path, error);
        let source_crs = CrsDef::Epsg(source_epsg);
        Ok(Some(match self.egm96_geoid {
            Some(geoid) if axis.is_above_egm96() => ToEllipsoid::Egm96 {
                geoid,
                to_wgs84: Transformer::new(source_crs, CrsDef::Epsg(WGS84_GEODETIC_EPSG))
                    .route()
                    .map_err(refuse)?,
            },
            _ => ToEllipsoid::Projicio(Box::new(
                EllipsoidHeights::new(&source_crs, axis).map_err(refuse)?,
            )),
        }))
    }

    fn axis_of_geotiff(
        &self,
        path: &Path,
        source_epsg: u32,
    ) -> Result<Option<HeightAxis>, IngestError> {
        if self.ignores_the_files_datum && self.metres_per_unit.is_some() {
            return Ok(None);
        }
        height_axis_of_geotiff(path, source_epsg).map_err(|error| match error {
            IngestError::Reprojection(error) => cannot_convert_heights(path, error),
            other => other,
        })
    }
}

impl SourceDem {
    fn convert_to_ellipsoid_heights(
        &mut self,
        path: &Path,
        heights: DemHeights<'_>,
    ) -> Result<(), IngestError> {
        let axis = self.height_axis.as_ref();
        let Some(to_ellipsoid) = heights.ellipsoid_conversion(path, self.epsg, axis)? else {
            return Ok(());
        };
        let [west, south, east, north] = self.grid.bounds;
        let (width, height) = (self.grid.width, self.grid.height);
        let columns: Vec<f64> = axis_positions(west, east, width).collect();
        let rows: Vec<f64> = axis_positions(north, south, height).collect();
        self.grid
            .elevations
            .par_chunks_mut(width)
            .zip(&rows)
            .try_for_each(|(elevations, &y)| {
                let (measured, points): (Vec<&mut f64>, Vec<Coord3D>) = elevations
                    .iter_mut()
                    .zip(&columns)
                    .filter(|(elevation, _)| !elevation.is_nan())
                    .map(|(elevation, &x)| {
                        let z = *elevation;
                        (elevation, Coord3D { x, y, z })
                    })
                    .unzip();
                let converted = to_ellipsoid.convert(path, &points)?;
                for (elevation, converted) in measured.into_iter().zip(converted) {
                    *elevation = converted;
                }
                Ok(())
            })
    }
}

fn check_size(path: &Path, width: usize, height: usize) -> Result<(), IngestError> {
    if width < 2 || height < 2 {
        return Err(IngestError::DemRefused(format!(
            "dem_too_small: {} is {width} x {height} samples, and a grid needs at least 2 x 2",
            file_name(path)
        )));
    }
    Ok(())
}

fn check_order(path: &Path, bounds: [f64; 4]) -> Result<(), IngestError> {
    let [west, south, east, north] = bounds;
    if !(west < east && south < north) {
        return Err(bad_bounds(path, bounds));
    }
    Ok(())
}

fn read_source_dem(
    path: &Path,
    fallback_source_epsg: Option<u32>,
    max_samples: u64,
    heights: DemHeights<'_>,
) -> Result<SourceDem, IngestError> {
    let samples = sample_count(path)?;
    if samples > max_samples {
        return Err(IngestError::DemRefused(format!(
            "dem_too_large: {} has {samples} samples and the limit is {max_samples}",
            file_name(path)
        )));
    }

    let geotiff = if is_geotiff(path) {
        Some(checked_geotiff(path, fallback_source_epsg)?)
    } else {
        None
    };

    let mut dem = read_heightmap(path)?;
    check_size(path, dem.width, dem.height)?;
    mark_voids(&mut dem);
    if dem.elevations.iter().all(|elevation| elevation.is_nan()) {
        return Err(IngestError::DemRefused(format!(
            "dem_no_elevations: every sample in {} is a void",
            file_name(path)
        )));
    }

    let (epsg, height_axis) = match geotiff {
        Some((layout, source_epsg)) => {
            dem.bounds = outer_sample_bounds(dem.bounds, &layout);
            (source_epsg, heights.axis_of_geotiff(path, source_epsg)?)
        }
        // HGT and DTED are geographic by format, with their outer samples on the bounds
        None => (WGS84_GEODETIC_EPSG, None),
    };
    let metres_per_unit = heights.metres_per_unit_of(height_axis.as_ref());
    for elevation in &mut dem.elevations {
        *elevation *= metres_per_unit;
    }

    check_order(path, dem.bounds)?;
    Ok(SourceDem {
        grid: dem,
        epsg,
        height_axis,
    })
}

fn fill_voids(path: &Path, dem: &mut Heightmap) {
    let filled_void_count = fill_voids_from_nearest_samples(dem);
    if filled_void_count > 0 {
        tracing::warn!(
            "{}: filled {filled_void_count} void samples from their nearest valid samples",
            file_name(path)
        );
    }
}

fn check_degrees(path: &Path, bounds: [f64; 4]) -> Result<(), IngestError> {
    let [west, south, east, north] = bounds;
    if !(-180.0 <= west && west < east && east <= 180.0)
        || !(-90.0 <= south && south < north && north <= 90.0)
    {
        return Err(bad_bounds(path, bounds));
    }
    Ok(())
}

pub fn read_dem_wgs84(
    path: &Path,
    fallback_source_epsg: Option<u32>,
    max_samples: u64,
    heights: DemHeights<'_>,
) -> Result<Heightmap, IngestError> {
    let mut source = read_source_dem(path, fallback_source_epsg, max_samples, heights)?;
    fill_voids(path, &mut source.grid);
    source.convert_to_ellipsoid_heights(path, heights)?;
    let SourceDem {
        grid: mut dem,
        epsg,
        ..
    } = source;
    if epsg != WGS84_GEODETIC_EPSG {
        dem = reproject(dem, epsg)?;
    }
    check_degrees(path, dem.bounds)?;
    Ok(dem)
}

pub struct DemSample {
    pub elevation: f64,
    // 1 between the outer samples, falling to 0 one sample spacing past them, or beside a kept void
    pub weight: f64,
    pub is_measured: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Voids {
    Filled,
    Kept,
}

#[derive(Clone, Copy)]
struct GridExtent {
    width: usize,
    height: usize,
    bounds_of_outer_samples: [f64; 4],
}

impl GridExtent {
    fn of(grid: &Heightmap) -> Self {
        Self {
            width: grid.width,
            height: grid.height,
            bounds_of_outer_samples: grid.bounds,
        }
    }

    fn corners_around(&self, [column, row]: [f64; 2]) -> Option<CornersOfPlace> {
        let last_column = (self.width - 1) as f64;
        let last_row = (self.height - 1) as f64;
        let nearest_column = column.clamp(0.0, last_column);
        let nearest_row = row.clamp(0.0, last_row);
        let weight = (1.0 - (column - nearest_column).abs()).max(0.0)
            * (1.0 - (row - nearest_row).abs()).max(0.0);
        // projections with no answer for the point give NaN
        if weight.is_nan() || weight == 0.0 {
            return None;
        }
        let (left, top) = (nearest_column.floor(), nearest_row.floor());
        let (from_left, from_top) = (nearest_column - left, nearest_row - top);
        let corner = |along: usize, down: usize| GridCorner {
            column: left as usize + along,
            row: top as usize + down,
            weight: [1.0 - from_left, from_left][along] * [1.0 - from_top, from_top][down],
        };
        Some(CornersOfPlace {
            weight,
            corners: [corner(0, 0), corner(1, 0), corner(0, 1), corner(1, 1)],
        })
    }
}

#[derive(Clone, Copy)]
struct GridCorner {
    column: usize,
    row: usize,
    weight: f64,
}

struct CornersOfPlace {
    weight: f64,
    corners: [GridCorner; 4],
}

impl CornersOfPlace {
    fn weighted(&self) -> impl Iterator<Item = GridCorner> {
        self.corners
            .into_iter()
            .filter(|corner| corner.weight != 0.0)
    }
}

struct GridPlacement {
    extent: GridExtent,
    to_source: Option<Route>,
    bounds_degrees: [f64; 4],
}

impl GridPlacement {
    fn new(path: &Path, extent: GridExtent, epsg: u32) -> Result<Self, IngestError> {
        let (bounds_degrees, to_source) = if epsg == WGS84_GEODETIC_EPSG {
            (extent.bounds_of_outer_samples, None)
        } else {
            let to_source = Transformer::new(CrsDef::Epsg(WGS84_GEODETIC_EPSG), CrsDef::Epsg(epsg))
                .route()
                .map_err(|error| cannot_reproject(epsg, error))?;
            (bounds_in_degrees(extent, epsg)?, Some(to_source))
        };
        check_degrees(path, bounds_degrees)?;
        Ok(Self {
            extent,
            to_source,
            bounds_degrees,
        })
    }

    fn column_and_row(&self, longitude: f64, latitude: f64) -> Option<[f64; 2]> {
        let (x, y) = match &self.to_source {
            None => (longitude, latitude),
            Some(route) => {
                let source = route
                    .apply(Coord3D {
                        x: longitude,
                        y: latitude,
                        z: 0.0,
                    })
                    .ok()?;
                (source.x, source.y)
            }
        };
        let [west, south, east, north] = self.extent.bounds_of_outer_samples;
        Some([
            (x - west) / (east - west) * (self.extent.width - 1) as f64,
            (north - y) / (north - south) * (self.extent.height - 1) as f64,
        ])
    }

    fn source_position(&self, [column, row]: [f64; 2]) -> [f64; 2] {
        let [west, south, east, north] = self.extent.bounds_of_outer_samples;
        [
            west + column / (self.extent.width - 1) as f64 * (east - west),
            north - row / (self.extent.height - 1) as f64 * (north - south),
        ]
    }
}

pub struct PlacedDem {
    grid: Heightmap,
    is_void: Vec<bool>,
    is_at_sea_level: Vec<bool>,
    voids: Voids,
    placement: GridPlacement,
}

// float DEMs written through a reprojection have their sea a rounding step from 0
const SEA_LEVEL_TOLERANCE_METRES: f64 = 0.005;

impl PlacedDem {
    pub fn read(
        path: &Path,
        fallback_source_epsg: Option<u32>,
        max_samples: u64,
        voids: Voids,
        heights: DemHeights<'_>,
    ) -> Result<Self, IngestError> {
        let mut source = read_source_dem(path, fallback_source_epsg, max_samples, heights)?;
        let where_elevation = |grid: &Heightmap, matches: fn(f64) -> bool| -> Vec<bool> {
            grid.elevations
                .iter()
                .map(|&value| matches(value))
                .collect()
        };
        let is_void = where_elevation(&source.grid, f64::is_nan);
        if voids == Voids::Filled {
            fill_voids(path, &mut source.grid);
        }
        let is_at_sea_level = where_elevation(&source.grid, |elevation| {
            elevation.abs() < SEA_LEVEL_TOLERANCE_METRES
        });
        source.convert_to_ellipsoid_heights(path, heights)?;
        let SourceDem { grid, epsg, .. } = source;
        let placement = GridPlacement::new(path, GridExtent::of(&grid), epsg)?;
        Ok(Self {
            grid,
            is_void,
            is_at_sea_level,
            voids,
            placement,
        })
    }

    pub fn width(&self) -> usize {
        self.grid.width
    }

    pub fn height(&self) -> usize {
        self.grid.height
    }

    pub fn bounds_degrees(&self) -> [f64; 4] {
        self.placement.bounds_degrees
    }

    pub fn nearest_is_at_sea_level(&self, longitude: f64, latitude: f64) -> Option<bool> {
        let [column, row] = self
            .placement
            .column_and_row(longitude, latitude)?
            .map(f64::round);
        let is_on_the_grid = (0.0..self.grid.width as f64).contains(&column)
            && (0.0..self.grid.height as f64).contains(&row);
        if !is_on_the_grid {
            return None;
        }
        let index = row as usize * self.grid.width + column as usize;
        self.grid.elevations[index]
            .is_finite()
            .then_some(self.is_at_sea_level[index])
    }

    pub fn sample(&self, longitude: f64, latitude: f64) -> Option<DemSample> {
        let cell = self.placement.column_and_row(longitude, latitude)?;
        let around = self.placement.extent.corners_around(cell)?;
        let mut elevation = 0.0;
        let mut found_weight = 0.0;
        let mut is_measured = true;
        for corner in around.weighted() {
            let index = corner.row * self.grid.width + corner.column;
            if self.grid.elevations[index].is_nan() {
                continue;
            }
            is_measured &= !self.is_void[index];
            elevation += self.grid.elevations[index] * corner.weight;
            found_weight += corner.weight;
        }
        if found_weight == 0.0 || (self.voids == Voids::Filled && found_weight < 1.0 - 1e-9) {
            return None;
        }
        Some(DemSample {
            elevation: elevation / found_weight,
            weight: around.weight * found_weight,
            is_measured,
        })
    }
}

pub struct StoredDem {
    path: PathBuf,
    epsg: u32,
    nodata: Option<f64>,
    max_samples: u64,
    placement: GridPlacement,
}

impl StoredDem {
    pub fn open(
        path: &Path,
        fallback_source_epsg: Option<u32>,
        max_samples: u64,
    ) -> Result<Self, IngestError> {
        let (placement, epsg, nodata) = if is_geotiff(path) {
            let (layout, epsg) = checked_geotiff(path, fallback_source_epsg)?;
            check_size(path, layout.width, layout.height)?;
            let extent = GridExtent {
                width: layout.width,
                height: layout.height,
                bounds_of_outer_samples: outer_sample_bounds(layout.bounds, &layout),
            };
            check_order(path, extent.bounds_of_outer_samples)?;
            let placement = GridPlacement::new(path, extent, epsg)?;
            (placement, epsg, layout.nodata)
        } else {
            let heights = DemHeights::default();
            let dem = PlacedDem::read(path, None, max_samples, Voids::Kept, heights)?;
            (dem.placement, WGS84_GEODETIC_EPSG, None)
        };
        Ok(Self {
            path: path.to_path_buf(),
            epsg,
            nodata,
            max_samples,
            placement,
        })
    }

    pub fn width(&self) -> usize {
        self.placement.extent.width
    }

    pub fn height(&self) -> usize {
        self.placement.extent.height
    }

    pub fn bounds_degrees(&self) -> [f64; 4] {
        self.placement.bounds_degrees
    }

    pub fn names_vertical_crs(&self, heights: DemHeights<'_>) -> Result<bool, IngestError> {
        if heights.ignores_the_files_datum {
            return Ok(true);
        }
        if !is_geotiff(&self.path) {
            return Ok(false);
        }
        let axis = heights.axis_of_geotiff(&self.path, self.epsg)?;
        Ok(axis.is_some_and(|axis| axis.names_a_datum))
    }

    pub fn measured_samples(
        &self,
        longitudes_and_latitudes: &[[f64; 2]],
        heights: DemHeights<'_>,
    ) -> Result<Vec<Option<DemSample>>, IngestError> {
        if !is_geotiff(&self.path) {
            let dem = PlacedDem::read(&self.path, None, self.max_samples, Voids::Kept, heights)?;
            return Ok(longitudes_and_latitudes
                .par_iter()
                .map(|[longitude, latitude]| dem.sample(*longitude, *latitude))
                .collect());
        }
        let cells: Vec<Option<[f64; 2]>> = longitudes_and_latitudes
            .par_iter()
            .map(|[longitude, latitude]| self.placement.column_and_row(*longitude, *latitude))
            .collect();
        let mut samples = self.blended_samples(&cells)?;

        let axis = heights.axis_of_geotiff(&self.path, self.epsg)?;
        let metres_per_unit = heights.metres_per_unit_of(axis.as_ref());
        let to_ellipsoid = heights.ellipsoid_conversion(&self.path, self.epsg, axis.as_ref())?;
        const PLACES_CONVERTED_AT_ONCE: usize = 4096;
        samples
            .par_chunks_mut(PLACES_CONVERTED_AT_ONCE)
            .zip(cells.par_chunks(PLACES_CONVERTED_AT_ONCE))
            .try_for_each(|(samples, cells)| -> Result<(), IngestError> {
                let mut found: Vec<(&mut DemSample, [f64; 2])> = (samples.iter_mut().zip(cells))
                    .filter_map(|(sample, cell)| Some((sample.as_mut()?, (*cell)?)))
                    .collect();
                for (sample, _) in &mut found {
                    sample.elevation *= metres_per_unit;
                }
                let Some(to_ellipsoid) = &to_ellipsoid else {
                    return Ok(());
                };
                let points: Vec<Coord3D> = (found.iter())
                    .map(|(sample, cell)| {
                        let [x, y] = self.placement.source_position(*cell);
                        let z = sample.elevation;
                        Coord3D { x, y, z }
                    })
                    .collect();
                let converted = to_ellipsoid.convert(&self.path, &points)?;
                for ((sample, _), height) in found.iter_mut().zip(converted) {
                    sample.elevation = height;
                }
                Ok(())
            })?;
        Ok(samples)
    }

    fn blended_samples(
        &self,
        cells: &[Option<[f64; 2]>],
    ) -> Result<Vec<Option<DemSample>>, IngestError> {
        let corners_of = |place: u32| {
            cells[place as usize].and_then(|cell| self.placement.extent.corners_around(cell))
        };
        let grid = ChunkedGrid::open(&self.path)?;
        let samples_per_chunk = grid.samples_per_chunk();
        if samples_per_chunk > self.max_samples {
            return Err(IngestError::DemRefused(format!(
                "dem_too_large: {} is stored in blocks of {samples_per_chunk} samples and the \
                 limit is {}: write it with gdal_translate -of COG",
                file_name(&self.path),
                self.max_samples
            )));
        }
        let mut chunks_and_places: Vec<(u32, u32)> = Vec::new();
        for place in 0..cells.len() as u32 {
            let Some(around) = corners_of(place) else {
                continue;
            };
            let first_of_place = chunks_and_places.len();
            for corner in around.weighted() {
                let pair = (grid.chunk_with(corner.column, corner.row), place);
                if !chunks_and_places[first_of_place..].contains(&pair) {
                    chunks_and_places.push(pair);
                }
            }
        }
        chunks_and_places.par_sort_unstable();
        let places_of_chunk: Vec<&[(u32, u32)]> = chunks_and_places
            .chunk_by(|left, right| left.0 == right.0)
            .collect();

        #[derive(Clone, Copy, Default)]
        struct Blend {
            elevation: f64,
            weight: f64,
        }
        let is_void = |value: f64| {
            value.is_nan()
                || self
                    .nodata
                    .is_some_and(|nodata| value as f32 == nodata as f32)
        };
        let blends_in_chunk = |grid: &mut Option<ChunkedGrid>, places: &[(u32, u32)]| {
            let grid = match grid {
                Some(grid) => grid,
                None => grid.insert(ChunkedGrid::open(&self.path)?),
            };
            let chunk_index = places[0].0;
            let chunk = grid.read(chunk_index)?;
            Ok(places
                .iter()
                .map(|&(_, place)| {
                    let mut blend = Blend::default();
                    for corner in corners_of(place).iter().flat_map(CornersOfPlace::weighted) {
                        if grid.chunk_with(corner.column, corner.row) != chunk_index {
                            continue;
                        }
                        let value = chunk.sample(corner.column, corner.row);
                        if !is_void(value) {
                            blend.elevation += value * corner.weight;
                            blend.weight += corner.weight;
                        }
                    }
                    (place, blend)
                })
                .collect())
        };
        let mut blends = vec![Blend::default(); cells.len()];
        let chunks_at_once = (self.max_samples / samples_per_chunk).max(1) as usize;
        for chunks in places_of_chunk.chunks(chunks_at_once) {
            let read: Vec<Vec<(u32, Blend)>> = chunks
                .par_iter()
                .map_init(|| None, |grid, places| blends_in_chunk(grid, places))
                .collect::<Result<_, IngestError>>()?;
            for (place, part) in read.into_iter().flatten() {
                let blend = &mut blends[place as usize];
                blend.elevation += part.elevation;
                blend.weight += part.weight;
            }
        }
        Ok((0..)
            .zip(blends)
            .map(|(place, blend)| {
                (blend.weight > 0.0).then(|| DemSample {
                    elevation: blend.elevation / blend.weight,
                    weight: corners_of(place).map_or(0.0, |around| around.weight) * blend.weight,
                    is_measured: true,
                })
            })
            .collect())
    }
}

fn bad_bounds(path: &Path, bounds: [f64; 4]) -> IngestError {
    IngestError::DemRefused(format!(
        "dem_bounds_invalid: {} resolves to bounds {bounds:?}, which are not west, south, east, north in degrees",
        file_name(path)
    ))
}

fn checked_geotiff(
    path: &Path,
    fallback_source_epsg: Option<u32>,
) -> Result<(GridLayout, u32), IngestError> {
    let layout = tiff_reader::grid_layout(path)?;
    if !layout.georeferenced {
        return Err(IngestError::DemRefused(format!(
            "dem_not_georeferenced: {} has no ModelTransformation or ModelTiepoint tag, so its location is unknown",
            file_name(path)
        )));
    }
    if layout.rotated {
        return Err(IngestError::DemRefused(format!(
            "dem_rotated: {} has a rotated or sheared ModelTransformation, and only north-up grids are read",
            file_name(path)
        )));
    }
    let source_epsg = detect_crs_from_geotiff(path)
        .to_epsg()
        .or(fallback_source_epsg)
        .ok_or_else(|| {
            IngestError::DemRefused(format!(
                "dem_no_crs: {} names no coordinate reference system: upload it with crs, such as EPSG:32632",
                file_name(path)
            ))
        })?;
    Ok((layout, source_epsg))
}

fn mark_voids(dem: &mut Heightmap) {
    let Some(nodata) = dem.nodata else {
        return;
    };
    // float32 samples only match their text nodata tag at float32 precision
    let nodata = nodata as f32;
    for elevation in &mut dem.elevations {
        if *elevation as f32 == nodata {
            *elevation = f64::NAN;
        }
    }
}

// gdal_fillnodata searches 100 pixels out by default
const MOST_VOID_FILL_RINGS: usize = 100;

fn fill_voids_from_nearest_samples(dem: &mut Heightmap) -> usize {
    let (width, height) = (dem.width, dem.height);
    let neighbours = |index: usize| {
        [
            (index >= width).then(|| index - width),
            (index + width < width * height).then(|| index + width),
            (!index.is_multiple_of(width)).then(|| index - 1),
            (index % width + 1 < width).then(|| index + 1),
        ]
        .into_iter()
        .flatten()
    };

    let mut ring: Vec<usize> = (0..dem.elevations.len())
        .filter(|&index| {
            dem.elevations[index].is_nan()
                && neighbours(index).any(|neighbour| !dem.elevations[neighbour].is_nan())
        })
        .collect();
    let mut filled_count = 0;
    for _ in 0..MOST_VOID_FILL_RINGS {
        let means: Vec<f64> = ring
            .iter()
            .map(|&index| {
                let values: Vec<f64> = neighbours(index)
                    .map(|neighbour| dem.elevations[neighbour])
                    .filter(|value| !value.is_nan())
                    .collect();
                values.iter().sum::<f64>() / values.len() as f64
            })
            .collect();
        for (&index, mean) in ring.iter().zip(means) {
            dem.elevations[index] = mean;
        }
        filled_count += ring.len();

        let mut next_ring: Vec<usize> = ring
            .iter()
            .flat_map(|&index| neighbours(index))
            .filter(|&neighbour| dem.elevations[neighbour].is_nan())
            .collect();
        next_ring.sort_unstable();
        next_ring.dedup();
        ring = next_ring;
    }
    filled_count
}

fn outer_sample_bounds(bounds: [f64; 4], layout: &GridLayout) -> [f64; 4] {
    let [west, south, east, north] = bounds;
    let x_step = (east - west) / layout.width as f64;
    let y_step = (north - south) / layout.height as f64;
    if layout.pixel_is_point {
        [west, south + y_step, east - x_step, north]
    } else {
        [
            west + x_step / 2.0,
            south + y_step / 2.0,
            east - x_step / 2.0,
            north - y_step / 2.0,
        ]
    }
}

fn axis_positions(start: f64, end: f64, count: usize) -> impl Iterator<Item = f64> {
    let step = (end - start) / (count - 1) as f64;
    (0..count).map(move |index| start + index as f64 * step)
}

fn cannot_reproject(source_epsg: u32, error: ReprojError) -> IngestError {
    IngestError::DemRefused(format!(
        "dem_crs_unsupported: EPSG:{source_epsg} cannot be reprojected to EPSG:{WGS84_GEODETIC_EPSG}: {error}"
    ))
}

fn bounds_in_degrees(source: GridExtent, source_epsg: u32) -> Result<[f64; 4], IngestError> {
    let refuse = |error: ReprojError| cannot_reproject(source_epsg, error);
    let source_crs = CrsDef::Epsg(source_epsg);
    let wgs84 = CrsDef::Epsg(WGS84_GEODETIC_EPSG);
    let [west, south, east, north] = source.bounds_of_outer_samples;

    let edge = |x: f64, y: f64| Coord3D { x, y, z: 0.0 };
    let mut perimeter: Vec<Coord3D> = Vec::with_capacity(2 * (source.width + source.height));
    perimeter.extend(axis_positions(west, east, source.width).map(|x| edge(x, south)));
    perimeter.extend(axis_positions(south, north, source.height).map(|y| edge(east, y)));
    perimeter.extend(axis_positions(east, west, source.width).map(|x| edge(x, north)));
    perimeter.extend(axis_positions(north, south, source.height).map(|y| edge(west, y)));
    let outline = Transformer::new(source_crs, wgs84)
        .transform_batch(&perimeter)
        .map_err(refuse)?;
    // a grid over the antimeridian or a pole wraps from +180 to -180 between two neighbouring points
    let longitude_wraps = outline
        .windows(2)
        .any(|pair| (pair[1].x - pair[0].x).abs() > 180.0);
    if longitude_wraps {
        return Err(IngestError::DemRefused(format!(
            "dem_crosses_antimeridian: the EPSG:{source_epsg} grid crosses longitude 180 or contains a pole, and bounds run west to east within -180 to 180"
        )));
    }
    Ok(outline.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |[min_x, min_y, max_x, max_y], point| {
            [
                min_x.min(point.x),
                min_y.min(point.y),
                max_x.max(point.x),
                max_y.max(point.y),
            ]
        },
    ))
}

fn reproject(source: Heightmap, source_epsg: u32) -> Result<Heightmap, IngestError> {
    let refuse = |error: ReprojError| cannot_reproject(source_epsg, error);
    let bounds = bounds_in_degrees(GridExtent::of(&source), source_epsg)?;
    let edge = |x: f64, y: f64| Coord3D { x, y, z: 0.0 };
    let inverse = Transformer::new(CrsDef::Epsg(WGS84_GEODETIC_EPSG), CrsDef::Epsg(source_epsg))
        .route()
        .map_err(refuse)?;
    let mut elevations = Vec::with_capacity(source.elevations.len());
    for latitude in axis_positions(bounds[3], bounds[1], source.height) {
        for longitude in axis_positions(bounds[0], bounds[2], source.width) {
            let projected = inverse.apply(edge(longitude, latitude)).map_err(refuse)?;
            elevations.push(
                source
                    .elevation_at(projected.x, projected.y)
                    .unwrap_or(f64::NAN),
            );
        }
    }

    Ok(Heightmap {
        width: source.width,
        height: source.height,
        elevations,
        bounds,
        nodata: source.nodata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    const GEOGRAPHIC_TYPE_GEO_KEY: u16 = 2048;
    const RASTER_TYPE_GEO_KEY: u16 = 1025;
    const PIXEL_IS_AREA: u16 = 1;
    const PIXEL_IS_POINT: u16 = 2;

    const NO_SAMPLE_LIMIT: u64 = u64::MAX;

    fn write_wgs84_geotiff(
        path: &Path,
        elevations: &[f32],
        side: u32,
        raster_type: u16,
        west: f64,
    ) {
        write_wgs84_geotiff_in_strips(path, elevations, side, raster_type, west, side);
    }

    fn write_wgs84_geotiff_in_strips(
        path: &Path,
        elevations: &[f32],
        side: u32,
        raster_type: u16,
        west: f64,
        rows_per_strip: u32,
    ) {
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = TiffEncoder::new(file).unwrap();
        let mut image = encoder
            .new_image::<colortype::Gray32Float>(side, side)
            .unwrap();
        image.rows_per_strip(rows_per_strip).unwrap();
        let tags = image.encoder();
        tags.write_tag(Tag::ModelPixelScaleTag, &[0.5f64, 0.5, 0.0][..])
            .unwrap();
        tags.write_tag(
            Tag::ModelTiepointTag,
            &[0.0f64, 0.0, 0.0, west, 50.0, 0.0][..],
        )
        .unwrap();
        tags.write_tag(
            Tag::GeoKeyDirectoryTag,
            &[
                1u16,
                1,
                0,
                2,
                RASTER_TYPE_GEO_KEY,
                0,
                1,
                raster_type,
                GEOGRAPHIC_TYPE_GEO_KEY,
                0,
                1,
                4326,
            ][..],
        )
        .unwrap();
        tags.write_tag(Tag::GdalNodata, "-9999").unwrap();
        image.write_data(elevations).unwrap();
    }

    #[test]
    fn pixel_is_area_bounds_move_half_a_pixel_onto_the_samples() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[1.0, 2.0, 3.0, 4.0], 2, PIXEL_IS_AREA, 10.0);

        let dem = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default()).unwrap();
        assert_eq!(dem.bounds, [10.25, 49.25, 10.75, 49.75]);
        assert_eq!(dem.elevation_at(10.25, 49.75), Some(1.0));
        assert_eq!(dem.elevation_at(10.75, 49.25), Some(4.0));
    }

    #[test]
    fn a_sample_beside_a_void_keeps_its_value_and_the_void_takes_the_mean_of_its_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[1.0, -9999.0, 3.0, 4.0], 2, PIXEL_IS_AREA, 10.0);

        let dem = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default()).unwrap();
        assert_eq!(dem.elevation_at(10.25, 49.75), Some(1.0));
        assert_eq!(dem.elevation_at(10.75, 49.75), Some(2.5));
        assert_eq!(dem.elevation_at(10.5, 49.75), Some(1.75));
    }

    #[test]
    fn ground_outside_the_dem_has_no_elevation_after_a_void_is_filled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[1.0, -9999.0, 3.0, 4.0], 2, PIXEL_IS_AREA, 10.0);

        let dem = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default()).unwrap();
        assert_eq!(dem.elevation_at(11.0, 49.75), None);
    }

    #[test]
    fn a_stored_dem_larger_than_the_limit_is_sampled_strip_by_strip() {
        const SIDE: u32 = 40;
        const ROWS_PER_STRIP: u32 = 7;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        // 100 metres in the north west, 1 more for each column and 10 more for each row
        let elevations: Vec<f32> = (0..SIDE * SIDE)
            .map(|index| match [index % SIDE, index / SIDE] {
                [30, 20] => -9999.0,
                [column, row] => 100.0 + column as f32 + 10.0 * row as f32,
            })
            .collect();
        write_wgs84_geotiff_in_strips(
            &path,
            &elevations,
            SIDE,
            PIXEL_IS_POINT,
            10.0,
            ROWS_PER_STRIP,
        );
        let in_half_metres = DemHeights {
            metres_per_unit: Some(0.5),
            ..DemHeights::default()
        };
        let strip_samples = u64::from(SIDE * ROWS_PER_STRIP);
        let dem = StoredDem::open(&path, None, strip_samples).unwrap();
        let place = |column: f64, row: f64| [10.0 + column * 0.5, 50.0 - row * 0.5];

        // row 6.5 lies between the first strip and the second
        let found = dem
            .measured_samples(
                &[
                    place(3.25, 6.5),
                    place(39.0, 39.0),
                    place(39.25, 0.0),
                    place(30.0, 20.0),
                    place(30.0, 20.25),
                    place(45.0, 0.0),
                ],
                in_half_metres,
            )
            .unwrap();

        let found: Vec<Option<[f64; 2]>> = found
            .iter()
            .map(|sample| sample.as_ref().map(|found| [found.elevation, found.weight]))
            .collect();
        let expected = [
            Some([(100.0 + 3.25 + 65.0) / 2.0, 1.0]),
            Some([(100.0 + 39.0 + 390.0) / 2.0, 1.0]),
            Some([139.0 / 2.0, 0.75]),
            None,
            Some([340.0 / 2.0, 0.25]),
            None,
        ];
        assert_eq!(found, expected);

        let below_a_strip = StoredDem::open(&path, None, strip_samples - 1).unwrap();
        let error = below_a_strip
            .measured_samples(&[place(0.0, 0.0)], in_half_metres)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("blocks of 280 samples"), "{error}");
    }

    struct GeoidAt48Metres;

    impl Egm96Geoid for GeoidAt48Metres {
        fn undulations(&self, places: &[[f64; 2]]) -> Result<Vec<f64>, String> {
            Ok(vec![48.0; places.len()])
        }
    }

    const EGM96_IN_FEET_PRJ: &str = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],VERTCS["EGM96_height",VDATUM["EGM96_Geoid"],PARAMETER["Vertical_Shift",0.0],PARAMETER["Direction",1.0],UNIT["Foot",0.3048]]"#;

    #[test]
    fn a_prj_beside_a_geotiff_gives_its_heights_a_datum_and_a_unit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(
            &path,
            &[0.0, 1000.0, 1000.0, -9999.0],
            2,
            PIXEL_IS_AREA,
            10.0,
        );
        std::fs::write(path.with_extension("prj"), EGM96_IN_FEET_PRJ).unwrap();
        let from_the_file = DemHeights {
            egm96_geoid: Some(&GeoidAt48Metres),
            ..DemHeights::default()
        };
        let in_half_metres = DemHeights {
            metres_per_unit: Some(0.5),
            ..from_the_file
        };
        let on_the_ellipsoid = DemHeights {
            ignores_the_files_datum: true,
            ..from_the_file
        };
        for (heights, expected) in [
            (from_the_file, 304.8 + 48.0),
            (in_half_metres, 500.0 + 48.0),
            (on_the_ellipsoid, 304.8),
        ] {
            let dem = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, heights).unwrap();
            let height = dem.elevation_at(10.75, 49.75).unwrap();
            assert!(
                (height - expected).abs() < 1e-9,
                "{height} is not {expected}"
            );
        }

        let dem =
            PlacedDem::read(&path, None, NO_SAMPLE_LIMIT, Voids::Kept, from_the_file).unwrap();
        assert_eq!(dem.sample(10.25, 49.75).unwrap().elevation, 48.0);
        assert_eq!(dem.nearest_is_at_sea_level(10.25, 49.75), Some(true));
        assert_eq!(dem.nearest_is_at_sea_level(10.75, 49.75), Some(false));
        assert!(dem.sample(10.75, 49.25).is_none());
    }

    fn void_grid(width: usize, height: usize, elevations: Vec<f64>) -> Heightmap {
        Heightmap {
            width,
            height,
            elevations,
            bounds: [0.0, 0.0, 1.0, 1.0],
            nodata: None,
        }
    }

    #[test]
    fn voids_fill_one_ring_at_a_time_from_the_nearest_samples() {
        let void = f64::NAN;
        let mut dem = void_grid(
            3,
            3,
            vec![1.0, void, void, void, void, void, void, void, 9.0],
        );

        assert_eq!(fill_voids_from_nearest_samples(&mut dem), 7);

        assert_eq!(
            dem.elevations,
            [1.0, 1.0, 5.0, 1.0, 5.0, 9.0, 5.0, 9.0, 9.0]
        );
    }

    #[test]
    fn voids_past_the_ring_limit_stay_voids() {
        let width = MOST_VOID_FILL_RINGS + 3;
        let mut elevations = vec![f64::NAN; width];
        elevations[0] = 7.0;
        let mut dem = void_grid(width, 1, elevations);

        assert_eq!(
            fill_voids_from_nearest_samples(&mut dem),
            MOST_VOID_FILL_RINGS
        );

        assert_eq!(dem.elevations[MOST_VOID_FILL_RINGS], 7.0);
        assert!(dem.elevations[MOST_VOID_FILL_RINGS + 1].is_nan());
    }

    #[test]
    fn pixel_is_point_bounds_start_on_the_tiepoint_sample() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[1.0, 2.0, 3.0, 4.0], 2, PIXEL_IS_POINT, 10.0);

        let dem = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default()).unwrap();
        assert_eq!(dem.bounds, [10.0, 49.5, 10.5, 50.0]);
        assert_eq!(dem.elevation_at(10.0, 50.0), Some(1.0));
    }

    #[test]
    fn nodata_samples_are_filled_from_their_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[-9999.0, 2.0, 3.0, 4.0], 2, PIXEL_IS_AREA, 10.0);

        let dem = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default()).unwrap();
        assert_eq!(dem.elevations[0], 2.5);
        assert_eq!(dem.elevation_at(10.25, 49.75), Some(2.5));
        assert_eq!(dem.elevation_at(10.75, 49.25), Some(4.0));
    }

    #[test]
    fn a_kept_void_takes_weight_from_the_samples_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[1.0, -9999.0, 3.0, 4.0], 2, PIXEL_IS_AREA, 10.0);
        let dem = PlacedDem::read(
            &path,
            None,
            NO_SAMPLE_LIMIT,
            Voids::Kept,
            DemHeights::default(),
        )
        .unwrap();

        let between = dem.sample(10.375, 49.75).unwrap();
        assert_eq!((between.elevation, between.weight), (1.0, 0.75));
        assert!(between.is_measured);
        assert!(dem.sample(10.75, 49.75).is_none());
        assert_eq!(dem.nearest_is_at_sea_level(10.76, 49.74), None);
        assert_eq!(dem.nearest_is_at_sea_level(10.3, 49.7), Some(false));
        assert_eq!(dem.nearest_is_at_sea_level(9.9, 49.7), None);

        let filled = PlacedDem::read(
            &path,
            None,
            NO_SAMPLE_LIMIT,
            Voids::Filled,
            DemHeights::default(),
        )
        .unwrap();
        let sample = filled.sample(10.75, 49.75).unwrap();
        assert_eq!((sample.elevation, sample.weight), (2.5, 1.0));
        assert!(!sample.is_measured);
    }

    #[test]
    fn a_dem_of_only_voids_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[-9999.0; 4], 2, PIXEL_IS_AREA, 10.0);

        let error = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("dem_no_elevations"), "{error}");
    }

    #[test]
    fn a_tiff_with_no_georeferencing_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.tif");
        TiffEncoder::new(std::fs::File::create(&path).unwrap())
            .unwrap()
            .write_image::<colortype::Gray8>(2, 2, &[1, 2, 3, 4])
            .unwrap();

        let error = read_dem_wgs84(&path, Some(4326), NO_SAMPLE_LIMIT, DemHeights::default())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("dem_not_georeferenced"), "{error}");
    }

    #[test]
    fn longitudes_past_180_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dem.tif");
        write_wgs84_geotiff(&path, &[1.0, 2.0, 3.0, 4.0], 2, PIXEL_IS_AREA, 190.0);

        let error = read_dem_wgs84(&path, None, NO_SAMPLE_LIMIT, DemHeights::default())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("dem_bounds_invalid"), "{error}");
    }

    fn utm_grid(west_easting: f64, utm_epsg: u32) -> Result<Heightmap, IngestError> {
        const SOUTH_NORTHING: f64 = 5_540_000.0;
        const SPAN_METRES: f64 = 10_000.0;
        let grid = Heightmap {
            width: 3,
            height: 3,
            elevations: vec![100.0; 9],
            bounds: [
                west_easting,
                SOUTH_NORTHING,
                west_easting + SPAN_METRES,
                SOUTH_NORTHING + SPAN_METRES,
            ],
            nodata: None,
        };
        reproject(grid, utm_epsg)
    }

    #[test]
    fn a_projected_grid_over_the_antimeridian_is_refused() {
        // zone 1 is centred on 177 west, so longitude 180 falls near easting 285000 at 50 north
        const UTM_1_NORTH: u32 = 32601;
        let error = utm_grid(280_000.0, UTM_1_NORTH).unwrap_err().to_string();
        assert!(error.starts_with("dem_crosses_antimeridian"), "{error}");

        let beside_it = utm_grid(500_000.0, UTM_1_NORTH).unwrap();
        assert!(beside_it.bounds[2] - beside_it.bounds[0] < 1.0);
    }

    #[test]
    fn a_dem_over_the_sample_limit_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("N47E011.hgt");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(2 * 5000 * 5000)
            .unwrap();

        let error = read_dem_wgs84(&path, None, 24_999_999, DemHeights::default())
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("dem_too_large"), "{error}");
        assert!(error.contains("25000000"), "{error}");
    }

    #[test]
    fn sample_count_reads_headers_without_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let hgt = dir.path().join("N47E011.hgt");
        std::fs::File::create(&hgt)
            .unwrap()
            .set_len(2 * 5000 * 5000)
            .unwrap();
        assert_eq!(sample_count(&hgt).unwrap(), 25_000_000);

        let tif = dir.path().join("dem.TIF");
        write_wgs84_geotiff(&tif, &[1.0; 9], 3, PIXEL_IS_AREA, 10.0);
        assert_eq!(sample_count(&tif).unwrap(), 9);

        let error = sample_count(Path::new("cloud.las")).unwrap_err();
        assert!(matches!(error, IngestError::UnsupportedFormat(_)));
    }
}
