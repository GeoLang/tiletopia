use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use axum::{
    Extension, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Json, Response},
    routing::get,
};
use futures::future::BoxFuture;
use geoplumb::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern,
    ResRange, SetField, ValueKind,
};
use geoplumb::chunk::{Chunk, RasterChunk};
use geoplumb::element::{CellsHeldByRead, InputArea, Source, Transform};
use geoplumb::elements::{CogSrc, Reproject, StoredRaster};
use geoplumb::resample::resample_to_grid;
use geoplumb::tile::{TILE_PX, XyzTile};
use geoplumb::window::{Bbox, DirtyArea, GridSpec, WindowReq};
use geoplumb::{Engine, Graph, NodeId, RasterBands};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, Nodata, Predictor, Raster, SampleFormat,
    write_cog_tiles,
};
use tiff::ColorType;
use tiff::decoder::{ChunkType, Decoder, DecodingResult, Limits};
use tiff::tags::Tag;
use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};
use tiletopia_ingest::crs_detect::{geo_key, geo_keys_epsg, parse_epsg_code};
use uuid::Uuid;

mod mosaic;
mod style;
pub(crate) use mosaic::{MOST_MERGED_RASTERS, merge_rasters};
use style::CellColors;
pub(crate) use style::RasterStyle;

use crate::asset_files::refuse_full_disk;
use crate::asset_tiles::LinkKey;
use crate::cell_types::{as_cell_type, cell_type};
use crate::earthworks::cut_or_fill_color;
use crate::elevation::BUILD_BUDGET_BYTES;
use crate::hosted_documents;
use crate::http_cache::CachePolicy;
use crate::imagery_services::{TileLimits, tile_limits, tile_map_document};
use crate::jp2;
use crate::raster_files;
use crate::terrain_api::Refusal;
use crate::users::to_hex;
use crate::{AppState, AssetType};

const CHUNK_BUDGET_BYTES: usize = 64 << 20;
// a pixel of zoom 22 is 4 cm wide
const MAX_ZOOM: u8 = 22;
pub(crate) const MERCATOR_MAX_LAT: f64 = 85.05112878;
pub(crate) const WEB_MERCATOR_EXTENT: f64 = 20037508.342789244;

pub(crate) fn mercator_x(lon: f64) -> f64 {
    lon / 180.0 * WEB_MERCATOR_EXTENT
}

pub(crate) fn mercator_y(lat: f64) -> f64 {
    lat.to_radians().tan().asinh() / std::f64::consts::PI * WEB_MERCATOR_EXTENT
}

const MANIFEST_FILE: &str = "imagery/manifest.json";
const SOURCE_COG_FILE: &str = "imagery/source.tif";

const DECODED_SCRATCH_FILE: &str = "decoded.raw";
const COG_TILE_SIDE: usize = 256;

// 4096 squared f64 samples are 128 MiB per band, the read behind one far zoomed out tile
const MAX_DIRECT_READ_SIDE: usize = 4096;

// each open layer has a CHUNK_BUDGET_BYTES chunk cache and one open file
const MAX_OPEN_LAYERS: usize = 8;

// TIFF ExtraSamples values 1 and 2 are associated and unassociated alpha
const ALPHA_EXTRA_SAMPLES: [u16; 2] = [1, 2];

const TIFF_JPEG_COMPRESSION: u16 = 7;

const TIFF_PALETTE_PHOTOMETRIC: u16 = 3;

// TIFF Photometric values terrano's samples mean as they stand: min-is-black, rgb and the indexes of a palette
const DIRECT_PHOTOMETRICS: [u16; 3] = [1, 2, TIFF_PALETTE_PHOTOMETRIC];

// terrano's CogReader decodes YCbCr JPEG blocks to rgb, and leaves raw YCbCr samples as they are
const TIFF_YCBCR_PHOTOMETRIC: u16 = 6;

const MODEL_TRANSFORMATION_TAG: u16 = 34264;

// the web mercator square's edge projects to 180.00000000000003 degrees
const GLOBE_EDGE_TOLERANCE_DEGREES: f64 = 1e-9;

pub fn imagery_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/assets/{id}/imagery/tilejson.json",
            get(imagery_tilejson),
        )
        .route("/api/v1/assets/{id}/imagery/{z}/{x}/{y}", get(imagery_tile))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PixelGrid {
    pub(crate) origin_x: f64,
    pub(crate) origin_y: f64,
    pub(crate) pixel_width: f64,
    pub(crate) pixel_height: f64,
}

impl PixelGrid {
    fn is_positive(&self) -> bool {
        [
            self.origin_x,
            self.origin_y,
            self.pixel_width,
            self.pixel_height,
        ]
        .iter()
        .all(|value| value.is_finite())
            && self.pixel_width > 0.0
            && self.pixel_height > 0.0
    }

