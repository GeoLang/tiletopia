use std::fmt;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use terrano_core::{
    CogParams, CogReader, Compression, GeoKeyDirectory, Predictor, SampleFormat, write_cog_tiles,
};

use crate::global_terrain::{
    CellWindow, RangeCache, RemoteCog, TileFailure, open_cog, sample_window, water_body_mask_url,
};

pub(crate) const BUILD_COMMAND: &str = "tiletopia build-coarse-dem";

#[derive(Clone, Copy)]
pub(crate) enum CoarseBand {
    Surface,
    Floor,
    Water,
}

impl CoarseBand {
    pub(crate) const COUNT: usize = 3;
}

pub(crate) const WATER_PERCENT_FULL: f64 = 100.0;

pub struct CoarseDemSources {
    pub etopo: PathBuf,
    pub etopo_source_ids_url: String,
    pub glo90_url: String,
}

pub struct CoarseDemReport {
    copernicus_cells: usize,
    etopo_pixels: usize,
    interpolated_pixels: usize,
    pixels_without_floor: usize,
    bytes: u64,
}

impl fmt::Display for CoarseDemReport {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(
            formatter,
            "wrote {} bytes from {} Copernicus cells. The floor of {} sea and lake pixels is from ETOPO, of {} from the pixels around them, and {} have the water surface",
            self.bytes,
            self.copernicus_cells,
            self.etopo_pixels,
            self.interpolated_pixels,
            self.pixels_without_floor
        )
    }
}

pub fn build(sources: &CoarseDemSources, output: &Path) -> Result<CoarseDemReport, String> {
    let etopo = GlobeGrid::read(&sources.etopo)?;
    let has_open_sea_floor = pixels_of_open_sea_floor(&etopo, &sources.etopo_source_ids_url)?;
    let cells = listed_cells(&sources.glo90_url)?;
    let ground = read_ground(&cells, &etopo)?;
    let depths = WaterDepths::new(&etopo, &ground, &has_open_sea_floor);
    let floor = ground
        .surface
        .iter()
        .zip(&depths.metres)
        .map(|(&surface, &depth)| surface - depth)
        .collect();

    let bytes = write_pyramid(
        BandLevel {
            width: etopo.width,
            height: etopo.height,
            bands: [
                ground.surface,
                floor,
                ground.water.into_iter().map(i16::from).collect(),
            ],
        },
        output,
    )?;
    Ok(CoarseDemReport {
        copernicus_cells: cells.len(),
        etopo_pixels: depths.etopo_pixels,
        interpolated_pixels: depths.interpolated_pixels,
        pixels_without_floor: depths.pixels_without_floor,
        bytes,
    })
}

// layer source ids in table 1 of https://doi.org/10.5194/essd-17-1835-2025
const GEBCO: u8 = 1;
const GEBCO_BELOW_ICE: u8 = 2;
const NOAA_ESTUARINE: u8 = 3;
const NOAA_REGIONAL: u8 = 4;
const GMRT: u8 = 5;
const BLUETOPO: u8 = 7;
const BOEM: u8 = 8;
const GEBCO_LAKES: u8 = 11;
const CUDEM: u8 = 13;

// fabdem, id 10, is cc by-nc-sa, and shallow bathymetry everywhere, id 6, states no licence
const OPEN_SEA_FLOOR_SOURCES: [u8; 9] = [
    GEBCO,
    GEBCO_BELOW_ICE,
    NOAA_ESTUARINE,
    NOAA_REGIONAL,
    GMRT,
    BLUETOPO,
    BOEM,
    GEBCO_LAKES,
    CUDEM,
];

const SOURCE_ID_TILE_DEGREES: usize = 15;

