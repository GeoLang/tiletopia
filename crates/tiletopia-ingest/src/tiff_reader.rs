//! GeoTIFF heightmap reader.

use crate::{Heightmap, IngestError};
use std::path::Path;
use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;

const RASTER_TYPE_GEO_KEY: u16 = 1025;
const RASTER_PIXEL_IS_POINT: u16 = 2;

/// Parse geographic bounds from GeoTIFF tags.
///
/// Tries (in order):
/// 1. ModelTransformation tag (34264) — 4×4 affine matrix
/// 2. ModelPixelScale (33550) + ModelTiepoint (33922)
/// 3. Fallback placeholder bounds
fn parse_geo_bounds<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
    width: usize,
    height: usize,
) -> [f64; 4] {
    georeferenced_bounds(decoder, width, height).unwrap_or([
        0.0,
        0.0,
        width as f64 / 3600.0,
        height as f64 / 3600.0,
    ])
}

fn georeferenced_bounds<R: std::io::Read + std::io::Seek>(
    decoder: &mut Decoder<R>,
    width: usize,
    height: usize,
) -> Option<[f64; 4]> {
    // ModelTransformation (34264): 16 doubles forming a 4×4 affine matrix
    if let Ok(matrix) = decoder.get_tag_f64_vec(Tag::ModelTransformationTag)
        && matrix.len() >= 16
    {
        let west = matrix[3];
        let north = matrix[7];
        let east = west + width as f64 * matrix[0];
        let south = north + height as f64 * matrix[5];
        return Some([west, south, east, north]);
    }

    // ModelPixelScale (33550): [ScaleX, ScaleY, ScaleZ]
    // ModelTiepoint (33922): [I, J, K, X, Y, Z]
    if let (Ok(scale), Ok(tiepoint)) = (
        decoder.get_tag_f64_vec(Tag::ModelPixelScaleTag),
        decoder.get_tag_f64_vec(Tag::ModelTiepointTag),
    ) && scale.len() >= 2
        && tiepoint.len() >= 6
    {
        let scale_x = scale[0];
        let scale_y = scale[1];
        let (i, j) = (tiepoint[0], tiepoint[1]);
        let (x, y) = (tiepoint[3], tiepoint[4]);
        let west = x - i * scale_x;
        let north = y + j * scale_y;
        let east = west + width as f64 * scale_x;
        let south = north - height as f64 * scale_y;
        return Some([west, south, east, north]);
    }

    None
}