    fn has_square_pixels(&self, cols: usize, rows: usize) -> bool {
        // geoplumb grids have one resolution for both axes
        let longest_side = cols.max(rows) as f64;
        (self.pixel_width - self.pixel_height).abs() * longest_side < 0.5 * self.pixel_width
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Georeference {
    grid: PixelGrid,
    epsg: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct BandLayout {
    color_bands: Vec<usize>,
    alpha_band: Option<usize>,
    opaque_alpha: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct PlacedCog {
    cog_file: String,
    epsg: u32,
    origin_x: f64,
    origin_y: f64,
    resolution: f64,
    bounds_degrees: [f64; 4],
    mercator_resolution: f64,
    // set when cog_file repeats the upload's cells to make them square
    uploaded_cells: Option<UploadedCells>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct UploadedCells {
    width: f64,
    height: f64,
    cols: usize,
    rows: usize,
    // none when the upload's own tags do not say what cog_file shows
    file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ImageryManifest {
    // the first file that covers a pixel paints it
    cogs: Vec<PlacedCog>,
    sample_format: String,
    bands: BandLayout,
    value_low: f64,
    value_high: f64,
    // one for each color band, or empty when all are drawn from value_low to value_high
    band_ranges: Vec<[f64; 2]>,
    colors: BandColors,
    transparent_class: Option<f64>,
    // of a raster op's result
    summary: Option<serde_json::Value>,
    pub(crate) bounds_degrees: [f64; 4],
    pub(crate) max_zoom: u8,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BandColors {
    Grey,
    Ramp,
    // colours from the lowest value to the highest, at equal distances
    Between(Vec<[u8; 3]>),
    Hues,
    // brown for a fall and green for a rise
    FallAndRise,
    // red, green and blue of each sample value
    Table(Vec<[u8; 3]>),
    CutAndFill,
    Styled(CellColors),
}

fn mercator_footprint(bounds_degrees: [f64; 4]) -> Bbox {
    let [west, south, east, north] = bounds_degrees;
    Bbox::new(
        mercator_x(west),
        mercator_y(south.clamp(-MERCATOR_MAX_LAT, MERCATOR_MAX_LAT)),
        mercator_x(east),
        mercator_y(north.clamp(-MERCATOR_MAX_LAT, MERCATOR_MAX_LAT)),
    )
}

impl ImageryManifest {
    pub(crate) fn rectangle_radians(&self) -> serde_json::Value {
        let [west, south, east, north] = self.bounds_degrees.map(f64::to_radians);
        serde_json::json!({ "west": west, "south": south, "east": east, "north": north })
    }

    pub(crate) fn only_file(&self, asset_dir: &FilePath) -> Option<PathBuf> {
        match self.cogs.as_slice() {
            [cog] => Some(asset_dir.join(&cog.cog_file)),
            _ => None,
        }
    }

    pub(crate) fn mercator_footprint(&self) -> Bbox {
        mercator_footprint(self.bounds_degrees)
    }

    fn finest_mercator_resolution(&self) -> f64 {
        self.cogs.iter().fold(f64::INFINITY, |finest, cog| {
            finest.min(cog.mercator_resolution)
        })
    }
}

pub(crate) fn tile_template(id: Uuid) -> String {
    format!("/api/v1/assets/{id}/imagery/{{z}}/{{x}}/{{y}}.png")
}

async fn manifest_written_at(data_dir: &FilePath, id: Uuid) -> Result<Option<SystemTime>, String> {
    let path = data_dir.join(id.to_string()).join(MANIFEST_FILE);
    match tokio::fs::metadata(&path)
        .await
        .and_then(|manifest| manifest.modified())
    {
        Ok(written_at) => Ok(Some(written_at)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(crate) async fn read_manifest(
    data_dir: &FilePath,
    id: Uuid,
) -> Result<Option<ImageryManifest>, String> {
    let path = data_dir.join(id.to_string()).join(MANIFEST_FILE);
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ImageryForm {
    pub(crate) world_file: Option<String>,
    pub(crate) bounds: Option<String>,
    pub(crate) crs: Option<String>,
    pub(crate) asset_type: Option<String>,
    pub(crate) style: Option<RasterStyle>,
}

impl ImageryForm {
    pub(crate) fn places_a_raster(&self) -> bool {
        self.world_file.is_some()
            || self.bounds.is_some()
            || self.asset_type.is_some()
            || self.style.is_some()
    }

    fn has_classes(&self) -> bool {
        self.style.as_ref().is_some_and(RasterStyle::has_classes)
    }
}

pub(crate) struct PreparedUpload {
    pub(crate) asset_type: AssetType,
    pub(crate) tiles_ready: bool,
}

pub(crate) fn takes_imagery_form(extension: &str) -> bool {
    matches!(
        extension,
        "jpg" | "jpeg" | "png" | "tif" | "tiff" | "jp2" | "j2k"
    ) || raster_files::is_raster_file(extension)
}

pub(crate) fn prepare_upload(
    input_path: &FilePath,
    asset_dir: &FilePath,
    detected_type: AssetType,
    form: &ImageryForm,
) -> Result<PreparedUpload, String> {
    let prepared = prepare_file(input_path, asset_dir, detected_type, form)?;
    if let Some(style) = &form.style {
        if prepared.asset_type != AssetType::Imagery {
            return Err("style applies to imagery: send asset_type imagery with it".to_string());
        }
        store_style(asset_dir, style.clone())?;
    }
    Ok(prepared)
}

fn store_style(asset_dir: &FilePath, style: RasterStyle) -> Result<(), String> {
    let mut manifest = stored_manifest(asset_dir)?;
    let path = manifest
        .only_file(asset_dir)
        .expect("an upload is one file");
    let reader =
        CogReader::open(File::open(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let base = &reader.levels()[0];
    let range_of = |band: usize| value_range(&reader, base.sample_format(), &[band]);
    manifest.colors = BandColors::Styled(style.for_file(base.samples, range_of)?);
    store_manifest(asset_dir, &manifest)
}

fn prepare_file(
    input_path: &FilePath,
    asset_dir: &FilePath,
    detected_type: AssetType,
    form: &ImageryForm,
) -> Result<PreparedUpload, String> {
    let extension = input_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_lowercase();
    match extension.as_str() {
        "jpg" | "jpeg" | "png" | "jp2" | "j2k" => {
            if requested_asset_type(form)? == Some(AssetType::Terrain) {
                return Err(format!(
                    "asset_type terrain: a {extension} upload is imagery"
                ));
            }
            if matches!(extension.as_str(), "jp2" | "j2k") {
                prepare_jp2(input_path, asset_dir, form)?;
            } else {
                prepare_picture(input_path, asset_dir, form)?;
            }
            Ok(PreparedUpload {
                asset_type: AssetType::Imagery,
                tiles_ready: true,
            })
        }
        "tif" | "tiff" => prepare_tiff_upload(input_path, asset_dir, form),
        "asc" | "flt" | "img" => prepare_raster_upload(input_path, asset_dir, form),
        extension if hosted_documents::may_host(extension) && form.asset_type.is_some() => {
            let requested = form.asset_type.as_deref().unwrap_or_default();
            hosted_documents::prepare(input_path, asset_dir, form, requested)
        }
        "czml" => crate::czml::store_document(input_path).map(|()| PreparedUpload {
            asset_type: AssetType::Czml,
            tiles_ready: true,
        }),
        _ => Ok(PreparedUpload {
            asset_type: detected_type,
            tiles_ready: false,
        }),
    }
}

fn requested_asset_type(form: &ImageryForm) -> Result<Option<AssetType>, String> {
    match form.asset_type.as_deref() {
        None => Ok(None),
        Some("imagery") => Ok(Some(AssetType::Imagery)),
        Some("terrain") => Ok(Some(AssetType::Terrain)),
        Some(other) => Err(format!("asset_type {other}: expected imagery or terrain")),
    }
}

fn terrain_upload(form: &ImageryForm) -> Result<PreparedUpload, String> {
    if form.world_file.is_some() || form.bounds.is_some() {
        return Err(
            "world_file and bounds apply to imagery: send asset_type imagery with them, \
             or drop them to upload terrain"
                .to_string(),
        );
    }
    Ok(PreparedUpload {
        asset_type: AssetType::Terrain,
        tiles_ready: false,
    })
}

fn prepare_tiff_upload(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
) -> Result<PreparedUpload, String> {
    let requested = requested_asset_type(form)?;
    let tags = match read_tiff_tags(input_path) {
        Ok(tags) => tags,
        Err(reason) if requested == Some(AssetType::Imagery) => {
            return Err(format!("not a readable TIFF: {reason}"));
        }
        Err(_) => return terrain_upload(form),
    };
    let is_picture = tags.samples >= 2 || tags.photometric == TIFF_PALETTE_PHOTOMETRIC;
    let asset_type = requested.unwrap_or(if is_picture {
        AssetType::Imagery
    } else {
        AssetType::Terrain
    });
    if asset_type == AssetType::Terrain {
        return terrain_upload(form);
    }
    prepare_geotiff(input_path, asset_dir, form, &tags)?;
    Ok(PreparedUpload {
        asset_type,
        tiles_ready: true,
    })
}

fn prepare_raster_upload(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
) -> Result<PreparedUpload, String> {
    let is_imagery = match requested_asset_type(form)? {
        Some(requested) => requested == AssetType::Imagery,
        None => raster_files::band_count(input_path)? > 1,
    };
    if !is_imagery {
        return terrain_upload(form);
    }
    prepare_raster_file(input_path, asset_dir, form)?;
    Ok(PreparedUpload {
        asset_type: AssetType::Imagery,
        tiles_ready: true,
    })
}

fn prepare_raster_file(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
) -> Result<(), String> {
    let raster = raster_files::read(input_path, BUILD_BUDGET_BYTES)?;
    let format = raster_files::sample_format(&raster.bands)?;
    let samples = raster.bands.len();
    let (cols, rows) = (raster.bands[0].width(), raster.bands[0].height());
    let embedded = EmbeddedPlacement {
        grid: Some(PixelGrid {
            origin_x: raster.west,
            origin_y: raster.north,
            pixel_width: raster.cell_width,
            pixel_height: raster.cell_height,
        }),
        epsg: raster.crs.as_ref().and_then(Crs::epsg),
        source: "the raster and its .prj",
    };
    let georeference = form_or_embedded_georeference(form, cols, rows, embedded)?;
    if !georeference.grid.is_positive() {
        return Err("the georeferencing has a pixel size that is not positive".into());
    }
    let pixel_bytes = samples * format.bytes() as usize;
    check_decoded_size(cols, rows, pixel_bytes)?;
    let scratch = ScratchRaster::create(asset_dir, DECODED_SCRATCH_FILE, cols, rows, pixel_bytes)?;
    let mut pixels = Vec::with_capacity(cols * pixel_bytes);
    for row in 0..rows {
        pixels.clear();
        for index in row * cols..(row + 1) * cols {
            for band in &raster.bands {
                format
                    .encode(raster_files::sample(band, index), &mut pixels)
                    .map_err(|e| e.to_string())?;
            }
        }
        scratch
            .write_pixels(row, 0, &pixels)
            .map_err(|e| e.to_string())?;
    }
    let decoded = DecodedRaster {
        scratch,
        samples,
        format,
        nodata: cog_nodata(format, raster.nodata),
    };
    write_source_cog(
        asset_dir,
        decoded,
        georeference,
        band_layout(samples, false, format),
        None,
        form.has_classes(),
    )
}

fn form_georeference(
    form: &ImageryForm,
    cols: usize,
    rows: usize,
) -> Result<Option<Georeference>, String> {
    let grid = match (&form.bounds, &form.world_file) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => {
            return Err("bounds and world_file both place the image, send one of them".into());
        }
        (Some(bounds), None) => {
            let [west, south, east, north] = parse_bounds(bounds)?;
            PixelGrid {
                origin_x: west,
                origin_y: north,
                pixel_width: (east - west) / cols as f64,
                pixel_height: (north - south) / rows as f64,
            }
        }
        (None, Some(world_file)) => parse_world_file(world_file)?,
    };
    let crs = form
        .crs
        .as_deref()
        .ok_or("bounds and world files do not name a CRS, add a crs field such as EPSG:32632")?;
    Ok(Some(Georeference {
        grid,
        epsg: parse_crs(crs)?,
    }))
}

fn parse_crs(crs: &str) -> Result<u32, String> {
    parse_epsg_code(crs)
        .ok_or_else(|| format!("crs {crs}: expected an EPSG code such as EPSG:32632"))
}

fn parse_bounds(raw: &str) -> Result<[f64; 4], String> {
    let parsed: Vec<f64> = raw
        .split(',')
        .map(|part| part.trim().parse::<f64>())
        .collect::<Result<_, _>>()
        .map_err(|_| format!("bounds {raw}: expected west,south,east,north in crs units"))?;
    let [west, south, east, north] = parsed[..] else {
        return Err(format!(
            "bounds {raw}: expected west,south,east,north in crs units"
        ));
    };
    let is_valid = parsed.iter().all(|value| value.is_finite()) && west < east && south < north;
    if !is_valid {
        return Err(format!(
            "bounds {raw}: west must be below east and south below north"
        ));
    }
    Ok([west, south, east, north])
}

fn parse_world_file(text: &str) -> Result<PixelGrid, String> {
    let values: Vec<f64> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| "world_file: every line must be a number".to_string())?;
    let [x_scale, y_rotation, x_rotation, y_scale, center_x, center_y] = values[..] else {
        return Err(format!(
            "world_file: expected 6 lines, found {}",
            values.len()
        ));
    };
    if x_rotation != 0.0 || y_rotation != 0.0 {
        return Err("world_file: rotated images are not served, north must be up".into());
    }
    if x_scale <= 0.0 || y_scale >= 0.0 {
        return Err(
            "world_file: expected a positive x pixel size and a negative y pixel size".into(),
        );
    }
    // world file coordinates are the center of the top left pixel
    Ok(PixelGrid {
        origin_x: center_x - x_scale / 2.0,
        origin_y: center_y - y_scale / 2.0,
        pixel_width: x_scale,
        pixel_height: -y_scale,
    })
}

struct TiffTags {
    cols: usize,
    rows: usize,
    samples: usize,
    bits: u16,
    sample_format: u16,
    compression: u16,
    photometric: u16,
    planar: u16,
    alpha_declared: bool,
    nodata: Option<f64>,
    grid: Option<PixelGrid>,
    epsg: Option<u32>,
}

fn first_short_tag<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
    tag: Tag,
    default: u16,
) -> u16 {
    // tiff's u16 tag getter errors on a one-value SHORT
    decoder
        .find_tag_unsigned_vec::<u16>(tag)
        .ok()
        .flatten()
        .and_then(|values| values.first().copied())
        .unwrap_or(default)
}

fn read_tiff_tags(path: &FilePath) -> Result<TiffTags, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    tiff_tags_from(BufReader::new(file))
}

fn tiff_tags_from<R: std::io::Read + std::io::Seek>(reader: R) -> Result<TiffTags, String> {
    let mut decoder = Decoder::new(reader).map_err(|e| e.to_string())?;
    let (cols, rows) = decoder.dimensions().map_err(|e| e.to_string())?;
    let samples = first_short_tag(&mut decoder, Tag::SamplesPerPixel, 1);
    let bits = first_short_tag(&mut decoder, Tag::BitsPerSample, 1);
    let sample_format = first_short_tag(&mut decoder, Tag::SampleFormat, 1);
    let compression = first_short_tag(&mut decoder, Tag::Compression, 1);
    let photometric = first_short_tag(&mut decoder, Tag::PhotometricInterpretation, 1);
    let planar = first_short_tag(&mut decoder, Tag::PlanarConfiguration, 1);
    let extra_sample = first_short_tag(&mut decoder, Tag::ExtraSamples, 0);
    let nodata = decoder
        .get_tag_ascii_string(Tag::GdalNodata)
        .ok()
        .and_then(|text| text.trim().parse().ok());
    let geo_keys: Vec<u16> = decoder
        .find_tag_unsigned_vec(Tag::GeoKeyDirectoryTag)
        .ok()
        .flatten()
        .unwrap_or_default();
    let pixel_is_point = geo_key(&geo_keys, 1025) == Some(2);
    Ok(TiffTags {
        cols: cols as usize,
        rows: rows as usize,
        samples: usize::from(samples),
        bits,
        sample_format,
        compression,
        photometric,
        planar,
        alpha_declared: ALPHA_EXTRA_SAMPLES.contains(&extra_sample),
        nodata,
        grid: tag_pixel_grid(&mut decoder, pixel_is_point),
        epsg: geo_keys_epsg(&geo_keys),
    })
}

fn tag_pixel_grid<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
    pixel_is_point: bool,
) -> Option<PixelGrid> {
    let scale = decoder.get_tag_f64_vec(Tag::ModelPixelScaleTag).ok();
    let tiepoint = decoder.get_tag_f64_vec(Tag::ModelTiepointTag).ok();
    let grid = match (scale, tiepoint) {
        (Some(scale), Some(tiepoint)) if scale.len() >= 2 && tiepoint.len() >= 6 => PixelGrid {
            origin_x: tiepoint[3] - tiepoint[0] * scale[0],
            origin_y: tiepoint[4] + tiepoint[1] * scale[1],
            pixel_width: scale[0],
            pixel_height: scale[1],
        },
        _ => {
            let matrix = decoder
                .get_tag_f64_vec(Tag::Unknown(MODEL_TRANSFORMATION_TAG))
                .ok()?;
            let is_north_up = matrix.len() >= 16 && matrix[1] == 0.0 && matrix[4] == 0.0;
            if !is_north_up {
                return None;
            }
            PixelGrid {
                origin_x: matrix[3],
                origin_y: matrix[7],
                pixel_width: matrix[0],
                pixel_height: -matrix[5],
            }
        }
    };
    if !pixel_is_point {
        return Some(grid);
    }
    // PixelIsPoint tiepoints are the center of the top left pixel
    Some(PixelGrid {
        origin_x: grid.origin_x - grid.pixel_width / 2.0,
        origin_y: grid.origin_y + grid.pixel_height / 2.0,
        ..grid
    })
}

fn color_band_count(samples: usize) -> usize {
    if samples >= 3 { 3 } else { 1 }
}

fn band_layout(samples: usize, alpha_declared: bool, format: SampleFormat) -> BandLayout {
    let first_extra = color_band_count(samples);
    let color_bands: Vec<usize> = (0..first_extra).collect();
    BandLayout {
        color_bands,
        alpha_band: (alpha_declared && samples > first_extra).then_some(first_extra),
        opaque_alpha: format
            .integer_range()
            .map_or(1.0, |range| *range.end() as f64),
    }
}

struct EmbeddedPlacement {
    grid: Option<PixelGrid>,
    epsg: Option<u32>,
    source: &'static str,
}

fn form_or_embedded_georeference(
    form: &ImageryForm,
    cols: usize,
    rows: usize,
    embedded: EmbeddedPlacement,
) -> Result<Georeference, String> {
    if let Some(georeference) = form_georeference(form, cols, rows)? {
        return Ok(georeference);
    }
    let source = embedded.source;
    let grid = embedded.grid.ok_or_else(|| {
        format!(
            "no north-up georeferencing in {source}: add a world_file or bounds field with a crs"
        )
    })?;
    let epsg = match (&form.crs, embedded.epsg) {
        (Some(crs), _) => parse_crs(crs)?,
        (None, Some(epsg)) => epsg,
        (None, None) => {
            return Err(format!(
                "{source} name no EPSG code: add a crs field such as EPSG:32632"
            ));
        }
    };
    Ok(Georeference { grid, epsg })
}

fn tiff_sample_format(tags: &TiffTags) -> Result<SampleFormat, String> {
    match SampleFormat::from_tiff(tags.bits, tags.sample_format) {
        // terrano reads no 64 bit integer samples as f64, which tiles are painted from
        Some(SampleFormat::I64 | SampleFormat::U64) => Ok(SampleFormat::F64),
        Some(format) if format.fits_f64() => Ok(format),
        _ => Err(format!(
            "{} bit samples of TIFF format {} are not served",
            tags.bits, tags.sample_format
        )),
    }
}

// tiff 6.0 sets bit 2 of NewSubfileType on a transparency mask
const NEW_SUBFILE_TYPE_MASK_BIT: u32 = 4;
// tiff 6.0 gives a transparency mask PhotometricInterpretation 4
const TRANSPARENCY_MASK_PHOTOMETRIC: u16 = 4;

fn has_internal_mask(path: &FilePath) -> Result<bool, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut decoder = Decoder::new(BufReader::new(file)).map_err(|e| e.to_string())?;
    loop {
        let subfile_type = decoder
            .find_tag_unsigned::<u32>(Tag::NewSubfileType)
            .map_err(|e| e.to_string())?
            .unwrap_or(0);
        let photometric = first_short_tag(&mut decoder, Tag::PhotometricInterpretation, 0);
        if subfile_type & NEW_SUBFILE_TYPE_MASK_BIT != 0
            || photometric == TRANSPARENCY_MASK_PHOTOMETRIC
        {
            return Ok(true);
        }
        if !decoder.more_images() {
            return Ok(false);
        }
        decoder.next_image().map_err(|e| {
            format!("a later image in this TIFF cannot be read, and it can be a mask: {e}")
        })?;
    }
}

fn prepare_geotiff(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
    tags: &TiffTags,
) -> Result<(), String> {
    let embedded = EmbeddedPlacement {
        grid: tags.grid,
        epsg: tags.epsg,
        source: "the TIFF tags",
    };
    let georeference = form_or_embedded_georeference(form, tags.cols, tags.rows, embedded)?;
    if !georeference.grid.is_positive() {
        return Err("the georeferencing has a pixel size that is not positive".into());
    }
    let format = tiff_sample_format(tags)?;
    let bands = band_layout(tags.samples, tags.alpha_declared, format);

    let uploaded_file = input_path
        .strip_prefix(asset_dir)
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    // gdal averages overviews by default, and only a colour table says that a file has classes
    let may_average_classes = form.has_classes() && tags.photometric != TIFF_PALETTE_PHOTOMETRIC;
    if serves_as_is(input_path, tags, &georeference) && !may_average_classes {
        let cog_file = uploaded_file;
        return write_manifest(asset_dir, cog_file, &georeference, format, bands, None);
    }

    if tags.photometric == TIFF_PALETTE_PHOTOMETRIC {
        let side = georeference
            .grid
            .pixel_width
            .min(georeference.grid.pixel_height);
        return Err(format!(
            "a TIFF with a colour table is served only as it is, with square cells and with tiles \
             or strips and some overview of at most {MAX_DIRECT_READ_SIDE} pixels a side: make it \
             one with gdalwarp -r near -tr {side} {side} -of COG -co COMPRESS=DEFLATE \
             -co OVERVIEW_RESAMPLING=NEAREST"
        ));
    }
    if has_internal_mask(input_path)? {
        return Err(format!(
            "this TIFF has an internal transparency mask, which is applied only to a file served \
             as it is, one whose tiles or strips and some overview are at most \
             {MAX_DIRECT_READ_SIDE} pixels a side: make it one with \
             gdal_translate -of COG -co COMPRESS=DEFLATE, or make the mask an alpha band with \
             -b 1 -b 2 -b 3 -b mask -colorinterp red,green,blue,alpha"
        ));
    }
    let decoded = decode_tiff(input_path, asset_dir, tags, format)?;
    let is_placed_by_its_tags =
        form.bounds.is_none() && form.world_file.is_none() && tags.epsg == Some(georeference.epsg);
    let readable_file = (is_placed_by_its_tags && samples_stand(tags)).then_some(uploaded_file);
    write_source_cog(
        asset_dir,
        decoded,
        georeference,
        bands,
        readable_file,
        form.has_classes(),
    )
}

fn samples_stand(tags: &TiffTags) -> bool {
    let decodes_to_rgb =
        tags.photometric == TIFF_YCBCR_PHOTOMETRIC && tags.compression == TIFF_JPEG_COMPRESSION;
    DIRECT_PHOTOMETRICS.contains(&tags.photometric) || decodes_to_rgb
}

fn serves_as_is(input_path: &FilePath, tags: &TiffTags, georeference: &Georeference) -> bool {
    if !samples_stand(tags) || !georeference.grid.has_square_pixels(tags.cols, tags.rows) {
        return false;
    }
    let Ok(file) = File::open(input_path) else {
        return false;
    };
    let Ok(reader) = CogReader::open(file) else {
        return false;
    };
    let levels = reader.levels();
    if !levels[0].sample_format().fits_f64() {
        return false;
    }
    let tiles_are_small = levels
        .iter()
        .all(|level| level.tile_width.max(level.tile_height) <= MAX_DIRECT_READ_SIDE);
    let has_a_small_level = levels.iter().any(|level| {
        level.samples == tags.samples && level.width.max(level.height) <= MAX_DIRECT_READ_SIDE
    });
    tiles_are_small && has_a_small_level
}

// terrano's cog writer stores the image width and height as 16 bit tiff shorts
const MAX_SIDE: usize = u16::MAX as usize;

// terrano's cog has 32 bit offsets, and its overviews add a third to the decoded bytes
const MAX_DECODED_BYTES: u64 = 2 << 30;

fn check_decoded_size(cols: usize, rows: usize, pixel_bytes: usize) -> Result<(), String> {
    let decoded_bytes = (cols as u64)
        .saturating_mul(rows as u64)
        .saturating_mul(pixel_bytes as u64);
    if cols.max(rows) > MAX_SIDE || decoded_bytes > MAX_DECODED_BYTES {
        return Err(format!(
            "{cols} x {rows} pixels of {pixel_bytes} bytes is past the limit of {MAX_SIDE} pixels \
             a side and {MAX_DECODED_BYTES} decoded bytes for a file not served as it is, one whose \
             tiles or strips or every overview are past {MAX_DIRECT_READ_SIDE} pixels a side: \
             convert it with \
             gdal_translate -of COG -co COMPRESS=DEFLATE"
        ));
    }
    Ok(())
}

struct ScratchRaster {
    path: PathBuf,
    file: File,
    cols: usize,
    rows: usize,
    pixel_bytes: usize,
}

impl ScratchRaster {
    fn create(
        asset_dir: &FilePath,
        name: &str,
        cols: usize,
        rows: usize,
        pixel_bytes: usize,
    ) -> Result<Self, String> {
        let directory = asset_dir.join("imagery");
        std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let path = directory.join(name);
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(ScratchRaster {
            path,
            file,
            cols,
            rows,
            pixel_bytes,
        })
    }

    fn offset(&self, row: usize, col: usize) -> u64 {
        (row as u64 * self.cols as u64 + col as u64) * self.pixel_bytes as u64
    }

    fn read_pixels(&self, row: usize, col: usize, pixels: &mut [u8]) -> std::io::Result<()> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(self.offset(row, col)))?;
        file.read_exact(pixels)
    }

    fn read_row(&self, row: usize) -> std::io::Result<Vec<u8>> {
        let mut pixels = vec![0; self.cols * self.pixel_bytes];
        self.read_pixels(row, 0, &mut pixels)?;
        Ok(pixels)
    }

    fn write_pixels(&self, row: usize, col: usize, pixels: &[u8]) -> std::io::Result<()> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(self.offset(row, col)))?;
        file.write_all(pixels)
    }

    fn remove(self) -> Result<(), String> {
        drop(self.file);
        std::fs::remove_file(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

struct DecodedRaster {
    scratch: ScratchRaster,
    samples: usize,
    format: SampleFormat,
    nodata: Option<f64>,
}

fn encoded_samples<T: Copy>(
    values: &[T],
    to_f64: impl Fn(T) -> f64,
    format: SampleFormat,
    float_nodata: Option<f64>,
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(values.len() * format.bytes() as usize);
    for &value in values {
        let value = to_f64(value);
        let value = if Some(value) == float_nodata {
            f64::NAN
        } else {
            value
        };
        format
            .encode(value, &mut bytes)
            .map_err(|e| e.to_string())?;
    }
    Ok(bytes)
}

// tiff decodes one strip or tile whole, and a striped file can be a single strip
const MAX_TIFF_CHUNK_BYTES: usize = 64 << 20;

fn decode_tiff(
    input_path: &FilePath,
    asset_dir: &FilePath,
    tags: &TiffTags,
    format: SampleFormat,
) -> Result<DecodedRaster, String> {
    let pixel_bytes = tags.samples * format.bytes() as usize;
    check_decoded_size(tags.cols, tags.rows, pixel_bytes)?;
    if tags.planar != 1 {
        return Err("TIFF band planes stored separately are not served".into());
    }
    let file = File::open(input_path).map_err(|e| e.to_string())?;
    let mut limits = Limits::default();
    limits.decoding_buffer_size = MAX_TIFF_CHUNK_BYTES;
    limits.intermediate_buffer_size = MAX_TIFF_CHUNK_BYTES;
    let mut decoder = Decoder::new(BufReader::new(file))
        .map_err(|e| e.to_string())?
        .with_limits(limits);
    let color = decoder
        .colortype()
        .map_err(|e| format!("this TIFF layout cannot be decoded: {e}"))?;
    let decodes_to_bands = match color {
        ColorType::Gray(_) | ColorType::RGB(_) | ColorType::RGBA(_) => true,
        // tiff's jpeg decoder returns rgb, and raw YCbCr samples stay YCbCr
        ColorType::YCbCr(_) => tags.compression == TIFF_JPEG_COMPRESSION,
        _ => false,
    };
    if !decodes_to_bands {
        return Err(format!("TIFF color type {color:?} is not served"));
    }
    let (chunk_width, chunk_height) = decoder.chunk_dimensions();
    let (chunk_width, chunk_height) = (chunk_width as usize, chunk_height as usize);
    if chunk_width == 0 || chunk_height == 0 {
        return Err("TIFF strips or tiles of no pixels are not served".into());
    }
    let chunk_bytes = chunk_width.min(tags.cols) * chunk_height.min(tags.rows) * pixel_bytes;
    if chunk_bytes > MAX_TIFF_CHUNK_BYTES {
        return Err(format!(
            "TIFF strips or tiles of {chunk_bytes} bytes are past the {MAX_TIFF_CHUNK_BYTES} byte \
             limit: convert it with gdal_translate -of COG -co COMPRESS=DEFLATE"
        ));
    }
    let chunk_count = match decoder.get_chunk_type() {
        ChunkType::Strip => decoder.strip_count(),
        ChunkType::Tile => decoder.tile_count(),
    }
    .map_err(|e| format!("this TIFF cannot be decoded: {e}"))?;
    let chunks_across = tags.cols.div_ceil(chunk_width);
    let chunks_expected = chunks_across * tags.rows.div_ceil(chunk_height);
    if chunk_count as usize != chunks_expected {
        return Err(format!(
            "this TIFF has {chunk_count} strips or tiles where its size needs {chunks_expected}"
        ));
    }
    let float_nodata = tags.nodata.filter(|_| format.integer_range().is_none());
    let scratch = ScratchRaster::create(
        asset_dir,
        DECODED_SCRATCH_FILE,
        tags.cols,
        tags.rows,
        pixel_bytes,
    )?;
    for chunk in 0..chunk_count {
        let decoded = decoder
            .read_chunk(chunk)
            .map_err(|e| format!("this TIFF cannot be decoded: {e}"))?;
        let bytes = match decoded {
            DecodingResult::U8(values) => encoded_samples(&values, f64::from, format, float_nodata),
            DecodingResult::U16(values) => {
                encoded_samples(&values, f64::from, format, float_nodata)
            }
            DecodingResult::U32(values) => {
                encoded_samples(&values, f64::from, format, float_nodata)
            }
            DecodingResult::U64(values) => {
                encoded_samples(&values, |v| v as f64, format, float_nodata)
            }
            DecodingResult::I8(values) => encoded_samples(&values, f64::from, format, float_nodata),
            DecodingResult::I16(values) => {
                encoded_samples(&values, f64::from, format, float_nodata)
            }
            DecodingResult::I32(values) => {
                encoded_samples(&values, f64::from, format, float_nodata)
            }
            DecodingResult::I64(values) => {
                encoded_samples(&values, |v| v as f64, format, float_nodata)
            }
            DecodingResult::F32(values) => {
                encoded_samples(&values, f64::from, format, float_nodata)
            }
            DecodingResult::F64(values) => encoded_samples(&values, |v| v, format, float_nodata),
        }?;
        let (data_width, data_height) = decoder.chunk_data_dimensions(chunk);
        let row_bytes = data_width as usize * pixel_bytes;
        if bytes.len() != row_bytes * data_height as usize {
            return Err(format!(
                "TIFF strip or tile {chunk} decoded to {} bytes, expected {}",
                bytes.len(),
                row_bytes * data_height as usize
            ));
        }
        let chunk = chunk as usize;
        let first_col = chunk % chunks_across * chunk_width;
        let first_row = chunk / chunks_across * chunk_height;
        for (row, pixels) in bytes.chunks_exact(row_bytes).enumerate() {
            scratch
                .write_pixels(first_row + row, first_col, pixels)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(DecodedRaster {
        scratch,
        samples: tags.samples,
        format,
        nodata: cog_nodata(format, tags.nodata),
    })
}

fn cog_nodata(format: SampleFormat, declared: Option<f64>) -> Option<f64> {
    match format.integer_range() {
        None => Some(f64::NAN),
        Some(range) => declared.filter(|v| v.fract() == 0.0 && range.contains(&(*v as i128))),
    }
}

fn prepare_picture(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
) -> Result<(), String> {
    let open_reader = || {
        ImageReader::open(input_path)
            .map_err(|e| e.to_string())?
            .with_guessed_format()
            .map_err(|e| e.to_string())
    };
    let reader = open_reader()?;
    let is_png = reader.format() == Some(ImageFormat::Png);
    let (cols, rows) = reader
        .into_dimensions()
        .map_err(|e| format!("this image cannot be read: {e}"))?;
    let (cols, rows) = (cols as usize, rows as usize);

    let georeference = form_georeference(form, cols, rows)?.ok_or(
        "JPEG and PNG carry no georeferencing: add a world_file or bounds field with a crs",
    )?;
    if !georeference.grid.is_positive() {
        return Err("the georeferencing has a pixel size that is not positive".into());
    }

    let png_rows = if is_png {
        non_interlaced_png_rows(input_path)?
    } else {
        None
    };
    let (decoded, alpha_declared) = match png_rows {
        Some(png_rows) => decode_png_rows(png_rows, asset_dir, cols, rows)?,
        None => decode_whole_picture(open_reader()?, asset_dir, cols, rows)?,
    };
    let bands = band_layout(decoded.samples, alpha_declared, decoded.format);
    write_source_cog(
        asset_dir,
        decoded,
        georeference,
        bands,
        None,
        form.has_classes(),
    )
}

fn non_interlaced_png_rows(
    input_path: &FilePath,
) -> Result<Option<png::Reader<BufReader<File>>>, String> {
    let file = File::open(input_path).map_err(|e| e.to_string())?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let reader = decoder
        .read_info()
        .map_err(|e| format!("this image cannot be read: {e}"))?;
    Ok((!reader.info().interlaced).then_some(reader))
}

fn decode_png_rows(
    mut reader: png::Reader<BufReader<File>>,
    asset_dir: &FilePath,
    cols: usize,
    rows: usize,
) -> Result<(DecodedRaster, bool), String> {
    let (color, _) = reader.output_color_type();
    let samples = color.samples();
    check_decoded_size(cols, rows, samples)?;
    let scratch = ScratchRaster::create(asset_dir, DECODED_SCRATCH_FILE, cols, rows, samples)?;
    for row in 0..rows {
        let pixels = reader
            .next_row()
            .map_err(|e| format!("this image cannot be decoded: {e}"))?
            .ok_or("this image ends before its last row")?;
        scratch
            .write_pixels(row, 0, pixels.data())
            .map_err(|e| e.to_string())?;
    }
    let decoded = DecodedRaster {
        scratch,
        samples,
        format: SampleFormat::U8,
        nodata: None,
    };
    let alpha_declared = matches!(color, png::ColorType::GrayscaleAlpha | png::ColorType::Rgba);
    Ok((decoded, alpha_declared))
}

// zune-jpeg holds two bytes of coefficients per sample of a progressive jpeg beside the decoded image
const WHOLE_PICTURE_BYTES_PER_DECODED_BYTE: u64 = 3;

fn decode_whole_picture(
    mut reader: ImageReader<BufReader<File>>,
    asset_dir: &FilePath,
    cols: usize,
    rows: usize,
) -> Result<(DecodedRaster, bool), String> {
    reader.no_limits();
    let decoder = reader
        .into_decoder()
        .map_err(|e| format!("this image cannot be read: {e}"))?;
    let decoded_bytes = ImageDecoder::total_bytes(&decoder);
    let max_decoded_bytes = BUILD_BUDGET_BYTES / WHOLE_PICTURE_BYTES_PER_DECODED_BYTE;
    if decoded_bytes > max_decoded_bytes {
        return Err(format!(
            "{cols} x {rows} pixels decode to {decoded_bytes} bytes, past the {max_decoded_bytes} \
             byte limit for pictures that decode whole, such as JPEG and interlaced PNG: send a \
             PNG that is not interlaced, or a GeoTIFF"
        ));
    }
    let picture = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("this image cannot be decoded: {e}"))?;
    let color = picture.color();
    let (pixels, samples) = if color.has_alpha() {
        (picture.into_rgba8().into_raw(), 4)
    } else if color.has_color() {
        (picture.into_rgb8().into_raw(), 3)
    } else {
        (picture.into_luma8().into_raw(), 1)
    };
    check_decoded_size(cols, rows, samples)?;
    let scratch = ScratchRaster::create(asset_dir, DECODED_SCRATCH_FILE, cols, rows, samples)?;
    scratch
        .write_pixels(0, 0, &pixels)
        .map_err(|e| e.to_string())?;
    let decoded = DecodedRaster {
        scratch,
        samples,
        format: SampleFormat::U8,
        nodata: None,
    };
    Ok((decoded, color.has_alpha()))
}

fn prepare_jp2(
    input_path: &FilePath,
    asset_dir: &FilePath,
    form: &ImageryForm,
) -> Result<(), String> {
    let file = jp2::Jp2File::open(input_path)?;
    let layout = &file.layout;
    let geotiff_tags = layout
        .geotiff
        .as_deref()
        .and_then(|bytes| tiff_tags_from(Cursor::new(bytes)).ok());
    let gml = layout
        .gml_documents
        .iter()
        .find_map(|document| jp2::gml_placement(document));
    let declared_nodata = geotiff_tags.as_ref().and_then(|tags| tags.nodata);
    let embedded = EmbeddedPlacement {
        grid: geotiff_tags
            .as_ref()
            .and_then(|tags| tags.grid)
            .or(gml.as_ref().map(|placement| placement.grid)),
        epsg: geotiff_tags
            .and_then(|tags| tags.epsg)
            .or(gml.and_then(|placement| placement.epsg)),
        source: "the GeoJP2 and GMLJP2 boxes",
    };
    let georeference = form_or_embedded_georeference(form, layout.cols, layout.rows, embedded)?;
    if !georeference.grid.is_positive() {
        return Err("the georeferencing has a pixel size that is not positive".into());
    }

    let format = jp2::sample_format(layout.precision, layout.signed)?;
    let alpha_declared = layout.first_opacity_band == Some(color_band_count(layout.samples));
    let mut bands = band_layout(layout.samples, alpha_declared, format);
    if !layout.signed {
        bands.opaque_alpha = f64::from((1u32 << layout.precision) - 1);
    }
    let decoded = decode_jp2(&file, asset_dir, format, declared_nodata)?;
    write_source_cog(
        asset_dir,
        decoded,
        georeference,
        bands,
        None,
        form.has_classes(),
    )
}

fn decode_jp2(
    file: &jp2::Jp2File,
    asset_dir: &FilePath,
    format: SampleFormat,
    declared_nodata: Option<f64>,
) -> Result<DecodedRaster, String> {
    let layout = &file.layout;
    let pixel_bytes = layout.samples * format.bytes() as usize;
    check_decoded_size(layout.cols, layout.rows, pixel_bytes)?;
    let rows_per_window = jp2::rows_per_window(layout.cols, layout.samples, layout.tile_height)?;
    let scratch = ScratchRaster::create(
        asset_dir,
        DECODED_SCRATCH_FILE,
        layout.cols,
        layout.rows,
        pixel_bytes,
    )?;
    for first_row in (0..layout.rows).step_by(rows_per_window) {
        let last_row = (first_row + rows_per_window).min(layout.rows);
        let pixels = file.decode_rows(first_row..last_row, format)?;
        scratch
            .write_pixels(first_row, 0, &pixels)
            .map_err(|e| e.to_string())?;
    }
    Ok(DecodedRaster {
        scratch,
        samples: layout.samples,
        format,
        nodata: cog_nodata(format, declared_nodata),
    })
}

fn onto_square_pixels(
    asset_dir: &FilePath,
    decoded: DecodedRaster,
    grid: PixelGrid,
) -> Result<(DecodedRaster, PixelGrid), String> {
    let (cols, rows) = (decoded.scratch.cols, decoded.scratch.rows);
    if grid.has_square_pixels(cols, rows) {
        return Ok((decoded, grid));
    }
    let pixel_bytes = decoded.scratch.pixel_bytes;
    let resolution = grid.pixel_width.min(grid.pixel_height);
    let square_cols = (cols as f64 * grid.pixel_width / resolution).round() as usize;
    let square_rows = (rows as f64 * grid.pixel_height / resolution).round() as usize;
    check_decoded_size(square_cols, square_rows, pixel_bytes)?;
    let source_col =
        |col: usize| (((col as f64 + 0.5) * resolution / grid.pixel_width) as usize).min(cols - 1);
    let source_cols: Vec<usize> = (0..square_cols).map(source_col).collect();
    let square = ScratchRaster::create(
        asset_dir,
        "square.raw",
        square_cols,
        square_rows,
        pixel_bytes,
    )?;
    let mut square_row = Vec::with_capacity(square_cols * pixel_bytes);
    for row in 0..square_rows {
        let source_row =
            (((row as f64 + 0.5) * resolution / grid.pixel_height) as usize).min(rows - 1);
        let source = decoded
            .scratch
            .read_row(source_row)
            .map_err(|e| e.to_string())?;
        square_row.clear();
        for &col in &source_cols {
            square_row.extend_from_slice(&source[col * pixel_bytes..(col + 1) * pixel_bytes]);
        }
        square
            .write_pixels(row, 0, &square_row)
            .map_err(|e| e.to_string())?;
    }
    decoded.scratch.remove()?;
    Ok((
        DecodedRaster {
            scratch: square,
            ..decoded
        },
        PixelGrid {
            pixel_width: resolution,
            pixel_height: resolution,
            ..grid
        },
    ))
}

fn overview_level(
    asset_dir: &FilePath,
    finer: &ScratchRaster,
    level: u32,
    format: SampleFormat,
    nodata: Option<f64>,
) -> Result<ScratchRaster, String> {
    let pixel_bytes = finer.pixel_bytes;
    let sample_bytes = format.bytes() as usize;
    let coarser = overview_scratch(asset_dir, finer, level)?;
    let (cols, rows) = (coarser.cols, coarser.rows);
    let absent = nodata.unwrap_or(f64::NAN);
    let mut averaged = Vec::with_capacity(cols * pixel_bytes);
    for row in 0..rows {
        let mut source_rows = vec![finer.read_row(2 * row).map_err(|e| e.to_string())?];
        if 2 * row + 1 < finer.rows {
            source_rows.push(finer.read_row(2 * row + 1).map_err(|e| e.to_string())?);
        }
        averaged.clear();
        for col in 0..cols {
            let source_cols = 2 * col..(2 * col + 2).min(finer.cols);
            for sample in 0..pixel_bytes / sample_bytes {
                let mut sum = 0.0;
                let mut count = 0usize;
                for source in &source_rows {
                    for source_col in source_cols.clone() {
                        let at = source_col * pixel_bytes + sample * sample_bytes;
                        let value = format.decode(&source[at..]).map_err(|e| e.to_string())?;
                        if !value.is_nan() && Some(value) != nodata {
                            sum += value;
                            count += 1;
                        }
                    }
                }
                let value = if count > 0 {
                    sum / count as f64
                } else {
                    absent
                };
                format
                    .encode(value, &mut averaged)
                    .map_err(|e| e.to_string())?;
            }
        }
        coarser
            .write_pixels(row, 0, &averaged)
            .map_err(|e| e.to_string())?;
    }
    Ok(coarser)
}

fn overview_scratch(
    asset_dir: &FilePath,
    finer: &ScratchRaster,
    level: u32,
) -> Result<ScratchRaster, String> {
    ScratchRaster::create(
        asset_dir,
        &format!("overview-{level}.raw"),
        finer.cols.div_ceil(2),
        finer.rows.div_ceil(2),
        finer.pixel_bytes,
    )
}

fn overview_of_classes(
    asset_dir: &FilePath,
    finer: &ScratchRaster,
    level: u32,
) -> Result<ScratchRaster, String> {
    let coarser = overview_scratch(asset_dir, finer, level)?;
    for row in 0..coarser.rows {
        let source = finer.read_row(2 * row).map_err(|e| e.to_string())?;
        let every_second: Vec<u8> = source
            .chunks_exact(finer.pixel_bytes)
            .step_by(2)
            .flatten()
            .copied()
            .collect();
        coarser
            .write_pixels(row, 0, &every_second)
            .map_err(|e| e.to_string())?;
    }
    Ok(coarser)
}

fn cog_tile(
    level: &ScratchRaster,
    tile_col: usize,
    tile_row: usize,
    padding: &[u8],
) -> std::io::Result<Vec<u8>> {
    let mut tile = padding.repeat(COG_TILE_SIDE * COG_TILE_SIDE);
    let first_col = tile_col * COG_TILE_SIDE;
    let first_row = tile_row * COG_TILE_SIDE;
    let row_bytes = COG_TILE_SIDE.min(level.cols - first_col) * level.pixel_bytes;
    let rows_inside = COG_TILE_SIDE.min(level.rows - first_row);
    let tile_rows = tile.chunks_exact_mut(COG_TILE_SIDE * level.pixel_bytes);
    for (row, pixels) in tile_rows.take(rows_inside).enumerate() {
        level.read_pixels(first_row + row, first_col, &mut pixels[..row_bytes])?;
    }
    Ok(tile)
}

const COARSEST_OVERVIEW_SIDE: f64 = 512.0;

fn write_source_cog(
    asset_dir: &FilePath,
    decoded: DecodedRaster,
    georeference: Georeference,
    bands: BandLayout,
    uploaded_file: Option<String>,
    has_classes: bool,
) -> Result<(), String> {
    let uploaded_cells = UploadedCells {
        width: georeference.grid.pixel_width,
        height: georeference.grid.pixel_height,
        cols: decoded.scratch.cols,
        rows: decoded.scratch.rows,
        file: uploaded_file,
    };
    let (decoded, grid) = onto_square_pixels(asset_dir, decoded, georeference.grid)?;
    let repeats_cells = grid != georeference.grid;
    let geo_keys = Crs::from_epsg(georeference.epsg)
        .and_then(|crs| crs.geo_keys())
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("EPSG:{} has no GeoTIFF keys", georeference.epsg))?;
    let DecodedRaster {
        scratch,
        samples,
        format,
        nodata,
    } = decoded;
    let (cols, rows) = (scratch.cols, scratch.rows);
    let overview_levels = (cols.max(rows) as f64 / COARSEST_OVERVIEW_SIDE)
        .log2()
        .ceil()
        .max(0.0) as u32;
    let mut levels = vec![scratch];
    for level in 1..=overview_levels {
        let finer = levels.last().expect("levels start with the full image");
        let coarser = match has_classes {
            true => overview_of_classes(asset_dir, finer, level)?,
            false => overview_level(asset_dir, finer, level, format, nodata)?,
        };
        levels.push(coarser);
    }

    let params = CogParams {
        tile_width: COG_TILE_SIDE as u32,
        tile_height: COG_TILE_SIDE as u32,
        overview_levels,
        geo_keys,
        origin_x: grid.origin_x,
        origin_y: grid.origin_y,
        pixel_width: grid.pixel_width,
        pixel_height: grid.pixel_height,
        compression: Compression::Deflate,
        predictor: Predictor::None,
        striped: false,
        nodata: nodata.map(Nodata::F64),
        format,
        palette: None,
        mask: false,
    };
    // terrano pads tiles past the image edge with nodata, or zero for integers and NaN for floats
    let padding_value = nodata.unwrap_or(if format.integer_range().is_some() {
        0.0
    } else {
        f64::NAN
    });
    let mut padding = Vec::new();
    for _ in 0..samples {
        format
            .encode(padding_value, &mut padding)
            .map_err(|e| e.to_string())?;
    }
    let path = asset_dir.join(SOURCE_COG_FILE);
    let mut writer = BufWriter::new(File::create(path).map_err(|e| e.to_string())?);
    write_cog_tiles(
        cols,
        rows,
        samples,
        &params,
        |level, tile_col, tile_row| {
            cog_tile(&levels[level], tile_col, tile_row, &padding)
                .map_err(terrano_core::Error::from)
        },
        &mut writer,
    )
    .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    drop(writer);
    for level in levels {
        level.remove()?;
    }
    write_manifest(
        asset_dir,
        SOURCE_COG_FILE.to_string(),
        &Georeference {
            grid,
            epsg: georeference.epsg,
        },
        format,
        bands,
        repeats_cells.then_some(uploaded_cells),
    )
}

fn band_colors(palette: Option<&[[u16; 3]]>) -> BandColors {
    let Some(palette) = palette else {
        return BandColors::Grey;
    };
    // tiff ColorMap entries go up to 65535, and some programs write them up to 255
    let is_8_bit = palette.iter().flatten().all(|&channel| channel <= 255);
    let shift = if is_8_bit { 0 } else { 8 };
    let to_bytes = |color: &[u16; 3]| color.map(|channel| (channel >> shift) as u8);
    BandColors::Table(palette.iter().map(to_bytes).collect())
}

fn write_manifest(
    asset_dir: &FilePath,
    cog_file: String,
    georeference: &Georeference,
    format: SampleFormat,
    bands: BandLayout,
    uploaded_cells: Option<UploadedCells>,
) -> Result<(), String> {
    let file = File::open(asset_dir.join(&cog_file)).map_err(|e| e.to_string())?;
    let reader = CogReader::open(file).map_err(|e| e.to_string())?;
    let base = &reader.levels()[0];
    let (cols, rows) = (base.width, base.height);
    let resolution = georeference.grid.pixel_width;
    let (value_low, value_high) = value_range(&reader, format, &bands.color_bands)?;
    let extent = mercator_extent(georeference, cols, rows)?;
    let manifest = ImageryManifest {
        cogs: vec![PlacedCog {
            cog_file,
            epsg: georeference.epsg,
            origin_x: georeference.grid.origin_x,
            origin_y: georeference.grid.origin_y,
            resolution,
            bounds_degrees: extent.bounds_degrees,
            mercator_resolution: extent.resolution,
            uploaded_cells,
        }],
        sample_format: format!("{format:?}"),
        bands,
        value_low,
        value_high,
        band_ranges: Vec::new(),
        colors: band_colors(base.palette()),
        transparent_class: None,
        summary: None,
        bounds_degrees: extent.bounds_degrees,
        max_zoom: max_zoom(extent.resolution),
    };
    open_layer(asset_dir, manifest.clone())
        .map_err(|e| format!("EPSG:{} cannot be tiled: {e}", georeference.epsg))?;
    store_manifest(asset_dir, &manifest)
}

fn store_manifest(asset_dir: &FilePath, manifest: &ImageryManifest) -> Result<(), String> {
    std::fs::create_dir_all(asset_dir.join("imagery")).map_err(|e| e.to_string())?;
    let json = serde_json::to_vec(manifest).map_err(|e| e.to_string())?;
    std::fs::write(asset_dir.join(MANIFEST_FILE), json).map_err(|e| e.to_string())
}

// around 0 for falls and rises, so that no change is pale
fn first_band_range(
    asset_dir: &FilePath,
    manifest: &ImageryManifest,
    falls_and_rises: bool,
) -> Result<(f64, f64), String> {
    let path = manifest.only_file(asset_dir).expect("a result is one file");
    let file = File::open(path).map_err(|e| e.to_string())?;
    let cells = coarsest_cells(&CogReader::open(file).map_err(|e| e.to_string())?)?;
    let mut values: Vec<f64> = cells.bands()[0].data().to_vec();
    values.retain(|value| value.is_finite());
    if falls_and_rises {
        values.iter_mut().for_each(|value| *value = value.abs());
    }
    values.sort_by(f64::total_cmp);
    let Some(lowest) = values.first() else {
        // a trend that is significant nowhere draws nothing
        return Ok((0.0, 1.0));
    };
    // a few wild cells make all others pale
    const SHARE_BELOW_THE_DARKEST: f64 = 0.98;
    let darkest = values[((values.len() - 1) as f64 * SHARE_BELOW_THE_DARKEST) as usize];
    Ok(match falls_and_rises {
        true => (-darkest, darkest),
        false => (*lowest, darkest),
    })
}

pub(crate) fn describe_op_result(
    asset_dir: &FilePath,
    is_categorical: bool,
    transparent_class: Option<f64>,
    summary: serde_json::Value,
) -> Result<(), String> {
    let manifest = stored_manifest(asset_dir)?;
    if summary["kind"] == "height_change" {
        let metres = |end: &str| summary[end].as_f64().map_or(0.0, f64::abs);
        let largest = metres("lowest").max(metres("highest"));
        let described = ImageryManifest {
            colors: BandColors::CutAndFill,
            value_low: -largest,
            value_high: largest,
            summary: Some(summary),
            ..manifest
        };
        return store_manifest(asset_dir, &described);
    }
    if let Some(drawn_as) = summary["first_band_drawn_as"].as_str() {
        let falls_and_rises = drawn_as == "fall_and_rise";
        let range = first_band_range(asset_dir, &manifest, falls_and_rises)?;
        let described = ImageryManifest {
            colors: match falls_and_rises {
                true => BandColors::FallAndRise,
                false => BandColors::Ramp,
            },
            bands: BandLayout {
                color_bands: vec![0],
                alpha_band: None,
                ..manifest.bands
            },
            value_low: range.0,
            value_high: range.1,
            summary: Some(summary),
            ..manifest
        };
        return store_manifest(asset_dir, &described);
    }
    let is_u8 = manifest.sample_format == format!("{:?}", SampleFormat::U8);
    let colors = match (is_categorical, is_u8) {
        (true, _) => BandColors::Hues,
        (false, true) => BandColors::Grey,
        (false, false) => BandColors::Ramp,
    };
    let described = ImageryManifest {
        colors,
        transparent_class,
        summary: Some(summary),
        ..manifest
    };
    store_manifest(asset_dir, &described)
}

fn coarsest_cells(reader: &CogReader<File>) -> Result<BandedRaster, String> {
    let levels = level_scales(reader, 1.0);
    let coarsest = levels.last().expect("the first level always qualifies");
    let level = &reader.levels()[coarsest.index];
    reader
        .read_window_bands(coarsest.index, 0, 0, level.width, level.height)
        .map_err(|e| e.to_string())
}

// none when cog_file was written by this server, without the tags of the upload
pub(crate) fn file_with_its_own_tags(asset_dir: &FilePath) -> Result<Option<PathBuf>, String> {
    let manifest = stored_manifest(asset_dir)?;
    let [placed] = manifest.cogs.as_slice() else {
        return Ok(None);
    };
    let file = match &placed.uploaded_cells {
        Some(cells) => cells.file.as_ref(),
        None => (placed.cog_file != SOURCE_COG_FILE).then_some(&placed.cog_file),
    };
    Ok(file.map(|file| asset_dir.join(file)))
}

// a cloud or a roof in the sun makes the ground black when the brightest pixel is white
const DRAWN_PART: [f64; 2] = [0.02, 0.98];

pub(crate) fn describe_scene(
    asset_dir: &FilePath,
    colour_bands: Option<[usize; 3]>,
    summary: serde_json::Value,
) -> Result<(), String> {
    let manifest = stored_manifest(asset_dir)?;
    let color_bands = colour_bands.map_or(vec![0], |bands| bands.to_vec());
    let file = File::open(asset_dir.join(&manifest.cogs[0].cog_file)).map_err(|e| e.to_string())?;
    let reader = CogReader::open(file).map_err(|e| e.to_string())?;
    let cells = coarsest_cells(&reader)?;
    // raw blue is brighter than raw red, so one range for all bands gives a green picture
    let band_ranges = color_bands
        .iter()
        .map(|&band| {
            let mut values: Vec<f64> = cells.bands()[band].data().to_vec();
            values.retain(|value| value.is_finite());
            values.sort_by(f64::total_cmp);
            let last = values.len().checked_sub(1)?;
            Some(DRAWN_PART.map(|part| values[(part * last as f64) as usize]))
        })
        .collect::<Option<Vec<[f64; 2]>>>()
        .ok_or("no part of the scene is on the terrain")?;
    let described = ImageryManifest {
        bands: BandLayout {
            color_bands,
            alpha_band: None,
            ..manifest.bands
        },
        band_ranges,
        colors: BandColors::Grey,
        summary: Some(summary),
        ..manifest
    };
    store_manifest(asset_dir, &described)
}

fn value_range(
    reader: &CogReader<File>,
    format: SampleFormat,
    color_bands: &[usize],
) -> Result<(f64, f64), String> {
    if format == SampleFormat::U8 {
        return Ok((0.0, 255.0));
    }
    let window = coarsest_cells(reader)?;
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    for &band in color_bands {
        for &value in window.bands()[band].data() {
            if value.is_finite() {
                low = low.min(value);
                high = high.max(value);
            }
        }
    }
    if low > high {
        return Err("every sample is nodata".into());
    }
    Ok((low, high))
}

struct MercatorExtent {
    bounds_degrees: [f64; 4],
    resolution: f64,
}

fn mercator_extent(
    georeference: &Georeference,
    cols: usize,
    rows: usize,
) -> Result<MercatorExtent, String> {
    const EDGE_STEPS: usize = 32;
    const PERIMETER_POINTS_PER_STEP: usize = 4;
    const POLE_ROUND_TRIP_DEGREES: f64 = 1e-6;
    let grid = &georeference.grid;
    let width = cols as f64 * grid.pixel_width;
    let height = rows as f64 * grid.pixel_height;
    let center_x = grid.origin_x + width / 2.0;
    let mut perimeter = Vec::with_capacity(PERIMETER_POINTS_PER_STEP * (EDGE_STEPS + 1));
    let mut pixel_neighbors = Vec::with_capacity(PERIMETER_POINTS_PER_STEP * (EDGE_STEPS + 1));
    for step in 0..=EDGE_STEPS {
        let t = step as f64 / EDGE_STEPS as f64;
        for (x, y) in [
            (grid.origin_x + t * width, grid.origin_y),
            (grid.origin_x + t * width, grid.origin_y - height),
            (grid.origin_x, grid.origin_y - t * height),
            (grid.origin_x + width, grid.origin_y - t * height),
        ] {
            perimeter.push(Coord3D { x, y, z: 0.0 });
            let toward_center = if x > center_x {
                -grid.pixel_width
            } else {
                grid.pixel_width
            };
            pixel_neighbors.push(Coord3D {
                x: x + toward_center,
                y,
                z: 0.0,
            });
        }
    }
    let transformer = Transformer::new(CrsDef::Epsg(georeference.epsg), CrsDef::Epsg(4326));
    let cannot_project = |e| format!("EPSG:{} cannot be projected: {e}", georeference.epsg);
    let projected = transformer
        .transform_batch(&perimeter)
        .map_err(cannot_project)?;
    let projected_neighbors = transformer
        .transform_batch(&pixel_neighbors)
        .map_err(cannot_project)?;
    let finest_pixel = projected
        .iter()
        .zip(&projected_neighbors)
        .filter(|(a, b)| a.y.abs() <= MERCATOR_MAX_LAT && b.y.abs() <= MERCATOR_MAX_LAT)
        .map(|(a, b)| (mercator_x(a.x) - mercator_x(b.x)).hypot(mercator_y(a.y) - mercator_y(b.y)))
        .fold(f64::INFINITY, f64::min);
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for point in &projected {
        bounds[0] = bounds[0].min(point.x);
        bounds[1] = bounds[1].min(point.y);
        bounds[2] = bounds[2].max(point.x);
        bounds[3] = bounds[3].max(point.y);
    }
    let [west, south, east, north] = bounds;
    let past_west = west < -180.0 - GLOBE_EDGE_TOLERANCE_DEGREES;
    let past_east = east > 180.0 + GLOBE_EDGE_TOLERANCE_DEGREES;
    let on_the_latitudes = south >= -90.0 - GLOBE_EDGE_TOLERANCE_DEGREES
        && north <= 90.0 + GLOBE_EDGE_TOLERANCE_DEGREES;
    let across_the_antimeridian = (past_west && east >= -180.0) || (past_east && west <= 180.0);
    if on_the_latitudes && across_the_antimeridian {
        return Err(format!(
            "the image lands at {bounds:?} in degrees, across the antimeridian: split it in two at 180 degrees"
        ));
    }
    if past_west || past_east || !on_the_latitudes {
        return Err(format!(
            "the image lands at {bounds:?} in degrees, off the globe: check the CRS, EPSG:{} was used",
            georeference.epsg
        ));
    }
    let mut bounds_degrees = [
        west.max(-180.0),
        south.max(-90.0),
        east.min(180.0),
        north.min(90.0),
    ];
    // perimeters of images around a pole reach neither the pole nor every longitude
    let degrees_to_source = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(georeference.epsg));
    let mut holds_a_pole = false;
    for pole_latitude in [90.0, -90.0] {
        let pole = Coord3D {
            x: 0.0,
            y: pole_latitude,
            z: 0.0,
        };
        // projections with no point for a pole fail, and their images contain no pole
        let Ok(in_source) = degrees_to_source.transform_batch(&[pole]) else {
            continue;
        };
        // stereographic projections send the far pole to the near pole's point
        let Ok(back) = transformer.transform_batch(&in_source) else {
            continue;
        };
        let holds_this_pole = (back[0].y - pole_latitude).abs() < POLE_ROUND_TRIP_DEGREES
            && (grid.origin_x..=grid.origin_x + width).contains(&in_source[0].x)
            && (grid.origin_y - height..=grid.origin_y).contains(&in_source[0].y);
        if holds_this_pole {
            holds_a_pole = true;
            bounds_degrees[0] = -180.0;
            bounds_degrees[2] = 180.0;
            let latitude_slot = if pole_latitude > 0.0 { 3 } else { 1 };
            bounds_degrees[latitude_slot] = pole_latitude;
        }
    }
    // some CRSs wrap longitude to -180..180
    let perimeter_jumps = projected
        .windows(PERIMETER_POINTS_PER_STEP + 1)
        .any(|points| (points[PERIMETER_POINTS_PER_STEP].x - points[0].x).abs() > 180.0);
    if perimeter_jumps && !holds_a_pole {
        return Err(format!(
            "the image lands at {bounds:?} in degrees, across the antimeridian: split it in two at 180 degrees"
        ));
    }
    // images wholly past web mercator's latitude edge have no pixel to measure
    let resolution = if finest_pixel.is_finite() {
        finest_pixel
    } else {
        (mercator_x(bounds_degrees[2]) - mercator_x(bounds_degrees[0])) / cols as f64
    };
    Ok(MercatorExtent {
        bounds_degrees,
        resolution,
    })
}

fn max_zoom(mercator_resolution: f64) -> u8 {
    let zoom = (2.0 * WEB_MERCATOR_EXTENT / (TILE_PX as f64 * mercator_resolution))
        .log2()
        .ceil();
    zoom.clamp(0.0, f64::from(MAX_ZOOM)) as u8
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LevelScale {
    index: usize,
    resolution: f64,
}

fn level_scales(reader: &CogReader<File>, base_resolution: f64) -> Vec<LevelScale> {
    let base = &reader.levels()[0];
    let mut scales: Vec<LevelScale> = reader
        .levels()
        .iter()
        .enumerate()
        .filter(|(_, level)| level.samples == base.samples)
        .map(|(index, level)| LevelScale {
            index,
            resolution: base_resolution * base.width as f64 / level.width as f64,
        })
        .collect();
    scales.sort_by(|a, b| a.resolution.total_cmp(&b.resolution));
    scales
}

fn level_for(levels: &[LevelScale], resolution: f64) -> LevelScale {
    levels
        .iter()
        .rev()
        .find(|level| level.resolution <= resolution * (1.0 + 1e-9))
        .copied()
        .unwrap_or(levels[0])
}

struct OpenCog {
    reader: CogReader<File>,
    levels: Vec<LevelScale>,
    origin_x: f64,
    origin_y: f64,
    resolution: f64,
}

impl OpenCog {
    fn open(asset_dir: &FilePath, placed: &PlacedCog) -> geoplumb::Result<Self> {
        let path = asset_dir.join(&placed.cog_file);
        let file = File::open(&path)
            .map_err(|e| geoplumb::Error::Source(format!("{}: {e}", path.display())))?;
        let reader = CogReader::open(file)?;
        Ok(Self {
            levels: level_scales(&reader, placed.resolution),
            reader,
            origin_x: placed.origin_x,
            origin_y: placed.origin_y,
            resolution: placed.resolution,
        })
    }

    fn extent(&self) -> Bbox {
        let base = &self.reader.levels()[0];
        Bbox::new(
            self.origin_x,
            self.origin_y - base.height as f64 * self.resolution,
            self.origin_x + base.width as f64 * self.resolution,
            self.origin_y,
        )
    }
}

struct ImageryCogSource {
    // every file has this CRS and these bands
    cogs: Arc<Vec<OpenCog>>,
    bands: BandLayout,
    band_count: u16,
    extent: Bbox,
    resolution: f64,
    crs: Crs,
    value_kind: ValueKind,
    cell_type: Dtype,
}

fn read_first_cover(
    cogs: &[OpenCog],
    bands: &BandLayout,
    req: &WindowReq,
    crs: &Crs,
    value_kind: ValueKind,
) -> geoplumb::Result<RasterChunk> {
    let mut covering = cogs
        .iter()
        .filter(|cog| cog.extent().intersects(&req.bbox))
        .peekable();
    // geoplumb asks for windows past every file too, and any file answers those with NaN
    let first = covering.next().unwrap_or(&cogs[0]);
    let read = |cog: &OpenCog| {
        let level = level_for(&cog.levels, req.resolution);
        let origin = (cog.origin_x, cog.origin_y);
        read_cog_chunk(&cog.reader, level, origin, req, crs.clone(), value_kind)
    };
    let merged = read(first)?;
    if covering.peek().is_none() {
        return Ok(merged);
    }

    let planes_of = |chunk: &RasterChunk| -> geoplumb::Result<Vec<Vec<f64>>> {
        chunk
            .bands
            .bands()
            .iter()
            .map(|band| Ok(band.to_raster()?.data().to_vec()))
            .collect()
    };
    let is_missing = |planes: &[Vec<f64>], pixel: usize| {
        let has_no_color = bands
            .color_bands
            .iter()
            .all(|&band| planes[band][pixel].is_nan());
        has_no_color
            || bands
                .alpha_band
                .is_some_and(|band| planes[band][pixel] == 0.0)
    };
    let mut planes = planes_of(&merged)?;
    let mut missing: Vec<usize> = (0..planes[0].len())
        .filter(|&pixel| is_missing(&planes, pixel))
        .collect();
    for cog in covering {
        if missing.is_empty() {
            break;
        }
        let below = planes_of(&read(cog)?)?;
        missing.retain(|&pixel| {
            if is_missing(&below, pixel) {
                return true;
            }
            for (plane, below) in planes.iter_mut().zip(&below) {
                plane[pixel] = below[pixel];
            }
            false
        });
    }
    let cols = (req.bbox.width() / req.resolution).round() as usize;
    let rows = (req.bbox.height() / req.resolution).round() as usize;
    let rasters = planes
        .into_iter()
        .map(|plane| Raster::from_vec(cols, rows, plane, req.resolution, f64::NAN))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(rasters)?,
        ..merged
    })
}

fn read_cog_chunk(
    reader: &CogReader<File>,
    level: LevelScale,
    origin: (f64, f64),
    req: &WindowReq,
    crs: Crs,
    value_kind: ValueKind,
) -> geoplumb::Result<RasterChunk> {
    let cols = (req.bbox.width() / req.resolution).round() as usize;
    let rows = (req.bbox.height() / req.resolution).round() as usize;
    let cog_level = &reader.levels()[level.index];
    let step = req.resolution / level.resolution;
    let left = (req.bbox.min_x - origin.0) / level.resolution;
    let top = (origin.1 - req.bbox.max_y) / level.resolution;
    let col_start = left.round().max(0.0) as usize;
    let row_start = top.round().max(0.0) as usize;
    let col_end = (left + cols as f64 * step).round().max(0.0) as usize;
    let row_end = (top + rows as f64 * step).round().max(0.0) as usize;
    let col_end = col_end.min(cog_level.width);
    let row_end = row_end.min(cog_level.height);

    let mut bands: Vec<Vec<f64>> = vec![vec![f64::NAN; cols * rows]; cog_level.samples];
    if col_start < col_end && row_start < row_end {
        let window = reader.read_window_bands(
            level.index,
            col_start,
            row_start,
            col_end - col_start,
            row_end - row_start,
        )?;
        let span = |start: f64, index: usize| -> (i64, i64) {
            let first = (start + index as f64 * step).round() as i64;
            let last = match value_kind {
                ValueKind::Categorical => first + 1,
                _ => (start + (index + 1) as f64 * step).round() as i64,
            };
            (first, last.max(first + 1))
        };
        let window_cols = (col_end - col_start) as i64;
        let window_rows = (row_end - row_start) as i64;
        for (plane, band) in bands.iter_mut().zip(window.bands()) {
            let data = band.data();
            for row in 0..rows {
                let (first_row, last_row) = span(top, row);
                let first_row = (first_row - row_start as i64).max(0);
                let last_row = (last_row - row_start as i64).min(window_rows);
                for col in 0..cols {
                    let (first_col, last_col) = span(left, col);
                    let first_col = (first_col - col_start as i64).max(0);
                    let last_col = (last_col - col_start as i64).min(window_cols);
                    let mut sum = 0.0;
                    let mut count = 0usize;
                    for source_row in first_row..last_row {
                        for source_col in first_col..last_col {
                            let value = data[(source_row * window_cols + source_col) as usize];
                            if value.is_finite() {
                                sum += value;
                                count += 1;
                            }
                        }
                    }
                    if count > 0 {
                        plane[row * cols + col] = sum / count as f64;
                    }
                }
            }
        }
    }
    let rasters = bands
        .into_iter()
        .map(|plane| Raster::from_vec(cols, rows, plane, req.resolution, f64::NAN))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(rasters)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

impl Source for ImageryCogSource {
    fn identity(&self) -> String {
        let mut digest = Sha256::new();
        for cog in self.cogs.iter() {
            digest.update(
                format!(
                    "{:?} {:?} {:?} {:?}",
                    cog.origin_x,
                    cog.origin_y,
                    cog.resolution,
                    cog.reader.levels()
                )
                .as_bytes(),
            );
        }
        format!(
            "ImageryCogSource crs={} value_kind={:?} extent={:?} resolution={:?} layout={}",
            self.crs,
            self.value_kind,
            self.extent,
            self.resolution,
            to_hex(&digest.finalize())
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(self.cell_type)),
            bands: SetField::one(self.band_count),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.resolution),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(BandKinds::from(self.value_kind)),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.extent.min_x,
            origin_y: self.extent.max_y,
            base_resolution: self.resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        let of_cog = |cog: &OpenCog| {
            let scale = level_for(&cog.levels, resolution);
            let level = &cog.reader.levels()[scale.index];
            let side = side_px * resolution / scale.resolution;
            CellsHeldByRead {
                window: side.min(level.width as f64) * side.min(level.height as f64),
                decoded_block: (level.tile_width * level.tile_height) as f64,
            }
        };
        self.cogs
            .iter()
            .map(of_cog)
            .reduce(|held, other| CellsHeldByRead {
                window: held.window.max(other.window),
                decoded_block: held.decoded_block.max(other.decoded_block),
            })
            .expect("an imagery source has a file")
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        let cogs = Arc::clone(&self.cogs);
        let bands = self.bands.clone();
        let crs = self.crs.clone();
        let (value_kind, cell_type) = (self.value_kind, self.cell_type);
        let req = *req;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let chunk = read_first_cover(&cogs, &bands, &req, &crs, value_kind)?;
                Ok(Chunk::Raster(RasterChunk {
                    bands: as_cell_type(chunk.bands, cell_type)?,
                    ..chunk
                }))
            })
            .await
            .expect("imagery read task panicked")
        })
    }
}

