use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use geoplumb::caps::Crs;
use geoplumb::elements::{RasterFile, RasterFileFormat, StoredRaster};
use terrano_core::{SampleFormat, TypedBand};
use tiff::encoder::{TiffEncoder, colortype};
use tiff::tags::Tag;

use crate::asset_failure::AssetFailure;
use crate::upload::lowercase_extension;
use crate::vector_files::sidecar;

// ascii and .hdr headers are a dozen short lines
const MOST_HEADER_BYTES: u64 = 64 * 1024;

pub(crate) fn is_raster_file(extension: &str) -> bool {
    matches!(extension, "asc" | "flt" | "img")
}

struct RasterSize {
    columns: u64,
    rows: u64,
    bands: u64,
    sample_bytes: u64,
    block_cells: u64,
}

fn head(path: &Path) -> Result<Vec<u8>, String> {
    let mut head = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MOST_HEADER_BYTES).read_to_end(&mut head))
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    Ok(head)
}

struct KeywordHeader {
    words: Vec<String>,
}

impl KeywordHeader {
    fn new(header: &[u8]) -> Self {
        Self {
            words: String::from_utf8_lossy(header)
                .split_ascii_whitespace()
                .map(str::to_string)
                .collect(),
        }
    }

    // the ehdr reader takes the last line that names a keyword, and the ascii grid reader the first
    fn values<'a>(&'a self, keyword: &'a str) -> impl Iterator<Item = &'a str> {
        self.words
            .windows(2)
            .filter(move |pair| pair[0].eq_ignore_ascii_case(keyword))
            .map(|pair| pair[1].as_str())
    }

    fn largest(&self, keyword: &str) -> Option<u64> {
        self.values(keyword)
            .filter_map(|value| value.parse().ok())
            .max()
    }

    fn size(&self, sample_bytes: u64) -> Result<RasterSize, String> {
        let required = |keyword: &str| {
            self.largest(keyword)
                .ok_or_else(|| format!("the header names no {keyword}"))
        };
        Ok(RasterSize {
            columns: required("ncols")?,
            rows: required("nrows")?,
            bands: self.largest("nbands").unwrap_or(1),
            sample_bytes,
            block_cells: 0,
        })
    }
}

fn ascii_grid_size(path: &Path) -> Result<RasterSize, String> {
    let header = KeywordHeader::new(&head(path)?);
    // geoplumb stores a grid as int32 or float32, and as float64 when its nodata value fits neither
    let nodata_fits_32_bits = header
        .values("NODATA_value")
        .filter_map(|value| value.parse::<f64>().ok())
        .all(|value| value.fract() == 0.0 || (value as f32).is_normal());
    header.size(if nodata_fits_32_bits { 4 } else { 8 })
}

fn floating_point_raster_size(path: &Path) -> Result<RasterSize, String> {
    let header = [path.with_extension("hdr"), path.with_extension("HDR")]
        .into_iter()
        .find(|header| header.is_file())
        .ok_or("a .flt is read with the .hdr beside it, upload both as one zip")?;
    let header = KeywordHeader::new(&head(&header)?);
    header.size(header.largest("nbits").unwrap_or(32).div_ceil(8))
}

const HFA_ENTRY_BYTES: usize = 128;
// the start of the Eimg_Layer type in the dictionary erdas and gdal write
const HFA_LAYER_FIELDS: &[u8] = b"1:lwidth,1:lheight,1:e3:thematic,athematic,fft of real-valued data,layerType,1:e13:u1,u2,u4,u8,s8,u16,s16,u32,s32,f32,f64,c64,c128,pixelType,1:lblockWidth,1:lblockHeight,";
const MOST_HFA_ENTRIES: usize = 10_000;

struct HfaFile {
    file: File,
}

impl HfaFile {
    fn bytes<const N: usize>(&mut self, offset: u32) -> Result<[u8; N], String> {
        let mut bytes = [0; N];
        self.file
            .seek(SeekFrom::Start(u64::from(offset)))
            .and_then(|_| self.file.read_exact(&mut bytes))
            .map_err(|error| format!("the Imagine file at byte {offset}: {error}"))?;
        Ok(bytes)
    }

    fn number(&mut self, offset: u32) -> Result<u32, String> {
        self.bytes(offset).map(u32::from_le_bytes)
    }
}