fn parse_nodata<R: std::io::Read + std::io::Seek>(decoder: &mut Decoder<R>) -> Option<f64> {
    decoder
        .get_tag_ascii_string(Tag::GdalNodata)
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

pub struct GridLayout {
    pub width: usize,
    pub height: usize,
    pub bounds: [f64; 4],
    pub nodata: Option<f64>,
    pub georeferenced: bool,
    pub rotated: bool,
    pub pixel_is_point: bool,
}

pub fn grid_layout(path: &Path) -> Result<GridLayout, IngestError> {
    let file = std::fs::File::open(path)?;
    let mut decoder = Decoder::new(std::io::BufReader::new(file))
        .map_err(|e| IngestError::ParseError(format!("TIFF decode error: {e}")))?;
    let (width, height) = decoder
        .dimensions()
        .map_err(|e| IngestError::ParseError(format!("TIFF dimensions error: {e}")))?;
    let (width, height) = (width as usize, height as usize);

    let rotated = decoder
        .get_tag_f64_vec(Tag::ModelTransformationTag)
        .is_ok_and(|matrix| matrix.len() >= 16 && (matrix[1] != 0.0 || matrix[4] != 0.0));
    let pixel_is_point = decoder
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .is_ok_and(|keys| {
            // the directory opens with a four-short header, the same size as one key entry
            keys.as_chunks::<4>()
                .0
                .iter()
                .skip(1)
                .any(|key| key[0] == RASTER_TYPE_GEO_KEY && key[3] == RASTER_PIXEL_IS_POINT)
        });

    Ok(GridLayout {
        width,
        height,
        bounds: parse_geo_bounds(&mut decoder, width, height),
        nodata: parse_nodata(&mut decoder),
        georeferenced: georeferenced_bounds(&mut decoder, width, height).is_some(),
        rotated,
        pixel_is_point,
    })
}

fn samples_of(image: DecodingResult, count: usize) -> Result<Vec<f64>, IngestError> {
    let samples: Vec<f64> = match image {
        DecodingResult::F32(data) => data.into_iter().map(|v| v as f64).collect(),
        DecodingResult::F64(data) => data,
        DecodingResult::U16(data) => data.into_iter().map(|v| v as f64).collect(),
        DecodingResult::I16(data) => data.into_iter().map(|v| v as f64).collect(),
        DecodingResult::U32(data) => data.into_iter().map(|v| v as f64).collect(),
        DecodingResult::I32(data) => data.into_iter().map(|v| v as f64).collect(),
        DecodingResult::U8(data) => data.into_iter().map(|v| v as f64).collect(),
        DecodingResult::I8(data) => data.into_iter().map(|v| v as f64).collect(),
        _ => {
            return Err(IngestError::ParseError(
                "unsupported TIFF sample format".into(),
            ));
        }
    };
    if samples.len() != count {
        return Err(IngestError::ParseError(format!(
            "expected {count} samples, got {}",
            samples.len()
        )));
    }
    Ok(samples)
}

pub struct ChunkedGrid {
    decoder: Decoder<std::io::BufReader<std::fs::File>>,
    grid_width: usize,
    chunk_width: usize,
    chunk_height: usize,
}

pub struct GridChunk {
    first_column: usize,
    first_row: usize,
    width: usize,
    samples: Vec<f64>,
}

impl GridChunk {
    pub fn sample(&self, column: usize, row: usize) -> f64 {
        self.samples[(row - self.first_row) * self.width + column - self.first_column]
    }
}

impl ChunkedGrid {
    pub fn open(path: &Path) -> Result<Self, IngestError> {
        let file = std::fs::File::open(path)?;
        let mut decoder = Decoder::new(std::io::BufReader::new(file))
            .map_err(|e| IngestError::ParseError(format!("TIFF decode error: {e}")))?;
        let (width, height) = decoder
            .dimensions()
            .map_err(|e| IngestError::ParseError(format!("TIFF dimensions error: {e}")))?;
        let (chunk_width, chunk_height) = decoder.chunk_dimensions();
        Ok(Self {
            decoder,
            grid_width: width as usize,
            chunk_width: chunk_width as usize,
            // tiff writers may give a single strip more rows than the image has
            chunk_height: chunk_height.min(height) as usize,
        })
    }

    pub fn samples_per_chunk(&self) -> u64 {
        self.chunk_width as u64 * self.chunk_height as u64
    }

    fn chunks_across(&self) -> usize {
        self.grid_width.div_ceil(self.chunk_width)
    }

    pub fn chunk_with(&self, column: usize, row: usize) -> u32 {
        (row / self.chunk_height * self.chunks_across() + column / self.chunk_width) as u32
    }

    pub fn read(&mut self, chunk: u32) -> Result<GridChunk, IngestError> {
        let (width, height) = self.decoder.chunk_data_dimensions(chunk);
        let image = self
            .decoder
            .read_chunk(chunk)
            .map_err(|e| IngestError::ParseError(format!("TIFF read error: {e}")))?;
        let index = chunk as usize;
        Ok(GridChunk {
            first_column: index % self.chunks_across() * self.chunk_width,
            first_row: index / self.chunks_across() * self.chunk_height,
            width: width as usize,
            samples: samples_of(image, width as usize * height as usize)?,
        })
    }
}

/// Read a GeoTIFF DEM/DTM into a Heightmap.
pub fn read(path: &Path) -> Result<Heightmap, IngestError> {
    let file = std::fs::File::open(path)?;
    let mut decoder = Decoder::new(std::io::BufReader::new(file))
        .map_err(|e| IngestError::ParseError(format!("TIFF decode error: {e}")))?;

    let (width, height) = decoder
        .dimensions()
        .map_err(|e| IngestError::ParseError(format!("TIFF dimensions error: {e}")))?;
    let width = width as usize;
    let height = height as usize;

    let bounds = parse_geo_bounds(&mut decoder, width, height);
    let nodata = parse_nodata(&mut decoder);

    let image = decoder
        .read_image()
        .map_err(|e| IngestError::ParseError(format!("TIFF read error: {e}")))?;
    let elevations = samples_of(image, width * height)?;

    tracing::info!(
        "Read {}×{} heightmap from {} (min={:.1}, max={:.1})",
        width,
        height,
        path.display(),
        elevations.iter().copied().fold(f64::INFINITY, f64::min),
        elevations.iter().copied().fold(f64::NEG_INFINITY, f64::max),
    );

    Ok(Heightmap {
        width,
        height,
        elevations,
        bounds,
        nodata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fallback_bounds() {
        let width = 3600;
        let height = 1800;
        // Create a minimal TIFF in memory with no geo tags
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut encoder = tiff::encoder::TiffEncoder::new(&mut buf).unwrap();
            let data = vec![0u8; width * height];
            encoder
                .write_image::<tiff::encoder::colortype::Gray8>(width as u32, height as u32, &data)
                .unwrap();
        }
        buf.set_position(0);
        let mut decoder = Decoder::new(buf).unwrap();
        let bounds = parse_geo_bounds(&mut decoder, width, height);
        assert_eq!(
            bounds,
            [0.0, 0.0, width as f64 / 3600.0, height as f64 / 3600.0]
        );
    }
}