fn pixels_inside(out: &WindowReq, footprint: &Bbox) -> Option<WindowReq> {
    let res = out.resolution;
    let last_col = (out.bbox.width() / res).round() - 1.0;
    let last_row = (out.bbox.height() / res).round() - 1.0;
    let first_inside_col = ((footprint.min_x - out.bbox.min_x) / res - 0.5)
        .ceil()
        .max(0.0);
    let last_inside_col = ((footprint.max_x - out.bbox.min_x) / res - 0.5)
        .floor()
        .min(last_col);
    let first_inside_row = ((out.bbox.max_y - footprint.max_y) / res - 0.5)
        .ceil()
        .max(0.0);
    let last_inside_row = ((out.bbox.max_y - footprint.min_y) / res - 0.5)
        .floor()
        .min(last_row);
    if first_inside_col > last_inside_col || first_inside_row > last_inside_row {
        return None;
    }
    let bbox = Bbox::new(
        out.bbox.min_x + first_inside_col * res,
        out.bbox.max_y - (last_inside_row + 1.0) * res,
        out.bbox.min_x + (last_inside_col + 1.0) * res,
        out.bbox.max_y - first_inside_row * res,
    );
    Some(out.with_window(bbox, res))
}

struct FootprintReproject {
    reproject: Reproject,
    footprint: Bbox,
    mercator_resolution: f64,
}