fn pixels_of_open_sea_floor(etopo: &GlobeGrid, root_url: &str) -> Result<Vec<bool>, String> {
    let root_url = root_url.trim_end_matches('/');
    let side = SOURCE_ID_TILE_DEGREES * etopo.samples_per_degree;
    let mut is_open = vec![true; etopo.width * etopo.height];
    for first_row in (0..etopo.height).step_by(side) {
        for first_column in (0..etopo.width).step_by(side) {
            let north = 90 - (first_row / etopo.samples_per_degree) as i32;
            let west = (first_column / etopo.samples_per_degree) as i32 - 180;
            let url = format!("{root_url}/{}", source_id_tile_name(north, west));
            let ids = with_retries(|| read_source_ids(&url))?;
            if ids.side % side != 0 {
                return Err(format!(
                    "{url} is {} pixels wide, not a whole number for each of {side} elevations",
                    ids.side
                ));
            }
            let ids_per_pixel = ids.side / side;
            for (at, id) in ids.values.into_iter().enumerate() {
                if !OPEN_SEA_FLOOR_SOURCES.contains(&id) {
                    let row = first_row + at / ids.side / ids_per_pixel;
                    let column = first_column + at % ids.side / ids_per_pixel;
                    is_open[row * etopo.width + column] = false;
                }
            }
        }
    }
    Ok(is_open)
}

fn source_id_tile_name(north: i32, west: i32) -> String {
    let latitude = if north < 0 { 'S' } else { 'N' };
    let longitude = if west < 0 { 'W' } else { 'E' };
    format!(
        "ETOPO_2022_v1_15s_{latitude}{:02}{longitude}{:03}_surface_sid.tif",
        north.abs(),
        west.abs()
    )
}

struct SourceIds {
    side: usize,
    values: Vec<u8>,
}

fn read_source_ids(url: &str) -> Result<SourceIds, TileFailure> {
    let reader = open_existing(&Arc::default(), url)?;
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    if width != height {
        return Err(unreadable(format!("{url} is {width}x{height}, not square")));
    }
    let window = reader
        .read_window(0, 0, 0, width, height)
        .map_err(|e| unreadable(format!("{url} could not be read: {e}")))?;
    Ok(SourceIds {
        side: width,
        // nodata reads as nan, which casts to 0, an id no source has
        values: window.data().iter().map(|&id| id as u8).collect(),
    })
}

fn unreadable(reason: String) -> TileFailure {
    (axum::http::StatusCode::SERVICE_UNAVAILABLE, reason)
}

fn open_existing(
    ranges: &Arc<Mutex<RangeCache>>,
    url: &str,
) -> Result<CogReader<RemoteCog>, TileFailure> {
    open_cog(ranges, url)?.ok_or_else(|| unreadable(format!("{url} answered 404")))
}

struct GlobeGrid {
    width: usize,
    height: usize,
    samples_per_degree: usize,
    heights: Vec<i16>,
}

const ROWS_PER_READ: usize = 256;

impl GlobeGrid {
    fn read(path: &Path) -> Result<Self, String> {
        let failed = |reason: String| format!("{}: {reason}", path.display());
        let file = File::open(path).map_err(|e| failed(e.to_string()))?;
        let reader = CogReader::open(file).map_err(|e| failed(e.to_string()))?;
        let meta = reader.meta().map_err(|e| failed(e.to_string()))?;
        let origin = (meta.origin_x, meta.origin_y);
        let level = &reader.levels()[0];
        let (width, height) = (level.width, level.height);
        let is_globe = width == 2 * height
            && height % 180 == 0
            && (level.pixel_width * width as f64 - 360.0).abs() < 1e-6
            && (origin.0 + 180.0).abs() < 1e-6
            && (origin.1 - 90.0).abs() < 1e-6;
        if !is_globe {
            return Err(failed(format!(
                "{width}x{height} from {origin:?} is not a whole number of pixels per degree from 180 west and 90 north around the globe"
            )));
        }

        let mut heights = Vec::with_capacity(width * height);
        for first_row in (0..height).step_by(ROWS_PER_READ) {
            let rows = ROWS_PER_READ.min(height - first_row);
            let window = reader
                .read_window(0, 0, first_row, width, rows)
                .map_err(|e| failed(e.to_string()))?;
            for &elevation in window.data() {
                if !elevation.is_finite() {
                    return Err(failed("has pixels with no elevation".to_string()));
                }
                heights.push(elevation.round() as i16);
            }
        }
        Ok(GlobeGrid {
            width,
            height,
            samples_per_degree: height / 180,
            heights,
        })
    }

    fn cell_pixels(&self, cell: &CopernicusCell) -> impl Iterator<Item = usize> + use<> {
        let (samples, width) = (self.samples_per_degree, self.width);
        let first_row = (89 - cell.latitude) as usize * samples;
        let first_column = (cell.longitude + 180) as usize * samples;
        (first_row..first_row + samples).flat_map(move |row| {
            (first_column..first_column + samples).map(move |column| row * width + column)
        })
    }
}