fn hfa_size(path: &Path) -> Result<RasterSize, String> {
    let mut hfa = HfaFile {
        file: File::open(path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?,
    };
    if &hfa.bytes::<15>(0)? != b"EHFA_HEADER_TAG" {
        return Err("not an Erdas Imagine file, it does not start with EHFA_HEADER_TAG".into());
    }
    let header = hfa.number(16)?;
    let past_header = |bytes: u32| {
        header
            .checked_add(bytes)
            .ok_or("the Imagine header lies past the end of the file")
    };
    let root = hfa.number(past_header(8)?)?;
    let dictionary_position = hfa.number(past_header(14)?)?;

    let mut dictionary = Vec::new();
    hfa.file
        .seek(SeekFrom::Start(u64::from(dictionary_position)))
        .and_then(|_| {
            (&hfa.file)
                .take(MOST_HEADER_BYTES)
                .read_to_end(&mut dictionary)
        })
        .map_err(|error| format!("the Imagine dictionary: {error}"))?;
    let has_known_layout = dictionary
        .iter()
        .position(|byte| *byte == 0)
        .is_some_and(|end| {
            let mut layer_types = dictionary[..end]
                .split(|byte| *byte == b'{')
                .filter(|fields| fields.windows(12).any(|window| window == b"}Eimg_Layer,"));
            layer_types
                .next()
                .is_some_and(|fields| fields.starts_with(HFA_LAYER_FIELDS))
                && layer_types.next().is_none()
        });
    if !has_known_layout {
        return Err(
            "the Imagine dictionary defines Eimg_Layer in a way this server does not read".into(),
        );
    }

    let mut size = RasterSize {
        columns: 0,
        rows: 0,
        bands: 0,
        sample_bytes: 0,
        block_cells: 0,
    };
    let mut position = hfa.number(root.checked_add(12).ok_or("the root entry is misplaced")?)?;
    for _ in 0..MOST_HFA_ENTRIES {
        if position == 0 {
            return Ok(size);
        }
        let entry: [u8; HFA_ENTRY_BYTES] = hfa.bytes(position)?;
        let word = |at: usize| u32::from_le_bytes(entry[at..at + 4].try_into().expect("4 bytes"));
        let type_name = entry[88..120].split(|byte| *byte == 0).next();
        if type_name == Some(b"Eimg_Layer") {
            // width, height, two 2 byte types, block width and block height
            let layer: [u8; 20] = hfa.bytes(word(16))?;
            let field = |at: usize| {
                u64::from(u32::from_le_bytes(
                    layer[at..at + 4].try_into().expect("4 bytes"),
                ))
            };
            size.columns = size.columns.max(field(0));
            size.rows = size.rows.max(field(4));
            // imagine numbers its pixel types u1, u2, u4, u8, s8, u16, s16, u32, s32, f32, f64
            let sample_bytes = match u16::from_le_bytes([layer[10], layer[11]]) {
                0..=4 => 1,
                5 | 6 => 2,
                7..=9 => 4,
                _ => 8,
            };
            size.sample_bytes = size.sample_bytes.max(sample_bytes);
            size.block_cells = size.block_cells.max(field(12).saturating_mul(field(16)));
            size.bands += 1;
        } else if type_name.is_some_and(|name| name.eq_ignore_ascii_case(b"Eimg_Layer")) {
            return Err("the Imagine layers have a type name this server does not read".into());
        }
        position = word(0);
    }
    Err(format!(
        "the Imagine file has more than {MOST_HFA_ENTRIES} entries under its root"
    ))
}

fn raster_size(path: &Path) -> Result<RasterSize, String> {
    match lowercase_extension(path).as_str() {
        "img" => hfa_size(path),
        "asc" => ascii_grid_size(path),
        _ => floating_point_raster_size(path),
    }
}

pub(crate) fn band_count(path: &Path) -> Result<u64, String> {
    raster_size(path).map(|size| size.bands)
}

// geoplumb decodes one band at a time as f64 and stores it in its own sample type
const DECODED_BYTES_PER_CELL: u64 = 8;

fn bytes_held(path: &Path) -> Result<u64, String> {
    let RasterSize {
        columns,
        rows,
        bands,
        sample_bytes,
        block_cells,
    } = raster_size(path)?;
    let file_bytes = std::fs::metadata(path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?
        .len();
    let stored_bytes_per_cell = bands.saturating_mul(sample_bytes);
    Ok(columns
        .saturating_mul(rows)
        .saturating_mul(stored_bytes_per_cell.saturating_add(DECODED_BYTES_PER_CELL))
        .saturating_add(block_cells.saturating_mul(DECODED_BYTES_PER_CELL))
        .saturating_add(file_bytes))
}

// 0 for files that are read another way, or are about to be refused
pub(crate) fn most_bytes_held(paths: &[PathBuf]) -> u64 {
    paths
        .iter()
        .filter(|path| is_raster_file(&lowercase_extension(path)))
        .filter_map(|path| bytes_held(path).ok())
        .max()
        .unwrap_or(0)
}

pub(crate) fn cell_count(path: &Path) -> Result<u64, String> {
    raster_size(path).map(|size| size.columns.saturating_mul(size.rows))
}

pub(crate) fn link_sidecars(input: &Path, linked: &Path) -> Result<(), String> {
    if !is_raster_file(&lowercase_extension(input)) {
        return Ok(());
    }
    let sidecars = ["hdr", "prj"]
        .into_iter()
        .filter_map(|extension| sidecar(input, extension));
    for sidecar in sidecars {
        let target = linked.with_extension(sidecar.extension().unwrap_or_default());
        std::fs::hard_link(&sidecar, &target)
            .map_err(|error| format!("{}: {error}", target.display()))?;
    }
    Ok(())
}

pub(crate) struct DecodedRasterFile {
    pub(crate) bands: Vec<TypedBand>,
    pub(crate) nodata: Option<f64>,
    pub(crate) west: f64,
    pub(crate) north: f64,
    pub(crate) cell_width: f64,
    pub(crate) cell_height: f64,
    pub(crate) crs: Option<Crs>,
}

pub(crate) fn read(path: &Path, most_bytes_held: u64) -> Result<DecodedRasterFile, String> {
    let extension = lowercase_extension(path);
    let format = match extension.as_str() {
        "asc" => RasterFileFormat::Aaigrid,
        "flt" => RasterFileFormat::Ehdr,
        "img" => RasterFileFormat::Hfa,
        other => return Err(format!("{other} is not a raster this server reads")),
    };
    let bytes_held = bytes_held(path)?;
    if bytes_held > most_bytes_held {
        return Err(format!(
            "this {extension} takes {bytes_held} bytes of memory to decode, past the limit of {most_bytes_held}: convert it with gdal_translate -of COG -co COMPRESS=DEFLATE"
        ));
    }
    let StoredRaster {
        cells,
        geotransform: [west, cell_width, _, north, _, negative_cell_height],
    } = RasterFile::read_cells(path, format, None).map_err(|error| error.to_string())?;
    Ok(DecodedRasterFile {
        nodata: cells
            .nodata
            .first()
            .copied()
            .flatten()
            .and_then(|nodata| nodata.f64()),
        bands: cells.bands,
        west,
        north,
        cell_width,
        cell_height: -negative_cell_height,
        crs: cells.crs,
    })
}

pub(crate) fn sample_format(bands: &[TypedBand]) -> Result<SampleFormat, String> {
    let format = bands[0].format();
    if bands.iter().any(|band| band.format() != format) {
        return Err("the bands have different sample types, and one image has one".into());
    }
    if !format.fits_f64() {
        return Err(format!("{} samples are not served", format.name()));
    }
    Ok(format)
}

pub(crate) fn sample(band: &TypedBand, index: usize) -> f64 {
    match band {
        TypedBand::U8 { samples, .. } => f64::from(samples.values()[index]),
        TypedBand::I8 { samples, .. } => f64::from(samples.values()[index]),
        TypedBand::U16 { samples, .. } => f64::from(samples.values()[index]),
        TypedBand::I16 { samples, .. } => f64::from(samples.values()[index]),
        TypedBand::U32 { samples, .. } => f64::from(samples.values()[index]),
        TypedBand::I32 { samples, .. } => f64::from(samples.values()[index]),
        TypedBand::F32(samples) => f64::from(samples.values()[index]),
        TypedBand::F64(raster) => raster.data()[index],
        TypedBand::I64 { .. }
        | TypedBand::U64 { .. }
        | TypedBand::CI16 { .. }
        | TypedBand::CI32 { .. }
        | TypedBand::CF32 { .. }
        | TypedBand::CF64 { .. } => unreachable!("sample_format refuses types past f64"),
    }
}

fn write_dem_geotiff(raster: &DecodedRasterFile, path: &Path) -> Result<(), String> {
    let [band] = raster.bands.as_slice() else {
        return Err(format!(
            "dem_bands: an elevation raster has one band, this one has {}",
            raster.bands.len()
        ));
    };
    sample_format(&raster.bands)?;
    let (width, height) = (band.width(), band.height());
    let elevations: Vec<f64> = (0..width * height)
        .map(|index| match band.is_absent(index) {
            true => f64::NAN,
            false => sample(band, index),
        })
        .collect();

    let write_failed = |error: tiff::TiffError| format!("could not write the elevations: {error}");
    let file = File::create(path).map_err(|error| error.to_string())?;
    let mut encoder = TiffEncoder::new(BufWriter::new(file)).map_err(write_failed)?;
    let mut image = encoder
        .new_image::<colortype::Gray64Float>(width as u32, height as u32)
        .map_err(write_failed)?;
    let scale = [raster.cell_width, raster.cell_height, 0.0];
    let tiepoint = [0.0, 0.0, 0.0, raster.west, raster.north, 0.0];
    image
        .encoder()
        .write_tag(Tag::ModelPixelScaleTag, &scale[..])
        .map_err(write_failed)?;
    image
        .encoder()
        .write_tag(Tag::ModelTiepointTag, &tiepoint[..])
        .map_err(write_failed)?;
    if let Some(crs) = &raster.crs
        && let Some(code) = crs.epsg().and_then(|code| u16::try_from(code).ok())
    {
        let is_geographic = crs.is_geographic().map_err(|error| error.to_string())?;
        // geotiff keys: 1024 model type, 1025 raster type of pixel is area, 2048 geographic crs, 3072 projected crs
        let (model_type, crs_key) = match is_geographic {
            true => (2, 2048),
            false => (1, 3072),
        };
        let keys: [u16; 16] = [
            1, 1, 0, 3, 1024, 0, 1, model_type, 1025, 0, 1, 1, crs_key, 0, 1, code,
        ];
        image
            .encoder()
            .write_tag(Tag::GeoKeyDirectoryTag, &keys[..])
            .map_err(write_failed)?;
    }
    image.write_data(&elevations).map_err(write_failed)
}

fn imagine_well_known_text(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    const TAG: &[u8] = b"PE_COORDSYS,.";
    // gdal's HFAGetPEString takes the ESRI WKT 30 bytes past the tag
    const TEXT_AFTER_TAG: usize = 30;
    let bytes = std::fs::read(path)?;
    Ok(bytes
        .windows(TAG.len())
        .position(|window| window.eq_ignore_ascii_case(TAG))
        .and_then(|tag| bytes.get(tag + TEXT_AFTER_TAG..))
        .and_then(|text| text.split(|byte| *byte == 0).next())
        .map(<[u8]>::to_vec))
}

fn write_prj_beside(converted: &Path, input_path: &Path) -> std::io::Result<()> {
    // geoplumb's Crs has no vertical part
    let text = match lowercase_extension(input_path).as_str() {
        "img" => imagine_well_known_text(input_path)?,
        _ => sidecar(input_path, "prj").map(std::fs::read).transpose()?,
    };
    match text {
        Some(text) => std::fs::write(converted.with_extension("prj"), text),
        None => Ok(()),
    }
}

fn dem_as_geotiff(
    input_path: &Path,
    directory: &Path,
    most_bytes_held: u64,
) -> Result<PathBuf, AssetFailure> {
    let input_name = input_path.file_name().unwrap_or_default().display();
    let converted = directory.join(format!("{input_name}.tif"));
    read(input_path, most_bytes_held)
        .and_then(|raster| write_dem_geotiff(&raster, &converted))
        .map_err(|reason| AssetFailure::UploadedData(format!("{input_name}: {reason}")))?;
    write_prj_beside(&converted, input_path)?;
    Ok(converted)
}

pub(crate) fn readable_dems(
    input_paths: Vec<PathBuf>,
    converted_dir: &Path,
    most_bytes_held: u64,
) -> Result<Vec<PathBuf>, AssetFailure> {
    input_paths
        .into_iter()
        .enumerate()
        .map(|(index, path)| {
            if !is_raster_file(&lowercase_extension(&path)) {
                return Ok(path);
            }
            // two files of one upload can have the same name in different directories
            let directory = converted_dir.join(index.to_string());
            std::fs::create_dir_all(&directory)
                .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
            dem_as_geotiff(&path, &directory, most_bytes_held)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRID: &str = "ncols 3\nnrows 2\nxllcorner 500000\nyllcorner 5200000\ncellsize 10\nNODATA_value -9999\n1.5 2 3\n4 -9999 6\n";

    #[test]
    fn an_ascii_grid_keeps_its_cells_and_place_as_a_geotiff() {
        let dir = tempfile::tempdir().unwrap();
        let grid = dir.path().join("dem.asc");
        std::fs::write(&grid, GRID).unwrap();
        std::fs::write(
            grid.with_extension("prj"),
            "Projection UTM\nZone 32\nDatum WGS84\nUnits METERS\n",
        )
        .unwrap();

        let converted = dem_as_geotiff(&grid, dir.path(), 1 << 20).unwrap();

        let heights = tiletopia_ingest::read_heightmap(&converted).unwrap();
        assert_eq!((heights.width, heights.height), (3, 2));
        assert_eq!(heights.bounds, [500000.0, 5200000.0, 500030.0, 5200020.0]);
        assert_eq!(heights.elevations[..4], [1.5, 2.0, 3.0, 4.0]);
        assert!(heights.elevations[4].is_nan());
        assert_eq!(
            tiletopia_ingest::crs_detect::detect_crs_from_geotiff(&converted).to_epsg(),
            Some(32632)
        );
    }

    struct GeoidAt48Metres;

    impl tiletopia_ingest::dem_wgs84::Egm96Geoid for GeoidAt48Metres {
        fn undulations(&self, places: &[[f64; 2]]) -> Result<Vec<f64>, String> {
            Ok(vec![48.0; places.len()])
        }
    }

    #[test]
    fn an_ascii_grid_and_an_imagine_file_keep_their_vertical_crs() {
        use tiletopia_ingest::dem_wgs84::{DemHeights, read_dem_wgs84};

        // gdal 3.13.3 wrote both from one 4 by 4 raster of 100 in EPSG:4326+5773
        const IMAGINE: &[u8] = include_bytes!("../tests/fixtures/dem_egm96_gdal.img");
        const GRID_PRJ: &str = r#"GEOGCS["GCS_WGS_1984",DATUM["D_WGS_1984",SPHEROID["WGS_1984",6378137.0,298.257223563]],PRIMEM["Greenwich",0.0],UNIT["Degree",0.0174532925199433]],VERTCS["EGM96_height",VDATUM["EGM96_Geoid"],PARAMETER["Vertical_Shift",0.0],PARAMETER["Direction",1.0],UNIT["Meter",1.0]]"#;
        let dir = tempfile::tempdir().unwrap();
        let imagine = dir.path().join("dem.img");
        std::fs::write(&imagine, IMAGINE).unwrap();
        let grid = dir.path().join("dem.asc");
        let row = "100 100 100 100\n";
        let header = "ncols 4\nnrows 4\nxllcorner 7\nyllcorner 46.96\ncellsize 0.01\n";
        std::fs::write(&grid, format!("{header}{}", row.repeat(4))).unwrap();
        std::fs::write(grid.with_extension("prj"), GRID_PRJ).unwrap();
        let heights = DemHeights {
            egm96_geoid: Some(&GeoidAt48Metres),
            ..DemHeights::default()
        };

        for input in [imagine, grid] {
            let converted = dem_as_geotiff(&input, dir.path(), 1 << 20).unwrap();
            let dem = read_dem_wgs84(&converted, None, u64::MAX, heights).unwrap();
            assert_eq!(dem.elevations, [148.0; 16], "{}", input.display());
        }
    }

    #[test]
    fn a_grid_past_the_memory_limit_is_refused_from_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let grid = dir.path().join("dem.asc");
        std::fs::write(&grid, GRID.replace("ncols 3", "ncols 300000000")).unwrap();

        let error = read(&grid, 1 << 30).err().unwrap();

        assert!(error.contains("7200000"), "{error}");
    }
}