impl Transform for FootprintReproject {
    fn constraint(&self) -> Constraint {
        self.reproject.constraint()
    }

    fn identity(&self) -> String {
        format!(
            "FootprintReproject {} footprint={:?}",
            self.reproject.identity(),
            self.footprint
        )
    }

    fn configure(&mut self, input: &Caps, area: InputArea, output: &Caps) -> geoplumb::Result<()> {
        self.reproject.configure(input, area, output)
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        input_extent: Option<Bbox>,
    ) -> geoplumb::Result<(GridSpec, Option<Bbox>)> {
        let (grid, extent) = self.reproject.output_grid(input, input_extent)?;
        let grid = GridSpec {
            // geoplumb's Reproject sizes its grid from the extent's diagonal, the manifest's max_zoom from the finest perimeter pixel
            base_resolution: self.mercator_resolution,
            ..grid
        };
        Ok((grid, extent))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        const CELLS_PER_SIDE: usize = 4;
        let inside = pixels_inside(out, &self.footprint).unwrap_or_else(|| {
            let (x, y) = (self.footprint.min_x, self.footprint.max_y);
            let corner_pixel = Bbox::new(x, y - out.resolution, x + out.resolution, y);
            out.with_window(corner_pixel, out.resolution)
        });
        let whole = self.reproject.plan(&inside)?;
        let cell_width = inside.bbox.width() / CELLS_PER_SIDE as f64;
        let cell_height = inside.bbox.height() / CELLS_PER_SIDE as f64;
        // geoplumb's Reproject takes the envelope of 21 points along each window edge, and a ring around a pole bulges past the chords between them
        let mut covered = whole.bbox;
        for row in 0..CELLS_PER_SIDE {
            for col in 0..CELLS_PER_SIDE {
                let min_x = inside.bbox.min_x + col as f64 * cell_width;
                let min_y = inside.bbox.min_y + row as f64 * cell_height;
                let cell = Bbox::new(min_x, min_y, min_x + cell_width, min_y + cell_height);
                let planned = self
                    .reproject
                    .plan(&inside.with_window(cell, inside.resolution))?;
                covered = covered.union(&planned.bbox);
            }
        }
        Ok(whole.with_window(covered, whole.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        self.reproject.spread(dirty, resolution)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        let res = out.resolution;
        let cols = (out.bbox.width() / res).round() as usize;
        let rows = (out.bbox.height() / res).round() as usize;
        let band_count = input.raster()?.bands.bands().len();
        let mut planes = vec![vec![f64::NAN; cols * rows]; band_count];
        if let Some(inside) = pixels_inside(out, &self.footprint) {
            let warped = self.reproject.compute(&inside, input)?;
            let warped = warped.raster()?;
            let first_col = ((inside.bbox.min_x - out.bbox.min_x) / res).round() as usize;
            let first_row = ((out.bbox.max_y - inside.bbox.max_y) / res).round() as usize;
            for (plane, band) in planes.iter_mut().zip(warped.bands.bands()) {
                let band = band.to_raster()?;
                let width = band.width();
                for (row, values) in band.data().chunks_exact(width).enumerate() {
                    let start = (first_row + row) * cols + first_col;
                    plane[start..start + width].copy_from_slice(values);
                }
            }
        }
        let rasters = planes
            .into_iter()
            .map(|plane| Raster::from_vec(cols, rows, plane, res, f64::NAN))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(rasters)?,
            bbox: out.bbox,
            resolution: res,
            crs: Crs::web_mercator(),
        }))
    }
}