impl GlobeGrid {
    fn neighbours(&self, pixel: usize) -> impl Iterator<Item = usize> + use<> {
        let (width, height) = (self.width, self.height);
        let (row, column) = (pixel / width, pixel % width);
        (row.saturating_sub(1)..=(row + 1).min(height - 1)).flat_map(move |other_row| {
            [column + width - 1, column, column + 1]
                .map(|other_column| other_row * width + other_column % width)
                .into_iter()
                .filter(move |&other| other != pixel)
        })
    }
}

struct CopernicusCell {
    latitude: i32,
    longitude: i32,
    root_url: String,
    name: String,
}

fn listed_cells(root_url: &str) -> Result<Vec<CopernicusCell>, String> {
    let root_url = root_url.trim_end_matches('/');
    let url = format!("{root_url}/tileList.txt");
    let failed = |e: reqwest::Error| format!("{url}: {e}");
    let list = crate::global_terrain::blocking_http_client()
        .get(&url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::text)
        .map_err(failed)?;
    list.lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let (latitude, longitude) =
                cell_corner(name).ok_or_else(|| format!("{url} lists {name:?}, not a cell"))?;
            Ok(CopernicusCell {
                latitude,
                longitude,
                root_url: root_url.to_string(),
                name: name.to_string(),
            })
        })
        .collect()
}

fn cell_corner(name: &str) -> Option<(i32, i32)> {
    let signed = |part: &str, negative: char, positive: char| -> Option<i32> {
        let degrees: i32 = part.get(1..)?.parse().ok()?;
        match part.chars().next()? {
            hemisphere if hemisphere == negative => Some(-degrees),
            hemisphere if hemisphere == positive => Some(degrees),
            _ => None,
        }
    };
    // Copernicus_DSM_COG_10_N46_00_E007_00_DEM
    let parts: Vec<&str> = name.split('_').collect();
    let latitude = signed(parts.get(4)?, 'S', 'N')?;
    let longitude = signed(parts.get(6)?, 'W', 'E')?;
    let is_on_globe = (-90..90).contains(&latitude) && (-180..180).contains(&longitude);
    is_on_globe.then_some((latitude, longitude))
}

const PARALLEL_READS: usize = 48;
const READ_ATTEMPTS: u32 = 5;

fn for_each_cell<Read: Send>(
    cells: &[CopernicusCell],
    read: impl Fn(&CopernicusCell) -> Result<Read, TileFailure> + Sync,
    mut store: impl FnMut(&CopernicusCell, Read),
) -> Result<(), String> {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(PARALLEL_READS);
        for _ in 0..PARALLEL_READS {
            let sender = sender.clone();
            let (next, read) = (&next, &read);
            scope.spawn(move || {
                while let Some(cell) = cells.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // the send fails once an earlier cell has failed
                    if sender.send((cell, with_retries(|| read(cell)))).is_err() {
                        return;
                    }
                }
            });
        }
        drop(sender);
        for (done, (cell, outcome)) in receiver.into_iter().enumerate() {
            store(cell, outcome?);
            if (done + 1) % 1000 == 0 {
                tracing::info!("read {} of {} cells", done + 1, cells.len());
            }
        }
        Ok(())
    })
}

fn with_retries<Read>(read: impl Fn() -> Result<Read, TileFailure>) -> Result<Read, String> {
    let mut attempt = 1;
    loop {
        match read() {
            Ok(outcome) => return Ok(outcome),
            Err((_, reason)) if attempt == READ_ATTEMPTS => return Err(reason),
            Err((_, reason)) => tracing::warn!("reading again: {reason}"),
        }
        std::thread::sleep(Duration::from_secs(1 << attempt));
        attempt += 1;
    }
}

struct Ground {
    surface: Vec<i16>,
    sea_or_lake: Vec<u8>,
    water: Vec<u8>,
}

struct GroundPixel {
    surface: i16,
    sea_or_lake: u8,
    water: u8,
}

const ALL: u8 = WATER_PERCENT_FULL as u8;

fn read_ground(cells: &[CopernicusCell], grid: &GlobeGrid) -> Result<Ground, String> {
    let pixels = grid.width * grid.height;
    // copernicus has no cell over open ocean
    let mut ground = Ground {
        surface: vec![0; pixels],
        sea_or_lake: vec![ALL; pixels],
        water: vec![ALL; pixels],
    };
    for_each_cell(
        cells,
        |cell| read_cell_ground(cell, grid.samples_per_degree),
        |cell, cell_ground| {
            for (pixel, read) in grid.cell_pixels(cell).zip(cell_ground) {
                ground.surface[pixel] = read.surface;
                ground.sea_or_lake[pixel] = read.sea_or_lake;
                ground.water[pixel] = read.water;
            }
        },
    )?;
    Ok(ground)
}

// the overviews of glo-90 step 12 arc-seconds, five to a 60 arc-second pixel
const OVERVIEW_SPACING_DEGREES: f64 = 12.5 / 3600.0;
const SAMPLES_ACROSS_PIXEL: usize = 5;

fn read_cell_ground(
    cell: &CopernicusCell,
    samples_per_degree: usize,
) -> Result<Vec<GroundPixel>, TileFailure> {
    let ranges = Arc::default();
    let window = |url: String| -> Result<CellWindow, TileFailure> {
        let reader = open_existing(&ranges, &url)?;
        let (west, south) = (f64::from(cell.longitude), f64::from(cell.latitude));
        let whole_cell = [west, south, west + 1.0, south + 1.0];
        let spacing = OVERVIEW_SPACING_DEGREES;
        sample_window(&reader, &url, whole_cell, spacing, |sample| sample)
    };
    let heights = window(format!("{}/{}/{}.tif", cell.root_url, cell.name, cell.name))?;
    let classes = window(water_body_mask_url(&cell.root_url, &cell.name))?;

    let step = 1.0 / (samples_per_degree * SAMPLES_ACROSS_PIXEL) as f64;
    let (west, north) = (f64::from(cell.longitude), f64::from(cell.latitude + 1));
    let within = |pixel: usize| {
        (0..SAMPLES_ACROSS_PIXEL)
            .map(move |sample| ((pixel * SAMPLES_ACROSS_PIXEL + sample) as f64 + 0.5) * step)
    };
    let samples = (SAMPLES_ACROSS_PIXEL * SAMPLES_ACROSS_PIXEL) as f64;
    let percent = |count: u32| (f64::from(count) / samples * WATER_PERCENT_FULL).round() as u8;
    let mut pixels = Vec::with_capacity(samples_per_degree * samples_per_degree);
    for row in 0..samples_per_degree {
        for column in 0..samples_per_degree {
            let mut height_sum = 0.0;
            // copernicus water body masks have 0 for land, 1 for ocean, 2 for lake and 3 for river
            let mut of_class = [0u32; 4];
            for southward in within(row) {
                for eastward in within(column) {
                    let (latitude, longitude) = (north - southward, west + eastward);
                    height_sum += heights.nearest_value(latitude, longitude);
                    of_class[classes.nearest_value(latitude, longitude) as usize] += 1;
                }
            }
            let [_, ocean, lake, river] = of_class;
            pixels.push(GroundPixel {
                surface: (height_sum / samples).round() as i16,
                sea_or_lake: percent(ocean + lake),
                water: percent(ocean + lake + river),
            });
        }
    }
    Ok(pixels)
}

struct WaterDepths {
    metres: Vec<i16>,
    etopo_pixels: usize,
    interpolated_pixels: usize,
    pixels_without_floor: usize,
}

// each pass takes the floor one pixel further from the pixels that etopo has, and evens out the drop towards land
const INTERPOLATION_PASSES: usize = 3;