struct LayerOfOneCrs {
    node: NodeId,
    footprint: Bbox,
}

struct ImageryLayer {
    engine: Engine,
    layers: Vec<LayerOfOneCrs>,
    manifest: ImageryManifest,
}

fn finest(cogs: &[&PlacedCog], of: fn(&PlacedCog) -> f64) -> f64 {
    cogs.iter()
        .map(|placed| of(placed))
        .fold(f64::INFINITY, f64::min)
}

fn cog_source(
    asset_dir: &FilePath,
    cogs: &[&PlacedCog],
    bands: &BandLayout,
    value_kind: ValueKind,
) -> geoplumb::Result<ImageryCogSource> {
    let open = cogs
        .iter()
        .map(|placed| OpenCog::open(asset_dir, placed))
        .collect::<geoplumb::Result<Vec<_>>>()?;
    let samples = open[0].reader.levels()[0].samples;
    let band_count = u16::try_from(samples)
        .map_err(|_| geoplumb::Error::Source(format!("{samples} bands is too many")))?;
    // the files of one asset share their sample format
    let cell_type = cell_type(open[0].reader.levels()[0].sample_format(), value_kind);
    let extent = open
        .iter()
        .map(OpenCog::extent)
        .reduce(|left, right| left.union(&right))
        .expect("every CRS has a file");
    Ok(ImageryCogSource {
        cogs: Arc::new(open),
        bands: bands.clone(),
        band_count,
        extent,
        resolution: finest(cogs, |placed| placed.resolution),
        crs: Crs::from_epsg(cogs[0].epsg)?,
        value_kind,
        cell_type,
    })
}