impl WaterDepths {
    fn new(etopo: &GlobeGrid, ground: &Ground, has_open_sea_floor: &[bool]) -> Self {
        let mut depths = vec![0f32; etopo.heights.len()];
        let mut unknown = Vec::new();
        let mut etopo_pixels = 0;
        for (pixel, depth) in depths.iter_mut().enumerate() {
            // etopo averages land into a pixel on the shore
            if ground.sea_or_lake[pixel] == ALL && has_open_sea_floor[pixel] {
                *depth = f32::from((ground.surface[pixel] - etopo.heights[pixel]).max(0));
                etopo_pixels += 1;
            } else if ground.sea_or_lake[pixel] > 0 {
                unknown.push(pixel);
            }
        }

        for _pass in 0..INTERPOLATION_PASSES {
            let means: Vec<f32> = unknown
                .iter()
                .map(|&pixel| {
                    let (sum, count) = etopo
                        .neighbours(pixel)
                        .fold((0.0, 0.0), |(sum, count), neighbour| {
                            (sum + depths[neighbour], count + 1.0)
                        });
                    sum / count
                })
                .collect();
            for (&pixel, mean) in unknown.iter().zip(means) {
                depths[pixel] = mean;
            }
        }
        for &pixel in &unknown {
            depths[pixel] *= f32::from(ground.sea_or_lake[pixel]) / f32::from(ALL);
        }

        let metres: Vec<i16> = depths.iter().map(|depth| depth.round() as i16).collect();
        let pixels_without_floor = unknown.iter().filter(|&&pixel| metres[pixel] == 0).count();
        WaterDepths {
            metres,
            etopo_pixels,
            interpolated_pixels: unknown.len() - pixels_without_floor,
            pixels_without_floor,
        }
    }
}

struct BandLevel {
    width: usize,
    height: usize,
    bands: [Vec<i16>; CoarseBand::COUNT],
}

impl BandLevel {
    fn halved(&self) -> BandLevel {
        let (width, height) = (self.width / 2, self.height / 2);
        let bands = self.bands.each_ref().map(|band| {
            let mut halved = Vec::with_capacity(width * height);
            for row in 0..height {
                for column in 0..width {
                    let first = 2 * row * self.width + 2 * column;
                    let block = [first, first + 1, first + self.width, first + self.width + 1];
                    let sum: f64 = block.iter().map(|&pixel| f64::from(band[pixel])).sum();
                    halved.push((sum / 4.0).round() as i16);
                }
            }
            halved
        });
        BandLevel {
            width,
            height,
            bands,
        }
    }

    fn tile_bytes(&self, tile_column: usize, tile_row: usize) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(COG_TILE_SIDE * COG_TILE_SIDE * CoarseBand::COUNT * 2);
        for row in tile_row * COG_TILE_SIDE..(tile_row + 1) * COG_TILE_SIDE {
            for column in tile_column * COG_TILE_SIDE..(tile_column + 1) * COG_TILE_SIDE {
                let is_inside = row < self.height && column < self.width;
                for band in &self.bands {
                    let sample = if is_inside {
                        band[row * self.width + column]
                    } else {
                        0
                    };
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
        }
        bytes
    }
}

const COG_TILE_SIDE: usize = 256;
const MOST_OVERVIEWS: u32 = 4;

fn write_pyramid(full: BandLevel, output: &Path) -> Result<u64, String> {
    let (width, height) = (full.width, full.height);
    let overview_levels = height.trailing_zeros().min(MOST_OVERVIEWS);
    let mut levels = vec![full];
    for level in 0..overview_levels as usize {
        levels.push(levels[level].halved());
    }

    let pixel = 180.0 / height as f64;
    let params = CogParams {
        tile_width: COG_TILE_SIDE as u32,
        tile_height: COG_TILE_SIDE as u32,
        overview_levels,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: -180.0,
        origin_y: 90.0,
        pixel_width: pixel,
        pixel_height: pixel,
        compression: Compression::Deflate,
        predictor: Predictor::Horizontal,
        striped: false,
        nodata: None,
        format: SampleFormat::I16,
        palette: None,
        mask: false,
    };
    let failed = |reason: String| format!("{}: {reason}", output.display());
    let partial = output.with_extension("partial");
    let file = File::create(&partial).map_err(|e| failed(e.to_string()))?;
    let mut writer = BufWriter::new(file);
    write_cog_tiles(
        width,
        height,
        CoarseBand::COUNT,
        &params,
        |level, column, row| Ok(levels[level].tile_bytes(column, row)),
        &mut writer,
    )
    .map_err(|e| failed(e.to_string()))?;
    writer.flush().map_err(|e| failed(e.to_string()))?;
    let bytes = partial.metadata().map_err(|e| failed(e.to_string()))?.len();
    std::fs::rename(&partial, output).map_err(|e| failed(e.to_string()))?;
    Ok(bytes)
}