fn stored_manifest(asset_dir: &FilePath) -> Result<ImageryManifest, String> {
    let json = std::fs::read(asset_dir.join(MANIFEST_FILE))
        .map_err(|e| format!("{MANIFEST_FILE}: {e}"))?;
    serde_json::from_slice(&json).map_err(|e| format!("{MANIFEST_FILE}: {e}"))
}

// none for an upload
pub(crate) fn op_summary(asset_dir: &FilePath) -> Option<serde_json::Value> {
    stored_manifest(asset_dir).ok()?.summary
}

pub(crate) fn raster_source(
    asset_dir: &FilePath,
    value_kind: ValueKind,
) -> Result<Arc<dyn Source>, String> {
    let manifest = stored_manifest(asset_dir)?;
    let cogs_by_crs = mosaic::cogs_by_crs(&manifest.cogs);
    let [cogs] = cogs_by_crs.as_slice() else {
        return Err(format!(
            "its files are in {} coordinate systems, and a raster op reads one",
            cogs_by_crs.len()
        ));
    };
    let source =
        cog_source(asset_dir, cogs, &manifest.bands, value_kind).map_err(|e| e.to_string())?;
    Ok(Arc::new(source))
}

pub(crate) fn stored_format(asset_dir: &FilePath) -> Result<SampleFormat, String> {
    let manifest = stored_manifest(asset_dir)?;
    let first = OpenCog::open(asset_dir, &manifest.cogs[0]).map_err(|e| e.to_string())?;
    Ok(first.reader.levels()[0].sample_format())
}

pub(crate) struct CellSize {
    pub(crate) width: f64,
    pub(crate) height: f64,
    pub(crate) columns: usize,
    pub(crate) rows: usize,
}

pub(crate) struct ImageryCells {
    pub(crate) source: Arc<dyn Source>,
    // set when the source repeats the upload's cells to make them square
    pub(crate) uploaded: Option<CellSize>,
    pub(crate) alpha_band: Option<usize>,
    pub(crate) block: (usize, usize),
}

pub(crate) fn stored_cells(asset_dir: &FilePath) -> Result<ImageryCells, String> {
    let manifest = stored_manifest(asset_dir)?;
    let source = raster_source(asset_dir, ValueKind::Continuous)?;
    let first = OpenCog::open(asset_dir, &manifest.cogs[0]).map_err(|e| e.to_string())?;
    let level = &first.reader.levels()[0];
    let uploaded = match manifest.cogs.as_slice() {
        [only] => only.uploaded_cells.as_ref().map(|cells| CellSize {
            width: cells.width,
            height: cells.height,
            columns: cells.cols,
            rows: cells.rows,
        }),
        _ => None,
    };
    Ok(ImageryCells {
        source,
        uploaded,
        alpha_band: manifest.bands.alpha_band,
        block: (level.tile_width, level.tile_height),
    })
}

fn advice_for_square_cells(
    cogs: &[PlacedCog],
    placed: &PlacedCog,
    cells: &UploadedCells,
) -> String {
    let square_side = cells.width.min(cells.height);
    let epsg = placed.epsg;
    let reason = format!(
        "its cells are {} wide and {} high, and an op that compares a cell with its neighbours reads square ones",
        cells.width, cells.height
    );
    if cogs.len() > 1 {
        return format!(
            "{reason}. Convert each file with gdalwarp -r cubic -ot Float32 -tr {square_side} {square_side}, and upload the results"
        );
    }
    let (left, top) = (placed.origin_x, placed.origin_y);
    let right = left + cells.cols as f64 * cells.width;
    let bottom = top - cells.rows as f64 * cells.height;
    format!(
        "{reason}. Convert it with gdal_translate -a_srs EPSG:{epsg} -a_ullr {left} {top} {right} {bottom} <your file> placed.tif, \
         then gdalwarp -r cubic -ot Float32 -tr {square_side} {square_side} placed.tif square.tif, and upload square.tif"
    )
}

pub(crate) fn raster_source_for_neighbours(
    asset_dir: &FilePath,
    value_kind: ValueKind,
) -> Result<Arc<dyn Source>, String> {
    let manifest = stored_manifest(asset_dir)?;
    let repeated = manifest
        .cogs
        .iter()
        .find_map(|placed| Some((placed, placed.uploaded_cells.as_ref()?)));
    let Some((placed, cells)) = repeated else {
        return raster_source(asset_dir, value_kind);
    };
    let Some(file) = &cells.file else {
        return Err(advice_for_square_cells(&manifest.cogs, placed, cells));
    };
    CogSrc::open_file_cells(&asset_dir.join(file), value_kind, None)
        .and_then(StoredRaster::on_square_grid)
        .map(Arc::from)
        .map_err(|e| e.to_string())
}

fn open_layer(asset_dir: &FilePath, manifest: ImageryManifest) -> geoplumb::Result<ImageryLayer> {
    let mut graph = Graph::new();
    let mut layers = Vec::new();
    let value_kind = match &manifest.colors {
        BandColors::Hues | BandColors::Table(_) => ValueKind::Categorical,
        BandColors::Styled(colors) if colors.has_classes() => ValueKind::Categorical,
        BandColors::Grey
        | BandColors::Ramp
        | BandColors::Between(_)
        | BandColors::FallAndRise
        | BandColors::CutAndFill
        | BandColors::Styled(_) => ValueKind::Continuous,
    };
    for cogs in mosaic::cogs_by_crs(&manifest.cogs) {
        let source = cog_source(asset_dir, &cogs, &manifest.bands, value_kind)?;
        let footprint = cogs
            .iter()
            .map(|placed| mercator_footprint(placed.bounds_degrees))
            .reduce(|left, right| left.union(&right))
            .expect("every CRS has a file");
        let source = graph.add_source(Box::new(source));
        let node = graph.add_transform(
            source,
            Box::new(FootprintReproject {
                reproject: Reproject::new(Crs::web_mercator()),
                footprint,
                mercator_resolution: finest(&cogs, |placed| placed.mercator_resolution),
            }),
        );
        layers.push(LayerOfOneCrs { node, footprint });
    }
    Ok(ImageryLayer {
        engine: Engine::new(graph, CHUNK_BUDGET_BYTES)?,
        layers,
        manifest,
    })
}

struct OpenImageryLayer {
    asset_id: Uuid,
    manifest_written_at: SystemTime,
    layer: Arc<ImageryLayer>,
}

#[derive(Default)]
pub struct ImageryLayers {
    open: Mutex<Vec<OpenImageryLayer>>,
}

impl ImageryLayers {
    pub fn new() -> Self {
        ImageryLayers::default()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<OpenImageryLayer>> {
        // poisoned lists still contain only whole Arcs
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn forget(&self, id: Uuid) {
        self.lock().retain(|open| open.asset_id != id);
    }

    async fn get_or_open(
        &self,
        id: Uuid,
        data_dir: &FilePath,
    ) -> Result<Option<Arc<ImageryLayer>>, String> {
        // read before the manifest, so a tiling published in between is opened by the next request
        let Some(manifest_written_at) = manifest_written_at(data_dir, id).await? else {
            return Ok(None);
        };
        if let Some(layer) = self.find(id, manifest_written_at) {
            return Ok(Some(layer));
        }
        let Some(manifest) = read_manifest(data_dir, id).await? else {
            return Ok(None);
        };
        let asset_dir: PathBuf = data_dir.join(id.to_string());
        let layer = tokio::task::spawn_blocking(move || open_layer(&asset_dir, manifest))
            .await
            .expect("imagery layer task panicked")
            .map_err(|e| e.to_string())?;
        if let Some(opened_meanwhile) = self.find(id, manifest_written_at) {
            return Ok(Some(opened_meanwhile));
        }
        let layer = Arc::new(layer);
        let mut open = self.lock();
        open.retain(|open| open.asset_id != id);
        if open.len() >= MAX_OPEN_LAYERS {
            open.remove(0);
        }
        open.push(OpenImageryLayer {
            asset_id: id,
            manifest_written_at,
            layer: Arc::clone(&layer),
        });
        Ok(Some(layer))
    }

    fn find(&self, id: Uuid, manifest_written_at: SystemTime) -> Option<Arc<ImageryLayer>> {
        self.lock()
            .iter()
            .find(|open| open.asset_id == id && open.manifest_written_at == manifest_written_at)
            .map(|open| Arc::clone(&open.layer))
    }
}

pub(crate) fn category_color(v: f64) -> [u8; 4] {
    // the golden angle, so that classes with numbers in a row differ most
    const HUE_STEP: f64 = 137.5;
    let [r, g, b] = hsv_to_rgb(v * HUE_STEP, 0.75, 0.95);
    [r, g, b, 255]
}

// blue, cyan, green, yellow and red
const RAMP: [[u8; 3]; 5] = [
    [0, 0, 128],
    [0, 153, 255],
    [0, 204, 77],
    [255, 255, 0],
    [255, 51, 0],
];

fn color_between(stops: &[[u8; 3]], share: f64) -> [u8; 3] {
    let place = share * (stops.len() - 1) as f64;
    let below = (place as usize).min(stops.len() - 2);
    std::array::from_fn(|channel| {
        let [from, to] = [stops[below], stops[below + 1]].map(|stop| f64::from(stop[channel]));
        (from + (to - from) * (place - below as f64)).round() as u8
    })
}

fn hsv_to_rgb(h: f64, s: f64, v: f64) -> [u8; 3] {
    let c = v * s;
    let hp = (h.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    [
        ((r + m) * 255.0) as u8,
        ((g + m) * 255.0) as u8,
        ((b + m) * 255.0) as u8,
    ]
}

fn fall_or_rise_color(share_of_darkest: f64) -> [u8; 3] {
    const NO_CHANGE: [f64; 3] = [245.0, 245.0, 235.0];
    const FALL: [f64; 3] = [140.0, 81.0, 10.0];
    const RISE: [f64; 3] = [0.0, 104.0, 55.0];
    let darkest = if share_of_darkest < 0.0 { FALL } else { RISE };
    std::array::from_fn(|channel| {
        let change = darkest[channel] - NO_CHANGE[channel];
        (NO_CHANGE[channel] + change * share_of_darkest.abs()).round() as u8
    })
}

fn to_channel(value: f64, low: f64, high: f64) -> u8 {
    let span = (high - low).max(f64::EPSILON);
    (((value - low) / span).clamp(0.0, 1.0) * 255.0).round() as u8
}

pub(crate) fn encode_png(image: &RgbaImage) -> Vec<u8> {
    let mut buffer = Cursor::new(Vec::new());
    image
        .write_to(&mut buffer, image::ImageFormat::Png)
        .expect("png encode");
    buffer.into_inner()
}

fn paint(
    chunk: &RasterChunk,
    manifest: &ImageryManifest,
    colors: &BandColors,
    [cols, rows]: [u32; 2],
) -> geoplumb::Result<RgbaImage> {
    let bands = &manifest.bands;
    let raster = |band: usize| {
        let missing = geoplumb::Error::Kind("raster with the manifest's bands");
        Ok(chunk.bands.band(band).ok_or(missing)?.to_raster()?)
    };
    if let BandColors::Styled(styled) = colors {
        let rasters = (0..chunk.bands.bands().len())
            .map(raster)
            .collect::<geoplumb::Result<Vec<_>>>()?;
        let alpha = bands.alpha_band.map(|band| rasters[band].data());
        let mut image = RgbaImage::new(cols, rows);
        for (index, pixel) in image.pixels_mut().enumerate() {
            let Some([red, green, blue, opacity]) =
                styled.color(|band| rasters[band].data()[index])
            else {
                continue;
            };
            let covered =
                alpha.map_or(255, |band| to_channel(band[index], 0.0, bands.opaque_alpha));
            let opacity = (u16::from(opacity) * u16::from(covered) / 255) as u8;
            *pixel = Rgba([red, green, blue, opacity]);
        }
        return Ok(image);
    }
    let color_rasters = bands
        .color_bands
        .iter()
        .map(|&band| raster(band))
        .collect::<geoplumb::Result<Vec<_>>>()?;
    let color: Vec<&[f64]> = color_rasters.iter().map(|raster| raster.data()).collect();
    let alpha_raster = bands.alpha_band.map(raster).transpose()?;
    let alpha = alpha_raster.as_deref().map(Raster::data);
    let shared_range = [manifest.value_low, manifest.value_high];
    let channel = |place: usize, value: f64| {
        let [low, high] = manifest
            .band_ranges
            .get(place)
            .copied()
            .unwrap_or(shared_range);
        to_channel(value, low, high)
    };
    let mut image = RgbaImage::new(cols, rows);
    for (index, pixel) in image.pixels_mut().enumerate() {
        // gdal nodata applies per band
        if color.iter().all(|band| band[index].is_nan())
            || manifest.transparent_class == Some(color[0][index])
        {
            continue;
        }
        // ground without a change shows the map under it
        if *colors == BandColors::CutAndFill && color[0][index] == 0.0 {
            continue;
        }
        let opacity = alpha.map_or(255, |band| to_channel(band[index], 0.0, bands.opaque_alpha));
        let first = channel(0, color[0][index]);
        *pixel = match color.as_slice() {
            [_, green, blue] => Rgba([
                first,
                channel(1, green[index]),
                channel(2, blue[index]),
                opacity,
            ]),
            _ => {
                let [red, green, blue] = match colors {
                    BandColors::Grey => [first; 3],
                    BandColors::Ramp => color_between(&RAMP, f64::from(first) / 255.0),
                    BandColors::Between(stops) => color_between(stops, f64::from(first) / 255.0),
                    BandColors::FallAndRise => {
                        fall_or_rise_color(f64::from(first) / 255.0 * 2.0 - 1.0)
                    }
                    BandColors::Hues => {
                        let [red, green, blue, _] = category_color(color[0][index]);
                        [red, green, blue]
                    }
                    BandColors::Table(palette) => palette[color[0][index] as usize],
                    BandColors::CutAndFill => {
                        let share_of_largest = color[0][index] / manifest.value_high;
                        let Rgba([red, green, blue, _]) =
                            cut_or_fill_color(share_of_largest.clamp(-1.0, 1.0));
                        [red, green, blue]
                    }
                    BandColors::Styled(_) => unreachable!("styled rasters are painted above"),
                };
                Rgba([red, green, blue, opacity])
            }
        };
    }
    Ok(image)
}

struct PixelWindow {
    bounds: Bbox,
    resolution: f64,
    cols: u32,
    rows: u32,
}

async fn render_layer(
    layer: &ImageryLayer,
    of_one_crs: &LayerOfOneCrs,
    window: &PixelWindow,
    colors: &BandColors,
) -> geoplumb::Result<Option<RgbaImage>> {
    let resolution = window.resolution;
    // bilinear resampling reads one pixel past the footprint edge
    let footprint = of_one_crs.footprint.expand(resolution);
    if !window.bounds.intersects(&footprint) {
        return Ok(None);
    }
    let clipped = Bbox::new(
        window.bounds.min_x.max(footprint.min_x),
        window.bounds.min_y.max(footprint.min_y),
        window.bounds.max_x.min(footprint.max_x),
        window.bounds.max_y.min(footprint.max_y),
    );
    let pulled = layer
        .engine
        .pull(
            of_one_crs.node,
            WindowReq {
                bbox: clipped,
                resolution,
                time: None,
            },
        )
        .await?;
    let value_kinds = &layer.engine.caps(of_one_crs.node).raster().value_kinds;
    let chunk = resample_to_grid(
        pulled.raster()?,
        &window.bounds,
        window.cols as usize,
        window.rows as usize,
        value_kinds,
    )?;
    paint(&chunk, &layer.manifest, colors, [window.cols, window.rows]).map(Some)
}

async fn render_tile_png(
    layer: &ImageryLayer,
    tile: XyzTile,
    colors: &BandColors,
) -> geoplumb::Result<Vec<u8>> {
    let window = PixelWindow {
        bounds: tile.bbox(),
        resolution: tile.resolution(),
        cols: TILE_PX as u32,
        rows: TILE_PX as u32,
    };
    render_window_png(layer, &window, colors).await
}

async fn render_window_png(
    layer: &ImageryLayer,
    window: &PixelWindow,
    colors: &BandColors,
) -> geoplumb::Result<Vec<u8>> {
    let mut image = RgbaImage::new(window.cols, window.rows);
    for of_one_crs in &layer.layers {
        let Some(below) = render_layer(layer, of_one_crs, window, colors).await? else {
            continue;
        };
        for (pixel, below) in image.pixels_mut().zip(below.pixels()) {
            if pixel.0[3] == 0 {
                *pixel = *below;
            }
        }
    }
    Ok(encode_png(&image))
}

pub(crate) struct WindowPicture {
    pub(crate) png: Vec<u8>,
    pub(crate) cols: u32,
    pub(crate) rows: u32,
}

const MOST_WINDOW_SIDE: f64 = 4096.0;

pub(crate) async fn window_picture(
    state: &AppState,
    asset_id: Uuid,
    mercator_window: Bbox,
) -> Result<WindowPicture, String> {
    let layer = state
        .imagery_layers
        .get_or_open(asset_id, &state.data_dir)
        .await?
        .ok_or_else(|| format!("asset {asset_id} has no imagery tiles"))?;
    let width = mercator_window.max_x - mercator_window.min_x;
    let height = mercator_window.max_y - mercator_window.min_y;
    let resolution = layer
        .manifest
        .finest_mercator_resolution()
        .max(width.max(height) / MOST_WINDOW_SIDE);
    let cols = (width / resolution).ceil().max(1.0) as u32;
    let rows = (height / resolution).ceil().max(1.0) as u32;
    let window = PixelWindow {
        bounds: mercator_window,
        resolution,
        cols,
        rows,
    };
    let png = render_window_png(&layer, &window, &layer.manifest.colors)
        .await
        .map_err(|error| format!("imagery of asset {asset_id} failed: {error}"))?;
    Ok(WindowPicture { png, cols, rows })
}

// a 100,000 pixel square raster has 204,000 tiles down to its own resolution
const MOST_WRITTEN_TILES: u64 = 1_000_000;

pub(crate) async fn write_tms_tiles(
    state: &AppState,
    asset: &crate::Asset,
    directory: &FilePath,
) -> Result<(), String> {
    let layer = state
        .imagery_layers
        .get_or_open(asset.id, &state.data_dir)
        .await?
        .ok_or_else(|| format!("asset {} has no imagery tiles", asset.id))?;
    let footprint = layer.manifest.mercator_footprint();
    let levels: Vec<(u8, TileLimits)> = (0..=layer.manifest.max_zoom)
        .map(|z| (z, tile_limits(&footprint, z)))
        .collect();
    let tile_count: u64 = levels
        .iter()
        .map(|(_, limits)| {
            u64::from(limits.max_col - limits.min_col + 1)
                * u64::from(limits.max_row - limits.min_row + 1)
        })
        .sum();
    if tile_count > MOST_WRITTEN_TILES {
        return Err(format!(
            "asset {} has {tile_count} imagery tiles, and at most {MOST_WRITTEN_TILES} are copied",
            asset.id
        ));
    }

    let write_failed = |error: std::io::Error| format!("writing an imagery tile failed: {error}");
    for (z, limits) in levels {
        for x in limits.min_col..=limits.max_col {
            let column = directory.join(z.to_string()).join(x.to_string());
            tokio::fs::create_dir_all(&column)
                .await
                .map_err(write_failed)?;
            refuse_full_disk(directory)?;
            for y in limits.min_row..=limits.max_row {
                let png = {
                    let _slot = loop {
                        if let Some(slot) = state.render_slots.take().await {
                            break slot;
                        }
                    };
                    render_tile_png(&layer, XyzTile { z, x, y }, &layer.manifest.colors)
                        .await
                        .map_err(|error| format!("imagery tile {z}/{x}/{y} failed: {error}"))?
                };
                // tms rows count up from the south edge, xyz rows down from the north edge
                let tms_y = (1u32 << z) - 1 - y;
                tokio::fs::write(column.join(format!("{tms_y}.png")), png)
                    .await
                    .map_err(write_failed)?;
            }
        }
    }
    // the open layer reads the files it was opened with, whatever a new tiling publishes meanwhile
    let current = read_manifest(&state.data_dir, asset.id).await?;
    if current.as_ref() != Some(&layer.manifest) {
        return Err(format!(
            "asset {} was tiled again while its imagery was copied, send the request again",
            asset.id
        ));
    }
    let tile_map = tile_map_document(&asset.name, &layer.manifest, |z| z.to_string());
    tokio::fs::write(directory.join("tilemapresource.xml"), tile_map)
        .await
        .map_err(write_failed)
}

pub(crate) fn no_imagery(id: Uuid) -> Response {
    (
        StatusCode::NOT_FOUND,
        format!("asset {id} has no imagery tiles: upload a georeferenced GeoTIFF, JPEG, PNG or JPEG 2000"),
    )
        .into_response()
}

pub(crate) fn server_error(context: &str, error: impl std::fmt::Display) -> Response {
    tracing::warn!("{context}: {error}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

#[derive(Deserialize)]
struct TileColors {
    // such as 440154,21918c,fde725, from the lowest value to the highest
    colors: Option<String>,
}

fn parse_colors(text: &str) -> Option<BandColors> {
    const MOST_COLORS: usize = 16;
    let stops = text
        .split(',')
        .map(|color| {
            let is_hex = color.len() == 6 && color.bytes().all(|digit| digit.is_ascii_hexdigit());
            let [_, red, green, blue] = u32::from_str_radix(color, 16).ok()?.to_be_bytes();
            is_hex.then_some([red, green, blue])
        })
        .collect::<Option<Vec<_>>>()?;
    (2..=MOST_COLORS)
        .contains(&stops.len())
        .then_some(BandColors::Between(stops))
}

async fn imagery_tile(
    State(state): State<Arc<AppState>>,
    Path((id, z, x, y)): Path<(Uuid, u8, u32, String)>,
    Query(TileColors { colors }): Query<TileColors>,
) -> Result<Response, Refusal> {
    let colors = colors
        .map(|text| parse_colors(&text).ok_or(StatusCode::BAD_REQUEST.into_response()))
        .transpose()?;
    let y: u32 = y
        .strip_suffix(".png")
        .and_then(|digits| digits.parse().ok())
        .ok_or(StatusCode::BAD_REQUEST.into_response())?;
    if z > MAX_ZOOM {
        return Err(StatusCode::BAD_REQUEST.into_response().into());
    }
    let side = 1u32 << z;
    if x >= side || y >= side {
        return Err(StatusCode::NOT_FOUND.into_response().into());
    }
    let asset = state
        .db
        .get_asset(id)
        .await
        .map_err(|e| server_error("imagery asset lookup failed", e))?;
    if asset.is_none() {
        return Err(no_imagery(id).into());
    }
    tile_png_response(&state, id, XyzTile { z, x, y }, colors).await
}

pub(crate) async fn tile_png_response(
    state: &AppState,
    id: Uuid,
    tile: XyzTile,
    wanted_colors: Option<BandColors>,
) -> Result<Response, Refusal> {
    let Some(_slot) = state.render_slots.take().await else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
        )
            .into_response()
            .into());
    };
    let layer = state
        .imagery_layers
        .get_or_open(id, &state.data_dir)
        .await
        .map_err(|e| server_error("imagery layer open failed", e))?
        .ok_or_else(|| no_imagery(id))?;
    let stored_colors = &layer.manifest.colors;
    let colors = match (stored_colors, &wanted_colors) {
        (BandColors::Grey | BandColors::Ramp, Some(wanted)) => wanted,
        _ => stored_colors,
    };
    let png = render_tile_png(&layer, tile, colors)
        .await
        .map_err(|e| server_error("imagery tile render failed", e))?;
    let headers = [
        (
            header::CACHE_CONTROL,
            CachePolicy::asset_tile().cache_control_header(),
        ),
        (header::CONTENT_TYPE, "image/png".to_string()),
    ];
    Ok((headers, png).into_response())
}

async fn imagery_tilejson(
    State(state): State<Arc<AppState>>,
    Extension(link_key): Extension<LinkKey>,
    Path(id): Path<Uuid>,
) -> Result<Response, Refusal> {
    let asset = state
        .db
        .get_asset(id)
        .await
        .map_err(|e| server_error("imagery asset lookup failed", e))?
        .ok_or_else(|| no_imagery(id))?;
    let manifest = read_manifest(&state.data_dir, id)
        .await
        .map_err(|e| server_error("imagery manifest read failed", e))?
        .ok_or_else(|| no_imagery(id))?;
    let mut tilejson = serde_json::json!({
        "tilejson": "3.0.0",
        "name": asset.name,
        "scheme": "xyz",
        "format": "png",
        "tiles": [link_key.append_to(&tile_template(id))],
        "minzoom": 0,
        "maxzoom": manifest.max_zoom,
        "bounds": manifest.bounds_degrees,
    });
    if let Some(summary) = manifest.summary {
        tilejson["summary"] = summary;
    }
    Ok(Json(tilejson).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use geoplumb::caps::RasterCaps;

    fn gdal_fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/imagery_rgb_gdal_cog.tif")
    }

    #[test]
    fn world_files_name_the_center_of_the_top_left_pixel() {
        let grid = parse_world_file("0.5\n0\n0\n-0.25\n10.25\n50.125\n").unwrap();
        assert_eq!(
            grid,
            PixelGrid {
                origin_x: 10.0,
                origin_y: 50.25,
                pixel_width: 0.5,
                pixel_height: 0.25,
            }
        );
    }

    #[test]
    fn a_rotated_world_file_is_refused() {
        let error = parse_world_file("1\n0.1\n0\n-1\n0\n0").unwrap_err();
        assert!(error.contains("rotated"), "{error}");
    }

    #[test]
    fn a_short_world_file_is_refused() {
        let error = parse_world_file("1\n0\n0\n-1").unwrap_err();
        assert!(error.contains("6 lines"), "{error}");
    }

    #[test]
    fn a_south_up_world_file_is_refused() {
        let error = parse_world_file("1\n0\n0\n1\n0\n0").unwrap_err();
        assert!(error.contains("negative y"), "{error}");
    }

    #[test]
    fn bounds_must_cover_ground() {
        for raw in ["1,2,3", "3,2,1,4", "1,4,3,2", "a,b,c,d", "1,2,inf,4"] {
            assert!(parse_bounds(raw).is_err(), "{raw}");
        }
        assert_eq!(parse_bounds("1, 2, 3, 4"), Ok([1.0, 2.0, 3.0, 4.0]));
    }

    #[test]
    fn a_world_file_without_a_crs_is_refused() {
        let form = ImageryForm {
            world_file: Some("1\n0\n0\n-1\n0\n0".into()),
            ..ImageryForm::default()
        };
        let error = form_georeference(&form, 4, 4).unwrap_err();
        assert!(error.contains("crs"), "{error}");
    }

    #[test]
    fn four_bands_are_alpha_only_when_the_file_says_so() {
        let declared = band_layout(4, true, SampleFormat::U8);
        assert_eq!(declared.alpha_band, Some(3));
        assert_eq!(declared.opaque_alpha, 255.0);
        assert_eq!(band_layout(4, false, SampleFormat::U8).alpha_band, None);
        assert_eq!(band_layout(2, true, SampleFormat::U16).alpha_band, Some(1));
        assert_eq!(
            band_layout(1, false, SampleFormat::F32).color_bands,
            vec![0]
        );
    }

    #[test]
    fn decoding_is_limited_by_side_and_decoded_bytes_not_by_memory() {
        assert!(check_decoded_size(8192, 8192, 4).is_ok());
        assert!(check_decoded_size(23_170, 23_170, 4).is_ok());
        let error = check_decoded_size(23_171, 23_171, 4).unwrap_err();
        assert!(error.contains("2147483648 decoded bytes"), "{error}");
        assert!(check_decoded_size(MAX_SIDE, 1, 4).is_ok());
        assert!(check_decoded_size(MAX_SIDE + 1, 1, 4).is_err());
        assert!(check_decoded_size(usize::MAX, usize::MAX, usize::MAX).is_err());
    }

    #[test]
    fn pixels_past_half_a_pixel_of_drift_are_not_square() {
        let grid = PixelGrid {
            origin_x: 0.0,
            origin_y: 0.0,
            pixel_width: 1.0,
            pixel_height: 1.001,
        };
        assert!(grid.has_square_pixels(100, 100));
        assert!(!grid.has_square_pixels(1000, 100));
    }

    #[test]
    fn non_square_pixels_resample_onto_the_finer_axis() {
        let asset_dir = tempfile::tempdir().unwrap();
        let scratch =
            ScratchRaster::create(asset_dir.path(), DECODED_SCRATCH_FILE, 2, 2, 1).unwrap();
        scratch.write_pixels(0, 0, &[1, 2, 3, 4]).unwrap();
        let decoded = DecodedRaster {
            scratch,
            samples: 1,
            format: SampleFormat::U8,
            nodata: None,
        };
        let grid = PixelGrid {
            origin_x: 0.0,
            origin_y: 0.0,
            pixel_width: 2.0,
            pixel_height: 1.0,
        };
        let (square, square_grid) = onto_square_pixels(asset_dir.path(), decoded, grid).unwrap();
        assert_eq!((square.scratch.cols, square.scratch.rows), (4, 2));
        assert_eq!(square_grid.pixel_width, 1.0);
        assert_eq!(square_grid.pixel_height, 1.0);
        let mut pixels = [0; 8];
        square.scratch.read_pixels(0, 0, &mut pixels).unwrap();
        assert_eq!(pixels, [1, 1, 2, 2, 3, 3, 4, 4]);
        assert!(
            !asset_dir
                .path()
                .join("imagery")
                .join(DECODED_SCRATCH_FILE)
                .exists()
        );
    }

    #[test]
    fn overviews_round_the_average_of_the_data_and_leave_nodata_blocks_nodata() {
        let asset_dir = tempfile::tempdir().unwrap();
        let finer = ScratchRaster::create(asset_dir.path(), DECODED_SCRATCH_FILE, 3, 3, 1).unwrap();
        finer
            .write_pixels(0, 0, &[10, 0, 7, 21, 0, 0, 5, 6, 0])
            .unwrap();
        let coarser =
            overview_level(asset_dir.path(), &finer, 1, SampleFormat::U8, Some(0.0)).unwrap();
        assert_eq!((coarser.cols, coarser.rows), (2, 2));
        let mut pixels = [0; 4];
        coarser.read_pixels(0, 0, &mut pixels).unwrap();
        assert_eq!(pixels, [16, 7, 6, 0]);
    }

    #[test]
    fn float_overviews_skip_nan_and_keep_every_band() {
        let asset_dir = tempfile::tempdir().unwrap();
        let mut samples = Vec::new();
        for value in [1.0, 100.0, f64::NAN, 200.0, 3.0, f64::NAN, f64::NAN, 600.0] {
            SampleFormat::F32.encode(value, &mut samples).unwrap();
        }
        let finer = ScratchRaster::create(asset_dir.path(), DECODED_SCRATCH_FILE, 2, 2, 8).unwrap();
        finer.write_pixels(0, 0, &samples).unwrap();
        let coarser = overview_level(
            asset_dir.path(),
            &finer,
            1,
            SampleFormat::F32,
            Some(f64::NAN),
        )
        .unwrap();
        let mut pixel = [0; 8];
        coarser.read_pixels(0, 0, &mut pixel).unwrap();
        assert_eq!(SampleFormat::F32.decode(&pixel[..4]).unwrap(), 2.0);
        assert_eq!(SampleFormat::F32.decode(&pixel[4..]).unwrap(), 300.0);
    }

    #[test]
    fn gdal_overviews_are_scaled_by_width_not_by_their_missing_tags() {
        let file = File::open(gdal_fixture()).unwrap();
        let reader = CogReader::open(file).unwrap();
        let levels = level_scales(&reader, 0.25);
        assert_eq!(levels[0].resolution, 0.25);
        assert_eq!(levels[1].resolution, 0.5);
        assert_eq!(level_for(&levels, 0.25).index, 0);
        assert_eq!(level_for(&levels, 0.6).index, 1);
        assert_eq!(level_for(&levels, 1000.0).index, 1);
        assert_eq!(level_for(&levels, 0.1).index, 0);
    }

    #[test]
    fn the_cog_source_extent_is_its_base_level_in_the_source_crs() {
        let fixture = gdal_fixture();
        let cog = OpenCog::open(
            fixture.parent().unwrap(),
            &PlacedCog {
                cog_file: fixture.file_name().unwrap().to_string_lossy().into_owned(),
                epsg: 4326,
                origin_x: 7.0,
                origin_y: 47.0,
                resolution: 0.001,
                bounds_degrees: [7.0, 46.488, 7.512, 47.0],
                mercator_resolution: 100.0,
                uploaded_cells: None,
            },
        )
        .unwrap();
        // gdalinfo gives the fixture 512 by 512 pixels of 0.001 degrees from 7 east, 47 north
        assert_eq!(
            cog.extent(),
            Bbox::new(7.0, 47.0 - 0.512, 7.0 + 0.512, 47.0)
        );
    }

    #[test]
    fn a_window_utm_cannot_reach_fails_the_footprint_plan() {
        let caps = |crs: Crs| {
            Caps::Raster(RasterCaps {
                dtypes: BandDtypes::from(Dtype::F64),
                bands: 1,
                crs,
                resolution: ResRange::ANY,
                chunk_px: 256,
                value_kinds: BandKinds::from(ValueKind::Continuous),
                masked: false,
            })
        };
        // utm zone 32n's transverse mercator has no image of the equator 90 degrees east of its 9 degree meridian
        let window = Bbox::new(
            mercator_x(97.0),
            mercator_y(-1.0),
            mercator_x(101.0),
            mercator_y(1.0),
        );
        let mut footprint_reproject = FootprintReproject {
            reproject: Reproject::new(Crs::web_mercator()),
            footprint: window,
            mercator_resolution: 10_000.0,
        };
        footprint_reproject
            .configure(
                &caps(Crs::from_epsg(32632).unwrap()),
                InputArea {
                    grid: GridSpec {
                        origin_x: 0.0,
                        origin_y: 0.0,
                        base_resolution: 10_000.0,
                        chunk_px: 256,
                        chunk_px_halving_levels: 0,
                    },
                    extent: None,
                    data_bounds: None,
                },
                &caps(Crs::web_mercator()),
            )
            .unwrap();
        let error = footprint_reproject
            .plan(&WindowReq {
                bbox: window,
                resolution: 10_000.0,
                time: None,
            })
            .unwrap_err();
        assert!(matches!(error, geoplumb::Error::Projection(_)), "{error}");
    }

    fn result_layer(
        asset_dir: &FilePath,
        format: SampleFormat,
        is_categorical: bool,
        transparent_class: Option<f64>,
        value: impl Fn(usize, usize) -> f64,
    ) -> ImageryLayer {
        write_result(asset_dir, format, &[&value]);
        let summary = serde_json::json!({ "kind": "values" });
        described_layer(asset_dir, is_categorical, transparent_class, summary)
    }

    fn described_layer(
        asset_dir: &FilePath,
        is_categorical: bool,
        transparent_class: Option<f64>,
        summary: serde_json::Value,
    ) -> ImageryLayer {
        describe_op_result(asset_dir, is_categorical, transparent_class, summary).unwrap();
        open_layer(asset_dir, stored_manifest(asset_dir).unwrap()).unwrap()
    }

    fn write_result(
        asset_dir: &FilePath,
        format: SampleFormat,
        bands: &[&dyn Fn(usize, usize) -> f64],
    ) {
        const SIDE: usize = 512;
        let bands = bands
            .iter()
            .map(|value| {
                let values = (0..SIDE * SIDE)
                    .map(|index| value(index / SIDE, index % SIDE))
                    .collect();
                Raster::from_vec(SIDE, SIDE, values, 10.0, f64::NAN).unwrap()
            })
            .collect();
        let bands = BandedRaster::new(bands).unwrap();
        let params = CogParams {
            overview_levels: 0,
            geo_keys: terrano_core::GeoKeyDirectory::projected(32632),
            origin_x: 400_000.0,
            origin_y: 5_200_000.0,
            pixel_width: 10.0,
            pixel_height: 10.0,
            format,
            nodata: None,
            ..CogParams::default()
        };
        let path = asset_dir.join("result.tif");
        let mut file = File::create(&path).unwrap();
        terrano_core::write_cog_bands(&bands, &params, &mut file).unwrap();
        let form = ImageryForm {
            asset_type: Some("imagery".to_string()),
            ..ImageryForm::default()
        };
        prepare_upload(&path, asset_dir, AssetType::Imagery, &form).unwrap();
    }

    async fn colors_drawn(layer: &ImageryLayer) -> std::collections::BTreeSet<[u8; 4]> {
        let bounds = layer.manifest.mercator_footprint();
        let window = PixelWindow {
            bounds,
            resolution: bounds.width() / 60.0,
            cols: 60,
            rows: (bounds.height() / bounds.width() * 60.0) as u32,
        };
        let png = render_window_png(layer, &window, &layer.manifest.colors)
            .await
            .unwrap();
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        image
            .pixels()
            .map(|pixel| pixel.0)
            .filter(|color| color[3] > 0)
            .collect()
    }

    #[tokio::test]
    async fn a_scene_is_drawn_in_its_colours_with_the_ground_not_the_clouds_as_white() {
        const SIDE: usize = 512;
        const CLOUD_COLUMNS: usize = 4;
        // blue comes first and is brighter than red, and red falls to the east where the others rise
        let band = |value_at: fn(f64) -> f64| {
            let values = (0..SIDE * SIDE)
                .map(|index| match index % SIDE < CLOUD_COLUMNS {
                    true => 10_000.0,
                    false => value_at((index % SIDE) as f64),
                })
                .collect();
            Raster::from_vec(SIDE, SIDE, values, 10.0, f64::NAN).unwrap()
        };
        let blue = band(|column| 1000.0 + 2.0 * column);
        let green = band(|column| 500.0 + column);
        let red = band(|column| 300.0 - column / 2.0);
        let bands = terrano_core::BandedRaster::new(vec![blue, green, red]).unwrap();
        let params = CogParams {
            geo_keys: terrano_core::GeoKeyDirectory::projected(32632),
            origin_x: 400_000.0,
            origin_y: 5_200_000.0,
            pixel_width: 10.0,
            pixel_height: 10.0,
            overview_levels: 0,
            format: SampleFormat::F32,
            ..CogParams::default()
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("result.tif");
        let mut file = File::create(&path).unwrap();
        terrano_core::write_cog_bands(&bands, &params, &mut file).unwrap();
        let form = ImageryForm {
            asset_type: Some("imagery".to_string()),
            ..ImageryForm::default()
        };
        prepare_upload(&path, directory.path(), AssetType::Imagery, &form).unwrap();
        let summary = serde_json::json!({ "kind": "scene" });
        describe_scene(directory.path(), Some([2, 1, 0]), summary).unwrap();
        let manifest = stored_manifest(directory.path()).unwrap();
        let layer = open_layer(directory.path(), manifest).unwrap();
        let drawn = colors_drawn(&layer).await;
        let west = |[red, green, blue, _]: &[u8; 4]| *red > 200 && *green < 50 && *blue < 50;
        let east = |[red, green, blue, _]: &[u8; 4]| *red < 50 && *green > 200 && *blue > 200;
        assert!(drawn.iter().any(west), "{drawn:?}");
        assert!(drawn.iter().any(east), "{drawn:?}");
    }

    #[tokio::test]
    async fn classes_are_drawn_in_their_hues_and_values_on_a_ramp_or_in_grey() {
        let stripes = |_: usize, column: usize| if column / 37 % 2 == 0 { 3.0 } else { 8.0 };
        let classes = tempfile::tempdir().unwrap();
        let layer = result_layer(classes.path(), SampleFormat::U8, true, None, stripes);
        let drawn = colors_drawn(&layer).await;
        let expected = [3.0, 8.0].map(category_color).into_iter().collect();
        assert_eq!(drawn, expected);
        let layer = result_layer(classes.path(), SampleFormat::U8, true, Some(3.0), stripes);
        assert_eq!(colors_drawn(&layer).await, [category_color(8.0)].into());

        let is_grey = |color: &[u8; 4]| color[0] == color[1] && color[1] == color[2];
        let climb = |_: usize, column: usize| column as f64 / 4.0;
        let shades = tempfile::tempdir().unwrap();
        let layer = result_layer(shades.path(), SampleFormat::U8, false, None, climb);
        assert!(colors_drawn(&layer).await.iter().all(is_grey));
        let values = tempfile::tempdir().unwrap();
        let layer = result_layer(values.path(), SampleFormat::F32, false, None, climb);
        let drawn = colors_drawn(&layer).await;
        assert!(drawn.iter().any(|[red, _, blue, _]| red > blue));
        assert!(drawn.iter().any(|[red, _, blue, _]| blue > red));
    }

    #[tokio::test]
    async fn only_the_first_band_of_named_bands_is_drawn_brown_and_green_around_zero() {
        let directory = tempfile::tempdir().unwrap();
        let asset_dir = directory.path();
        // the first band falls by 1 in the west and rises by 1 in the east, with one wild cell
        let first = |row: usize, column: usize| match (row, column) {
            (0, 0) => 500.0,
            (_, column) if column < 128 => -1.0,
            _ => 1.0,
        };
        let bands: [&dyn Fn(usize, usize) -> f64; 3] = [&first, &|_, _| 900.0, &|_, _| 0.5];
        write_result(asset_dir, SampleFormat::F32, &bands);
        let summary =
            serde_json::json!({ "kind": "values", "first_band_drawn_as": "fall_and_rise" });
        let layer = described_layer(asset_dir, false, None, summary.clone());
        let drawn = colors_drawn(&layer).await;
        assert!(drawn.contains(&[140, 81, 10, 255]), "{drawn:?}");
        assert!(drawn.contains(&[0, 104, 55, 255]), "{drawn:?}");

        let nowhere = tempfile::tempdir().unwrap();
        let bands: [&dyn Fn(usize, usize) -> f64; 3] = [&|_, _| f64::NAN, &first, &first];
        write_result(nowhere.path(), SampleFormat::F32, &bands);
        let layer = described_layer(nowhere.path(), false, None, summary);
        assert!(colors_drawn(&layer).await.is_empty());
    }

    #[tokio::test]
    async fn one_wild_cell_leaves_the_colours_of_a_rising_first_band() {
        let climb = |row: usize, column: usize| match (row, column) {
            (0, 0) => 1e6,
            (_, column) => column as f64,
        };
        let summary = serde_json::json!({ "kind": "values", "first_band_drawn_as": "values" });
        let directory = tempfile::tempdir().unwrap();
        write_result(directory.path(), SampleFormat::F32, &[&climb, &|_, _| 1.0]);
        let layer = described_layer(directory.path(), false, None, summary);
        let drawn = colors_drawn(&layer).await;
        assert!(drawn.len() > 100, "{} colours", drawn.len());
    }

    #[test]
    fn channels_stretch_low_to_high_and_clamp() {
        assert_eq!(to_channel(0.0, 0.0, 255.0), 0);
        assert_eq!(to_channel(128.0, 0.0, 255.0), 128);
        assert_eq!(to_channel(300.0, 100.0, 200.0), 255);
        assert_eq!(to_channel(5.0, 5.0, 5.0), 0);
    }
}
